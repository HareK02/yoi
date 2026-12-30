//! Workspace-authority-backed Worker session management tools.

pub(crate) mod permission_declaration;

#[cfg(test)]
#[path = "manage_worker_startup_tests.rs"]
mod startup_tests;

#[cfg(test)]
#[path = "manage_worker_remove_tests.rs"]
mod remove_tests;

use std::sync::Arc;

use agen::tool::{Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolMeta, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use protocol::Segment;
use server_api::authorization::PermissionResource;
use server_api::worker_workdirs::{
    ManagedWorkerWorkdirInspectRequest, ManagedWorkerWorkdirInspection,
    ManagedWorkerWorkdirMutationRequest, ManagedWorkerWorkdirOperation,
    ManagedWorkerWorkdirOperationState, ManagedWorkerWorkdirStatusRequest,
};
use server_api::{BrowserWorkerWorkingDirectorySelection, CreateWorkspaceWorkerRequest};

use crate::feature::contracts::{
    WORKER_CONTROL_SERVICE_ID, WORKER_CONTROL_SERVICE_VERSION, WORKER_LIFECYCLE_SERVICE_ID,
    WORKER_LIFECYCLE_SERVICE_VERSION, WorkerControlInputKind, WorkerControlService,
    WorkerControlStopKind, WorkerControlSubject, WorkerLifecycleService,
    WorkerLifecycleSpawnRequest, WorkerLifecycleWorkdirAttachment, WorkerObservationSubjectRef,
};
use crate::feature::{
    FeatureDescriptor, FeatureInstallContext, FeatureInstallError, FeatureModule,
    ServiceDeclaration, ServiceId, ToolContribution, ToolDeclaration,
};
use crate::spawn::registry::{SpawnedWorkerRegistry, SubWorkerStopSummary};
use crate::worker::{WorkspaceClient, WorkspaceClientError, WorkspaceResponse};

const FEATURE_ID: &str = "worker";
const FEATURE_NAME: &str = "Worker";
const FEATURE_DESCRIPTION: &str =
    "Workspace-authority tools for managing Workdir-bound Backend/Runtime Worker sessions.";
#[cfg(test)]
const INITIAL_WORKDIR_ALIAS: &str = "workdir";

struct WorkspaceWorkerControlService {
    client: Arc<dyn WorkspaceClient>,
    workspace_id: String,
    registry: Option<Arc<SpawnedWorkerRegistry>>,
    runtime_worker_control: bool,
}

impl WorkspaceWorkerControlService {
    fn authorize_runtime_operation(&self, operation: &str) -> Result<(), WorkspaceClientError> {
        if !self.runtime_worker_control {
            return Err(WorkspaceClientError::Unavailable(
                "Runtime Worker control is not enabled for this Worker".into(),
            ));
        }
        // Common authorization permits using the operation. The Backend separately
        // checks the authenticated caller's control grant for the actual target.
        self.client.authorize_operation(
            operation,
            &PermissionResource::WorkerOperation {
                workspace_id: self.workspace_id.clone(),
            },
        )
    }

    fn known_subworkers(&self) -> Result<Vec<serde_json::Value>, WorkspaceClientError> {
        let Some(registry) = &self.registry else {
            return Ok(Vec::new());
        };
        registry
            .list_observable_internal()
            .into_iter()
            .map(|internal| {
                let active = registry
                    .get_internal(&internal.worker_name)
                    .is_some_and(|record| {
                        record.session.session_id_string() == internal.session.session_id_string()
                    });
                let permissions = if active {
                    vec!["send_input", "stop", "observe"]
                } else {
                    vec!["observe"]
                };
                Ok(serde_json::json!({
                    "subject": {
                        "kind": "sub_worker",
                        "name": internal.worker_name,
                        "session_id": internal.session.session_id_string(),
                    },
                    "relation": "direct_child",
                    "permissions": permissions,
                    "display_name": internal.worker_name,
                    "state": subworker_list_state(internal.session.status()),
                }))
            })
            .collect()
    }
}

fn subworker_list_state(
    status: crate::internal_worker::WorkerStatus,
) -> server_api::WorkerListState {
    use crate::internal_worker::WorkerStatus as I;
    use server_api::WorkerListState as S;
    match status {
        I::Idle => S::Idle,
        I::Running => S::Running,
        I::Paused => S::Paused,
        I::Stopped => S::Stopped,
    }
}

impl std::fmt::Debug for WorkspaceWorkerControlService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceWorkerControlService")
            .field("workspace_id", &self.workspace_id)
            .field("has_subworker_registry", &self.registry.is_some())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl WorkerControlService for WorkspaceWorkerControlService {
    fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    async fn list_workers(&self) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let response = if self.runtime_worker_control {
            self.client.authorize_operation(
                "worker.list",
                &PermissionResource::Workspace {
                    workspace_id: self.workspace_id.clone(),
                },
            )?;
            self.client.execute_server_operation(
                crate::worker::WorkspaceServerOperation::WorkerControlList,
            )?
        } else {
            WorkspaceResponse {
                content_type: None,
                status: 200,
                body: serde_json::json!({ "items": [], "limit": 500, "truncated": false })
                    .to_string(),
            }
        };
        if !response.is_success() {
            return Ok(response);
        }

        let mut payload: serde_json::Value =
            serde_json::from_str(&response.body).map_err(|error| {
                WorkspaceClientError::Request(format!(
                    "invalid Workspace control response: {error}"
                ))
            })?;
        let limit = payload
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .filter(|limit| (1..=500).contains(limit))
            .ok_or_else(|| {
                WorkspaceClientError::Request(
                    "invalid Workspace control response: missing or invalid limit".into(),
                )
            })? as usize;
        let items = payload
            .get_mut("items")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| {
                WorkspaceClientError::Request(
                    "invalid Workspace control response: missing items".to_string(),
                )
            })?;
        for item in items.iter_mut() {
            let subject = item.get_mut("subject").ok_or_else(|| {
                WorkspaceClientError::Request(
                    "invalid Workspace control response: missing subject".to_string(),
                )
            })?;
            let runtime: server_api::WorkerControlSubject = serde_json::from_value(subject.take())
                .map_err(|error| {
                    WorkspaceClientError::Request(format!(
                        "invalid Workspace control subject: {error}"
                    ))
                })?;
            // Backend lists only Runtime subjects; the service adds the tagged
            // union that the Tool boundary exposes under the target key.
            *subject = serde_json::json!({
                "kind": "runtime_worker",
                "runtime_id": runtime.runtime_id,
                "worker_id": runtime.worker_id,
            });
        }
        let mut seen = std::collections::HashSet::new();
        items.retain(|item| {
            item.get("subject")
                .map(serde_json::Value::to_string)
                .is_none_or(|subject| seen.insert(subject))
        });
        for worker in self.known_subworkers()? {
            let is_new = worker
                .get("subject")
                .map(serde_json::Value::to_string)
                .is_none_or(|subject| seen.insert(subject));
            if is_new {
                items.push(worker);
            }
        }
        if items.len() > limit {
            items.truncate(limit);
            payload["truncated"] = serde_json::Value::Bool(true);
        }
        if let Some(registry) = &self.registry {
            // Parent diagnostics are not actionable Session targets.
            payload["sub_worker_restore_diagnostics"] =
                serde_json::to_value(registry.sub_worker_restore_diagnostics())
                    .map_err(|error| WorkspaceClientError::Request(error.to_string()))?;
        }
        Ok(WorkspaceResponse {
            content_type: response.content_type,
            status: response.status,
            body: serde_json::to_string(&payload)
                .map_err(|error| WorkspaceClientError::Request(error.to_string()))?,
        })
    }

    async fn worker_details(
        &self,
        runtime_id: String,
        worker_id: String,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if !self.runtime_worker_control {
            return Err(WorkspaceClientError::Unavailable(
                "Runtime Worker details are unavailable".into(),
            ));
        }
        self.client.authorize_operation(
            "worker.list",
            &PermissionResource::Workspace {
                workspace_id: self.workspace_id.clone(),
            },
        )?;
        self.client.execute_server_operation(
            crate::worker::WorkspaceServerOperation::WorkerControlDetails {
                runtime_id,
                worker_id,
            },
        )
    }

    async fn inspect_workdir(
        &self,
        request: ManagedWorkerWorkdirInspectRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if !self.runtime_worker_control {
            return Err(WorkspaceClientError::Unavailable(
                "Runtime Worker Workdir inspection is unavailable".into(),
            ));
        }
        self.client.authorize_operation(
            "worker.list",
            &PermissionResource::Workspace {
                workspace_id: self.workspace_id.clone(),
            },
        )?;
        self.client.execute_server_operation(
            crate::worker::WorkspaceServerOperation::WorkerControlWorkdirInspect(request),
        )
    }

    async fn change_workdir(
        &self,
        request: ManagedWorkerWorkdirMutationRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.authorize_runtime_operation("worker.workdir_connections")?;
        self.client.execute_server_operation(
            crate::worker::WorkspaceServerOperation::WorkerControlWorkdirChange(request),
        )
    }

    async fn workdir_evidence(
        &self,
        request: WorkdirEvidenceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.authorize_runtime_operation("worker.workdir_connections")?;
        if matches!(request, WorkdirEvidenceRequest::Removal { .. }) {
            self.authorize_runtime_operation("worker.remove")?;
        }
        self.client.execute_server_operation(
            crate::worker::WorkspaceServerOperation::WorkerControlWorkdirEvidence(request),
        )
    }

    async fn workdir_status(
        &self,
        request: ManagedWorkerWorkdirStatusRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.authorize_runtime_operation("worker.workdir_connections")?;
        self.client.execute_server_operation(
            crate::worker::WorkspaceServerOperation::WorkerControlWorkdirStatus(request),
        )
    }

    async fn send_input(
        &self,
        subject: WorkerControlSubject,
        content: String,
        kind: WorkerControlInputKind,
        segments: Option<Vec<protocol::Segment>>,
        submission_request_id: Option<String>,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if segments.is_some()
            && (kind != WorkerControlInputKind::User
                || matches!(&subject, WorkerControlSubject::SubWorker { .. }))
        {
            return Err(WorkspaceClientError::Request(
                "typed segments require Runtime Worker user input".into(),
            ));
        }
        match subject {
            WorkerControlSubject::RuntimeWorker {
                runtime_id,
                worker_id,
            } => {
                self.authorize_runtime_operation(match kind {
                    WorkerControlInputKind::User => "worker.send_input",
                    WorkerControlInputKind::Notify => "worker.messaging",
                })?;
                let kind = match kind {
                    WorkerControlInputKind::User => "user",
                    WorkerControlInputKind::Notify => "notify",
                };
                self.client.execute_server_operation(
                    crate::worker::WorkspaceServerOperation::WorkerControlInput {
                        runtime_id,
                        worker_id,
                        request: server_api::RuntimeWorkerInputRequest {
                            submission_request_id,
                            kind: Some(kind.to_string()),
                            content,
                            segments,
                        },
                    },
                )
            }
            WorkerControlSubject::SubWorker { name, session_id } => {
                if kind != WorkerControlInputKind::User {
                    return Err(WorkspaceClientError::Request(
                        "notify is not available for parent-owned subworkers".to_string(),
                    ));
                }
                self.ensure_permission(
                    &WorkerObservationSubjectRef::SubWorker {
                        name: name.clone(),
                        session_id: session_id.clone(),
                    },
                    "send_input",
                )
                .await?;
                let record = self
                    .registry
                    .as_ref()
                    .and_then(|registry| registry.get_internal(&name))
                    .filter(|record| record.session.session_id_string() == session_id)
                    .ok_or_else(|| {
                        WorkspaceClientError::Request(
                            "unknown Worker or permission not granted".to_string(),
                        )
                    })?;
                let request_id =
                    submission_request_id.unwrap_or_else(protocol::new_submission_request_id);
                let receipt = record
                    .session
                    .send_with_id(request_id.clone(), content)
                    .await
                    .map_err(|error| subworker_input_error(error, request_id))?;
                Ok(WorkspaceResponse {
                    content_type: None,
                    status: 200,
                    body: serde_json::json!({
                        "subject": { "kind": "sub_worker", "name": name, "session_id": session_id },
                        "submission_request_id": receipt.submission_request_id,
                        "submission_id": receipt.submission_id,
                        "disposition": receipt.disposition,
                        "outcome": receipt.outcome,
                    })
                    .to_string(),
                })
            }
        }
    }

    async fn stop_worker(
        &self,
        subject: WorkerControlSubject,
        kind: WorkerControlStopKind,
        reason: Option<String>,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        match subject {
            WorkerControlSubject::RuntimeWorker {
                runtime_id,
                worker_id,
            } => {
                self.authorize_runtime_operation("worker.stop")?;
                let operation = match kind {
                    WorkerControlStopKind::Stop => {
                        crate::worker::WorkspaceServerOperation::WorkerControlStop {
                            runtime_id,
                            worker_id,
                            request: server_api::RuntimeWorkerLifecycleRequest {
                                stop_intent: None,
                                reason,
                            },
                        }
                    }
                };
                self.client.execute_server_operation(operation)
            }
            WorkerControlSubject::SubWorker { name, session_id } => {
                self.ensure_permission(
                    &WorkerObservationSubjectRef::SubWorker {
                        name: name.clone(),
                        session_id: session_id.clone(),
                    },
                    "stop",
                )
                .await?;
                let registry = self.registry.as_ref().ok_or_else(|| {
                    WorkspaceClientError::Request(
                        "unknown Worker or permission not granted".to_string(),
                    )
                })?;
                if !registry
                    .get_internal(&name)
                    .is_some_and(|record| record.session.session_id_string() == session_id)
                {
                    return Err(WorkspaceClientError::Request(
                        "unknown Worker or permission not granted".to_string(),
                    ));
                }
                let summary = registry
                    .remove_internal_exact(&name, &session_id)
                    .await
                    .map_err(|error| WorkspaceClientError::Request(error.to_string()))?
                    .ok_or_else(|| {
                        WorkspaceClientError::Request(
                            "unknown Worker or permission not granted".to_string(),
                        )
                    })?;
                Ok(WorkspaceResponse {
                    content_type: None,
                    status: 200,
                    body: serde_json::to_string(&summary)
                        .map_err(|error| WorkspaceClientError::Request(error.to_string()))?,
                })
            }
        }
    }

    async fn cancel_worker(
        &self,
        runtime_id: String,
        worker_id: String,
        request: server_api::WorkerCancelRequest,
        lookup_only: bool,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.authorize_runtime_operation(if lookup_only {
            "worker.observe"
        } else {
            "worker.cancel"
        })?;
        let operation = if lookup_only {
            crate::worker::WorkspaceServerOperation::WorkerControlCancelOutcome {
                runtime_id,
                worker_id,
                request,
            }
        } else {
            crate::worker::WorkspaceServerOperation::WorkerControlCancel {
                runtime_id,
                worker_id,
                request,
            }
        };
        self.client.execute_server_operation(operation)
    }

    async fn spawn_worker(
        &self,
        request: WorkerLifecycleSpawnRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        WorkspaceWorkerLifecycleService {
            client: self.client.clone(),
        }
        .spawn(request)
        .await
    }

    async fn restore_worker(
        &self,
        runtime_id: String,
        worker_id: String,
        request: server_api::WorkerRestoreRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if !self.runtime_worker_control {
            return Err(WorkspaceClientError::Unavailable(
                "Runtime Worker control is not enabled for this Worker".to_string(),
            ));
        }
        self.authorize_runtime_operation("worker.restore")?;
        self.client.execute_server_operation(
            crate::worker::WorkspaceServerOperation::WorkerControlRestore {
                runtime_id,
                worker_id,
                request,
            },
        )
    }

    fn remove_runtime_worker(
        &self,
        runtime_id: &str,
        worker_id: &str,
        reason: &str,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if !self.runtime_worker_control {
            return Err(WorkspaceClientError::Unavailable(
                "Runtime Worker control is not enabled for this Worker".to_string(),
            ));
        }
        self.authorize_runtime_operation("worker.remove")?;
        self.client
            .execute_worker_remove(runtime_id, worker_id, reason)
    }

    async fn ensure_permission(
        &self,
        subject: &WorkerObservationSubjectRef,
        permission: &str,
    ) -> Result<(), WorkspaceClientError> {
        match subject {
            WorkerObservationSubjectRef::SubWorker { name, session_id } => {
                let known = self.registry.as_ref().is_some_and(|registry| {
                    if permission == "observe" {
                        registry
                            .get_internal_observation(name, session_id)
                            .is_some()
                    } else {
                        registry
                            .get_internal(name)
                            .is_some_and(|record| record.session.session_id_string() == *session_id)
                    }
                });
                if known && matches!(permission, "send_input" | "stop" | "observe") {
                    // The direct-child registry is the ownership authority.
                    Ok(())
                } else {
                    Err(WorkspaceClientError::Request(
                        "unknown Worker or permission not granted".to_string(),
                    ))
                }
            }
            WorkerObservationSubjectRef::RuntimeWorker {
                runtime_id,
                worker_id,
            } => {
                let operation = if permission == "notify" {
                    "worker.messaging".to_owned()
                } else {
                    format!("worker.{permission}")
                };
                let diagnose = |stage, error: &WorkspaceClientError| {
                    if permission == "observe" {
                        super::worker_observation::authorization_failure(stage, error);
                    }
                };
                self.authorize_runtime_operation(&operation)
                    .inspect_err(|error| diagnose("control_operation", error))?;
                let response = self
                    .client
                    .execute_server_operation(
                        crate::worker::WorkspaceServerOperation::WorkerControlAuthorize {
                            runtime_id: runtime_id.clone(),
                            worker_id: worker_id.clone(),
                            permission: permission.into(),
                        },
                    )
                    .inspect_err(|error| diagnose("control_target", error))?;
                if permission == "observe" {
                    // Only the decoded no-content verdict is a grant.
                    return match response.status {
                        204 if response.body.is_empty() => Ok(()),
                        200..=299 => Err(crate::worker::invalid_authorization_response()),
                        status => Err(WorkspaceClientError::AuthorizationRejected { status }),
                    }
                    .inspect_err(|error| diagnose("control_target", error));
                }
                if response.is_success() {
                    Ok(())
                } else {
                    Err(WorkspaceClientError::Request(format!(
                        "Worker target permission check returned {}: {}",
                        response.status, response.body
                    )))
                }
            }
        }
    }
}

struct WorkspaceWorkerLifecycleService {
    client: Arc<dyn WorkspaceClient>,
}

use crate::feature::contracts::validate_launch_selection;

pub(crate) fn canonical_launch_profile(profile: String) -> Result<String, ToolError> {
    server_api::launch_policy::validate_canonical_profile(&profile)
        .map_err(ToolError::InvalidArgument)?;
    Ok(profile)
}

fn workspace_worker_create_request(
    request: WorkerLifecycleSpawnRequest,
) -> Result<CreateWorkspaceWorkerRequest, WorkspaceClientError> {
    let control_operation_id = request.operation_id.filter(|id| {
        !id.trim().is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
    }).ok_or_else(|| WorkspaceClientError::Request(
        "operation_id is required for every Worker spawn (reuse the same ID and full input after an unknown outcome)".into()
    ))?;
    validate_launch_selection(&request.authorization, &request.profile)
        .map_err(WorkspaceClientError::Request)?;
    Ok(CreateWorkspaceWorkerRequest {
        runtime_id: request.runtime_id,
        display_name: request.display_name,
        singleton_key: request.singleton_key,
        profile: Some(request.profile),
        initial_submit: request.initial_submit,
        workdir_attachments: request
            .workdir_attachments
            .into_iter()
            .map(|attachment| BrowserWorkerWorkingDirectorySelection {
                alias: attachment.alias,
                working_directory_id: attachment.working_directory_id,
                relative_cwd: attachment.relative_cwd,
            })
            .collect(),
        feature_connections: request.feature_connections,
        control_operation_id: Some(control_operation_id),
        authorization: request.authorization,
    })
}

#[async_trait]
impl WorkerLifecycleService for WorkspaceWorkerLifecycleService {
    async fn spawn(
        &self,
        request: WorkerLifecycleSpawnRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let body = workspace_worker_create_request(request)?;
        let workspace_id = self.client.workspace_id().ok_or_else(|| {
            WorkspaceClientError::Unavailable("Worker creation requires Workspace identity".into())
        })?;
        self.client.authorize_operation(
            "worker.create",
            &PermissionResource::Workspace {
                workspace_id: workspace_id.into(),
            },
        )?;
        self.client.execute_server_operation(
            crate::worker::WorkspaceServerOperation::WorkerControlSpawn(body),
        )
    }
}

#[derive(Clone)]
pub struct ManageWorkerFeature {
    client: Arc<dyn WorkspaceClient>,
    control: Arc<dyn WorkerControlService>,
    direct_spawn: bool,
}

impl std::fmt::Debug for ManageWorkerFeature {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ManageWorkerFeature")
            .field("direct_spawn", &self.direct_spawn)
            .finish_non_exhaustive()
    }
}

pub fn manage_worker_feature(
    client: Arc<dyn WorkspaceClient>,
    registry: Option<Arc<SpawnedWorkerRegistry>>,
    direct_spawn: bool,
) -> ManageWorkerFeature {
    let workspace_id = client.workspace_id().unwrap_or_default().to_string();
    let control: Arc<dyn WorkerControlService> = Arc::new(WorkspaceWorkerControlService {
        client: client.clone(),
        workspace_id,
        registry,
        runtime_worker_control: true,
    });
    ManageWorkerFeature {
        client,
        control,
        direct_spawn,
    }
}

const SUB_WORKER_CONTROL_OPERATIONS: &[WorkerOperation] = &[
    WorkerOperation::List,
    WorkerOperation::SendInput,
    WorkerOperation::Stop,
];

pub struct SubWorkerControlFeature {
    client: Arc<dyn WorkspaceClient>,
    registry: Arc<SpawnedWorkerRegistry>,
}

impl SubWorkerControlFeature {
    pub fn new(client: Arc<dyn WorkspaceClient>, registry: Arc<SpawnedWorkerRegistry>) -> Self {
        Self { client, registry }
    }
}

impl FeatureModule for SubWorkerControlFeature {
    fn descriptor(&self) -> FeatureDescriptor {
        let mut descriptor = FeatureDescriptor::builtin("sub-worker-control", "SubWorker Control")
            .with_description(
                "Parent-owned SubWorker lifecycle through the canonical Worker control surface",
            )
            .with_provided_service(ServiceDeclaration::new(
                ServiceId::builtin(WORKER_CONTROL_SERVICE_ID),
                WORKER_CONTROL_SERVICE_VERSION,
                "Parent-owned SubWorker discovery and control operations",
            ));
        for operation in SUB_WORKER_CONTROL_OPERATIONS {
            descriptor = descriptor.with_tool(sub_worker_tool_declaration(*operation));
        }
        descriptor
    }

    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        let control: Arc<dyn WorkerControlService> = Arc::new(WorkspaceWorkerControlService {
            workspace_id: self.client.workspace_id().unwrap_or_default().to_string(),
            client: self.client.clone(),
            registry: Some(self.registry.clone()),
            runtime_worker_control: false,
        });
        context.services().provide(
            ServiceDeclaration::new(
                ServiceId::builtin(WORKER_CONTROL_SERVICE_ID),
                WORKER_CONTROL_SERVICE_VERSION,
                "Parent-owned SubWorker discovery and control operations",
            ),
            control.clone(),
        )?;
        for operation in SUB_WORKER_CONTROL_OPERATIONS {
            context.tools().register(worker_tool_contribution(
                *operation,
                control.clone(),
                false,
            ))?;
        }
        Ok(())
    }
}

pub fn sub_worker_control_feature(
    client: Arc<dyn WorkspaceClient>,
    registry: Arc<SpawnedWorkerRegistry>,
) -> SubWorkerControlFeature {
    SubWorkerControlFeature::new(client, registry)
}

impl FeatureModule for ManageWorkerFeature {
    fn declare_permissions(
        &self,
        registrar: &mut crate::feature::permissions::FeaturePermissionRegistrar<'_>,
    ) -> Result<(), FeatureInstallError> {
        permission_declaration::DECLARATION.declare(registrar)
    }

    fn descriptor(&self) -> FeatureDescriptor {
        let mut descriptor = FeatureDescriptor::builtin(FEATURE_ID, FEATURE_NAME)
            .with_description(FEATURE_DESCRIPTION)
            .with_provided_service(ServiceDeclaration::new(
                ServiceId::builtin(WORKER_LIFECYCLE_SERVICE_ID),
                WORKER_LIFECYCLE_SERVICE_VERSION,
                "Workspace-authoritative Worker lifecycle operations",
            ))
            .with_provided_service(ServiceDeclaration::new(
                ServiceId::builtin(WORKER_CONTROL_SERVICE_ID),
                WORKER_CONTROL_SERVICE_VERSION,
                "Known-Worker discovery and permission-fenced control operations",
            ));
        for operation in WorkerOperation::ALL {
            if operation != WorkerOperation::Spawn || self.direct_spawn {
                descriptor = descriptor.with_tool(worker_tool_declaration(operation));
            }
        }
        descriptor
    }

    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        self.client
            .workspace_id()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                FeatureInstallError::InvalidDescriptor(
                    "worker feature requires a Workspace id".to_string(),
                )
            })?;
        let lifecycle: Arc<dyn WorkerLifecycleService> =
            Arc::new(WorkspaceWorkerLifecycleService {
                client: self.client.clone(),
            });
        context.services().provide(
            ServiceDeclaration::new(
                ServiceId::builtin(WORKER_LIFECYCLE_SERVICE_ID),
                WORKER_LIFECYCLE_SERVICE_VERSION,
                "Workspace-authoritative Worker lifecycle operations",
            ),
            lifecycle,
        )?;
        context.services().provide(
            ServiceDeclaration::new(
                ServiceId::builtin(WORKER_CONTROL_SERVICE_ID),
                WORKER_CONTROL_SERVICE_VERSION,
                "Known-Worker discovery and permission-fenced control operations",
            ),
            self.control.clone(),
        )?;
        for operation in WorkerOperation::ALL {
            if operation == WorkerOperation::Spawn && !self.direct_spawn {
                continue;
            }
            context.tools().register(worker_tool_contribution(
                operation,
                self.control.clone(),
                true,
            ))?;
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkerListInput {}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkerSpawnInput {
    runtime_id: String,
    /// Ordered existing Workdir selections; empty is valid. Access remains provider-owned.
    #[serde(default)]
    workdir_attachments: Vec<WorkerLifecycleWorkdirAttachment>,
    /// Stable caller-chosen intent ID. Exact retries retain this ID and full input.
    operation_id: String,
    /// Omit for the shared Worker default, or select an explicit assignment or launch policy.
    /// Policy selection carries the exact observed string authorization identity.
    #[serde(default)]
    authorization: server_api::launch_policy::WorkerCreationAuthorization,
    profile: String,
    /// Optional opaque Workspace singleton key. Prefixes are caller-owned and uninterpreted.
    #[serde(default)]
    singleton_key: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    /// Normal typed initial user submission delivered after spawn. An empty
    /// vector starts the Worker without initial input.
    #[serde(default)]
    initial_submit: Vec<Segment>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WorkerTargetInput {
    RuntimeWorker {
        runtime_id: String,
        worker_id: String,
    },
    SubWorker {
        name: String,
        session_id: String,
    },
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkerDetailsInput {
    target: RuntimeWorkerTargetInput,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RuntimeWorkerTargetInput {
    RuntimeWorker {
        runtime_id: String,
        worker_id: String,
    },
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkerRestoreInput {
    /// Exact Worker target returned by WorkerList; self is not accepted.
    target: WorkerTargetInput,
    expected_observation_token: String,
    /// Reuse the reported ID for explicit unknown-outcome recovery. A new intent
    /// defaults to the durable Tool call identity.
    #[serde(default)]
    request_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum DirectSubWorkerTargetInput {
    SubWorker { name: String, session_id: String },
}

impl From<DirectSubWorkerTargetInput> for WorkerTargetInput {
    fn from(target: DirectSubWorkerTargetInput) -> Self {
        match target {
            DirectSubWorkerTargetInput::SubWorker { name, session_id } => {
                Self::SubWorker { name, session_id }
            }
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DirectSubWorkerMessageInput {
    /// Exact direct SubWorker target returned by WorkerList.
    target: DirectSubWorkerTargetInput,
    content: String,
    /// Stable original intent. Exact retry retains this and the full input.
    #[serde(default)]
    submission_request_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DirectSubWorkerStopInput {
    /// Exact direct SubWorker target returned by WorkerList.
    target: DirectSubWorkerTargetInput,
    reason: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkerMessageInput {
    /// Exact Worker target returned by WorkerList; self is not accepted.
    target: WorkerTargetInput,
    content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkerSubmitInput {
    /// Exact Worker target returned by WorkerList; self is not accepted.
    target: WorkerTargetInput,
    content: String,
    /// Typed user input. A Flow segment requests a new Flow instance, even for the
    /// same selector; it never continues or replaces an active Flow. To continue
    /// the pinned active Flow, send normal text without a Flow segment.
    /// Validated by the Runtime input boundary.
    #[serde(default)]
    segments: Option<Vec<protocol::Segment>>,
    /// Stable original intent. Exact retry retains this and the full input.
    #[serde(default)]
    submission_request_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkerCancelInput {
    /// Exact Runtime Worker target returned by WorkerList.
    target: RuntimeWorkerTargetInput,
    /// Caller-chosen stable identity; retain this and the full request for outcome lookup.
    request_id: String,
    /// Exact restore_observation_token from WorkerDetails; never refresh it for lookup.
    expected_observation_token: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkerStopInput {
    /// Exact Worker target returned by WorkerList; self is not accepted.
    target: WorkerTargetInput,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkerRemoveInput {
    /// Exact Worker target returned by WorkerList; self is not accepted.
    target: WorkerTargetInput,
    reason: String,
}

use server_api::worker_workdirs::{WorkdirEvidence, WorkdirEvidenceRequest};

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum WorkdirStatusInput {
    Exact(ManagedWorkerWorkdirStatusRequest),
    Evidence(WorkdirEvidenceRequest),
}

struct WorkspaceWorkerTool {
    operation: WorkerOperation,
    control: Arc<dyn WorkerControlService>,
    runtime_worker_control: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerOperation {
    List,
    Details,
    WorkdirInspect,
    WorkdirChange,
    WorkdirStatus,
    Spawn,
    SendInput,
    Notify,
    Cancel,
    CancelOutcome,
    Stop,
    Restore,
    Remove,
}

impl WorkerOperation {
    const ALL: [Self; 13] = [
        Self::List,
        Self::Details,
        Self::WorkdirInspect,
        Self::WorkdirChange,
        Self::WorkdirStatus,
        Self::Spawn,
        Self::SendInput,
        Self::Notify,
        Self::Cancel,
        Self::CancelOutcome,
        Self::Stop,
        Self::Restore,
        Self::Remove,
    ];

    fn tool_name(self) -> &'static str {
        match self {
            Self::List => "WorkerList",
            Self::Details => "WorkerDetails",
            Self::WorkdirInspect => "WorkerWorkdirInspect",
            Self::WorkdirChange => "WorkerWorkdirChange",
            Self::WorkdirStatus => "WorkerWorkdirStatus",
            Self::Spawn => "WorkerSpawn",
            Self::SendInput => "WorkerSendInput",
            Self::Notify => "WorkerNotify",
            Self::Cancel => "WorkerCancel",
            Self::CancelOutcome => "WorkerCancelOutcome",
            Self::Stop => "WorkerStop",
            Self::Restore => "WorkerRestore",
            Self::Remove => "WorkerRemove",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::List => {
                "List only known Runtime Workers and direct SubWorkers granted to the current Worker. State describes the target itself, not child activity or Ticket case state, and never authorizes an operation. Reuse each returned target unchanged. Runtime detail failures are shown as unavailable for that target, not Idle; other granted Workers remain listed. Use WorkerDetails for live Workdir bindings and Restore observation tokens; Workspace discovery is separate."
            }
            Self::Details => {
                "Read current details of a Runtime target selected from WorkerList under its current control grant. Returns all live Workdir attachment alias/working_directory_id/connection_id for explicit connection management when binding-read permission exists (null is not an empty set), plus the current Restore observation token when permitted. This read is not an operation receipt or a grant; effects recheck state, permissions and fences. Refresh before a new Restore intent, not for replay of an unknown outcome."
            }
            Self::WorkdirInspect => {
                "Inspect one managed Runtime Worker's Workdir connection by exact target runtime_id/worker_id and alias. Returns the current connection observation for a deliberate change; null means no connection, while a null environment is unknown, not unrestricted. Backend checks current target observation authority. This read never attaches, opens a provider, grants access, or manages internal SubWorkers."
            }
            Self::WorkdirChange => {
                "Request a managed Runtime Worker's Workdir connection change independently of Ticket lifecycle. Inspect first; provide an operation_id for correlation, exact target and alias, required expected_connection (the complete observation or explicit null), and required desired (Workdir id/capabilities or explicit null to disconnect). Backend checks target control authority, current resource grants, provider ceilings and safe application. The response distinguishes dispatch errors, application, reservation release and the independently read current connection. After any uncertainty or stale observation, use WorkerWorkdirInspect to check current state. Do not resend a mutation for confirmation; a later change requires a fresh observation and deliberate intent. No scope/cwd/Profile changes or internal SubWorker management."
            }
            Self::WorkdirStatus => {
                "Read legacy Workdir change history and saved Worker removal evidence. For the current connection use WorkerWorkdirInspect; new changes are not persisted in this history. Use target and change_operation_id for your own legacy change (saved checkpoint; only application_unknown additionally looks up its exact Runtime receipt, admission_pending confirms a fence only), or target and removal_operation_id (also requires remove authority; optionally pin correlation, otherwise last recorded conflict) for the removal plan and any visible linked change. Missing or denied evidence does not revoke earlier confirmed results. For journal-only exact request matching use the full mutation: operation_id, target, alias, required nullable expected_connection and required nullable desired. Backend rechecks current control authority and exact request identity. Distinguishes accepted, settling, applied, failed and unknown; null means no matching legacy record was found, not failure or permission to resend. This read never dispatches, retries, attaches, disconnects, changes Ticket case state, or manages internal SubWorkers. Do not treat an unknown outcome as failure or automatically create a new operation."
            }
            Self::Spawn => {
                "Spawn an ordinary Backend/Runtime Worker with zero or more existing Workdir attachments. Worker creation, Ticket participation and WorkerSendInput are independent operations. Record Ticket involvement with TicketRelatedWorkerAdd without granting resources or starting work; manage Workdir connections with WorkerWorkdirInspect/Change/Status under current control and resource grants. Continuing an existing MR as another authorized Worker uses the MR's separate SetMergeRequestWorker binding, not replacement of Ticket involvement records; obtain the required resource/operation grants through the ordinary launch path, never a Ticketless bypass of a refusal. The Workdir id is authority; filesystem paths and Runtime URLs are not accepted. `initial_submit` carries the normal typed user submission; an optional Flow segment requests a new Flow instance, not continuation. Selecting a profile or Flow does not grant review authority. Omit authorization to use the shared worker_default; an explicit assignment (including empty) or Policy selection is forwarded without fallback. profile must be a source-qualified builtin: or project: selector; Profile selection does not grant permissions. Reuse operation_id and the full input after an unknown outcome."
            }
            Self::SendInput => {
                "Start a fresh turn for an Idle Worker. Runtime input may include typed segments; attaching a Flow segment is a new Flow START request, even for the same Flow name, never implicit continuation. To continue an existing pinned active Flow, send normal text without a Flow segment. Notify and SubWorkers remain text-only. A restored Session retains pinned Flow instructions; catalog updates do not migrate it. An active Flow rejects a new Flow start without changing the existing instance. A saved refusal returns a tool error with a correlated `failed_before_commit` outcome (`active_flow`); acceptance of other inputs is not proof of input commit or completion. Explicit selection on a new Worker or after a terminal instance resolves the current catalog through normal Runtime checks. For MR continuation, include its identity and current intent; the Worker must reread saved phase/ownership/source/review/publications, not assume a new implementation or repeat approval. Non-Idle Workers reject WorkerSendInput without queueing. Use WorkerNotify for advisory information during work already in progress. Direct SubWorkers also require Idle."
            }
            Self::Notify => {
                "Send an advisory notification to a known Runtime Worker so information can be incorporated into work already in progress without creating a queued Submit."
            }
            Self::Cancel => {
                "Request fenced cancellation of a known Runtime Worker's current turn. Supply caller-chosen stable request_id and exact restore_observation_token from WorkerDetails as expected_observation_token. Retain the complete input. Accepted means command admission, not actual termination, Session cleanup, Ticket conclusion or release. On unknown outcome use WorkerCancelOutcome with the identical input; never automatically issue a new Cancel or Restore."
            }
            Self::CancelOutcome => {
                "Read saved cancellation evidence without rerunning Cancel. Supply the exact original WorkerCancel target, request_id, expected_observation_token and reason. Inspect outcome, cause, stage and command; not_found means no saved result was found, not proof of no effect. This lookup never retries, restores or cleans up the Worker."
            }
            Self::Stop => {
                "Stop a known Runtime Worker when allowed. Stop is independent of Ticket conclusion: it does not end unfinished work, remove retained session records, release attachments, or delete Workdirs."
            }
            Self::Restore => {
                "Restore a stopped Backend/Runtime Worker session in the current Workspace. Supply expected_observation_token from a fresh WorkerDetails observation; a conflict requires refreshing and deliberate new intent. New requests default to the durable Tool call ID. For explicit recovery of an unknown/pending outcome, supply the reported request_id and the original token unchanged; never create a new intent or automatically retry."
            }
            Self::Remove => {
                "Remove an eligible stopped, non-internal Worker. Ticket involvement alone does not block removal; active resource claims and retention holds remain authoritative. Conclusion, stopping, retention/removal, attachment release, and Workdir deletion are separate decisions. Removal releases attachments but preserves Workdir materialization. Supply a bounded reason; Backend validation and retention are authoritative. HTTP 202 / removed:false is a saved removal intent, not deletion: waiting or held retains the Worker, history and writer. Inspect operation_id, phase and typed cause in the result and current Worker observation; do not force discard, infer completion, or create a new removal intent to retry."
            }
        }
    }
}

#[async_trait]
impl Tool for WorkspaceWorkerTool {
    async fn execute(
        &self,
        input_json: &str,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let response = match self.operation {
            WorkerOperation::List => {
                parse::<WorkerListInput>(input_json, "WorkerList")?;
                self.control
                    .list_workers()
                    .await
                    .map_err(control_tool_error)?
            }
            WorkerOperation::Details => {
                let input = parse::<WorkerDetailsInput>(input_json, "WorkerDetails")?;
                let RuntimeWorkerTargetInput::RuntimeWorker {
                    runtime_id,
                    worker_id,
                } = input.target;
                self.control
                    .worker_details(
                        authority_id(&runtime_id, "runtime_id")?,
                        authority_id(&worker_id, "worker_id")?,
                    )
                    .await
                    .map_err(control_tool_error)?
            }
            WorkerOperation::WorkdirInspect => {
                let request = parse::<ManagedWorkerWorkdirInspectRequest>(
                    input_json,
                    self.operation.tool_name(),
                )?;
                self.control
                    .inspect_workdir(request)
                    .await
                    .map_err(control_tool_error)?
            }
            WorkerOperation::WorkdirChange => {
                let request = parse::<ManagedWorkerWorkdirMutationRequest>(
                    input_json,
                    self.operation.tool_name(),
                )?;
                self.control
                    .change_workdir(request)
                    .await
                    .map_err(control_tool_error)?
            }
            WorkerOperation::WorkdirStatus => {
                match parse::<WorkdirStatusInput>(input_json, self.operation.tool_name())? {
                    WorkdirStatusInput::Exact(request) => self
                        .control
                        .workdir_status(request)
                        .await
                        .map_err(control_tool_error)?,
                    WorkdirStatusInput::Evidence(request) => {
                        let response = self.control.workdir_evidence(request.clone()).await;
                        return evidence_output(&request, response);
                    }
                }
            }
            WorkerOperation::Spawn => {
                let input = parse::<WorkerSpawnInput>(input_json, "WorkerSpawn")?;
                let operation_id = Some(authority_id(&input.operation_id, "operation_id")?);
                let mut workdir_attachments = input.workdir_attachments;
                for attachment in &mut workdir_attachments {
                    workdir::WorkdirAttachmentAlias::new(attachment.alias.clone())
                        .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
                    attachment.working_directory_id =
                        authority_id(&attachment.working_directory_id, "working_directory_id")?;
                    attachment.relative_cwd = attachment
                        .relative_cwd
                        .as_deref()
                        .map(validate_relative_cwd)
                        .transpose()?;
                }
                self.control
                    .spawn_worker(WorkerLifecycleSpawnRequest {
                        runtime_id: authority_id(&input.runtime_id, "runtime_id")?,
                        workdir_attachments,
                        authorization: input.authorization,
                        feature_connections: Default::default(),
                        profile: canonical_launch_profile(input.profile)?,
                        singleton_key: input.singleton_key,
                        operation_id,
                        display_name: input
                            .display_name
                            .filter(|value| !value.trim().is_empty())
                            .unwrap_or_else(|| "Workspace Worker".to_string()),
                        initial_submit: input.initial_submit,
                    })
                    .await
                    .map_err(control_tool_error)?
            }
            WorkerOperation::SendInput | WorkerOperation::Notify => {
                let input = if self.runtime_worker_control
                    && self.operation == WorkerOperation::SendInput
                {
                    parse::<WorkerSubmitInput>(input_json, self.operation.tool_name())?
                } else if self.runtime_worker_control {
                    let input =
                        parse::<WorkerMessageInput>(input_json, self.operation.tool_name())?;
                    WorkerSubmitInput {
                        target: input.target,
                        content: input.content,
                        segments: None,
                        submission_request_id: None,
                    }
                } else {
                    let input = parse::<DirectSubWorkerMessageInput>(
                        input_json,
                        self.operation.tool_name(),
                    )?;
                    WorkerSubmitInput {
                        target: input.target.into(),
                        content: input.content,
                        segments: None,
                        submission_request_id: input.submission_request_id,
                    }
                };
                let content = non_empty(input.content, "content")?;
                if content.len() > 16 * 1024 {
                    return Err(ToolError::ExecutionFailed(
                        "content must contain at most 16384 bytes".to_string(),
                    ));
                }
                let subject = worker_control_subject(input.target)?;
                let kind = if self.operation == WorkerOperation::Notify {
                    WorkerControlInputKind::Notify
                } else {
                    WorkerControlInputKind::User
                };
                let direct_subworker = matches!(&subject, WorkerControlSubject::SubWorker { .. });
                let response = self
                    .control
                    .send_input(
                        subject,
                        content,
                        kind,
                        input.segments,
                        if self.operation == WorkerOperation::SendInput {
                            Some(input.submission_request_id.unwrap_or_else(|| {
                                format!(
                                    "worker-input:{}",
                                    ctx.logical_call_id.as_deref().unwrap_or(&ctx.call_id)
                                )
                            }))
                        } else {
                            None
                        },
                    )
                    .await
                    .map_err(control_tool_error)?;
                if direct_subworker && response.is_success() {
                    let mut receipt: serde_json::Value = serde_json::from_str(&response.body)
                        .map_err(|_| invalid_worker_target_response())?;
                    project_worker_target(&mut receipt)?;
                    return Ok(ToolOutput {
                        summary: "SubWorker input receipt observed; model processing and completion are unconfirmed".into(),
                        content: Some(receipt.to_string()),
                        attachments: Vec::new(),
                    });
                }
                response
            }
            WorkerOperation::Cancel | WorkerOperation::CancelOutcome => {
                let input = parse::<WorkerCancelInput>(input_json, self.operation.tool_name())?;
                let RuntimeWorkerTargetInput::RuntimeWorker {
                    runtime_id,
                    worker_id,
                } = input.target;
                let runtime_id = authority_id(&runtime_id, "runtime_id")?;
                let worker_id = authority_id(&worker_id, "worker_id")?;
                let request = server_api::WorkerCancelRequest {
                    request_id: exact_cancel_field(input.request_id, "request_id", 512)?,
                    expected_observation_token: exact_cancel_field(
                        input.expected_observation_token,
                        "expected_observation_token",
                        512,
                    )?,
                    reason: input.reason,
                };
                request
                    .validate()
                    .map_err(|message| ToolError::InvalidArgument(message.into()))?;
                let encode = crate::worker::encode_workspace_path_segment;
                let guidance = format!(
                    "request_id={}; read-only WorkerCancelOutcome with the exact original input (POST /api/w/{}/worker-control/workers/{}/{}/cancel/outcome). Do not create a fresh Cancel or Restore; admission is not termination or cleanup",
                    request.request_id,
                    encode(self.control.workspace_id()),
                    encode(&runtime_id),
                    encode(&worker_id),
                );
                let recoverable_error = |error: ToolError| match error {
                    ToolError::ExecutionFailure(mut output) => {
                        output.summary = format!("{guidance}. {}", output.summary);
                        ToolError::ExecutionFailure(output)
                    }
                    _ => ToolError::ExecutionFailed(format!(
                        "{guidance}. Cancellation result could not be observed safely"
                    )),
                };
                let response = self
                    .control
                    .cancel_worker(
                        runtime_id,
                        worker_id,
                        request.clone(),
                        self.operation == WorkerOperation::CancelOutcome,
                    )
                    .await
                    .map_err(|error| recoverable_error(control_tool_error(error)))?;
                if response.is_success() {
                    let result: server_api::WorkerCancelResult = if response.body.len() <= 64 * 1024
                    {
                        serde_json::from_str(&response.body)
                            .map_err(|_| recoverable_error(invalid_worker_target_response()))?
                    } else {
                        return Err(recoverable_error(invalid_worker_target_response()));
                    };
                    if result.request_id != request.request_id
                        || (self.operation == WorkerOperation::Cancel
                            && matches!(result.outcome, server_api::WorkerCancelOutcome::NotFound))
                    {
                        return Err(recoverable_error(invalid_worker_target_response()));
                    }
                }
                let mut output =
                    tool_output(self.operation, response).map_err(recoverable_error)?;
                output.summary = format!("{}. {guidance}", output.summary);
                return Ok(output);
            }
            WorkerOperation::Stop => {
                let input = if self.runtime_worker_control {
                    parse::<WorkerStopInput>(input_json, self.operation.tool_name())?
                } else {
                    let input =
                        parse::<DirectSubWorkerStopInput>(input_json, self.operation.tool_name())?;
                    WorkerStopInput {
                        target: input.target.into(),
                        reason: input.reason,
                    }
                };
                let subject = worker_control_subject(input.target)?;
                self.control
                    .stop_worker(subject, WorkerControlStopKind::Stop, input.reason)
                    .await
                    .map_err(control_tool_error)?
            }
            WorkerOperation::Restore => {
                let input = parse::<WorkerRestoreInput>(input_json, "WorkerRestore")?;
                let (runtime_id, worker_id) = runtime_target_ids(&input.target, self.operation)?;
                let request_id = match input.request_id {
                    Some(id) => non_empty(id, "request_id")?,
                    None => format!(
                        "worker-restore:{}",
                        non_empty(ctx.call_id.clone(), "tool call_id")?
                    ),
                };
                if request_id.len() > 512 {
                    return Err(ToolError::InvalidArgument(
                        "request_id must contain at most 512 bytes".into(),
                    ));
                }
                let recoverable_error = |error: ToolError| {
                    let guidance = format!(
                        "WorkerRestore request_id={request_id}; reuse this ID with the original observation token only for explicit unknown/pending outcome recovery, not after a stale-intent conflict"
                    );
                    match error {
                        ToolError::ExecutionFailure(mut output) => {
                            output.summary = format!("{guidance}: {}", output.summary);
                            ToolError::ExecutionFailure(output)
                        }
                        error => ToolError::ExecutionFailed(format!("{guidance}: {error}")),
                    }
                };
                let response = self
                    .control
                    .restore_worker(
                        runtime_id,
                        worker_id,
                        server_api::WorkerRestoreRequest {
                            expected_observation_token: non_empty(
                                input.expected_observation_token,
                                "expected_observation_token",
                            )?,
                            request_id: request_id.clone(),
                        },
                    )
                    .await
                    .map_err(|error| recoverable_error(control_tool_error(error)))?;
                return tool_output(self.operation, response).map_err(recoverable_error);
            }
            WorkerOperation::Remove => {
                let input = parse::<WorkerRemoveInput>(input_json, "WorkerRemove")?;
                let (runtime_id, worker_id) = runtime_target_ids(&input.target, self.operation)?;
                let reason = non_empty(input.reason, "reason")?;
                if reason.len() > 512 {
                    return Err(ToolError::ExecutionFailed(
                        "reason must contain at most 512 bytes".to_string(),
                    ));
                }
                let response = self
                    .control
                    .remove_runtime_worker(&runtime_id, &worker_id, &reason)
                    .map_err(control_tool_error)?;
                return targeted_tool_output(
                    self.operation,
                    response,
                    Some((&runtime_id, &worker_id)),
                );
            }
        };
        tool_output(self.operation, response)
    }
}

fn worker_control_subject(target: WorkerTargetInput) -> Result<WorkerControlSubject, ToolError> {
    match target {
        WorkerTargetInput::RuntimeWorker {
            runtime_id,
            worker_id,
        } => Ok(WorkerControlSubject::RuntimeWorker {
            runtime_id: authority_id(&runtime_id, "runtime_id")?,
            worker_id: authority_id(&worker_id, "worker_id")?,
        }),
        WorkerTargetInput::SubWorker { name, session_id } => Ok(WorkerControlSubject::SubWorker {
            name: authority_id(&name, "name")?,
            session_id: authority_id(&session_id, "session_id")?,
        }),
    }
}

fn runtime_target_ids(
    target: &WorkerTargetInput,
    operation: WorkerOperation,
) -> Result<(String, String), ToolError> {
    match target {
        WorkerTargetInput::RuntimeWorker {
            runtime_id,
            worker_id,
        } => Ok((
            authority_id(runtime_id, "runtime_id")?,
            authority_id(worker_id, "worker_id")?,
        )),
        WorkerTargetInput::SubWorker { .. } => Err(unsupported_target(operation, "sub_worker")),
    }
}

fn unsupported_target(operation: WorkerOperation, kind: &str) -> ToolError {
    ToolError::InvalidArgument(format!(
        "{} does not support target kind '{kind}'",
        operation.tool_name()
    ))
}

fn subworker_input_error(
    error: crate::internal_worker::InternalWorkerSessionError,
    submission_request_id: String,
) -> WorkspaceClientError {
    use crate::controller::SubmissionError;
    use crate::internal_worker::InternalWorkerSessionError as E;
    WorkspaceClientError::WorkerInput(match error {
        E::Input(error) => error,
        E::Stopped => SubmissionError::Stopped {
            submission_request_id,
        },
        // These legacy/session failures do not attest an admission verdict.
        // In particular, never turn Build/Unavailable prose into a rejection.
        E::ReviewContinuation(reason) => SubmissionError::Rejected {
            submission_request_id,
            reason: crate::controller::SubmissionRejection::ReviewContinuation(reason),
        },
        E::Build { .. } | E::Unavailable => SubmissionError::AdmissionUnknown {
            submission_request_id,
        },
    })
}

fn control_tool_error(error: WorkspaceClientError) -> ToolError {
    use protocol::control_failure::RuntimeControlCause as C;
    let cause = match error {
        WorkspaceClientError::WorkerInput(error) => {
            use crate::controller::SubmissionError as E;
            use tools::failure::ToolFailureBoundary as B;
            // Only typed receipt fields and fixed labels cross the Tool boundary;
            // persistence/provider messages and rejection payloads stay private.
            let (cause, boundary, result) = match error {
                E::Busy {
                    submission_request_id,
                    state,
                } => (
                    C::ExecutionRejected,
                    B::Execution,
                    serde_json::json!({
                        "submission_request_id": submission_request_id,
                        "disposition": "busy",
                        "state": state,
                    }),
                ),
                E::Stopped {
                    submission_request_id,
                } => (
                    C::ExecutionUnavailable,
                    B::Execution,
                    serde_json::json!({
                        "submission_request_id": submission_request_id,
                        "disposition": "stopped",
                    }),
                ),
                E::AcceptancePersistenceFailure {
                    submission_request_id,
                    ..
                } => (
                    C::PersistenceFailed,
                    B::Execution,
                    serde_json::json!({
                        "submission_request_id": submission_request_id,
                        "disposition": "persistence_failed",
                    }),
                ),
                E::ReceiptUnavailable {
                    submission_request_id,
                    ..
                }
                | E::AdmissionUnknown {
                    submission_request_id,
                } => (
                    C::TransportFailed,
                    B::Observation,
                    serde_json::json!({
                        "submission_request_id": submission_request_id,
                        "disposition": "admission_unknown",
                    }),
                ),
                E::AcceptedDeliveryUnknown { receipt } => (
                    C::TransportFailed,
                    B::Observation,
                    serde_json::json!({
                        "submission_request_id": receipt.submission_request_id,
                        "disposition": "accepted_unknown",
                        "receipt": receipt,
                    }),
                ),
                E::SubjectReleaseReserved {
                    submission_request_id,
                } => (
                    C::ExecutionRejected,
                    B::Execution,
                    serde_json::json!({
                        "submission_request_id": submission_request_id,
                        "disposition": "subject_release_reserved",
                    }),
                ),
                E::Rejected {
                    submission_request_id,
                    reason: crate::controller::SubmissionRejection::ReviewContinuation(reason),
                } => (
                    C::ExecutionRejected,
                    B::Execution,
                    serde_json::json!({"submission_request_id":submission_request_id, "disposition":"review_continuation_refused", "reason":reason}),
                ),
                E::Rejected {
                    submission_request_id,
                    ..
                } => (
                    C::InvalidRequest,
                    B::Execution,
                    serde_json::json!({
                        "submission_request_id": submission_request_id,
                        "disposition": "rejected",
                    }),
                ),
            };
            return worker_tool_failure(cause, boundary, &result);
        }
        WorkspaceClientError::Unavailable(_) => C::ExecutionUnavailable,
        WorkspaceClientError::InvalidPath(_) => C::InvalidRequest,
        // Legacy clients have not attested a typed domain verdict. Their text is
        // neither a cause classifier nor safe material to copy into model history.
        WorkspaceClientError::ResponseTooLarge { .. }
        | WorkspaceClientError::Http(_)
        | WorkspaceClientError::InvalidResponseEncoding { .. }
        | WorkspaceClientError::ResponseInterrupted { .. }
        | WorkspaceClientError::Request(_) => C::ResultUnavailable,
        WorkspaceClientError::AuthorizationFailed(diagnostic)
            if diagnostic.classification
                == workdir::authorization::HostAuthorizationClassification::Denied =>
        {
            C::AuthorizationFailed
        }
        WorkspaceClientError::AuthorizationRejected { .. }
        | WorkspaceClientError::AuthorizationFailed(_) => C::ResultUnavailable,
    };
    worker_tool_failure(cause, tools::failure::ToolFailureBoundary::Observation, &())
}

fn worker_tool_failure<R: serde::Serialize>(
    cause: protocol::control_failure::RuntimeControlCause,
    boundary: tools::failure::ToolFailureBoundary,
    result: &R,
) -> ToolError {
    let failure = error_contract::FailureFacts::new(cause)
        .and_then(|facts| error_contract::project_failure::<error_contract::Tool, _>(&facts, &()));
    match failure {
        Ok(failure) => tools::failure::execution_failure(&failure, boundary, result, 64 * 1024),
        Err(_) => ToolError::ExecutionFailure(ToolOutput {
            summary: format!("{} Failure details unavailable.", cause.explanation()),
            content: None,
            attachments: Vec::new(),
        }),
    }
}

fn api_macros_control_decode(
    response: &WorkspaceResponse,
) -> Option<protocol::control_failure::RuntimeControlCause> {
    // Never infer a representation from body contents or trust received explanation text.
    match error_contract::problem::decode_problem_details::<
        protocol::control_failure::RuntimeControlCause,
    >(
        response.body.as_bytes(),
        response.status,
        response.content_type.as_deref().unwrap_or(""),
        &server_api::control_failure::ControlBoundary,
        error_contract::Budget::new(16384, 16384),
    ) {
        error_contract::DecodeFailure::Known(value) => Some(*value.facts().cause()),
        _ => None,
    }
}

fn invalid_worker_target_response() -> ToolError {
    worker_tool_failure(
        protocol::control_failure::RuntimeControlCause::InvalidResponse,
        tools::failure::ToolFailureBoundary::Observation,
        &(),
    )
}

// Preserve service and Backend subject contracts; only the model-facing selector
// is renamed. Never recurse into domain Subject data carried by other fields.
fn project_worker_target(value: &mut serde_json::Value) -> Result<(), ToolError> {
    let object = value
        .as_object_mut()
        .ok_or_else(invalid_worker_target_response)?;
    if object.contains_key("target") {
        return Err(invalid_worker_target_response());
    }
    let subject = object
        .remove("subject")
        .ok_or_else(invalid_worker_target_response)?;
    object.insert("target".into(), subject);
    Ok(())
}

fn evidence_failure(
    request: &WorkdirEvidenceRequest,
    cause: protocol::control_failure::RuntimeControlCause,
) -> ToolError {
    let unverified = match request {
        WorkdirEvidenceRequest::Change { .. } => {
            "Workdir change application and reservation release"
        }
        WorkdirEvidenceRequest::Removal { .. } => {
            "removal plan, recorded conflict and deletion status"
        }
    };
    let mut error = worker_tool_failure(
        cause,
        tools::failure::ToolFailureBoundary::Observation,
        &serde_json::json!({"unverified_by_this_read": unverified}),
    );
    if let ToolError::ExecutionFailure(output) = &mut error {
        output.summary = format!(
            "WorkerWorkdirStatus could not verify {unverified} from saved evidence on this read. Keep previously confirmed results. Do not resend the original operation. Check current access and connectivity. {}",
            output.summary
        );
    }
    error
}

fn evidence_output(
    request: &WorkdirEvidenceRequest,
    response: Result<WorkspaceResponse, WorkspaceClientError>,
) -> Result<ToolOutput, ToolError> {
    use protocol::control_failure::RuntimeControlCause as C;
    use workdir::authorization::HostAuthorizationClassification as A;

    let response = response.map_err(|error| {
        let cause = match error {
            WorkspaceClientError::AuthorizationFailed(diagnostic) => {
                match diagnostic.classification {
                    A::Denied => C::AuthorizationFailed,
                    A::Transport => C::TransportFailed,
                    A::InvalidResponse => C::InvalidResponse,
                    _ => C::ResultUnavailable,
                }
            }
            // A request error alone does not establish a transport failure or denial.
            _ => C::ResultUnavailable,
        };
        evidence_failure(request, cause)
    })?;
    if !response.is_success() {
        // Target concealment can look like WorkerMissing. Never infer existence,
        // echo received details, or import a mutation outcome into a read failure.
        let cause = match api_macros_control_decode(&response) {
            Some(
                cause @ (C::AuthorizationFailed
                | C::TransportFailed
                | C::InvalidResponse
                | C::StoreUnavailable),
            ) => cause,
            _ => C::ResultUnavailable,
        };
        return Err(evidence_failure(request, cause));
    }
    let invalid = || evidence_failure(request, C::InvalidResponse);
    let evidence: WorkdirEvidence = serde_json::from_str(&response.body).map_err(|_| invalid())?;
    let bound = match request {
        WorkdirEvidenceRequest::Change {
            change_operation_id,
            ..
        } => {
            evidence.removal.is_none()
                && evidence
                    .change
                    .as_ref()
                    .is_none_or(|change| &change.change_operation_id == change_operation_id)
        }
        WorkdirEvidenceRequest::Removal {
            removal_operation_id,
            correlation,
            ..
        } => {
            let event = evidence
                .removal
                .as_ref()
                .and_then(|r| r.recorded_conflict.as_ref());
            evidence
                .removal
                .as_ref()
                .is_none_or(|r| &r.removal_operation_id == removal_operation_id)
                && (evidence.change.is_none() || event.is_some())
                && event.is_none_or(|e| correlation.as_ref().is_none_or(|id| id == &e.correlation))
        }
    };
    if response.status != 200 || !bound || &evidence.target != request.target() {
        return Err(invalid());
    }
    Ok(ToolOutput {
        summary: "WorkerWorkdirStatus: saved checkpoints only, except a direct change with application_unknown also checks its Runtime receipt. Failure details from earlier responses are not stored. Null means no matching visible evidence (check target, IDs, source and authority), not non-execution. A plan or prior conflict does not confirm deletion or current blocking. No Controller check or retry. Missing receipt is not proof of non-execution; keep confirmed results.".into(),
        content: Some(serde_json::to_string(&evidence).map_err(|_| invalid())?),
        attachments: Vec::new(),
    })
}

fn tool_output(
    operation: WorkerOperation,
    response: WorkspaceResponse,
) -> Result<ToolOutput, ToolError> {
    targeted_tool_output(operation, response, None)
}

fn targeted_tool_output(
    operation: WorkerOperation,
    response: WorkspaceResponse,
    removal_target: Option<(&str, &str)>,
) -> Result<ToolOutput, ToolError> {
    use protocol::control_failure::RuntimeControlCause as C;
    use tools::failure::ToolFailureBoundary as B;
    if !response.is_success() {
        if operation == WorkerOperation::Spawn {
            use runtime_api::startup::{
                CreationAcceptance, DecodeStartupProblem, ExecutionOutcome, StartupBoundary,
                StartupCause, StartupProblemFacts, decode_startup_problem,
            };
            if let DecodeStartupProblem::Known(failure) = decode_startup_problem(
                response.body.as_bytes(),
                response.status,
                response.content_type.as_deref().unwrap_or(""),
                StartupBoundary::Browser,
            ) {
                // The Worker control service authorized this current caller. A
                // received explanation is not authority for model disclosure.
                let projected = failure
                    .startup()
                    .primary
                    .project_for::<error_contract::Tool, StartupCause>(
                        &protocol::session_failure::SessionFailureVisibility {
                            can_view_cause: true,
                        },
                    );
                let boundary = if failure.operation().acceptance == CreationAcceptance::Unknown
                    || matches!(
                        failure.operation().execution,
                        ExecutionOutcome::Unknown | ExecutionOutcome::Unsupported
                    ) {
                    B::Observation
                } else {
                    B::Execution
                };
                #[derive(serde::Serialize)]
                struct StartupObservation {
                    status: u16,
                    startup: StartupProblemFacts,
                }
                return Err(match projected {
                    Ok(projected) => tools::failure::execution_failure(
                        &projected,
                        boundary,
                        &StartupObservation {
                            status: response.status,
                            startup: failure.public_facts(),
                        },
                        64 * 1024,
                    ),
                    Err(_) => worker_tool_failure(C::ResultUnavailable, B::Observation, &()),
                });
            }
        }
        #[derive(serde::Serialize)]
        struct HttpObservation {
            status: u16,
            #[serde(skip_serializing_if = "Option::is_none")]
            command: Option<protocol::WorkerCommandResult>,
            #[serde(skip_serializing_if = "Option::is_none")]
            submission: Option<runtime_api::WorkerSubmissionAck>,
        }
        if operation == WorkerOperation::Remove
            && let Some(attempt) = server_api::removal_lookup::decode_attempt(
                response.body.as_bytes(),
                response.status,
                response.content_type.as_deref().unwrap_or(""),
            )
        {
            let (_, worker_id) = removal_target.ok_or_else(invalid_worker_target_response)?;
            if let Ok(expected) = uuid::Uuid::parse_str(worker_id)
                && attempt.worker_id != expected
            {
                return Err(invalid_worker_target_response());
            }
            let boundary = match attempt.stage {
                protocol::control_failure::RemovalConflictStage::Prepare => B::Execution,
                _ => B::Observation,
            };
            let facts = error_contract::FailureFacts::new(attempt).expect("validated attempt");
            let failure = error_contract::project_failure::<error_contract::Tool, _>(&facts, &())
                .expect("bounded attempt");
            return Err(tools::failure::execution_failure(
                &failure,
                boundary,
                &HttpObservation {
                    status: response.status,
                    command: None,
                    submission: None,
                },
                64 * 1024,
            ));
        }
        if operation == WorkerOperation::Remove
            && let Some(lookup) = server_api::removal_lookup::decode(
                response.body.as_bytes(),
                response.status,
                response.content_type.as_deref().unwrap_or(""),
            )
        {
            let facts = error_contract::FailureFacts::new(lookup).expect("validated lookup");
            let failure = error_contract::project_failure::<error_contract::Tool, _>(&facts, &())
                .expect("bounded removal lookup");
            return Err(tools::failure::execution_failure(
                &failure,
                B::Observation,
                &HttpObservation {
                    status: response.status,
                    command: None,
                    submission: None,
                },
                64 * 1024,
            ));
        }
        let details = match error_contract::problem::decode_problem_details::<
            protocol::control_failure::RuntimeControlFailure,
        >(
            response.body.as_bytes(),
            response.status,
            response.content_type.as_deref().unwrap_or(""),
            &server_api::control_failure::ControlBoundary,
            error_contract::Budget::new(16384, 16384),
        ) {
            error_contract::DecodeFailure::Known(value) => Some(value.facts().cause().clone()),
            _ => None,
        };
        let cause = match details
            .as_ref()
            .map(|details| details.cause)
            .or_else(|| api_macros_control_decode(&response))
        {
            Some(C::RemovalManagedWorkdirConflict) if operation == WorkerOperation::Remove => {
                C::InvalidResponse
            }
            Some(cause) => cause,
            None => C::ResultUnavailable,
        };
        let boundary = if (operation == WorkerOperation::Spawn && cause == C::SpawnWorkdirMissing)
            || (operation == WorkerOperation::Remove
                && matches!(
                    cause,
                    C::RemovalSelfForbidden
                        | C::RemovalHeld
                        | C::RemovalTicketClaimPending
                        | C::RemovalNotStopped
                )) {
            B::Execution
        } else {
            B::Observation
        };
        return Err(worker_tool_failure(
            cause,
            boundary,
            &HttpObservation {
                status: response.status,
                command: details.as_ref().and_then(|details| details.command.clone()),
                submission: details.and_then(|details| details.submission),
            },
        ));
    }
    if operation == WorkerOperation::WorkdirInspect {
        serde_json::from_str::<ManagedWorkerWorkdirInspection>(&response.body)
            .map_err(|_| worker_tool_failure(C::InvalidResponse, B::Observation, &()))?;
    }
    if matches!(
        operation,
        WorkerOperation::WorkdirChange | WorkerOperation::WorkdirStatus
    ) {
        let receipt: Option<ManagedWorkerWorkdirOperation> = if operation
            == WorkerOperation::WorkdirStatus
        {
            serde_json::from_str(&response.body)
                .map_err(|_| worker_tool_failure(C::InvalidResponse, B::Observation, &()))?
        } else {
            Some(
                serde_json::from_str(&response.body)
                    .map_err(|_| worker_tool_failure(C::InvalidResponse, B::Observation, &()))?,
            )
        };
        let Some(receipt) = receipt else {
            return Ok(ToolOutput {
                summary: "WorkerWorkdirStatus found no matching legacy operation record; use WorkerWorkdirInspect for current state".into(),
                content: Some(response.body),
                attachments: Vec::new(),
            });
        };
        if operation == WorkerOperation::WorkdirChange
            && let Some(failure) = receipt.failure
        {
            let cause = match failure.cause {
                server_api::worker_workdirs::ChangeCause::Control(cause) => cause,
                server_api::worker_workdirs::ChangeCause::Parent { .. } => C::ResultUnavailable,
            };
            return Err(worker_tool_failure(cause, B::Execution, &receipt));
        }
        let summary = match &receipt.state {
            ManagedWorkerWorkdirOperationState::Accepted => {
                "accepted; application unconfirmed, retain the exact original request for status"
            }
            ManagedWorkerWorkdirOperationState::Settling { .. } => {
                "application confirmed; reservation settlement unconfirmed, retain the exact original request"
            }
            ManagedWorkerWorkdirOperationState::Applied { .. } => {
                match &receipt.current_connection {
                    Some(
                        server_api::worker_workdirs::CurrentConnectionObservation::Confirmed {
                            ..
                        },
                    ) => {
                        "applied; reservation settlement confirmed; see the independent current connection observation"
                    }
                    Some(
                        server_api::worker_workdirs::CurrentConnectionObservation::Unconfirmed {
                            ..
                        },
                    ) => {
                        "applied; reservation settlement confirmed; current connection unconfirmed, inspect again"
                    }
                    None => {
                        "historical application and reservation settlement confirmed; no current connection observation"
                    }
                }
            }
            ManagedWorkerWorkdirOperationState::Failed { .. } => {
                return Err(worker_tool_failure(
                    C::ExecutionFailed,
                    B::Execution,
                    &receipt,
                ));
            }
            ManagedWorkerWorkdirOperationState::Unknown { .. } => {
                return Err(worker_tool_failure(
                    C::ResultUnavailable,
                    B::Observation,
                    &receipt,
                ));
            }
        };
        return Ok(ToolOutput {
            summary: format!("{} {summary}", operation.tool_name()),
            content: Some(response.body),
            attachments: Vec::new(),
        });
    }
    if operation == WorkerOperation::Details {
        let mut payload: serde_json::Value =
            serde_json::from_str(&response.body).map_err(|_| invalid_worker_target_response())?;
        let subject: server_api::WorkerControlSubject =
            serde_json::from_value(payload["subject"].take())
                .map_err(|_| invalid_worker_target_response())?;
        payload["subject"] = serde_json::json!({ "kind": "runtime_worker", "runtime_id": subject.runtime_id, "worker_id": subject.worker_id });
        project_worker_target(&mut payload)?;
        return Ok(ToolOutput {
            summary: "WorkerDetails completed".into(),
            content: Some(payload.to_string()),
            attachments: Vec::new(),
        });
    }
    if operation == WorkerOperation::List {
        let mut payload: serde_json::Value =
            serde_json::from_str(&response.body).map_err(|_| invalid_worker_target_response())?;
        let items = payload
            .get_mut("items")
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(invalid_worker_target_response)?;
        for item in items {
            project_worker_target(item)?;
        }
        return Ok(ToolOutput {
            summary: format!("{} completed", operation.tool_name()),
            content: Some(payload.to_string()),
            attachments: Vec::new(),
        });
    }
    if operation == WorkerOperation::Remove {
        let invalid = || worker_tool_failure(C::InvalidResponse, B::Observation, &());
        let removed: server_api::WorkerRemoveResponse =
            serde_json::from_str(&response.body).map_err(|_| invalid())?;
        let (runtime_id, worker_id) = removal_target.ok_or_else(invalid_worker_target_response)?;
        // Only the authorized Backend can resolve W-* keys to canonical IDs.
        // A supplied UUID must match even when the receipt is for a pending plan.
        let worker_matches = match uuid::Uuid::parse_str(worker_id) {
            Ok(expected) => uuid::Uuid::parse_str(&removed.worker_id).ok() == Some(expected),
            Err(_) => {
                removed.worker_id == worker_id
                    || protocol::WorkerId::parse(&removed.worker_id).is_some()
            }
        };
        if removed.runtime_id != runtime_id
            || !worker_matches
            || !matches!(
                (response.status, removed.removed),
                (200, true) | (202, false)
            )
            || (removed.removed
                && (removed.phase.is_some() || removed.state.is_some() || removed.cause.is_some()))
            || (!removed.removed
                && removed
                    .observation()
                    .is_none_or(|obs| obs.operation_id.trim().is_empty()))
        {
            return Err(invalid());
        }
        let summary = if removed.removed && response.status != 202 {
            "WorkerRemove completed; Worker removed"
        } else {
            match removed.state {
                Some(server_api::WorkerRemovalState::Waiting) => {
                    "WorkerRemove accepted; removal waiting, Worker not removed. Inspect operation_id, phase and cause; acceptance is not completion"
                }
                Some(server_api::WorkerRemovalState::Held) => {
                    "WorkerRemove accepted; removal held, Worker not removed. Inspect operation_id, phase and cause; no forced discard or automatic retry"
                }
                None => {
                    "WorkerRemove accepted; deletion unconfirmed. Inspect the current saved operation; acceptance is not completion"
                }
            }
        };
        return Ok(ToolOutput {
            summary: summary.into(),
            content: Some(response.body),
            attachments: Vec::new(),
        });
    }
    if matches!(
        operation,
        WorkerOperation::Notify | WorkerOperation::SendInput
    ) {
        let input: server_api::RuntimeWorkerInputResult = serde_json::from_str(&response.body)
            .map_err(|_| worker_tool_failure(C::InvalidResponse, B::Observation, &()))?;
        // This is the source-owned acceptance result, independent of diagnostic
        // severity/code/order and independent of later model processing.
        if input.disposition != server_api::WorkerInputDisposition::Accepted
            || input.state != server_api::WorkerOperationState::Accepted
        {
            let (cause, boundary) = match input.disposition {
                server_api::WorkerInputDisposition::Unknown => {
                    (C::ResultUnavailable, B::Observation)
                }
                _ => (C::ExecutionRejected, B::Execution),
            };
            return Err(worker_tool_failure(
                input.control.unwrap_or(cause),
                boundary,
                &input,
            ));
        }
        return Ok(ToolOutput {
            summary: format!(
                "{} accepted; model processing and work completion are unconfirmed",
                operation.tool_name()
            ),
            content: Some(response.body),
            attachments: Vec::new(),
        });
    }
    if operation == WorkerOperation::Restore {
        let restored: server_api::WorkerRestoreResponse = serde_json::from_str(&response.body)
            .map_err(|_| worker_tool_failure(C::InvalidResponse, B::Observation, &()))?;
        if restored.result.state != server_api::WorkerRestoreState::Accepted {
            let cause = match restored.result.state {
                server_api::WorkerRestoreState::Rejected => C::ExecutionRejected,
                server_api::WorkerRestoreState::RolledBack => C::ExecutionFailed,
                server_api::WorkerRestoreState::Superseded
                | server_api::WorkerRestoreState::ReconciliationRequired => C::ResultUnavailable,
                server_api::WorkerRestoreState::Accepted => unreachable!(),
            };
            let boundary = if matches!(
                restored.result.state,
                server_api::WorkerRestoreState::Superseded
                    | server_api::WorkerRestoreState::ReconciliationRequired
            ) {
                B::Observation
            } else {
                B::Execution
            };
            if let Some(startup) = &restored.result.startup {
                use crate::startup_failure::PublicStartupFailure;
                let projected =
                    crate::startup_failure::project_public_startup_failure::<error_contract::Tool>(
                        &startup.primary,
                        protocol::session_failure::SessionFailureVisibility {
                            can_view_cause: true,
                        },
                    );
                return Err(match projected {
                    Ok(PublicStartupFailure::Session(failure)) => {
                        tools::failure::execution_failure(&failure, boundary, &restored, 64 * 1024)
                    }
                    Ok(PublicStartupFailure::Runtime(failure)) => {
                        tools::failure::execution_failure(&failure, boundary, &restored, 64 * 1024)
                    }
                    Ok(PublicStartupFailure::Workdir(failure)) => {
                        tools::failure::execution_failure(&failure, boundary, &restored, 64 * 1024)
                    }
                    Err(_) => worker_tool_failure(
                        C::ResultUnavailable,
                        B::Observation,
                        &restored.result.state,
                    ),
                });
            }
            return Err(worker_tool_failure(
                restored.result.control.unwrap_or(cause),
                boundary,
                &restored,
            ));
        }
    }
    if operation == WorkerOperation::Stop
        && let Ok(summary) = serde_json::from_str::<SubWorkerStopSummary>(&response.body)
    {
        return Ok(ToolOutput {
            summary: render_subworker_stop_summary(&summary),
            content: Some(response.body),
            attachments: Vec::new(),
        });
    }
    if matches!(
        operation,
        WorkerOperation::Cancel | WorkerOperation::CancelOutcome
    ) {
        if response.body.len() > 64 * 1024 {
            return Err(worker_tool_failure(
                C::ResponseTooLarge,
                B::Observation,
                &(),
            ));
        }
        let result: server_api::WorkerCancelResult = serde_json::from_str(&response.body)
            .map_err(|_| worker_tool_failure(C::InvalidResponse, B::Observation, &()))?;
        use server_api::WorkerCancelOutcome as O;
        if let Some(cause) = result.recording_failure {
            let mut error = worker_tool_failure(cause, B::Observation, &result);
            if let ToolError::ExecutionFailure(output) = &mut error {
                output.summary = format!(
                    "Observed Cancel admission evidence is retained in this response, but final recording failed; this is not a saved receipt. Do not resend cancellation. {}",
                    output.summary
                );
            }
            return Err(error);
        }
        let summary = match &result.outcome {
            O::AlreadyStopped => {
                "Worker was already stopped; no Cancel command was issued. This does not prove an earlier cancellation or cleanup succeeded"
            }
            O::Accepted { .. } => {
                "Cancel command admission accepted; actual turn termination, Session cleanup and Ticket release are not established"
            }
            O::NotFound => "No saved cancellation result found; this is not proof of no effect",
            O::Unconfirmed { cause, .. } => {
                return Err(worker_tool_failure(*cause, B::Observation, &result));
            }
            O::Rejected { cause, .. } => {
                return Err(worker_tool_failure(*cause, B::Execution, &result));
            }
        };
        return Ok(ToolOutput {
            summary: summary.into(),
            content: Some(
                serde_json::to_string(&result).map_err(|_| invalid_worker_target_response())?,
            ),
            attachments: Vec::new(),
        });
    }
    if operation == WorkerOperation::Stop {
        let lifecycle: server_api::RuntimeWorkerLifecycleResult =
            serde_json::from_str(&response.body)
                .map_err(|_| worker_tool_failure(C::InvalidResponse, B::Observation, &()))?;
        if lifecycle.state != server_api::WorkerOperationState::Accepted {
            let cause = match lifecycle.state {
                server_api::WorkerOperationState::Unsupported => C::UnsupportedOperation,
                _ => C::ExecutionRejected,
            };
            return Err(worker_tool_failure(
                lifecycle.control.unwrap_or(cause),
                if matches!(
                    lifecycle.command,
                    Some(protocol::WorkerCommandResult::Unconfirmed { .. })
                ) {
                    B::Observation
                } else {
                    B::Execution
                },
                &lifecycle,
            ));
        }
        return Ok(ToolOutput {
            summary: format!(
                "{} request accepted; this receipt alone does not prove execution termination",
                operation.tool_name()
            ),
            content: Some(response.body),
            attachments: Vec::new(),
        });
    }
    Ok(ToolOutput {
        summary: format!("{} completed", operation.tool_name()),
        content: Some(response.body),
        attachments: Vec::new(),
    })
}

fn render_subworker_stop_summary(summary: &SubWorkerStopSummary) -> String {
    let tools = if summary.tool_counts.is_empty() {
        "No tool calls".to_string()
    } else {
        summary
            .tool_counts
            .iter()
            .map(|tool| format!("{} {}", tool.count, tool.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let elapsed = format_elapsed(summary.elapsed_ms);
    let changes = summary
        .change_stat
        .as_ref()
        .map(|stat| format!("+{}/-{} Changes · ", stat.added, stat.deleted))
        .unwrap_or_default();
    format!("WorkerStop - done\n  {tools}\n  {changes}{elapsed}",)
}

fn format_elapsed(elapsed_ms: u64) -> String {
    let seconds = elapsed_ms / 1_000;
    let minutes = seconds / 60;
    let seconds = seconds % 60;
    if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

fn sub_worker_tool_declaration(operation: WorkerOperation) -> ToolDeclaration {
    let description = match operation {
        WorkerOperation::List => {
            "List this Worker's direct SubWorkers. Reuse each returned target unchanged in Worker control tools."
        }
        WorkerOperation::SendInput => {
            "Start a fresh user turn for an Idle direct SubWorker. Running or Paused SubWorkers reject Submit."
        }
        WorkerOperation::Stop => {
            "Stop a direct SubWorker and release all authority delegated to its child session."
        }
        _ => unreachable!("unsupported direct SubWorker operation"),
    };
    ToolDeclaration::new(operation.tool_name(), description)
}

fn worker_tool_declaration(operation: WorkerOperation) -> ToolDeclaration {
    ToolDeclaration::new(operation.tool_name(), operation.description())
}

fn worker_tool_contribution(
    operation: WorkerOperation,
    control: Arc<dyn WorkerControlService>,
    runtime_worker_control: bool,
) -> ToolContribution {
    let definition = match operation {
        WorkerOperation::List => {
            definition::<WorkerListInput>(operation, control, runtime_worker_control)
        }
        WorkerOperation::Details => {
            definition::<WorkerDetailsInput>(operation, control, runtime_worker_control)
        }
        WorkerOperation::WorkdirInspect => definition::<ManagedWorkerWorkdirInspectRequest>(
            operation,
            control,
            runtime_worker_control,
        ),
        WorkerOperation::WorkdirChange => definition::<ManagedWorkerWorkdirMutationRequest>(
            operation,
            control,
            runtime_worker_control,
        ),
        WorkerOperation::WorkdirStatus => {
            definition::<WorkdirStatusInput>(operation, control, runtime_worker_control)
        }
        WorkerOperation::Spawn => {
            definition::<WorkerSpawnInput>(operation, control, runtime_worker_control)
        }
        WorkerOperation::SendInput | WorkerOperation::Notify => {
            if runtime_worker_control && operation == WorkerOperation::SendInput {
                definition::<WorkerSubmitInput>(operation, control, true)
            } else if runtime_worker_control {
                definition::<WorkerMessageInput>(operation, control, true)
            } else {
                definition::<DirectSubWorkerMessageInput>(operation, control, false)
            }
        }
        WorkerOperation::Cancel | WorkerOperation::CancelOutcome => {
            definition::<WorkerCancelInput>(operation, control, runtime_worker_control)
        }
        WorkerOperation::Stop => {
            if runtime_worker_control {
                definition::<WorkerStopInput>(operation, control, true)
            } else {
                definition::<DirectSubWorkerStopInput>(operation, control, false)
            }
        }
        WorkerOperation::Restore => {
            definition::<WorkerRestoreInput>(operation, control, runtime_worker_control)
        }
        WorkerOperation::Remove => {
            definition::<WorkerRemoveInput>(operation, control, runtime_worker_control)
        }
    };
    ToolContribution::new(operation.tool_name(), definition)
}

// Providers need an object root even when the DTO is an untagged union.
// Publish its top-level fields without flattening the closed alternatives or
// following references inside field values (such as the target's own fields).
fn expose_workdir_status_fields(schema: &mut serde_json::Value) {
    use serde_json::{Map, Value};
    fn collect(root: &Value, branch: &Value, fields: &mut Map<String, Value>) {
        if let Some(pointer) = branch["$ref"].as_str().and_then(|r| r.strip_prefix('#')) {
            collect(
                root,
                root.pointer(pointer)
                    .expect("local status schema reference"),
                fields,
            );
        } else if let Some(variants) = branch["anyOf"].as_array() {
            for variant in variants {
                collect(root, variant, fields);
            }
        } else {
            fields.extend(
                branch["properties"]
                    .as_object()
                    .expect("status object alternative")
                    .clone(),
            );
        }
    }
    let mut fields = Map::new();
    collect(schema, schema, &mut fields);
    schema["type"] = Value::from("object");
    schema["properties"] = Value::Object(fields);
}

fn definition<I: JsonSchema + 'static>(
    operation: WorkerOperation,
    control: Arc<dyn WorkerControlService>,
    runtime_worker_control: bool,
) -> ToolDefinition {
    Arc::new(move || {
        let schema = schemars::schema_for!(I);
        let mut schema_value = serde_json::to_value(schema).unwrap_or(serde_json::json!({}));
        if operation == WorkerOperation::WorkdirStatus {
            expose_workdir_status_fields(&mut schema_value);
        }
        let meta = ToolMeta::new(operation.tool_name())
            .description(operation.description())
            .input_schema(schema_value);
        let tool: Arc<dyn Tool> = Arc::new(WorkspaceWorkerTool {
            operation,
            control: control.clone(),
            runtime_worker_control,
        });
        (meta, tool)
    })
}

fn parse<T: for<'de> Deserialize<'de>>(input: &str, tool: &str) -> Result<T, ToolError> {
    serde_json::from_str(input)
        .map_err(|error| ToolError::InvalidArgument(format!("invalid {tool} input: {error}")))
}

fn exact_cancel_field(value: String, field: &str, max_bytes: usize) -> Result<String, ToolError> {
    if value.trim().is_empty() || value.len() > max_bytes || value.chars().any(char::is_control) {
        return Err(ToolError::InvalidArgument(format!(
            "{field} must be nonblank, contain no controls and be at most {max_bytes} bytes"
        )));
    }
    // Opaque request identities and fences must not be trimmed or regenerated.
    Ok(value)
}

fn authority_id(value: &str, field: &str) -> Result<String, ToolError> {
    let value = non_empty(value.to_string(), field)?;
    if value.contains('/') || value.contains('?') || value.contains('#') {
        return Err(ToolError::InvalidArgument(format!(
            "{field} must be an authority id, not a path or URL"
        )));
    }
    Ok(value)
}

fn non_empty(value: String, field: &str) -> Result<String, ToolError> {
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(ToolError::InvalidArgument(format!(
            "{field} must not be empty"
        )));
    }
    Ok(value)
}

fn validate_relative_cwd(value: &str) -> Result<String, ToolError> {
    let value = value.trim();
    if value.is_empty()
        || value.starts_with('/')
        || value.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(ToolError::InvalidArgument(
            "relative_cwd must be a normalized relative path inside the Workdir".to_string(),
        ));
    }
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::worker::{WorkspaceClientError, WorkspaceRequest, WorkspaceResponse};

    #[derive(Debug, Default)]
    struct RecordingWorkspaceClient {
        requests: Mutex<Vec<WorkspaceRequest>>,
        authorizations: Mutex<Vec<server_api::authorization::OperationAuthorizationRequest>>,
        bound_authorizations:
            Mutex<Vec<server_api::authorization::BoundOperationAuthorizationRequest>>,
        denied: std::sync::atomic::AtomicBool,
        removals: Mutex<Vec<(String, String, String)>>,
        removal_response: Mutex<Option<WorkspaceResponse>>,
        evidence_response: Mutex<Option<Result<WorkspaceResponse, WorkspaceClientError>>>,
        cancel_response: Mutex<Option<WorkspaceResponse>>,
        input_response: Mutex<Option<WorkspaceResponse>>,
    }

    impl WorkspaceClient for RecordingWorkspaceClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace/test")
        }

        fn kind(&self) -> &str {
            "recording"
        }

        fn is_available(&self) -> bool {
            true
        }

        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            if request.path.ends_with("/authorization/check") {
                let auth = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                self.authorizations.lock().unwrap().push(auth);
                return Ok(crate::worker::test_host_authorization_response(
                    if self.denied.load(std::sync::atomic::Ordering::SeqCst) {
                        403
                    } else {
                        200
                    },
                    r#"{"scope":null}"#.into(),
                ));
            }
            if request.path.ends_with("/authorization/bound-check") {
                let auth = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                self.bound_authorizations.lock().unwrap().push(auth);
                return Ok(WorkspaceResponse {
                    content_type: None,
                    status: 200,
                    body: r#"{"scope":null}"#.into(),
                });
            }
            if request.path.ends_with("/permissions/observe") {
                self.requests.lock().unwrap().push(request);
                return Ok(WorkspaceResponse {
                    status: 204,
                    content_type: None,
                    body: String::new(),
                });
            }
            let is_worker_list = request.path.ends_with("/worker-control/workers");
            let is_worker_details = request.path.ends_with("/runtime-a/worker-a");
            let is_worker_input = request.path.ends_with("/input");
            let is_workdir_inspect = request.path.ends_with("/workdir-connections/inspect");
            let is_workdir_mutation = request.path.ends_with("/workdir-connections/change")
                || request.path.ends_with("/workdir-connections/status");
            let workdir_response = if request.path.ends_with("/workdir-connections/evidence") {
                if let Some(response) = self.evidence_response.lock().unwrap().take() {
                    return response;
                }
                let body: serde_json::Value =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                Some(
                    serde_json::json!({"target":body["target"],"removal":null,"change":null})
                        .to_string(),
                )
            } else if is_workdir_inspect || is_workdir_mutation {
                let body: serde_json::Value =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                Some(
                    if is_workdir_inspect {
                        serde_json::json!({
                            "workspace_id":"workspace/test", "target":body["target"],
                            "alias":body["alias"], "connection":null, "environment":null,
                        })
                    } else {
                        serde_json::json!({
                            "workspace_id":"workspace/test", "request":body,
                            "state":{"state":"accepted"},
                        })
                    }
                    .to_string(),
                )
            } else {
                None
            };
            let is_worker_cancel =
                request.path.ends_with("/cancel") || request.path.ends_with("/cancel/outcome");
            let cancel_request = is_worker_cancel.then(|| {
                serde_json::from_str::<server_api::WorkerCancelRequest>(
                    request.body.as_deref().unwrap(),
                )
                .unwrap()
            });
            let is_worker_lifecycle = request.path.ends_with("/stop");
            self.requests.lock().unwrap().push(request);
            if is_worker_input {
                if let Some(response) = self.input_response.lock().unwrap().take() {
                    return Ok(response);
                }
            }
            if is_worker_cancel {
                if let Some(response) = self.cancel_response.lock().unwrap().take() {
                    return Ok(response);
                }
            }
            Ok(WorkspaceResponse {
                content_type: None,
                status: 200,
                body: if let Some(body) = workdir_response {
                    body
                } else if is_worker_list {
                    serde_json::json!({
                        "limit":500, "truncated":false,
                        "items": [
                            {
                                "subject": {
                                    "runtime_id": "runtime-a",
                                    "worker_id": "worker-a"
                                },
                                "permissions": ["observe"],
                                "worker": "W-7", "display_name": "fixture", "state": "running", "relation": "created"
                            },
                            {
                                "subject": {
                                    "runtime_id": "runtime-a",
                                    "worker_id": "worker-a"
                                },
                                "permissions": ["observe"],
                                "worker": "W-7", "display_name": "fixture", "state": "running", "relation": "created"
                            }
                        ]
                    })
                    .to_string()
                } else if is_worker_details {
                    serde_json::json!({ "subject": {"runtime_id":"runtime-a", "worker_id":"worker-a"},
                        "worker":"W-7", "state":"running", "restore_observation_token":"observed-token",
                        "workdir_connections":[{"alias":"main", "working_directory_id":"wd-1", "connection_id":"conn-1", "capabilities":[]}]
                    }).to_string()
                } else if is_worker_input {
                    serde_json::to_string(&server_api::RuntimeWorkerInputResult {
                        submission: None,
                        command: None,
                        control_explanation: None,
                        control: None,
                        state: server_api::WorkerOperationState::Accepted,
                        disposition: server_api::WorkerInputDisposition::Accepted,
                        runtime_id: "runtime-a".into(),
                        worker_id: "worker-a".into(),
                        diagnostics: vec![],
                    })
                    .unwrap()
                } else if let Some(cancel) = cancel_request {
                    serde_json::to_string(&server_api::WorkerCancelResult {
                        request_id: cancel.request_id,
                        recording_failure: None,
                        replayed: false,
                        outcome: server_api::WorkerCancelOutcome::Accepted {
                            command: Some(protocol::WorkerCommandResult::Acknowledged {
                                acknowledgement: protocol::WorkerCommandAcknowledgement {
                                    command_id: 1,
                                    command: protocol::WorkerCommandKind::Cancel,
                                    disposition: protocol::WorkerCommandDisposition::Accepted,
                                    state: protocol::WorkerStateSnapshot::initial(),
                                },
                            }),
                        },
                    })
                    .unwrap()
                } else if is_worker_lifecycle {
                    serde_json::to_string(&server_api::RuntimeWorkerLifecycleResult {
                        command: None,
                        cleanup_failures: vec![],
                        control_explanation: None,
                        control: None,
                        replayed: false,
                        state: server_api::WorkerOperationState::Accepted,
                        runtime_id: "runtime-a".into(),
                        worker_id: "worker-a".into(),
                        diagnostics: vec![],
                    })
                    .unwrap()
                } else {
                    "{}".to_string()
                },
            })
        }

        fn execute_worker_remove(
            &self,
            target_runtime_id: &str,
            target_worker_id: &str,
            reason: &str,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            self.removals.lock().unwrap().push((
                target_runtime_id.to_string(),
                target_worker_id.to_string(),
                reason.to_string(),
            ));
            if let Some(response) = self.removal_response.lock().unwrap().take() {
                return Ok(response);
            }
            Ok(WorkspaceResponse {
                content_type: None,
                status: 200,
                body: serde_json::json!({
                    "removed": true,
                    "runtime_id": target_runtime_id,
                    "worker_id": target_worker_id,
                })
                .to_string(),
            })
        }
    }

    #[derive(Debug, Default)]
    struct RecordingSubWorkerControl {
        sent: Mutex<Vec<(String, String)>>,
        request_ids: Mutex<Vec<String>>,
        input_error: Mutex<Option<crate::internal_worker::InternalWorkerSessionError>>,
        stopped: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl WorkerLifecycleService for RecordingSubWorkerControl {
        async fn spawn(
            &self,
            _request: WorkerLifecycleSpawnRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            Err(WorkspaceClientError::Unavailable(
                "Runtime Worker control is disabled in this test".to_string(),
            ))
        }
    }

    #[async_trait]
    impl WorkerControlService for RecordingSubWorkerControl {
        fn workspace_id(&self) -> &str {
            "workspace-test"
        }

        async fn list_workers(&self) -> Result<WorkspaceResponse, WorkspaceClientError> {
            Ok(WorkspaceResponse {
                content_type: None,
                status: 200,
                body: serde_json::json!({ "items": [] }).to_string(),
            })
        }

        async fn worker_details(
            &self,
            _: String,
            _: String,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            unreachable!("direct children have no Runtime details")
        }

        async fn send_input(
            &self,
            subject: WorkerControlSubject,
            content: String,
            kind: WorkerControlInputKind,
            segments: Option<Vec<protocol::Segment>>,
            submission_request_id: Option<String>,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            let WorkerControlSubject::SubWorker { name, session_id } = subject else {
                return Err(WorkspaceClientError::Request(
                    "expected subworker subject".to_string(),
                ));
            };
            assert!(segments.is_none());
            if kind != WorkerControlInputKind::User {
                return Err(WorkspaceClientError::Request(
                    "expected user input".to_string(),
                ));
            }
            assert_eq!(session_id, "review-session");
            let submission_request_id = submission_request_id.expect("stable Tool input ID");
            self.request_ids
                .lock()
                .unwrap()
                .push(submission_request_id.clone());
            self.sent.lock().unwrap().push((name.clone(), content));
            if let Some(error) = self.input_error.lock().unwrap().take() {
                return Err(subworker_input_error(error, submission_request_id));
            }
            Ok(WorkspaceResponse {
                content_type: None,
                status: 200,
                body: serde_json::json!({
                    "subject": { "kind": "sub_worker", "name": name, "session_id": session_id },
                    "submission_request_id": submission_request_id,
                    "submission_id": "saved-submission",
                    "disposition": protocol::SubmissionDisposition::Started,
                    "outcome": protocol::SubmissionOutcome::Accepted,
                })
                .to_string(),
            })
        }

        async fn stop_worker(
            &self,
            subject: WorkerControlSubject,
            kind: WorkerControlStopKind,
            _reason: Option<String>,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            let WorkerControlSubject::SubWorker { name, session_id } = subject else {
                return Err(WorkspaceClientError::Request(
                    "expected subworker subject".to_string(),
                ));
            };
            if kind != WorkerControlStopKind::Stop {
                return Err(WorkspaceClientError::Request("expected stop".to_string()));
            }
            self.stopped.lock().unwrap().push(name.clone());
            Ok(WorkspaceResponse {
                content_type: None,
                status: 200,
                body: serde_json::to_string(&SubWorkerStopSummary {
                    session_id,
                    display_name: name,
                    outcome: crate::spawn::registry::SubWorkerFinalOutcome::Done,
                    elapsed_ms: 0,
                    tool_counts: vec![],
                    change_stat: None,
                })
                .unwrap(),
            })
        }

        async fn spawn_worker(
            &self,
            _request: WorkerLifecycleSpawnRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            Err(WorkspaceClientError::Unavailable(
                "Runtime Worker control is disabled in this test".to_string(),
            ))
        }

        fn remove_runtime_worker(
            &self,
            _runtime_id: &str,
            _worker_id: &str,
            _reason: &str,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            Err(WorkspaceClientError::Unavailable(
                "Runtime Worker control is disabled in this test".to_string(),
            ))
        }

        async fn ensure_permission(
            &self,
            _subject: &crate::feature::contracts::WorkerObservationSubjectRef,
            _permission: &str,
        ) -> Result<(), WorkspaceClientError> {
            Ok(())
        }
    }

    fn test_control(client: Arc<RecordingWorkspaceClient>) -> Arc<dyn WorkerControlService> {
        Arc::new(WorkspaceWorkerControlService {
            client,
            workspace_id: "workspace/test".to_string(),
            registry: None,
            runtime_worker_control: true,
        })
    }

    #[test]
    fn command_evidence_reaches_model_from_domain_and_http_failures() {
        use protocol::control_failure::RuntimeControlCause as C;
        use protocol::{
            WorkerCommandDelivery, WorkerCommandKind, WorkerCommandObservationFailure,
            WorkerCommandResult,
        };
        let command = WorkerCommandResult::Unconfirmed {
            command: WorkerCommandKind::Cancel,
            command_id: Some(31),
            delivery: WorkerCommandDelivery::Enqueued,
            reason: WorkerCommandObservationFailure::TimedOut,
        };
        let lifecycle = server_api::RuntimeWorkerLifecycleResult {
            command: Some(command.clone()),
            control: Some(C::ResultUnavailable),
            control_explanation: None,
            state: server_api::WorkerOperationState::Rejected,
            runtime_id: "runtime".into(),
            worker_id: "worker".into(),
            diagnostics: Vec::new(),
            cleanup_failures: Vec::new(),
            replayed: false,
        };
        let error = tool_output(
            WorkerOperation::Stop,
            WorkspaceResponse {
                status: 200,
                content_type: None,
                body: serde_json::to_string(&lifecycle).unwrap(),
            },
        )
        .unwrap_err();
        let result = assert_control_failure(
            error,
            tools::failure::ToolFailureBoundary::Observation,
            C::ResultUnavailable,
        );
        assert_eq!(result["command"], serde_json::to_value(&command).unwrap());
        let problem = server_api::control_failure::control_problem_with_command(
            C::ResultUnavailable,
            Some(command.clone()),
        )
        .unwrap();
        let error = tool_output(
            WorkerOperation::Stop,
            WorkspaceResponse {
                status: problem.status,
                content_type: Some(problem.content_type.into()),
                body: String::from_utf8(problem.body.to_vec()).unwrap(),
            },
        )
        .unwrap_err();
        let result = assert_control_failure(
            error,
            tools::failure::ToolFailureBoundary::Observation,
            C::ResultUnavailable,
        );
        assert_eq!(result["command"], serde_json::to_value(&command).unwrap());
    }

    #[test]
    fn confirmed_compact_rejection_is_an_execution_failure_with_command_evidence() {
        use protocol::control_failure::RuntimeControlCause as C;
        let command = protocol::WorkerCommandResult::Acknowledged {
            acknowledgement: protocol::WorkerCommandAcknowledgement {
                command_id: 92,
                command: protocol::WorkerCommandKind::Compact,
                disposition: protocol::WorkerCommandDisposition::InvalidState,
                state: protocol::WorkerStatus::Running.into(),
            },
        };
        let input = server_api::RuntimeWorkerInputResult {
            submission: None,
            command: Some(command.clone()),
            control: Some(C::ExecutionRejected),
            control_explanation: None,
            state: server_api::WorkerOperationState::Rejected,
            disposition: server_api::WorkerInputDisposition::Rejected,
            runtime_id: "remote".into(),
            worker_id: "worker".into(),
            diagnostics: Vec::new(),
        };
        let error = tool_output(
            WorkerOperation::SendInput,
            WorkspaceResponse {
                content_type: None,
                status: 200,
                body: serde_json::to_string(&input).unwrap(),
            },
        )
        .unwrap_err();
        let result = assert_control_failure(
            error,
            tools::failure::ToolFailureBoundary::Execution,
            C::ExecutionRejected,
        );
        assert_eq!(result["command"], serde_json::to_value(command).unwrap());
    }

    #[test]
    fn shared_control_problem_reaches_model_failure_without_disclosing_received_prose() {
        for cause in protocol::control_failure::RuntimeControlCause::ALL {
            let response = server_api::control_failure::control_problem(*cause).unwrap();
            let mut body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
            body["detail"] = "private-body-canary".into();
            body["yoi_failure"]["explanation"] = "private-body-canary".into();
            let result = tool_output(
                WorkerOperation::Stop,
                WorkspaceResponse {
                    content_type: Some(response.content_type.to_owned()),
                    status: response.status,
                    body: body.to_string(),
                },
            )
            .unwrap_err();
            assert!(!format!("{result:?}").contains("private-body-canary"));
            assert_control_failure(
                result,
                tools::failure::ToolFailureBoundary::Observation,
                *cause,
            );
        }
    }

    #[test]
    fn control_tool_does_not_infer_problem_from_body_when_media_or_status_is_wrong() {
        use protocol::control_failure::RuntimeControlCause as C;
        let problem = server_api::control_failure::control_problem(C::AuthorizationFailed).unwrap();
        for (status, content_type) in [
            (problem.status, None),
            (problem.status, Some("text/plain".to_owned())),
            (409, Some(problem.content_type.to_owned())),
        ] {
            let error = tool_output(
                WorkerOperation::Stop,
                WorkspaceResponse {
                    status,
                    content_type,
                    body: String::from_utf8(problem.body.to_vec()).unwrap(),
                },
            )
            .unwrap_err();
            assert_control_failure(
                error,
                tools::failure::ToolFailureBoundary::Observation,
                C::ResultUnavailable,
            );
        }
    }

    fn assert_control_failure(
        error: ToolError,
        boundary: tools::failure::ToolFailureBoundary,
        cause: protocol::control_failure::RuntimeControlCause,
    ) -> serde_json::Value {
        #[derive(Deserialize)]
        struct Report {
            boundary: tools::failure::ToolFailureBoundary,
            failure: serde_json::Value,
            result: serde_json::Value,
        }
        let ToolError::ExecutionFailure(output) = error else {
            panic!("expected a structured execution failure, got {error:?}");
        };
        let report: Report = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(report.boundary, boundary);
        let encoded = serde_json::to_vec(&report.failure).unwrap();
        let error_contract::DecodeFailure::Known(failure) =
            error_contract::decode_failure::<protocol::control_failure::RuntimeControlCause>(
                &encoded,
                error_contract::Budget::new(65536, 65536),
            )
        else {
            panic!("expected a known Runtime control cause");
        };
        assert_eq!(*failure.facts().cause(), cause);
        // Restore may prefix its recovery identity; the projected explanation stays intact.
        assert!(output.summary.ends_with(cause.explanation()));
        report.result
    }

    #[test]
    fn workdir_change_rejection_keeps_current_link_with_distinct_tool_diagnostic() {
        use protocol::control_failure::RuntimeControlCause as C;
        use tools::failure::ToolFailureBoundary as B;
        let connection = serde_json::json!({
            "connection_id": "connection-before",
            "working_directory_id": "workdir-before",
            "capabilities": workdir::WorkdirSessionCapabilities::READ_ONLY,
        });
        let input = serde_json::json!({
            "workspace_id":"workspace",
            "request":{"target":{"runtime_id":"runtime","worker_id":"worker"},
                "operation_id":"change","alias":"checkout","expected_connection":connection,
                "desired":null},
            "state":{"state":"failed","reason":"reservation_rejected"},
            "failure":{"stage":"reservation","cause":"execution_rejected",
                "confirmed":"reservation_rejected"},
            "current_connection":{"state":"confirmed","connection":connection},
        });
        let receipt: ManagedWorkerWorkdirOperation = serde_json::from_value(input).unwrap();
        let error = targeted_tool_output(
            WorkerOperation::WorkdirChange,
            WorkspaceResponse {
                content_type: None,
                status: 200,
                body: serde_json::to_string(&receipt).unwrap(),
            },
            None,
        )
        .unwrap_err();
        let result = assert_control_failure(error, B::Execution, C::ExecutionRejected);
        assert_eq!(result["current_connection"]["connection"], connection);
        assert_eq!(result["failure"]["confirmed"], "reservation_rejected");
    }

    #[tokio::test]
    async fn ordinary_send_input_tool_retains_input_receipt_without_claiming_delivery() {
        // Only the Workspace transport is replaced. Execute the ordinary Tool's
        // authorization, routing, typed request and final result projection.
        async fn execute(response: WorkspaceResponse) -> ToolError {
            let client = Arc::new(RecordingWorkspaceClient::default());
            *client.input_response.lock().unwrap() = Some(response);
            let error = WorkspaceWorkerTool {
                operation: WorkerOperation::SendInput,
                control: test_control(client.clone()),
                runtime_worker_control: true,
            }
            .execute(
                &serde_json::json!({
                    "target": {"kind":"runtime_worker", "runtime_id":"r", "worker_id":"w"},
                    "content":"original input", "submission_request_id":"original-request",
                })
                .to_string(),
                ToolExecutionContext::new("call-receipt", "batch-receipt", 0),
            )
            .await
            .unwrap_err();
            assert_eq!(
                client.authorizations.lock().unwrap()[0].operation,
                "worker.send_input"
            );
            let requests = client.requests.lock().unwrap();
            assert_eq!(
                requests.len(),
                1,
                "unknown input must not trigger another send"
            );
            let body: serde_json::Value =
                serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
            assert_eq!(body["submission_request_id"], "original-request");
            error
        }
        use protocol::control_failure::RuntimeControlCause as C;
        use tools::failure::ToolFailureBoundary as B;
        let receipt = runtime_api::WorkerSubmissionAck {
            submission_request_id: "original-request".into(),
            submission_id: "durable-submission".into(),
            disposition: protocol::SubmissionDisposition::Started,
            outcome: protocol::SubmissionOutcome::InputCommitted,
        };
        for cause in [C::ResultUnavailable, C::StateUnavailable] {
            for submission in [None, Some(receipt.clone())] {
                let input = server_api::RuntimeWorkerInputResult {
                    submission: submission.clone(),
                    command: None,
                    control_explanation: Some(cause.explanation().into()),
                    control: Some(cause),
                    state: server_api::WorkerOperationState::Rejected,
                    disposition: server_api::WorkerInputDisposition::Unknown,
                    runtime_id: "r".into(),
                    worker_id: "w".into(),
                    diagnostics: vec![],
                };
                // Ordinary Server 200 result is still a Tool failure for unknown
                // delivery, and retains the original accepted receipt when known.
                let error = execute(WorkspaceResponse {
                    content_type: Some("application/json".into()),
                    status: 200,
                    body: serde_json::to_string(&input).unwrap(),
                })
                .await;
                let retained = assert_control_failure(error, B::Observation, cause);
                let retained: server_api::RuntimeWorkerInputResult =
                    serde_json::from_value(retained).unwrap();
                assert_eq!(retained, input);

                // A typed HTTP/control error must not drop the same evidence.
                let problem = runtime_api::control_failure::control_problem_with_evidence(
                    cause,
                    None,
                    submission.clone(),
                )
                .unwrap();
                let error = execute(WorkspaceResponse {
                    content_type: Some(problem.content_type.into()),
                    status: problem.status,
                    body: String::from_utf8(problem.body.to_vec()).unwrap(),
                })
                .await;
                let retained = assert_control_failure(error, B::Observation, cause);
                assert_eq!(
                    retained.get("submission").cloned(),
                    submission.map(|receipt| serde_json::to_value(receipt).unwrap())
                );
                assert!(!retained.to_string().contains("PRIVATE_"));
            }
        }
    }

    #[test]
    fn notify_transport_success_requires_runtime_acceptance_and_preserves_unknown_diagnostics() {
        use protocol::control_failure::RuntimeControlCause as C;
        use server_api::{WorkerInputDisposition as D, WorkerOperationState as S};
        use tools::failure::ToolFailureBoundary as B;

        // Diagnostic severity, code and prose must not override the source-owned verdict.
        let diagnostics = serde_json::json!([
            {"code":"worker_input_outcome_unknown","severity":"warning","message":"inspect current session before retrying"},
            {"code":"arbitrary_code","severity":"error","message":"accepted rejected unknown: not a verdict"}
        ]);
        for (state, disposition, boundary, cause) in [
            (S::Rejected, D::Rejected, B::Execution, C::ExecutionRejected),
            (S::Rejected, D::Accepted, B::Execution, C::ExecutionRejected),
            (
                S::Unsupported,
                D::Rejected,
                B::Execution,
                C::ExecutionRejected,
            ),
            (
                S::Rejected,
                D::Unknown,
                B::Observation,
                C::ResultUnavailable,
            ),
            (
                S::Accepted,
                D::Unknown,
                B::Observation,
                C::ResultUnavailable,
            ),
        ] {
            let input = server_api::RuntimeWorkerInputResult {
                submission: None,
                command: None,
                control_explanation: None,
                control: None,
                state,
                disposition,
                runtime_id: "r".into(),
                worker_id: "w".into(),
                diagnostics: serde_json::from_value(diagnostics.clone()).unwrap(),
            };
            let result = assert_control_failure(
                tool_output(
                    WorkerOperation::Notify,
                    WorkspaceResponse {
                        content_type: None,
                        status: 200,
                        body: serde_json::to_string(&input).unwrap(),
                    },
                )
                .unwrap_err(),
                boundary,
                cause,
            );
            let retained: server_api::RuntimeWorkerInputResult =
                serde_json::from_value(result).unwrap();
            assert_eq!(retained, input);
        }

        // Missing legacy disposition is unknown, even with an accepted state.
        let result = assert_control_failure(
            tool_output(
                WorkerOperation::Notify,
                WorkspaceResponse {
                    content_type: None,
                    status: 200,
                    body: serde_json::json!({"state":"accepted","runtime_id":"r","worker_id":"w"})
                        .to_string(),
                },
            )
            .unwrap_err(),
            B::Observation,
            C::ResultUnavailable,
        );
        let legacy: server_api::RuntimeWorkerInputResult = serde_json::from_value(result).unwrap();
        assert_eq!(legacy.state, S::Accepted);
        assert_eq!(legacy.disposition, D::Unknown);
        assert_control_failure(
            tool_output(
                WorkerOperation::Notify,
                WorkspaceResponse {
                    content_type: None,
                    status: 200,
                    body: "{}".into(),
                },
            )
            .unwrap_err(),
            B::Observation,
            C::InvalidResponse,
        );

        let input = server_api::RuntimeWorkerInputResult {
            submission: None,
            command: None,
            control_explanation: None,
            control: None,
            state: S::Accepted,
            disposition: D::Accepted,
            runtime_id: "r".into(),
            worker_id: "w".into(),
            diagnostics: serde_json::from_value(diagnostics).unwrap(),
        };
        let accepted = tool_output(
            WorkerOperation::Notify,
            WorkspaceResponse {
                content_type: None,
                status: 200,
                body: serde_json::to_string(&input).unwrap(),
            },
        )
        .unwrap();
        let retained: server_api::RuntimeWorkerInputResult =
            serde_json::from_str(accepted.content.as_deref().unwrap()).unwrap();
        assert_eq!(retained, input);
        assert!(
            accepted
                .summary
                .contains("model processing and work completion are unconfirmed")
        );
    }

    #[tokio::test]
    async fn worker_restore_forwards_exact_observation_and_request_identity() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let control = test_control(client.clone());
        for _ in 0..2 {
            control
                .restore_worker(
                    "runtime/a".into(),
                    "worker/b".into(),
                    server_api::WorkerRestoreRequest {
                        expected_observation_token: "same-observation".into(),
                        request_id: "same-request".into(),
                    },
                )
                .await
                .unwrap();
        }
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].path,
            "/api/w/workspace%2Ftest/worker-control/workers/runtime%2Fa/worker%2Fb/restore"
        );
        assert_eq!(requests[0].body, requests[1].body);
        let body: serde_json::Value =
            serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"expected_observation_token":"same-observation","request_id":"same-request"})
        );
        assert!(serde_json::from_str::<WorkerRestoreInput>(r#"{"target":{"kind":"runtime_worker","runtime_id":"runtime-a","worker_id":"worker-a"}}"#).is_err());
    }

    #[tokio::test]
    async fn worker_restore_reports_retry_identity_and_reuses_it_across_explicit_tool_calls() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Restore,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        };
        let mut input = serde_json::json!({
            "target": {"kind":"runtime_worker", "runtime_id":"runtime-a", "worker_id":"worker-b"},
            "expected_observation_token":"original-observation"
        });
        // The fixture deliberately returns malformed JSON shape: delivery may
        // have succeeded, so retain the exact tuple rather than issuing new intent.
        let first = tool
            .execute(
                &input.to_string(),
                ToolExecutionContext::new("original-call", "batch", 0),
            )
            .await
            .unwrap_err();
        assert!(
            first
                .to_string()
                .contains("request_id=worker-restore:original-call")
        );
        input["request_id"] = "worker-restore:original-call".into();
        let second = tool
            .execute(
                &input.to_string(),
                ToolExecutionContext::new("explicit-recovery-call", "batch", 1),
            )
            .await
            .unwrap_err();
        assert!(
            second
                .to_string()
                .contains("request_id=worker-restore:original-call")
        );
        {
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].body, requests[1].body);
        }
        input["request_id"] = "x".repeat(513).into();
        assert!(
            tool.execute(
                &input.to_string(),
                ToolExecutionContext::new("invalid", "batch", 2)
            )
            .await
            .is_err()
        );
        assert_eq!(client.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn worker_spawn_forwards_typed_initial_submit_to_workspace_api() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Spawn,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        };
        tool.execute(
            &serde_json::json!({
                "runtime_id": "runtime-1",
                "workdir_attachments": [{"alias":"workdir","working_directory_id":"workdir-1","relative_cwd":"crates/worker"}],
                "profile": "builtin:coder",
                "operation_id": "stable-ticket-intent",
                "initial_submit": [
                    { "kind": "flow", "selector": "builtin:coder-review" },
                    { "kind": "text", "content": "Implement Ticket 00001" }
                ]
            })
            .to_string(),
            ToolExecutionContext::new("call-1", "batch-1", 0),
        )
        .await
        .unwrap();

        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].path,
            "/api/w/workspace%2Ftest/worker-control/workers"
        );
        let body: serde_json::Value =
            serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["initial_submit"][0]["kind"], "flow");
        assert_eq!(
            body["initial_submit"][0]["selector"],
            "builtin:coder-review"
        );
        assert_eq!(body["initial_submit"][1]["kind"], "text");
        assert!(body.get("ticket_assignment").is_none());
        assert_eq!(body["workdir_attachments"].as_array().unwrap().len(), 1);
        assert_eq!(
            body["workdir_attachments"][0]["alias"],
            INITIAL_WORKDIR_ALIAS
        );
        assert_eq!(
            body["workdir_attachments"][0]["working_directory_id"],
            "workdir-1"
        );
        assert_eq!(
            body["workdir_attachments"][0]["relative_cwd"],
            "crates/worker"
        );
        assert!(body.get("working_directory").is_none());
        assert!(body.get("initial_text").is_none());
        serde_json::from_value::<CreateWorkspaceWorkerRequest>(body)
            .expect("guarded spawn body must satisfy the strict Workspace create DTO");
    }

    #[tokio::test]
    async fn lifecycle_spawn_forwards_feature_connections_unchanged_to_workspace_api() {
        use protocol::feature_initialization::{FeatureInitialization, FeatureInitializations};
        let connections = FeatureInitializations::new(vec![
            FeatureInitialization::encode(
                "test:spawn-connection",
                1,
                &serde_json::json!({"resource":"requested-resource"}),
            )
            .unwrap(),
        ])
        .unwrap();
        let input = serde_json::json!({
            "runtime_id":"runtime-1",
            "workdir_attachments":[],
            "profile":"builtin:coder",
            "operation_id":"feature-spawn-intent",
            "display_name":"Worker",
            "initial_submit":[],
            "feature_connections":connections
        });
        let client = Arc::new(RecordingWorkspaceClient::default());
        test_control(client.clone())
            .spawn_worker(serde_json::from_value(input).unwrap())
            .await
            .unwrap();
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, crate::WorkspaceRequestMethod::Post);
        assert_eq!(
            requests[0].path,
            "/api/w/workspace%2Ftest/worker-control/workers"
        );
        let actual: CreateWorkspaceWorkerRequest =
            serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(actual.feature_connections, connections);
        assert_eq!(
            actual.control_operation_id.as_deref(),
            Some("feature-spawn-intent")
        );
    }

    #[tokio::test]
    async fn worker_and_sub_worker_providers_are_ambiguous_before_install() {
        let runtime_base = tempfile::tempdir().unwrap();
        let runtime_dir = Arc::new(
            crate::runtime::dir::RuntimeDir::create(runtime_base.path(), "feature-plan")
                .await
                .unwrap(),
        );
        let registry = SpawnedWorkerRegistry::new(runtime_dir);
        let client: Arc<dyn WorkspaceClient> = Arc::new(RecordingWorkspaceClient::default());
        let mut builder = crate::feature::FeatureRegistryBuilder::new();
        builder.add_module(sub_worker_control_feature(client.clone(), registry.clone()));
        builder.add_module(manage_worker_feature(client, Some(registry), true));

        assert_eq!(
            builder.plan(),
            Err(crate::feature::FeaturePlanError::AmbiguousServiceProvider {
                service: ServiceId::builtin(WORKER_CONTROL_SERVICE_ID),
                providers: vec![
                    crate::feature::FeatureId::builtin("sub-worker-control"),
                    crate::feature::FeatureId::builtin("worker"),
                ],
            })
        );

        let mut hooks = crate::HookRegistryBuilder::default();
        let mut pending_tools = Vec::new();
        let report = builder.install_into_pending(&mut pending_tools, &mut hooks);
        assert!(matches!(
            report.plan_error,
            Some(crate::feature::FeaturePlanError::AmbiguousServiceProvider { .. })
        ));
        assert!(pending_tools.is_empty());
        assert!(report.services.providers().is_empty());
    }

    #[tokio::test]
    async fn worker_list_projects_backend_subject_to_target_and_deduplicates() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let control = WorkspaceWorkerControlService {
            client: client.clone(),
            workspace_id: "workspace/test".to_string(),
            registry: None,
            runtime_worker_control: true,
        };

        let response = control.list_workers().await.unwrap();
        let service_value: serde_json::Value = serde_json::from_str(&response.body).unwrap();
        assert!(service_value["items"][0].get("subject").is_some());
        assert!(service_value["items"][0].get("target").is_none());
        let output = tool_output(WorkerOperation::List, response).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(value["items"].as_array().unwrap().len(), 1);
        assert!(value["items"][0].get("subject").is_none());
        assert_eq!(
            value["items"][0]["target"],
            serde_json::json!({
                "kind": "runtime_worker",
                "runtime_id": "runtime-a",
                "worker_id": "worker-a"
            })
        );
        assert_eq!(value["items"][0]["worker"], "W-7");
        assert_eq!(value["items"][0]["state"], "running");
        for hidden in [
            "summary",
            "workdir_connections",
            "restore_observation_token",
            "origin",
        ] {
            assert!(value["items"][0].get(hidden).is_none());
        }
        assert_eq!(client.requests.lock().unwrap().len(), 1);
        WorkspaceWorkerTool {
            operation: WorkerOperation::SendInput,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        }
        .execute(
            &serde_json::json!({
                "target": value["items"][0]["target"],
                "content": "continue",
            })
            .to_string(),
            ToolExecutionContext::direct(),
        )
        .await
        .unwrap();
        assert!(
            client.requests.lock().unwrap()[1]
                .path
                .ends_with("/runtime-a/worker-a/input")
        );
    }

    #[tokio::test]
    async fn worker_details_uses_exact_list_target_and_exposes_current_bindings_and_restore_token()
    {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let control = test_control(client.clone());
        let listed =
            tool_output(WorkerOperation::List, control.list_workers().await.unwrap()).unwrap();
        let list: serde_json::Value =
            serde_json::from_str(listed.content.as_deref().unwrap()).unwrap();
        let output = WorkspaceWorkerTool {
            operation: WorkerOperation::Details,
            control,
            runtime_worker_control: true,
        }
        .execute(
            &serde_json::json!({"target":list["items"][0]["target"]}).to_string(),
            ToolExecutionContext::direct(),
        )
        .await
        .unwrap();
        let details: serde_json::Value =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(details["target"], list["items"][0]["target"]);
        assert!(details.get("subject").is_none());
        assert_eq!(details["workdir_connections"][0]["connection_id"], "conn-1");
        assert_eq!(details["restore_observation_token"], "observed-token");
        assert!(
            client.requests.lock().unwrap()[1]
                .path
                .ends_with("/runtime-a/worker-a")
        );
        let auth = client.authorizations.lock().unwrap();
        assert!(auth.iter().all(|a| a.operation == "worker.list"));
        assert!(
            serde_json::from_value::<WorkerDetailsInput>(
                serde_json::json!({"target":{"kind":"sub_worker","name":"child","session_id":"child-session"}})
            )
            .is_err()
        );
    }

    #[test]
    fn send_input_rejection_is_a_tool_error_with_notify_guidance() {
        use protocol::control_failure::RuntimeControlCause as C;
        use tools::failure::ToolFailureBoundary as B;

        let rejected = server_api::RuntimeWorkerInputResult {
            submission: None,
            command: None,
            control_explanation: None,
            control: None,
            state: server_api::WorkerOperationState::Rejected,
            disposition: server_api::WorkerInputDisposition::Rejected,
            runtime_id: "r".into(),
            worker_id: "w".into(),
            diagnostics: vec![],
        };
        let result = assert_control_failure(
            tool_output(
                WorkerOperation::SendInput,
                WorkspaceResponse {
                    content_type: None,
                    status: 200,
                    body: serde_json::to_string(&rejected).unwrap(),
                },
            )
            .unwrap_err(),
            B::Execution,
            C::ExecutionRejected,
        );
        assert_eq!(
            serde_json::from_value::<server_api::RuntimeWorkerInputResult>(result).unwrap(),
            rejected
        );

        // A non-success HTTP response without a typed verdict is an observation
        // failure, not proof of rejection. Arbitrary transport prose is not public.
        for body in [
            "WorkerSendInput requires an Idle Worker. Use WorkerNotify for work already in progress.",
            "accepted: private provider text /secret/path?token=do-not-expose",
        ] {
            let error = tool_output(
                WorkerOperation::SendInput,
                WorkspaceResponse {
                    content_type: None,
                    status: 400,
                    body: body.into(),
                },
            )
            .unwrap_err();
            let ToolError::ExecutionFailure(output) = &error else {
                panic!("expected a structured failure");
            };
            assert!(!output.summary.contains(body));
            assert!(!output.content.as_deref().unwrap().contains(body));
            let result = assert_control_failure(error, B::Observation, C::ResultUnavailable);
            assert_eq!(result, serde_json::json!({"status":400}));
        }
    }

    #[tokio::test]
    async fn control_service_routes_by_subject_without_cross_provider_fallback() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let control = WorkspaceWorkerControlService {
            client: client.clone(),
            workspace_id: "workspace/test".to_string(),
            registry: None,
            runtime_worker_control: true,
        };

        control
            .send_input(
                WorkerControlSubject::RuntimeWorker {
                    runtime_id: "runtime-1".to_string(),
                    worker_id: "worker-1".to_string(),
                },
                "continue".to_string(),
                WorkerControlInputKind::User,
                None,
                None,
            )
            .await
            .unwrap();
        let runtime_request_count = client.requests.lock().unwrap().len();
        assert_eq!(runtime_request_count, 1);

        let error = control
            .send_input(
                WorkerControlSubject::SubWorker {
                    name: "missing-reviewer".to_string(),
                    session_id: "missing-session".to_string(),
                },
                "continue".to_string(),
                WorkerControlInputKind::User,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, WorkspaceClientError::Request(_)));
        assert_eq!(
            client.requests.lock().unwrap().len(),
            runtime_request_count,
            "a subworker failure must not fall through to Workspace control"
        );
    }

    #[tokio::test]
    async fn sub_worker_control_surface_lists_registry_without_workspace_authority() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let runtime_base = tempfile::tempdir().unwrap();
        let runtime_dir = Arc::new(
            crate::runtime::dir::RuntimeDir::create(runtime_base.path(), "sub-worker-control")
                .await
                .unwrap(),
        );
        let registry = SpawnedWorkerRegistry::new(runtime_dir);
        let control: Arc<dyn WorkerControlService> = Arc::new(WorkspaceWorkerControlService {
            client: client.clone(),
            workspace_id: "workspace/test".to_string(),
            registry: Some(registry),
            runtime_worker_control: false,
        });
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::List,
            control,
            runtime_worker_control: false,
        };

        let output = tool
            .execute(
                "{}",
                ToolExecutionContext::new("call-list", "batch-list", 0),
            )
            .await
            .unwrap();

        assert!(client.requests.lock().unwrap().is_empty());
        let value: serde_json::Value =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(value["items"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn canonical_send_and_stop_tools_route_to_direct_subworker_control() {
        let control = Arc::new(RecordingSubWorkerControl::default());
        let send_tool = WorkspaceWorkerTool {
            operation: WorkerOperation::SendInput,
            control: control.clone(),
            runtime_worker_control: false,
        };
        let stop_tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Stop,
            control: control.clone(),
            runtime_worker_control: false,
        };

        let sent = send_tool
            .execute(
                r#"{"target":{"kind":"sub_worker","name":"reviewer","session_id":"review-session"},"content":"continue"}"#,
                ToolExecutionContext::new("call-send", "batch-control", 0),
            )
            .await
            .unwrap();
        assert!(
            sent.summary
                .contains("model processing and completion are unconfirmed")
        );
        let input_receipt: serde_json::Value =
            serde_json::from_str(sent.content.as_deref().unwrap()).unwrap();
        assert!(input_receipt.get("subject").is_none());
        assert_eq!(
            input_receipt["target"],
            serde_json::json!({"kind":"sub_worker","name":"reviewer","session_id":"review-session"})
        );
        assert_eq!(
            input_receipt["submission_request_id"],
            "worker-input:call-send"
        );
        assert_eq!(input_receipt["submission_id"], "saved-submission");
        assert_eq!(input_receipt["disposition"], "started");
        assert_eq!(
            input_receipt["outcome"],
            serde_json::json!(protocol::SubmissionOutcome::Accepted)
        );
        assert_eq!(
            *control.request_ids.lock().unwrap(),
            vec!["worker-input:call-send"]
        );
        let stopped = stop_tool
            .execute(
                r#"{"target":{"kind":"sub_worker","name":"reviewer","session_id":"review-session"},"reason":"review completed"}"#,
                ToolExecutionContext::new("call-stop", "batch-control", 1),
            )
            .await
            .unwrap();
        let stop_receipt: SubWorkerStopSummary =
            serde_json::from_str(stopped.content.as_deref().unwrap()).unwrap();
        assert_eq!(stop_receipt.session_id, "review-session");
        assert_eq!(stop_receipt.display_name, "reviewer");
        assert_eq!(
            stop_receipt.outcome,
            crate::spawn::registry::SubWorkerFinalOutcome::Done
        );
        assert_eq!(
            stopped.summary,
            render_subworker_stop_summary(&stop_receipt)
        );

        assert_eq!(
            *control.sent.lock().unwrap(),
            vec![("reviewer".to_string(), "continue".to_string())]
        );
        assert_eq!(
            *control.stopped.lock().unwrap(),
            vec!["reviewer".to_string()]
        );
    }

    #[tokio::test]
    async fn subworker_input_preserves_explicit_request_identity_on_both_tool_surfaces() {
        for runtime_worker_control in [false, true] {
            let control = Arc::new(RecordingSubWorkerControl::default());
            let tool = WorkspaceWorkerTool {
                operation: WorkerOperation::SendInput,
                control: control.clone(),
                runtime_worker_control,
            };
            let output = tool.execute(
                r#"{"target":{"kind":"sub_worker","name":"reviewer","session_id":"review-session"},"content":"continue","submission_request_id":"original-intent"}"#,
                ToolExecutionContext::new("different-call", "batch-control", 0),
            ).await.unwrap();
            assert_eq!(
                *control.request_ids.lock().unwrap(),
                vec!["original-intent"]
            );
            let receipt: serde_json::Value =
                serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
            assert_eq!(receipt["submission_request_id"], "original-intent");
        }
    }

    #[tokio::test]
    async fn subworker_input_typed_failures_reach_tool_without_private_diagnostics() {
        use crate::controller::{SubmissionError as E, SubmissionReceipt, SubmissionRejection};
        use crate::internal_worker::InternalWorkerSessionError as I;
        use protocol::control_failure::RuntimeControlCause as C;
        use tools::failure::ToolFailureBoundary as B;

        let request_id = "worker-input:call-typed-send";
        let private = "private provider text /secret/path?token=do-not-expose";
        let accepted = SubmissionReceipt {
            submission_request_id: request_id.into(),
            submission_id: "saved-accepted-submission".into(),
            disposition: protocol::SubmissionDisposition::Started,
            outcome: protocol::SubmissionOutcome::Accepted,
        };
        let cases = [
            (
                I::Input(E::Busy {
                    submission_request_id: request_id.into(),
                    state: protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                        protocol::WorkerRunState::Running,
                    )),
                }),
                C::ExecutionRejected,
                B::Execution,
                "busy",
            ),
            (
                I::Input(E::Stopped {
                    submission_request_id: request_id.into(),
                }),
                C::ExecutionUnavailable,
                B::Execution,
                "stopped",
            ),
            (I::Stopped, C::ExecutionUnavailable, B::Execution, "stopped"),
            (
                I::Input(E::AcceptancePersistenceFailure {
                    submission_request_id: request_id.into(),
                    message: private.into(),
                }),
                C::PersistenceFailed,
                B::Execution,
                "persistence_failed",
            ),
            (
                I::Input(E::AcceptedDeliveryUnknown {
                    receipt: accepted.clone(),
                }),
                C::TransportFailed,
                B::Observation,
                "accepted_unknown",
            ),
            (
                I::Input(E::AdmissionUnknown {
                    submission_request_id: request_id.into(),
                }),
                C::TransportFailed,
                B::Observation,
                "admission_unknown",
            ),
            (
                I::Input(E::ReceiptUnavailable {
                    submission_request_id: request_id.into(),
                    message: private.into(),
                }),
                C::TransportFailed,
                B::Observation,
                "admission_unknown",
            ),
            (
                I::Build {
                    message: private.into(),
                },
                C::TransportFailed,
                B::Observation,
                "admission_unknown",
            ),
            (
                I::Unavailable,
                C::TransportFailed,
                B::Observation,
                "admission_unknown",
            ),
            (
                I::Input(E::SubjectReleaseReserved {
                    submission_request_id: request_id.into(),
                }),
                C::ExecutionRejected,
                B::Execution,
                "subject_release_reserved",
            ),
            (
                I::Input(E::Rejected {
                    submission_request_id: request_id.into(),
                    reason: SubmissionRejection::InvalidInvocation(private.into()),
                }),
                C::InvalidRequest,
                B::Execution,
                "rejected",
            ),
        ];
        for (error, cause, boundary, disposition) in cases {
            let control = Arc::new(RecordingSubWorkerControl::default());
            *control.input_error.lock().unwrap() = Some(error);
            let tool = WorkspaceWorkerTool {
                operation: WorkerOperation::SendInput,
                control: control.clone(),
                runtime_worker_control: false,
            };
            let error = tool.execute(
                r#"{"target":{"kind":"sub_worker","name":"reviewer","session_id":"review-session"},"content":"continue"}"#,
                ToolExecutionContext::new("call-typed-send", "batch-control", 0),
            ).await.unwrap_err();
            let ToolError::ExecutionFailure(output) = &error else {
                panic!("expected structured failure: {error:?}");
            };
            for text in [&output.summary, output.content.as_ref().unwrap()] {
                assert!(!text.contains(private));
                assert!(!text.contains("/secret/path"));
            }
            let result = assert_control_failure(error, boundary, cause);
            assert_eq!(result["submission_request_id"], request_id);
            assert_eq!(result["disposition"], disposition);
            assert_eq!(*control.request_ids.lock().unwrap(), vec![request_id]);
            if disposition == "accepted_unknown" {
                assert_eq!(result["receipt"], serde_json::to_value(&accepted).unwrap());
            }
        }
    }

    #[tokio::test]
    async fn sub_worker_control_surface_rejects_runtime_target_without_workspace_call() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let control: Arc<dyn WorkerControlService> = Arc::new(WorkspaceWorkerControlService {
            client: client.clone(),
            workspace_id: "workspace/test".to_string(),
            registry: None,
            runtime_worker_control: false,
        });
        let permission_error = control
            .ensure_permission(
                &crate::feature::contracts::WorkerObservationSubjectRef::RuntimeWorker {
                    runtime_id: "runtime-1".to_string(),
                    worker_id: "worker-1".to_string(),
                },
                "stop",
            )
            .await
            .unwrap_err();
        assert!(matches!(
            permission_error,
            WorkspaceClientError::Unavailable(_)
        ));

        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Stop,
            control,
            runtime_worker_control: false,
        };

        let error = tool
            .execute(
                r#"{"target":{"kind":"runtime_worker","runtime_id":"runtime-1","worker_id":"worker-1"},"reason":"not authorized"}"#,
                ToolExecutionContext::new("call-stop", "batch-stop", 0),
            )
            .await
            .unwrap_err();

        assert!(matches!(error, ToolError::InvalidArgument(_)));
        assert!(client.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn worker_remove_accepted_receipts_preserve_progress_without_claiming_completion() {
        for (state, cause) in [("waiting", "job_pending"), ("held", "job_failed")] {
            let body = serde_json::json!({
                "removed": false, "runtime_id": "r", "worker_id": "w",
                "operation_id": "saved-removal", "state": state,
                "phase": "input_handoff", "cause": cause,
            })
            .to_string();
            let output = targeted_tool_output(
                WorkerOperation::Remove,
                WorkspaceResponse {
                    status: 202,
                    content_type: None,
                    body: body.clone(),
                },
                Some(("r", "w")),
            )
            .unwrap();
            assert!(output.summary.contains(state));
            assert!(output.summary.contains("not removed"));
            assert!(!output.summary.contains("completed"));
            assert_eq!(output.content.as_deref(), Some(body.as_str()));
        }
        let output = targeted_tool_output(
            WorkerOperation::Remove,
            WorkspaceResponse {
                status: 200,
                content_type: None,
                body: r#"{"removed":true,"runtime_id":"r","worker_id":"w"}"#.into(),
            },
            Some(("r", "w")),
        )
        .unwrap();
        assert!(output.summary.contains("completed"));
        assert!(
            targeted_tool_output(
                WorkerOperation::Remove,
                WorkspaceResponse {
                    status: 202,
                    content_type: None,
                    body:
                        r#"{"removed":false,"runtime_id":"r","worker_id":"w","phase":"invented"}"#
                            .into(),
                },
                Some(("r", "w"))
            )
            .is_err()
        );
    }

    #[test]
    fn worker_service_can_remain_enabled_without_direct_spawn_surface() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let descriptor = manage_worker_feature(client, None, false).descriptor();
        let tools: Vec<_> = descriptor
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(!tools.contains(&"WorkerSpawn"));
        assert!(tools.contains(&"WorkerList"));
        assert_eq!(
            descriptor.provides_services[1].id,
            ServiceId::builtin(WORKER_CONTROL_SERVICE_ID)
        );
    }

    #[test]
    fn worker_control_inputs_require_target_and_reject_subject_and_self() {
        fn check<I: for<'de> Deserialize<'de> + JsonSchema>(mut input: serde_json::Value) {
            let schema = serde_json::to_value(schemars::schema_for!(I)).unwrap();
            assert!(schema["properties"].get("target").is_some());
            assert!(schema["properties"].get("subject").is_none());
            assert!(jsonschema::is_valid(&schema, &input));
            assert!(serde_json::from_value::<I>(input.clone()).is_ok());

            let target = input.as_object_mut().unwrap().remove("target").unwrap();
            let mut old = input.clone();
            old["subject"] = target.clone();
            let mut mixed = old.clone();
            mixed["target"] = target;
            let mut self_target = input.clone();
            self_target["target"] = serde_json::json!({"kind":"self"});
            for invalid in [input, old, mixed, self_target] {
                assert!(!jsonschema::is_valid(&schema, &invalid), "{invalid}");
                assert!(
                    serde_json::from_value::<I>(invalid.clone()).is_err(),
                    "{invalid}"
                );
            }
        }

        for target in [
            serde_json::json!({"kind":"runtime_worker", "runtime_id":"r", "worker_id":"w"}),
            serde_json::json!({"kind":"sub_worker", "name":"child", "session_id":"child-session"}),
        ] {
            let message = serde_json::json!({"target":target, "content":"continue"});
            check::<WorkerMessageInput>(message.clone());
            check::<WorkerSubmitInput>(message);
            check::<WorkerStopInput>(serde_json::json!({"target":target}));
        }
        let runtime =
            serde_json::json!({"kind":"runtime_worker", "runtime_id":"r", "worker_id":"w"});
        check::<WorkerRestoreInput>(serde_json::json!({
            "target":runtime, "expected_observation_token":"observed"
        }));
        check::<WorkerRemoveInput>(serde_json::json!({"target":runtime, "reason":"retire"}));
        let child =
            serde_json::json!({"kind":"sub_worker", "name":"child", "session_id":"child-session"});
        check::<DirectSubWorkerMessageInput>(serde_json::json!({
            "target":child, "content":"continue"
        }));
        check::<DirectSubWorkerStopInput>(serde_json::json!({"target":child}));
    }

    #[test]
    fn subworker_control_inputs_require_session_identity() {
        fn check<I: for<'de> Deserialize<'de> + JsonSchema>(input: serde_json::Value) {
            let schema = serde_json::to_value(schemars::schema_for!(I)).unwrap();
            assert!(jsonschema::is_valid(&schema, &input));
            assert!(serde_json::from_value::<I>(input.clone()).is_ok());
            for session_id in [
                None,
                Some(serde_json::Value::Null),
                Some(serde_json::json!(7)),
            ] {
                let mut invalid = input.clone();
                let target = invalid["target"].as_object_mut().unwrap();
                target.remove("session_id");
                if let Some(session_id) = session_id {
                    target.insert("session_id".into(), session_id);
                }
                assert!(!jsonschema::is_valid(&schema, &invalid), "{invalid}");
                assert!(serde_json::from_value::<I>(invalid).is_err());
            }
        }
        let target = serde_json::json!({
            "kind":"sub_worker", "name":"child", "session_id":"child-session"
        });
        let message = serde_json::json!({"target":target, "content":"continue"});
        check::<WorkerMessageInput>(message.clone());
        check::<WorkerSubmitInput>(message.clone());
        check::<DirectSubWorkerMessageInput>(message);
        check::<WorkerStopInput>(serde_json::json!({"target":target}));
        check::<DirectSubWorkerStopInput>(serde_json::json!({"target":target}));
        assert!(
            worker_control_subject(WorkerTargetInput::SubWorker {
                name: "child".into(),
                session_id: " ".into(),
            })
            .is_err()
        );
    }

    // Connection: registered Tools, DTO schemas, typed control service and HTTP
    // serialization are production code; only authorization and Backend replies
    // are replaced by RecordingWorkspaceClient. No target grant is fabricated here.
    #[tokio::test]
    async fn published_workdir_tools_preserve_full_requests_and_recheck_operation_authority() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let mut pending = Vec::new();
        let mut hooks = crate::HookRegistryBuilder::default();
        let report = crate::feature::FeatureRegistryBuilder::new()
            .with_module(manage_worker_feature(client.clone(), None, false))
            .install_into_pending(&mut pending, &mut hooks);
        assert!(report.reports[0].installed);
        let tools: Vec<_> = pending.into_iter().map(|definition| definition()).collect();
        let inspect = serde_json::json!({
            "target":{"runtime_id":"runtime-a", "worker_id":"worker-a"},
            "alias":"source",
        });
        let mutation = serde_json::json!({
            "operation_id":"exact-intent", "target":inspect["target"], "alias":"source",
            "expected_connection":{
                "connection_id":"old-connection", "working_directory_id":"old-workdir",
                "capabilities":workdir::WorkdirSessionCapabilities::READ_ONLY,
            },
            "desired":{
                "working_directory_id":"new-workdir",
                "capabilities":workdir::WorkdirSessionCapabilities::READ_WRITE,
            },
        });
        let (meta, tool) = tools
            .iter()
            .find(|(meta, _)| meta.name == "WorkerWorkdirStatus")
            .unwrap();
        let schema = &meta.input_schema;
        assert_eq!(schema["type"], "object");
        let properties = schema["properties"].as_object().unwrap();
        assert_eq!(properties.len(), 8);
        for field in [
            "target",
            "operation_id",
            "alias",
            "expected_connection",
            "desired",
            "change_operation_id",
            "removal_operation_id",
            "correlation",
        ] {
            assert!(properties.contains_key(field), "missing {field}");
        }
        let mut mixed = mutation.clone();
        mixed["change_operation_id"] = serde_json::json!("exact-intent");
        for invalid in [
            mixed,
            serde_json::json!({"target":inspect["target"],"change_operation_id":"change","removal_operation_id":"removal"}),
            serde_json::json!({"target":inspect["target"],"change_operation_id":"change","correlation":"support"}),
        ] {
            assert!(!jsonschema::is_valid(schema, &invalid), "{invalid}");
            assert!(
                tool.execute(&invalid.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err()
            );
        }
        assert!(client.requests.lock().unwrap().is_empty());
        for reference in [
            serde_json::json!({"change_operation_id":"exact-intent"}),
            serde_json::json!({"removal_operation_id":"saved-removal","correlation":"support"}),
        ] {
            let mut input = reference;
            input["target"] = inspect["target"].clone();
            assert!(jsonschema::is_valid(&meta.input_schema, &input));
            let output = tool
                .execute(&input.to_string(), ToolExecutionContext::direct())
                .await
                .unwrap();
            assert!(output.summary.contains("saved checkpoints"));
            let requests = client.requests.lock().unwrap();
            assert!(
                requests
                    .last()
                    .unwrap()
                    .path
                    .ends_with("/workdir-connections/evidence")
            );
        }
        for (name, route, operation, input) in [
            ("WorkerWorkdirInspect", "inspect", "worker.list", inspect),
            (
                "WorkerWorkdirChange",
                "change",
                "worker.workdir_connections",
                mutation.clone(),
            ),
            (
                "WorkerWorkdirStatus",
                "status",
                "worker.workdir_connections",
                mutation,
            ),
        ] {
            let (meta, tool) = tools.iter().find(|(meta, _)| meta.name == name).unwrap();
            assert!(jsonschema::is_valid(&meta.input_schema, &input));
            let mut invalid_inputs = Vec::new();
            for target in [
                serde_json::json!({"kind":"sub_worker", "name":"child", "session_id":"session"}),
                serde_json::json!({"kind":"self"}),
                serde_json::json!({"runtime_id":"runtime-a", "worker_id":"worker-a", "subject_id":"claimed"}),
            ] {
                let mut invalid = input.clone();
                invalid["target"] = target;
                invalid_inputs.push(invalid);
            }
            let mut extra = input.clone();
            extra["scope"] = serde_json::json!([]);
            invalid_inputs.push(extra);
            if route != "inspect" {
                for required in ["operation_id", "expected_connection", "desired"] {
                    let mut missing = input.clone();
                    missing.as_object_mut().unwrap().remove(required);
                    invalid_inputs.push(missing);
                }
                let mut disconnect = input.clone();
                disconnect["expected_connection"] = serde_json::Value::Null;
                disconnect["desired"] = serde_json::Value::Null;
                assert!(jsonschema::is_valid(&meta.input_schema, &disconnect));
            }
            let before = client.requests.lock().unwrap().len();
            let before_checks = client.authorizations.lock().unwrap().len();
            for invalid in invalid_inputs {
                assert!(
                    !jsonschema::is_valid(&meta.input_schema, &invalid),
                    "{name}: {invalid}"
                );
                assert!(
                    tool.execute(&invalid.to_string(), ToolExecutionContext::direct())
                        .await
                        .is_err()
                );
            }
            assert_eq!(client.requests.lock().unwrap().len(), before);
            assert_eq!(client.authorizations.lock().unwrap().len(), before_checks);
            client
                .denied
                .store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(
                tool.execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err()
            );
            assert_eq!(client.requests.lock().unwrap().len(), before);
            client
                .denied
                .store(false, std::sync::atomic::Ordering::SeqCst);
            for call_id in ["first-call", "exact-replay-another-call"] {
                let output = tool
                    .execute(
                        &input.to_string(),
                        ToolExecutionContext::new(call_id, "batch", 0),
                    )
                    .await
                    .unwrap();
                let body: serde_json::Value =
                    serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
                if route != "inspect" {
                    assert_eq!(body["request"], input);
                    assert!(output.summary.contains("accepted; application unconfirmed"));
                    assert!(!output.summary.contains("completed"));
                }
            }
            {
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests.len(), before + 2);
                for request in &requests[before..] {
                    assert_eq!(request.method, crate::worker::WorkspaceRequestMethod::Post);
                    assert_eq!(
                        request.path,
                        format!(
                            "/api/w/workspace%2Ftest/worker-control/workdir-connections/{route}"
                        )
                    );
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(request.body.as_deref().unwrap())
                            .unwrap(),
                        input
                    );
                }
                assert_eq!(requests[before].body, requests[before + 1].body);
            }
            client
                .denied
                .store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(
                tool.execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err()
            );
            assert_eq!(client.requests.lock().unwrap().len(), before + 2);
            let checks = client.authorizations.lock().unwrap();
            for check in &checks[before_checks..] {
                assert_eq!(check.operation, operation);
                assert_eq!(
                    check.resource,
                    if route == "inspect" {
                        PermissionResource::Workspace {
                            workspace_id: "workspace/test".into(),
                        }
                    } else {
                        PermissionResource::WorkerOperation {
                            workspace_id: "workspace/test".into(),
                        }
                    }
                );
            }
        }
    }

    #[test]
    fn workdir_receipts_distinguish_application_settlement_failure_and_unknown() {
        for operation in [
            WorkerOperation::WorkdirChange,
            WorkerOperation::WorkdirStatus,
        ] {
            for (state, summary, cause) in [
                (
                    serde_json::json!({"state":"accepted"}),
                    "accepted; application unconfirmed",
                    None,
                ),
                (
                    serde_json::json!({"state":"settling", "connection":null}),
                    "application confirmed; reservation settlement unconfirmed",
                    None,
                ),
                (
                    serde_json::json!({"state":"applied", "connection":null}),
                    "historical application and reservation settlement confirmed",
                    None,
                ),
                (
                    serde_json::json!({"state":"failed", "reason":"stale_connection"}),
                    "",
                    Some(protocol::control_failure::RuntimeControlCause::ExecutionFailed),
                ),
                (
                    serde_json::json!({"state":"unknown", "reason":"response_lost"}),
                    "",
                    Some(protocol::control_failure::RuntimeControlCause::ResultUnavailable),
                ),
            ] {
                let receipt = serde_json::json!({
                    "workspace_id":"workspace/test",
                    "request":{
                        "operation_id":"original", "target":{"runtime_id":"r", "worker_id":"w"},
                        "alias":"source", "expected_connection":null, "desired":null,
                    },
                    "state":state,
                });
                let result = tool_output(
                    operation,
                    WorkspaceResponse {
                        content_type: None,
                        status: 200,
                        body: receipt.to_string(),
                    },
                );
                if let Some(cause) = cause {
                    let boundary = if state["state"] == "failed" {
                        tools::failure::ToolFailureBoundary::Execution
                    } else {
                        tools::failure::ToolFailureBoundary::Observation
                    };
                    assert_eq!(
                        assert_control_failure(result.unwrap_err(), boundary, cause),
                        receipt
                    );
                } else {
                    let output = result.unwrap();
                    assert!(output.summary.contains(summary));
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(
                            output.content.as_deref().unwrap()
                        )
                        .unwrap(),
                        receipt
                    );
                }
            }
        }
    }

    #[test]
    fn workdir_status_absent_record_is_not_mutation_success_or_failure() {
        let response = || WorkspaceResponse {
            content_type: None,
            status: 200,
            body: "null".into(),
        };
        let output = tool_output(WorkerOperation::WorkdirStatus, response()).unwrap();
        assert!(
            output
                .summary
                .contains("no matching legacy operation record")
        );
        assert!(
            output
                .summary
                .contains("WorkerWorkdirInspect for current state")
        );
        assert_eq!(output.content.as_deref(), Some("null"));
        for operation in [
            WorkerOperation::WorkdirChange,
            WorkerOperation::WorkdirInspect,
        ] {
            assert_control_failure(
                tool_output(operation, response()).unwrap_err(),
                tools::failure::ToolFailureBoundary::Observation,
                protocol::control_failure::RuntimeControlCause::InvalidResponse,
            );
        }
    }

    #[tokio::test]
    async fn subworker_only_service_cannot_manage_runtime_workdirs() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let control = WorkspaceWorkerControlService {
            workspace_id: "workspace/test".into(),
            client: client.clone(),
            registry: None,
            runtime_worker_control: false,
        };
        let target = server_api::worker_workdirs::ManagedWorkerWorkdirTarget {
            runtime_id: "runtime-a".into(),
            worker_id: "worker-a".into(),
        };
        assert!(
            control
                .inspect_workdir(ManagedWorkerWorkdirInspectRequest {
                    target: target.clone(),
                    alias: "source".into(),
                })
                .await
                .is_err()
        );
        let mutation = ManagedWorkerWorkdirMutationRequest {
            operation_id: "intent".into(),
            target,
            alias: "source".into(),
            expected_connection: None,
            desired: None,
        };
        assert!(control.change_workdir(mutation.clone()).await.is_err());
        assert!(control.workdir_status(mutation).await.is_err());
        assert!(client.requests.lock().unwrap().is_empty());
        assert!(client.authorizations.lock().unwrap().is_empty());
    }

    #[test]
    fn canonical_worker_tool_family_uses_one_target_based_namespace() {
        assert_eq!(
            WorkerOperation::ALL.map(WorkerOperation::tool_name),
            [
                "WorkerList",
                "WorkerDetails",
                "WorkerWorkdirInspect",
                "WorkerWorkdirChange",
                "WorkerWorkdirStatus",
                "WorkerSpawn",
                "WorkerSendInput",
                "WorkerNotify",
                "WorkerCancel",
                "WorkerCancelOutcome",
                "WorkerStop",
                "WorkerRestore",
                "WorkerRemove",
            ]
        );
    }

    #[tokio::test]
    async fn ordinary_spawn_requires_stable_id_and_forwards_policy_without_ticket_or_workdir() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Spawn,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        };
        let mut input = serde_json::json!({"runtime_id":"runtime-1", "profile":"builtin:coder", "authorization":{"kind":"policy", "policy_id":"policy-1", "policy_authorization_key":"auth-key"}});
        assert!(
            tool.execute(&input.to_string(), ToolExecutionContext::direct())
                .await
                .is_err()
        );
        assert!(client.requests.lock().unwrap().is_empty());
        input["operation_id"] = serde_json::json!("ordinary-intent-1");
        for call_id in ["call-1", "retry-another-call"] {
            tool.execute(
                &input.to_string(),
                ToolExecutionContext::new(call_id, "batch", 0),
            )
            .await
            .unwrap();
        }
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, requests[1].body);
        let body: serde_json::Value =
            serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["control_operation_id"], "ordinary-intent-1");
        assert_eq!(body["authorization"]["policy_id"], "policy-1");
        assert_eq!(
            body["authorization"]["policy_authorization_key"],
            "auth-key"
        );
        assert!(body["authorization"].get("policy_revision").is_none());
        assert!(
            body.get("execution_grant")
                .is_none_or(serde_json::Value::is_null)
        );
        assert_eq!(body["workdir_attachments"], serde_json::json!([]));
        assert!(body.get("ticket_assignment").is_none());
    }

    #[tokio::test]
    async fn worker_spawn_defaults_authorization_and_preserves_explicit_selections() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Spawn,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        };
        for authorization in [
            None,
            Some(serde_json::json!({"kind":"assignment", "assignment":null})),
            Some(serde_json::json!({"kind":"assignment", "assignment":{
                "grants":[], "exclusions":[], "revoked":false
            }})),
            Some(serde_json::json!({"kind":"assignment", "assignment":{
                "grants":[{"kind":"set", "value":"conversation"}],
                "exclusions":[], "revoked":true
            }})),
            Some(
                serde_json::json!({"kind":"policy", "policy_id":"coder", "policy_authorization_key":"auth-key"}),
            ),
        ] {
            let mut input = serde_json::json!({
                "runtime_id":"runtime-1", "operation_id":"spawn-selection",
                "profile":"builtin:coder"
            });
            if let Some(authorization) = &authorization {
                input["authorization"] = authorization.clone();
            }
            tool.execute(&input.to_string(), ToolExecutionContext::direct())
                .await
                .unwrap();
            let requests = client.requests.lock().unwrap();
            let body: serde_json::Value =
                serde_json::from_str(requests.last().unwrap().body.as_deref().unwrap()).unwrap();
            assert_eq!(
                body["authorization"],
                authorization
                    .unwrap_or_else(|| serde_json::json!({"kind":"assignment", "assignment":null}))
            );
        }
    }

    #[test]
    fn lifecycle_spawn_rejects_missing_or_blank_id_before_backend() {
        for operation_id in [
            None,
            Some("".into()),
            Some(" ".into()),
            Some("bad\nidentity".into()),
        ] {
            let result = workspace_worker_create_request(WorkerLifecycleSpawnRequest {
                runtime_id: "runtime-1".into(),
                workdir_attachments: Vec::new(),
                profile: "builtin:coder".into(),
                singleton_key: None,
                operation_id,
                authorization: Default::default(),
                feature_connections: Default::default(),
                display_name: "Worker".into(),
                initial_submit: Vec::new(),
            });
            assert!(result.unwrap_err().to_string().contains("operation_id"));
        }
    }

    #[tokio::test]
    async fn worker_spawn_rejects_invalid_selection_legacy_grants_and_noncanonical_profiles() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Spawn,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        };
        let valid = serde_json::json!({
            "runtime_id":"runtime-1", "operation_id":"spawn-policy-test",
            "profile":"builtin:coder"
        });
        for field in ["profile"] {
            for value in [None, Some(serde_json::Value::Null)] {
                let mut input = valid.clone();
                input.as_object_mut().unwrap().remove(field);
                if let Some(value) = value {
                    input[field] = value;
                }
                assert!(
                    tool.execute(&input.to_string(), ToolExecutionContext::direct())
                        .await
                        .is_err()
                );
            }
        }
        for authorization in [
            serde_json::Value::Null,
            serde_json::json!({"kind":"human", "assignment":null}),
            serde_json::json!({"kind":"policy", "policy_id":"coder"}),
            serde_json::json!({"kind":"policy", "policy_authorization_key":"auth-key"}),
            serde_json::json!({"kind":"policy", "policy_id":"", "policy_authorization_key":"auth-key"}),
            serde_json::json!({"kind":"policy", "policy_id":"coder", "policy_revision":1}),
            serde_json::json!({"kind":"policy", "policy_id":"coder", "policy_authorization_key":"auth-key", "policy_revision":1}),
            serde_json::json!({"kind":"policy", "policy_id":"coder", "policy_authorization_key":1}),
            serde_json::json!({"kind":"policy", "policy_id":"coder", "policy_authorization_key":""}),
            serde_json::json!({"kind":"policy", "policy_id":"coder", "policy_authorization_key":"é".repeat(257)}),
            serde_json::json!({"kind":"policy", "policy_id":"coder", "policy_authorization_key":"bad\u{85}key"}),
            serde_json::json!({"kind":"assignment", "policy_id":"coder"}),
        ] {
            let mut input = valid.clone();
            input["authorization"] = authorization;
            assert!(
                tool.execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err()
            );
        }
        for (field, value) in [
            ("policy_id", serde_json::json!("coder")),
            ("policy_revision", serde_json::json!(1)),
            ("profile", serde_json::json!("default")),
            ("profile", serde_json::json!("coder")),
            ("profile", serde_json::json!("path:coder.toml")),
            ("profile", serde_json::json!("user:coder")),
            (
                "execution_grant",
                serde_json::json!({"permissions":[], "redelegation":[]}),
            ),
            ("redelegation", serde_json::json!([])),
        ] {
            let mut input = valid.clone();
            input[field] = value;
            assert!(
                tool.execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err()
            );
        }
        assert!(client.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn worker_spawn_schema_exposes_normal_typed_segment_variants() {
        let schema = serde_json::to_value(schemars::schema_for!(WorkerSpawnInput)).unwrap();
        let text = serde_json::to_string(&schema).unwrap();
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("operation_id"))
        );
        assert!(!text.contains("execution_grant"));
        assert!(!text.contains("redelegation"));
        for field in ["profile"] {
            assert!(
                schema["required"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(field))
            );
        }
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("authorization"))
        );
        assert!(schema["properties"].get("authorization").is_some());
        assert!(schema["properties"].get("feature_connections").is_none());
        assert!(schema["properties"].get("policy_id").is_none());
        assert!(schema["properties"].get("policy_revision").is_none());
        assert!(text.contains("policy_authorization_key"));
        assert!(!text.contains("policy_revision"));
        let mut input = serde_json::json!({
            "runtime_id":"runtime-1", "operation_id":"schema-test", "profile":"builtin:coder",
            "authorization":{"kind":"policy", "policy_id":"coder", "policy_authorization_key":"auth-key"}
        });
        assert!(jsonschema::is_valid(&schema, &input));
        for key in [
            serde_json::json!(1),
            serde_json::json!(""),
            serde_json::json!("x".repeat(513)),
        ] {
            input["authorization"]["policy_authorization_key"] = key;
            assert!(!jsonschema::is_valid(&schema, &input));
        }
        assert!(text.contains("initial_submit"));
        assert!(!text.contains("ticket_id"));
        assert!(text.contains("selector"));
        assert!(text.contains("flow"));
        assert!(!text.contains("initial_text"));
    }

    #[test]
    fn worker_lifecycle_spawn_request_preserves_canonical_attachment_collection() {
        let request = workspace_worker_create_request(WorkerLifecycleSpawnRequest {
            runtime_id: "runtime-1".to_string(),
            workdir_attachments: vec![
                WorkerLifecycleWorkdirAttachment {
                    alias: "checkout".to_string(),
                    working_directory_id: "wd-1".to_string(),
                    relative_cwd: Some("repo".to_string()),
                },
                WorkerLifecycleWorkdirAttachment {
                    alias: "docs".to_string(),
                    working_directory_id: "wd-2".to_string(),
                    relative_cwd: None,
                },
            ],
            profile: "builtin:coder".to_string(),
            singleton_key: Some("subjektiv:subject-1".to_string()),
            operation_id: Some("ordinary-spawn-intent-1".into()),
            authorization: Default::default(),
            feature_connections: Default::default(),
            display_name: "Coder".to_string(),
            initial_submit: vec![
                Segment::Flow {
                    selector: "builtin:coder-review".to_string(),
                },
                Segment::text("Implement the Ticket"),
            ],
        })
        .unwrap();
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["runtime_id"], "runtime-1");
        assert_eq!(value["workdir_attachments"].as_array().unwrap().len(), 2);
        assert_eq!(value["workdir_attachments"][0]["alias"], "checkout");
        assert_eq!(
            value["workdir_attachments"][0]["working_directory_id"],
            "wd-1"
        );
        assert_eq!(value["workdir_attachments"][0]["relative_cwd"], "repo");
        assert_eq!(value["workdir_attachments"][1]["alias"], "docs");
        assert_eq!(
            value["workdir_attachments"][1]["working_directory_id"],
            "wd-2"
        );
        assert_eq!(
            value["workdir_attachments"][1]["relative_cwd"],
            serde_json::Value::Null
        );
        assert!(value.get("working_directory").is_none());
        assert!(value.get("cwd").is_none());
        assert!(value.get("runtime_url").is_none());
        assert_eq!(value["initial_submit"][0]["kind"], "flow");
        assert_eq!(
            value["initial_submit"][0]["selector"],
            "builtin:coder-review"
        );
        assert_eq!(value["initial_submit"][1]["kind"], "text");
        assert!(value.get("initial_text").is_none());
    }

    #[test]
    fn worker_lifecycle_spawn_without_resources_has_no_ticket_contract() {
        let request = workspace_worker_create_request(WorkerLifecycleSpawnRequest {
            runtime_id: "runtime-1".to_string(),
            workdir_attachments: Vec::new(),
            profile: "project:ticket-worker".to_string(),
            singleton_key: None,
            operation_id: Some("spawn-ticket-worker:T-719:call-1".to_string()),
            authorization: Default::default(),
            feature_connections: Default::default(),
            display_name: "Worker · T-719".to_string(),
            initial_submit: vec![Segment::text("Investigate Ticket T-719.")],
        })
        .unwrap();
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["workdir_attachments"], serde_json::json!([]));
        assert_eq!(value["profile"], "project:ticket-worker");
        assert!(value.get("ticket_assignment").is_none());
        assert_eq!(
            value["control_operation_id"],
            "spawn-ticket-worker:T-719:call-1"
        );
        assert_eq!(
            value["initial_submit"],
            serde_json::json!([
                {"kind": "text", "content": "Investigate Ticket T-719."}
            ])
        );
    }

    #[tokio::test]
    async fn worker_message_and_cancel_use_permission_fenced_control_routes() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        for (operation, args, expected_suffix, expected_kind) in [
            (
                WorkerOperation::SendInput,
                serde_json::json!({
                    "target": {
                        "kind": "runtime_worker",
                        "runtime_id": "runtime-1",
                        "worker_id": "worker-7",
                    },
                    "content": "continue",
                }),
                "/input",
                Some("user"),
            ),
            (
                WorkerOperation::Notify,
                serde_json::json!({
                    "target": {
                        "kind": "runtime_worker",
                        "runtime_id": "runtime-1",
                        "worker_id": "worker-7",
                    },
                    "content": "review ready",
                }),
                "/input",
                Some("notify"),
            ),
            (
                WorkerOperation::Cancel,
                serde_json::json!({
                    "target": {
                        "kind": "runtime_worker",
                        "runtime_id": "runtime-1",
                        "worker_id": "worker-7",
                    },
                    "request_id": "caller-cancel-1",
                    "expected_observation_token": "exact-observed-token",
                    "reason": "superseded",
                }),
                "/cancel",
                None,
            ),
        ] {
            let output = WorkspaceWorkerTool {
                operation,
                control: test_control(client.clone()),
                runtime_worker_control: true,
            }
            .execute(
                &args.to_string(),
                ToolExecutionContext::new("call-control", "batch-control", 0),
            )
            .await
            .unwrap();
            if expected_kind.is_some() {
                let receipt: server_api::RuntimeWorkerInputResult =
                    serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
                assert_eq!(receipt.state, server_api::WorkerOperationState::Accepted);
                assert_eq!(
                    receipt.disposition,
                    server_api::WorkerInputDisposition::Accepted
                );
                assert!(
                    output
                        .summary
                        .contains("model processing and work completion are unconfirmed")
                );
            } else {
                let receipt: server_api::WorkerCancelResult =
                    serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
                assert_eq!(receipt.request_id, "caller-cancel-1");
                assert!(matches!(
                    receipt.outcome,
                    server_api::WorkerCancelOutcome::Accepted { command: Some(_) }
                ));
                assert!(output.summary.contains("admission accepted"));
                assert!(output.summary.contains("actual turn termination"));
                assert!(output.summary.contains("WorkerCancelOutcome"));
                assert!(output.summary.contains("/cancel/outcome"));
            }
            let check = client
                .authorizations
                .lock()
                .unwrap()
                .last()
                .cloned()
                .unwrap();
            assert_eq!(
                check.operation,
                match operation {
                    WorkerOperation::SendInput => "worker.send_input",
                    WorkerOperation::Notify => "worker.messaging",
                    WorkerOperation::Cancel => "worker.cancel",
                    _ => unreachable!(),
                }
            );
            assert_eq!(
                check.resource,
                PermissionResource::WorkerOperation {
                    workspace_id: "workspace/test".into(),
                }
            );
            let request = client.requests.lock().unwrap().last().cloned().unwrap();
            assert!(request.path.ends_with(expected_suffix));
            assert!(request.path.contains("/worker-control/workers/"));
            if let Some(expected_kind) = expected_kind {
                let body: serde_json::Value =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                assert_eq!(body["kind"], expected_kind);
            }
        }
    }

    #[tokio::test]
    async fn cancel_tool_keeps_exact_lookup_input_and_unknown_receipt_without_retry() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let args = serde_json::json!({
            "target":{"kind":"runtime_worker","runtime_id":"runtime-1","worker_id":"worker-7"},
            "request_id":" exact-cancel ", "expected_observation_token":" exact-token ", "reason":"cancel run"
        });
        for (index, operation) in [WorkerOperation::Cancel, WorkerOperation::CancelOutcome]
            .into_iter()
            .enumerate()
        {
            let receipt = serde_json::json!({
                "request_id":" exact-cancel ", "replayed":index == 1,
                "outcome":{"state":"unconfirmed", "cause":"command_acknowledgement_timed_out",
                    "stage":"command_observation", "command":{"kind":"unconfirmed", "command":"cancel",
                    "command_id":41, "delivery":"enqueued", "reason":"timed_out"}}
            });
            *client.cancel_response.lock().unwrap() = Some(WorkspaceResponse {
                status: 200,
                content_type: None,
                body: receipt.to_string(),
            });
            let error = WorkspaceWorkerTool {
                operation,
                control: test_control(client.clone()),
                runtime_worker_control: true,
            }
            .execute(&args.to_string(), ToolExecutionContext::direct())
            .await
            .unwrap_err();
            let ToolError::ExecutionFailure(output) = error else {
                panic!("typed failure evidence lost: {error:?}")
            };
            assert!(output.summary.contains("WorkerCancelOutcome"));
            assert!(output.summary.contains("Do not create a fresh Cancel"));
            let content = output.content.as_deref().unwrap();
            assert!(content.contains("command_acknowledgement_timed_out"));
            assert!(content.contains("command_observation"));
            assert!(content.contains(" exact-cancel "));
            assert!(content.contains("41"));
            assert_eq!(client.requests.lock().unwrap().len(), index + 1);
        }
        let requests = client.requests.lock().unwrap();
        assert!(requests[0].path.ends_with("/cancel"));
        assert!(requests[1].path.ends_with("/cancel/outcome"));
        assert_eq!(requests[0].body, requests[1].body);
    }

    #[tokio::test]
    async fn cancel_tool_keeps_observed_ack_when_final_recording_failed() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        *client.cancel_response.lock().unwrap() = Some(WorkspaceResponse {
            status: 200, content_type: None,
            body: serde_json::json!({
                "request_id":"cancel-recording-failed", "replayed":false, "recording_failure":"persistence_failed",
                "outcome":{"state":"accepted", "command":{"kind":"acknowledged", "acknowledgement":{
                    "command":"cancel", "command_id":42, "disposition":"accepted", "state":protocol::WorkerStateSnapshot::initial()
                }}}
            }).to_string(),
        });
        let error = WorkspaceWorkerTool {
            operation: WorkerOperation::Cancel,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        }
        .execute(
            &serde_json::json!({
                "target":{"kind":"runtime_worker","runtime_id":"runtime-1","worker_id":"worker-7"},
                "request_id":"cancel-recording-failed", "expected_observation_token":"observed"
            })
            .to_string(),
            ToolExecutionContext::direct(),
        )
        .await
        .unwrap_err();
        let ToolError::ExecutionFailure(output) = error else {
            panic!("typed result lost: {error:?}")
        };
        assert!(output.summary.contains("not a saved receipt"));
        let body: serde_json::Value =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(body["result"]["outcome"]["state"], "accepted");
        assert_eq!(
            body["result"]["outcome"]["command"]["acknowledgement"]["command_id"],
            42
        );
        assert_eq!(body["result"]["recording_failure"], "persistence_failed");
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cancel_tool_rejects_control_reason_before_dispatch() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        for operation in [WorkerOperation::Cancel, WorkerOperation::CancelOutcome] {
            let error = WorkspaceWorkerTool { operation, control:test_control(client.clone()), runtime_worker_control:true }
                .execute(&serde_json::json!({
                    "target":{"kind":"runtime_worker","runtime_id":"runtime-1","worker_id":"worker-7"},
                    "request_id":"cancel", "expected_observation_token":"token", "reason":"unicode\u{85}control"
                }).to_string(), ToolExecutionContext::direct()).await.unwrap_err();
            assert!(matches!(error, ToolError::InvalidArgument(_)));
        }
        assert!(client.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn submission_preserves_explicit_flow_and_never_converts_notify_or_subworker() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let segments = serde_json::json!([
            {"kind":"flow","selector":"builtin:coder-review"},
            {"kind":"text","content":"Implement the requested Ticket"}
        ]);
        let args = serde_json::json!({
            "target":{"kind":"runtime_worker","runtime_id":"runtime-1","worker_id":"worker-7"},
            "content":"Implement the requested Ticket", "segments":segments
        });
        WorkspaceWorkerTool {
            operation: WorkerOperation::SendInput,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        }
        .execute(&args.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
        let body: serde_json::Value =
            serde_json::from_str(client.requests.lock().unwrap()[0].body.as_deref().unwrap())
                .unwrap();
        assert_eq!(body["segments"], segments);
        assert_eq!(body["kind"], "user");
        assert_eq!(
            client
                .authorizations
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .operation,
            "worker.send_input"
        );
        assert!(
            WorkspaceWorkerTool {
                operation: WorkerOperation::Notify,
                control: test_control(client.clone()),
                runtime_worker_control: true
            }
            .execute(&args.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
        );
        let mut sub = args;
        sub["target"] = serde_json::json!({"kind":"sub_worker","name":"reviewer","session_id":"review-session"});
        assert!(
            WorkspaceWorkerTool {
                operation: WorkerOperation::SendInput,
                control: test_control(client.clone()),
                runtime_worker_control: true
            }
            .execute(&sub.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
        );
        assert_eq!(client.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn worker_remove_binds_receipts_before_disclosing_them() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Remove,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        };
        let id = protocol::WorkerId::now_v7().to_string();
        let other = protocol::WorkerId::now_v7().to_string();
        for state in [None, Some("waiting"), Some("held")] {
            for (requested, runtime, worker, valid) in [
                (&id[..], "other", &id, false),
                (&id[..], "r", &other, false),
                ("W-7", "r", &id, true),
                ("W-7", "other", &id, false),
                (&id[..], "r", &id, true),
            ] {
                let mut body = serde_json::json!({"removed":state.is_none(),"runtime_id":runtime,"worker_id":worker,"operation_id":"private-canary"});
                if let Some(state) = state {
                    body["state"] = state.into();
                    body["phase"] = "input_handoff".into();
                }
                *client.removal_response.lock().unwrap() = Some(WorkspaceResponse {
                    status: if state.is_some() { 202 } else { 200 },
                    content_type: None,
                    body: body.to_string(),
                });
                let input = serde_json::json!({"target":{"kind":"runtime_worker","runtime_id":"r","worker_id":requested},"reason":"retire"});
                let result = tool
                    .execute(&input.to_string(), ToolExecutionContext::direct())
                    .await;
                if valid {
                    result.unwrap();
                    continue;
                }
                let ToolError::ExecutionFailure(out) = result.unwrap_err() else {
                    panic!("structured failure")
                };
                assert!(!format!("{out:?}").contains("private-canary"));
                let report: serde_json::Value =
                    serde_json::from_str(out.content.as_deref().unwrap()).unwrap();
                assert_eq!(report["failure"]["reason"], "invalid_response");
                assert_eq!(report["boundary"], "observation");
            }
        }
    }

    #[tokio::test]
    async fn workdir_evidence_failed_reads_preserve_prior_results_without_disclosing_targets() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::WorkdirStatus,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        };
        for (field, expected) in [
            ("change_operation_id", "application and reservation release"),
            ("removal_operation_id", "removal plan, recorded conflict"),
        ] {
            let input = serde_json::json!({"target":{"runtime_id":"r","worker_id":"worker-a"},(field):"private-canary"});
            let p = server_api::control_failure::control_problem(
                protocol::control_failure::RuntimeControlCause::WorkerMissing,
            )
            .unwrap();
            for (response, reason) in [
                (
                    Some(Ok(WorkspaceResponse {
                        status: p.status,
                        content_type: Some(p.content_type.into()),
                        body: String::from_utf8(p.body.to_vec()).unwrap(),
                    })),
                    "result_unavailable",
                ),
                (
                    Some(Err(WorkspaceClientError::Request("private-canary".into()))),
                    "result_unavailable",
                ),
                (
                    Some(Ok(WorkspaceResponse {
                        status: 200,
                        content_type: None,
                        body: "private-canary".into(),
                    })),
                    "invalid_response",
                ),
                (None, "authorization_failed"),
            ] {
                client
                    .denied
                    .store(response.is_none(), std::sync::atomic::Ordering::SeqCst);
                *client.evidence_response.lock().unwrap() = response;
                let ToolError::ExecutionFailure(out) = tool
                    .execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .unwrap_err()
                else {
                    panic!("structured failure")
                };
                assert!(out.summary.contains(expected));
                assert!(out.summary.contains("previously confirmed"));
                assert!(out.summary.contains("Do not resend"));
                assert!(!format!("{out:?}").contains("private-canary"));
                let report: serde_json::Value =
                    serde_json::from_str(out.content.as_deref().unwrap()).unwrap();
                assert_eq!(report["failure"]["reason"], reason);
                assert_eq!(report["boundary"], "observation");
            }
        }
    }

    #[tokio::test]
    async fn worker_remove_forwards_only_target_and_bounded_reason() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Remove,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        };
        tool.execute(
            &serde_json::json!({
                "target": {
                    "kind": "runtime_worker",
                    "runtime_id": "runtime-1",
                    "worker_id": "worker-7",
                },
                "reason": "  retire completed Worker  "
            })
            .to_string(),
            ToolExecutionContext::new("call-remove", "batch-remove", 0),
        )
        .await
        .unwrap();
        assert_eq!(
            client.removals.lock().unwrap().as_slice(),
            [(
                "runtime-1".to_string(),
                "worker-7".to_string(),
                "retire completed Worker".to_string(),
            )]
        );

        let schema = serde_json::to_value(schemars::schema_for!(WorkerRemoveInput))
            .unwrap()
            .to_string();
        for field in ["runtime_id", "worker_id", "reason"] {
            assert!(schema.contains(field));
        }
        for forbidden in ["proof", "actor", "workspace_id", "policy", "plan", "stage"] {
            assert!(!schema.contains(forbidden), "schema leaked {forbidden}");
        }
    }

    #[tokio::test]
    async fn worker_remove_rejects_empty_oversized_and_unknown_authority_input() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let tool = WorkspaceWorkerTool {
            operation: WorkerOperation::Remove,
            control: test_control(client.clone()),
            runtime_worker_control: true,
        };
        for reason in ["   ".to_string(), "x".repeat(513)] {
            let _error = tool
                .execute(
                    &serde_json::json!({
                        "target": {
                            "kind": "runtime_worker",
                            "runtime_id": "runtime-1",
                            "worker_id": "worker-7",
                        },
                        "reason": reason,
                    })
                    .to_string(),
                    ToolExecutionContext::new("call-invalid", "batch-remove", 0),
                )
                .await
                .unwrap_err();
        }
        // Unknown authority fields must be rejected individually, before mutation.
        for (field, value) in [
            ("unexpected_state_guard", "caller-controlled"),
            ("source_proof", "caller-controlled"),
        ] {
            let mut input = serde_json::json!({
                "target": {
                    "kind": "runtime_worker",
                    "runtime_id": "runtime-1",
                    "worker_id": "worker-7",
                },
                "reason": "retire",
            });
            input[field] = serde_json::json!(value);
            let _error = tool
                .execute(
                    &input.to_string(),
                    ToolExecutionContext::new("call-spoof", "batch-remove", 0),
                )
                .await
                .unwrap_err();
        }
        assert!(client.removals.lock().unwrap().is_empty());
    }

    #[test]
    fn subworker_stop_output_is_compact_and_keeps_typed_evidence() {
        let summary = SubWorkerStopSummary {
            session_id: "session-1".to_string(),
            display_name: "research".to_string(),
            outcome: crate::spawn::registry::SubWorkerFinalOutcome::Done,
            elapsed_ms: 78_000,
            tool_counts: vec![
                crate::spawn::registry::SubWorkerToolCount {
                    name: "Read".to_string(),
                    count: 26,
                },
                crate::spawn::registry::SubWorkerToolCount {
                    name: "Grep".to_string(),
                    count: 5,
                },
            ],
            change_stat: Some(crate::spawn::registry::SubWorkerChangeStat {
                added: 215,
                deleted: 148,
                source: "tracked_write_edit_tools".to_string(),
            }),
        };
        let response = WorkspaceResponse {
            content_type: None,
            status: 200,
            body: serde_json::to_string(&summary).unwrap(),
        };

        let output = tool_output(WorkerOperation::Stop, response).unwrap();

        assert_eq!(
            output.summary,
            "WorkerStop - done\n  26 Read, 5 Grep\n  +215/-148 Changes · 1m 18s"
        );
        assert_eq!(
            serde_json::from_str::<SubWorkerStopSummary>(output.content.as_deref().unwrap())
                .unwrap(),
            summary
        );
    }

    #[test]
    fn worker_inputs_reject_paths_and_parent_traversal() {
        assert!(authority_id("https://runtime.example", "runtime_id").is_err());
        assert!(authority_id("runtime/id", "runtime_id").is_err());
        assert!(validate_relative_cwd("../repo").is_err());
        assert!(validate_relative_cwd("/repo").is_err());
        assert_eq!(validate_relative_cwd("repo/src").unwrap(), "repo/src");
    }
    // Connection: production control/lifecycle services and WorkspaceClient authorization
    // transport; only the Host verdict and downstream Backend are fixture boundaries.
    #[tokio::test]
    async fn every_runtime_control_effect_rechecks_host_before_backend_dispatch() {
        async fn call(
            control: &dyn WorkerControlService,
            op: &str,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            let subject = WorkerControlSubject::RuntimeWorker {
                runtime_id: "target-runtime".into(),
                worker_id: "target-worker".into(),
            };
            match op {
                "worker.list" => control.list_workers().await,
                "worker.send_input" | "worker.messaging" => {
                    control
                        .send_input(
                            subject,
                            "input".into(),
                            if op == "worker.messaging" {
                                WorkerControlInputKind::Notify
                            } else {
                                WorkerControlInputKind::User
                            },
                            None,
                            None,
                        )
                        .await
                }
                "worker.cancel" => {
                    control
                        .cancel_worker(
                            "target-runtime".into(),
                            "target-worker".into(),
                            server_api::WorkerCancelRequest {
                                request_id: "cancel-intent".into(),
                                expected_observation_token: "observed".into(),
                                reason: None,
                            },
                            false,
                        )
                        .await
                }
                "worker.stop" => {
                    control
                        .stop_worker(subject, WorkerControlStopKind::Stop, None)
                        .await
                }
                "worker.restore" => {
                    control
                        .restore_worker(
                            "target-runtime".into(),
                            "target-worker".into(),
                            server_api::WorkerRestoreRequest {
                                request_id: "restore-intent".into(),
                                expected_observation_token: "observed".into(),
                            },
                        )
                        .await
                }
                "worker.remove" => control.remove_runtime_worker(
                    "target-runtime",
                    "target-worker",
                    "requested removal",
                ),
                "worker.observe" => {
                    control
                        .ensure_permission(
                            &WorkerObservationSubjectRef::RuntimeWorker {
                                runtime_id: "runtime-a".into(),
                                worker_id: "worker-a".into(),
                            },
                            "observe",
                        )
                        .await?;
                    Ok(WorkspaceResponse {
                        content_type: None,
                        status: 200,
                        body: "{}".into(),
                    })
                }
                "worker.create" => {
                    control
                        .spawn_worker(WorkerLifecycleSpawnRequest {
                            runtime_id: "target-runtime".into(),
                            workdir_attachments: vec![],
                            profile: "builtin:coder".into(),
                            singleton_key: None,
                            operation_id: Some("spawn-intent".into()),
                            authorization: Default::default(),
                            feature_connections: Default::default(),
                            display_name: "child".into(),
                            initial_submit: vec![Segment::text("work")],
                        })
                        .await
                }
                _ => unreachable!(),
            }
        }
        for op in [
            "worker.list",
            "worker.send_input",
            "worker.messaging",
            "worker.cancel",
            "worker.stop",
            "worker.restore",
            "worker.remove",
            "worker.observe",
            "worker.create",
        ] {
            let client = Arc::new(RecordingWorkspaceClient::default());
            let control = test_control(client.clone());
            client
                .denied
                .store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(call(control.as_ref(), op).await.is_err(), "{op}");
            assert!(client.requests.lock().unwrap().is_empty(), "{op}");
            assert!(client.removals.lock().unwrap().is_empty(), "{op}");
            client
                .denied
                .store(false, std::sync::atomic::Ordering::SeqCst);
            assert!(
                call(control.as_ref(), op).await.unwrap().is_success(),
                "{op}"
            );
            let effects =
                client.requests.lock().unwrap().len() + client.removals.lock().unwrap().len();
            assert_eq!(effects, 1, "{op}");
            client
                .denied
                .store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(call(control.as_ref(), op).await.is_err(), "{op}");
            assert_eq!(
                client.requests.lock().unwrap().len() + client.removals.lock().unwrap().len(),
                effects,
                "{op}"
            );
            let checks = client.authorizations.lock().unwrap();
            assert_eq!(checks.len(), 3, "{op}");
            for check in checks.iter() {
                assert_eq!(check.operation, op);
                assert_eq!(
                    check.resource,
                    if matches!(op, "worker.list" | "worker.create") {
                        PermissionResource::Workspace {
                            workspace_id: "workspace/test".into(),
                        }
                    } else {
                        PermissionResource::WorkerOperation {
                            workspace_id: "workspace/test".into(),
                        }
                    }
                );
            }
        }
    }
    // Connection: published Tool registration and dispatch, production typed control
    // service and authorization transport; the Host and Backend are fixture boundaries.
    #[tokio::test]
    async fn published_runtime_tools_reject_missing_operation_grant_without_backend_effects() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        let mut pending_tools = Vec::new();
        let mut hooks = crate::HookRegistryBuilder::default();
        let report = crate::feature::FeatureRegistryBuilder::new()
            .with_module(manage_worker_feature(client.clone(), None, true))
            .install_into_pending(&mut pending_tools, &mut hooks);
        assert!(report.reports[0].installed);
        let tools: Vec<_> = pending_tools
            .into_iter()
            .map(|definition| definition())
            .collect();
        client
            .denied
            .store(true, std::sync::atomic::Ordering::SeqCst);
        for (tool_name, operation, fields) in [
            (
                "WorkerSendInput",
                "worker.send_input",
                serde_json::json!({"content":"continue"}),
            ),
            (
                "WorkerNotify",
                "worker.messaging",
                serde_json::json!({"content":"result ready"}),
            ),
            (
                "WorkerCancel",
                "worker.cancel",
                serde_json::json!({"reason":"cancel", "request_id":"cancel-original", "expected_observation_token":"observed"}),
            ),
            (
                "WorkerCancelOutcome",
                "worker.observe",
                serde_json::json!({"reason":"cancel", "request_id":"cancel-original", "expected_observation_token":"observed"}),
            ),
            (
                "WorkerStop",
                "worker.stop",
                serde_json::json!({"reason":"stop"}),
            ),
            (
                "WorkerRestore",
                "worker.restore",
                serde_json::json!({"expected_observation_token":"observed"}),
            ),
            (
                "WorkerRemove",
                "worker.remove",
                serde_json::json!({"reason":"retire"}),
            ),
        ] {
            let (_, tool) = tools
                .iter()
                .find(|(meta, _)| meta.name == tool_name)
                .unwrap();
            for worker_id in ["worker-a", "worker-b"] {
                let mut input = fields.clone();
                input["target"] = serde_json::json!({
                    "kind":"runtime_worker", "runtime_id":"runtime-a", "worker_id":worker_id,
                });
                let error = tool
                    .execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .unwrap_err();
                // The Host response owns the typed denial; its prose is not a classifier.
                let result = assert_control_failure(
                    error,
                    tools::failure::ToolFailureBoundary::Observation,
                    protocol::control_failure::RuntimeControlCause::AuthorizationFailed,
                );
                assert!(result.is_null());
                let checks = client.authorizations.lock().unwrap();
                let check = checks.last().unwrap();
                assert_eq!(check.operation, operation);
                assert_eq!(
                    check.resource,
                    PermissionResource::WorkerOperation {
                        workspace_id: "workspace/test".into(),
                    }
                );
                assert!(client.requests.lock().unwrap().is_empty(), "{tool_name}");
                assert!(client.removals.lock().unwrap().is_empty(), "{tool_name}");
            }
        }
        assert_eq!(client.authorizations.lock().unwrap().len(), 14);
    }

    #[tokio::test]
    async fn internal_control_and_capture_reject_stale_targets_after_name_reuse() {
        use crate::feature::builtin::worker_observation::{
            CompositeWorkerObservationProvider, SpawnedSubWorkerObservationProvider,
            WorkspaceClientWorkerObservationProvider,
        };
        use crate::feature::contracts::WorkerObservationProvider;
        use crate::internal_worker::{InternalWorkerVisibility, test_internal_worker_session};
        use crate::spawn::registry::InternalSpawnedWorkerRecord;
        use workdir::*;

        let root = tempfile::tempdir().unwrap();
        let scope = manifest::Scope::writable(root.path()).unwrap();
        let registry = SpawnedWorkerRegistry::new_internal(
            "parent".into(),
            manifest::SharedScope::new(scope.clone()),
        );
        let other = SpawnedWorkerRegistry::new_internal(
            "other".into(),
            manifest::SharedScope::new(scope.clone()),
        );
        let source = WorkdirToolBroker::new(Arc::new(LocalWorkdirSession::new(
            scope,
            root.path().into(),
        )));
        let lease = source
            .scope(WorkdirToolScope {
                rules: vec![WorkdirToolScopeRule {
                    target: WorkdirPath::root(),
                    permission: WorkdirToolScopePermission::Read,
                    recursive: true,
                    symlink_policy: Default::default(),
                }],
                cwd: WorkdirPath::root(),
                command: false,
            })
            .await
            .unwrap();
        let (session, _events) =
            test_internal_worker_session(InternalWorkerVisibility::ParentClient);
        let session_id = session.session_id_string();
        registry
            .reserve_internal_name("child".into())
            .unwrap()
            .commit(InternalSpawnedWorkerRecord::new(
                "child".into(),
                Vec::new(),
                Arc::new(
                    WorkdirScopeLeaseSet::from_single(
                        WorkdirAttachmentAlias::new("workdir").unwrap(),
                        lease,
                    )
                    .unwrap(),
                ),
                Vec::new(),
                session,
                other.clone(),
                None,
            ))
            .await
            .unwrap();
        let client = Arc::new(RecordingWorkspaceClient::default());
        client
            .denied
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let control = WorkspaceWorkerControlService {
            client: client.clone(),
            workspace_id: "workspace/test".into(),
            registry: Some(registry.clone()),
            runtime_worker_control: false,
        };
        let subject = WorkerObservationSubjectRef::SubWorker {
            name: "child".into(),
            session_id: session_id.clone(),
        };
        for permission in ["send_input", "stop", "observe"] {
            control
                .ensure_permission(&subject, permission)
                .await
                .unwrap();
        }
        assert!(control.ensure_permission(&subject, "remove").await.is_err());
        // Observation-only fixture has no Controller: the production send branch
        // must preserve the caller ID when converting its retained Stopped error.
        let error = control
            .send_input(
                WorkerControlSubject::SubWorker {
                    name: "child".into(),
                    session_id: session_id.clone(),
                },
                "must not run".into(),
                WorkerControlInputKind::User,
                None,
                Some("retained-stopped-intent".into()),
            )
            .await
            .unwrap_err();
        let result = assert_control_failure(
            control_tool_error(error),
            tools::failure::ToolFailureBoundary::Execution,
            protocol::control_failure::RuntimeControlCause::ExecutionUnavailable,
        );
        assert_eq!(result["submission_request_id"], "retained-stopped-intent");
        assert_eq!(result["disposition"], "stopped");
        let foreign = WorkspaceWorkerControlService {
            client: client.clone(),
            workspace_id: "workspace/test".into(),
            registry: Some(other),
            runtime_worker_control: false,
        };
        assert!(
            foreign
                .ensure_permission(&subject, "observe")
                .await
                .is_err()
        );
        let listed = control.list_workers().await.unwrap();
        let output = tool_output(WorkerOperation::List, listed).unwrap();
        let listed: serde_json::Value =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(
            listed["items"][0]["target"],
            serde_json::json!({"kind":"sub_worker", "name":"child", "session_id":session_id})
        );
        assert!(listed["items"][0].get("subject").is_none());
        // Even a Server provider placed first must not receive a child selector.
        let provider = CompositeWorkerObservationProvider::new(vec![
            Arc::new(WorkspaceClientWorkerObservationProvider::new(
                client.clone(),
            )),
            Arc::new(SpawnedSubWorkerObservationProvider::new(registry.clone())),
        ]);
        provider.capture_worker_session(&subject).await.unwrap();
        control
            .stop_worker(
                WorkerControlSubject::SubWorker {
                    name: "child".into(),
                    session_id: session_id.clone(),
                },
                WorkerControlStopKind::Stop,
                None,
            )
            .await
            .unwrap();
        assert!(
            control
                .ensure_permission(&subject, "observe")
                .await
                .is_err()
        );
        assert!(provider.capture_worker_session(&subject).await.is_err());

        let replacement_lease = source
            .scope(WorkdirToolScope {
                rules: vec![WorkdirToolScopeRule {
                    target: WorkdirPath::root(),
                    permission: WorkdirToolScopePermission::Read,
                    recursive: true,
                    symlink_policy: Default::default(),
                }],
                cwd: WorkdirPath::root(),
                command: false,
            })
            .await
            .unwrap();
        let (replacement, _replacement_events) =
            test_internal_worker_session(InternalWorkerVisibility::ParentClient);
        let replacement_id = replacement.session_id_string();
        assert_ne!(session_id, replacement_id);
        registry
            .reserve_internal_name("child".into())
            .unwrap()
            .commit(InternalSpawnedWorkerRecord::new(
                "child".into(),
                Vec::new(),
                Arc::new(
                    WorkdirScopeLeaseSet::from_single(
                        WorkdirAttachmentAlias::new("workdir").unwrap(),
                        replacement_lease,
                    )
                    .unwrap(),
                ),
                Vec::new(),
                replacement,
                SpawnedWorkerRegistry::new_for_internal_services(),
                None,
            ))
            .await
            .unwrap();
        for permission in ["send_input", "stop", "observe"] {
            assert!(
                control
                    .ensure_permission(&subject, permission)
                    .await
                    .is_err()
            );
        }
        let stale_control = WorkerControlSubject::SubWorker {
            name: "child".into(),
            session_id: session_id.clone(),
        };
        let error = control
            .send_input(
                stale_control.clone(),
                "must not reach replacement".into(),
                WorkerControlInputKind::User,
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unknown Worker or permission not granted")
        );
        assert!(
            control
                .stop_worker(stale_control, WorkerControlStopKind::Stop, None)
                .await
                .is_err()
        );
        assert!(matches!(
            provider.capture_worker_session(&subject).await,
            Err(crate::feature::contracts::WorkerObservationError::NotFound)
        ));
        assert_eq!(
            registry
                .get_internal("child")
                .unwrap()
                .session
                .session_id_string(),
            replacement_id
        );
        let fresh = WorkerObservationSubjectRef::SubWorker {
            name: "child".into(),
            session_id: replacement_id.clone(),
        };
        control.ensure_permission(&fresh, "observe").await.unwrap();
        let fresh_capture = provider.capture_worker_session(&fresh).await.unwrap();
        assert_eq!(
            fresh_capture.segment_id,
            format!("subworker:{replacement_id}")
        );
        let listed = control.list_workers().await.unwrap();
        let output = tool_output(WorkerOperation::List, listed).unwrap();
        let listed: serde_json::Value =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(
            listed["items"][0]["target"],
            serde_json::json!({"kind":"sub_worker", "name":"child", "session_id":replacement_id})
        );
        let summary = control
            .stop_worker(
                WorkerControlSubject::SubWorker {
                    name: "child".into(),
                    session_id: replacement_id.clone(),
                },
                WorkerControlStopKind::Stop,
                None,
            )
            .await
            .unwrap();
        let summary: SubWorkerStopSummary = serde_json::from_str(&summary.body).unwrap();
        assert_eq!(summary.session_id, replacement_id);
        assert!(registry.get_internal("child").is_none());
        assert!(client.bound_authorizations.lock().unwrap().is_empty());
        assert!(client.authorizations.lock().unwrap().is_empty());
        assert!(client.requests.lock().unwrap().is_empty());
        source.tool_session().close().await.unwrap();
    }

    #[tokio::test]
    async fn internal_control_rejects_unknown_children_without_server_authorization() {
        let client = Arc::new(RecordingWorkspaceClient::default());
        client
            .denied
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let control = WorkspaceWorkerControlService {
            client: client.clone(),
            workspace_id: "workspace/test".into(),
            registry: None,
            runtime_worker_control: false,
        };
        assert!(control.known_subworkers().unwrap().is_empty());
        for permission in ["send_input", "stop", "observe", "remove"] {
            assert!(
                control
                    .ensure_permission(
                        &WorkerObservationSubjectRef::SubWorker {
                            name: "child".into(),
                            session_id: "missing-session".into(),
                        },
                        permission,
                    )
                    .await
                    .is_err()
            );
        }
        assert!(client.bound_authorizations.lock().unwrap().is_empty());
        assert!(client.authorizations.lock().unwrap().is_empty());
        assert!(client.requests.lock().unwrap().is_empty());
    }
}
