//! Read local self history or committed Sessions of Host-authorized Workers.
//!
//! Self capture is a narrow Host-bound reader, not a Worker-control grant or a
//! Workspace fallback. Remote captures retain their operation and target checks.
//!
//! The Host injects [`WorkerObservationProvider`]; model input never constructs grants, URLs,
//! session handles, or provider clients. List returns only currently authorized subjects, and every
//! capture reauthorizes. Missing and unauthorized subjects return the same NotFound, preventing
//! distinction. Runtime peers and parent-owned SubWorkers are separate tagged subjects.
//!
//! Each exploration operation recaptures its target to reflect newly committed entries. Shared
//! Session capture owns exploration projections and reference semantics. This Feature does not
//! enable fixed-snapshot session-explore or Memory extraction; observation grants no Worker control,
//! Ticket mutation, or approval capability. SubWorker completion notifications contain no transcript;
//! they prompt inspection rather than substitute for reading the committed Session.

use std::{cell::OnceCell, sync::Arc};

pub(crate) mod self_session;
use crate::worker::WorkspaceClientError;
use self_session::SelfSessionReader;
use workdir::diagnostic::OperationRef;

#[cfg(test)]
use agen::Item;
use agen::tool::{Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolMeta, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::feature::contracts::{
    WORKER_CONTROL_SERVICE_ID, WORKER_CONTROL_SERVICE_VERSION, WorkerControlService,
    WorkerObservationError, WorkerObservationProvider, WorkerObservationSubject,
    WorkerObservationSubjectRef, WorkerSessionCapture,
};
use crate::feature::{
    FeatureDescriptor, FeatureInstallContext, FeatureInstallError, FeatureInstructionContribution,
    FeatureInstructionDeclaration, FeatureInstructionId, FeatureModule, ServiceId,
    ServiceRequirement, ServiceVersionReq, ToolContribution, ToolDeclaration,
};
use crate::session_capture::{
    ReadDetail, ReadOptions, ReadSelector, ReferenceKind, SearchOptions, SessionCapture,
    SessionEntryRef, ToolPart,
};
use crate::spawn::registry::SpawnedWorkerRegistry;

const MAX_SUBJECTS: usize = 100;
const DEFAULT_PAGE_LIMIT: usize = 20;
const MAX_PAGE_LIMIT: usize = 100;
const MAX_READ_BYTES: usize = 16 * 1024;
const OBSERVATION_INSTRUCTION_ID: &str = "worker-observation.policy";
const OBSERVATION_PROMPT_REF: &str = "common.worker_observation";

tokio::task_local! {
    static OBSERVATION_DIAGNOSTIC: ObservationDiagnostic;
}

#[derive(Default)]
struct ObservationDiagnostic {
    logical_call_id: Option<String>,
    reference: OnceCell<String>,
}

impl ObservationDiagnostic {
    fn failure_ref(&self) -> &str {
        self.reference.get_or_init(|| {
            // The Host supplies the public ToolCall entry ID. Never echo the
            // provider call ID, a target identifier, or an upstream request ref.
            if let Some(id) = &self.logical_call_id
                && let Ok(uuid) = uuid::Uuid::parse_str(id)
                && uuid.get_version_num() == 7
                && uuid.get_variant() == uuid::Variant::RFC4122
                && uuid
                    .hyphenated()
                    .encode_lower(&mut uuid::Uuid::encode_buffer())
                    == id.as_str()
            {
                return id.clone();
            }
            OperationRef::fresh().to_string()
        })
    }
}

// Correlate the public opaque reference with closed operational fields only.
// Neither provider strings nor subject identifiers belong in this event.
pub(super) fn authorization_failure(stage: &'static str, error: &WorkspaceClientError) {
    let mut request_ref = None;
    let mut status = None;
    let reason = match error {
        WorkspaceClientError::AuthorizationFailed(diagnostic) => {
            request_ref = diagnostic.request_ref;
            // Both Runtime authorization adapters report local request timeouts
            // as OutcomeUnknown. This says nothing about target membership.
            if diagnostic.reason == workdir::authorization::HostAuthorizationReason::OutcomeUnknown
            {
                "timeout_outcome_unknown"
            } else {
                diagnostic.reason.as_str()
            }
        }
        WorkspaceClientError::AuthorizationRejected { status: code } => {
            status = Some(*code);
            match code {
                401 | 403 | 404 => "inaccessible",
                408 | 504 => "timeout",
                500..=599 => "dependency_failure",
                _ => "rejected",
            }
        }
        WorkspaceClientError::Unavailable(_) => "unavailable",
        _ => "request_failed",
    };
    let log = |reference: Option<&str>| {
        tracing::warn!(
            event = "worker_observation_authorization_failed",
            observation_ref = reference,
            stage,
            reason,
            status,
            ?request_ref,
            "Worker observation not authorized"
        );
    };
    // Direct provider checks have no public Tool result to correlate. Keep the
    // stage and any existing upstream request ref without issuing a new ID.
    if OBSERVATION_DIAGNOSTIC
        .try_with(|diagnostic| log(Some(diagnostic.failure_ref())))
        .is_err()
    {
        log(None);
    }
}

fn hidden_authorization(
    stage: &'static str,
    error: WorkspaceClientError,
) -> WorkerObservationError {
    authorization_failure(stage, &error);
    WorkerObservationError::NotFound
}

fn observation_instruction() -> FeatureInstructionDeclaration {
    FeatureInstructionDeclaration::new(
        FeatureInstructionId::builtin(OBSERVATION_INSTRUCTION_ID),
        OBSERVATION_PROMPT_REF,
        "Worker session observation authority and privacy policy",
    )
    .expect("static worker-observation instruction declaration is valid")
}

#[derive(Debug, Deserialize)]
struct WorkspaceWorkerObservationListResponse {
    sessions: Vec<WorkerObservationSubject>,
}

#[derive(Debug, Deserialize)]
struct WorkspaceWorkerObservationCaptureResponse {
    segment_id: String,
    session: protocol::SessionSnapshot,
}

pub struct WorkspaceClientWorkerObservationProvider {
    client: Arc<dyn crate::worker::WorkspaceClient>,
}

impl WorkspaceClientWorkerObservationProvider {
    pub fn new(client: Arc<dyn crate::worker::WorkspaceClient>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl WorkerObservationProvider for WorkspaceClientWorkerObservationProvider {
    async fn list_worker_sessions(
        &self,
    ) -> Result<Vec<WorkerObservationSubject>, WorkerObservationError> {
        let workspace_id = self.client.workspace_id().ok_or_else(|| {
            hidden_authorization(
                "workspace_binding",
                WorkspaceClientError::Unavailable("missing workspace".into()),
            )
        })?;
        self.client
            .authorize_operation(
                "worker.observe.list",
                &server_api::authorization::PermissionResource::Workspace {
                    workspace_id: workspace_id.into(),
                },
            )
            .map_err(|error| hidden_authorization("list_operation", error))?;
        let response = self
            .client
            .execute_server_operation(
                crate::worker::WorkspaceServerOperation::WorkerObservationSessions,
            )
            .map_err(workspace_client_error)?;
        let body = workspace_response_body(response)?;
        serde_json::from_str::<WorkspaceWorkerObservationListResponse>(&body)
            .map(|response| response.sessions)
            .map_err(|error| WorkerObservationError::Unavailable(error.to_string()))
    }

    async fn capture_worker_session(
        &self,
        subject: &WorkerObservationSubjectRef,
    ) -> Result<WorkerSessionCapture, WorkerObservationError> {
        let request = match subject {
            WorkerObservationSubjectRef::RuntimeWorker {
                runtime_id,
                worker_id,
            } => server_api::WorkerObservationSubjectRef::RuntimeWorker {
                runtime_id: runtime_id.clone(),
                worker_id: worker_id.clone(),
            },
            // Internal captures belong to the parent registry provider, never
            // to the Workspace transport (including when that transport fails).
            WorkerObservationSubjectRef::SubWorker { .. } => {
                return Err(WorkerObservationError::UnsupportedSubject);
            }
        };
        let workspace_id = self.client.workspace_id().ok_or_else(|| {
            hidden_authorization(
                "workspace_binding",
                WorkspaceClientError::Unavailable("missing workspace".into()),
            )
        })?;
        self.client
            .authorize_operation(
                "worker.observe",
                &server_api::authorization::PermissionResource::WorkerOperation {
                    workspace_id: workspace_id.into(),
                },
            )
            .map_err(|error| hidden_authorization("capture_operation", error))?;
        let response = self
            .client
            .execute_server_operation(
                crate::worker::WorkspaceServerOperation::WorkerObservationCapture(request),
            )
            .map_err(workspace_client_error)?;
        let body = workspace_response_body(response)?;
        let response = serde_json::from_str::<WorkspaceWorkerObservationCaptureResponse>(&body)
            .map_err(|error| WorkerObservationError::Unavailable(error.to_string()))?;
        Ok(WorkerSessionCapture {
            segment_id: response.segment_id,
            session: response.session,
        })
    }
}

fn workspace_response_body(
    response: crate::worker::WorkspaceResponse,
) -> Result<String, WorkerObservationError> {
    match response.status {
        200..=299 => Ok(response.body),
        401 | 403 | 404 => Err(hidden_authorization(
            "workspace_response",
            WorkspaceClientError::AuthorizationRejected {
                status: response.status,
            },
        )),
        status => Err(WorkerObservationError::Unavailable(format!(
            "Workspace observation request failed with status {status}: {}",
            response.body
        ))),
    }
}

fn workspace_client_error(error: crate::worker::WorkspaceClientError) -> WorkerObservationError {
    WorkerObservationError::Unavailable(error.to_string())
}

#[derive(Clone)]
struct ControlAuthorizedObservationProvider {
    control: Arc<dyn WorkerControlService>,
    inner: Arc<dyn WorkerObservationProvider>,
}

#[async_trait]
impl WorkerObservationProvider for ControlAuthorizedObservationProvider {
    async fn list_worker_sessions(
        &self,
    ) -> Result<Vec<WorkerObservationSubject>, WorkerObservationError> {
        let candidates = self.inner.list_worker_sessions().await?;
        let mut granted = Vec::new();
        for candidate in candidates {
            if self
                .control
                .ensure_permission(&candidate.subject, "observe")
                .await
                .is_ok()
            {
                granted.push(candidate);
            }
        }
        Ok(granted)
    }

    async fn capture_worker_session(
        &self,
        subject: &WorkerObservationSubjectRef,
    ) -> Result<WorkerSessionCapture, WorkerObservationError> {
        self.control
            .ensure_permission(subject, "observe")
            .await
            .map_err(|_| WorkerObservationError::NotFound)?;
        self.inner.capture_worker_session(subject).await
    }
}

pub struct WorkerObservationFeature {
    provider: Arc<dyn WorkerObservationProvider>,
    self_reader: Option<SelfSessionReader>,
    remote_enabled: bool,
}

impl WorkerObservationFeature {
    pub fn new(provider: Arc<dyn WorkerObservationProvider>) -> Self {
        Self {
            provider,
            self_reader: None,
            remote_enabled: true,
        }
    }

    pub(crate) fn local(reader: SelfSessionReader) -> Self {
        Self {
            provider: Arc::new(CompositeWorkerObservationProvider::new(Vec::new())),
            self_reader: Some(reader),
            remote_enabled: false,
        }
    }

    pub(crate) fn with_self_reader(mut self, reader: SelfSessionReader) -> Self {
        self.self_reader = Some(reader);
        self
    }
}

impl FeatureModule for WorkerObservationFeature {
    fn descriptor(&self) -> FeatureDescriptor {
        let descriptor = FeatureDescriptor::builtin("worker-observation", "Worker Observation")
            .with_description(
                "Read-only exploration of explicitly granted active Worker sessions.",
            )
            .with_instruction(observation_instruction())
            .with_tool(ToolDeclaration::new(
                "ViewSessionOverview",
                "Show a sparse overview of the latest committed capture for one granted Worker session.",
            ))
            .with_tool(ToolDeclaration::new(
                "SearchSessionEntries",
                "Search or compactly list a bounded range in one granted Worker session.",
            ))
            .with_tool(ToolDeclaration::new(
                "ReadSessionEntry",
                "Read one committed entry from one granted Worker session by SessionEntryRef.",
            ));
        if self.remote_enabled {
            descriptor.with_service_requirement(
                ServiceRequirement::required(
                    ServiceId::builtin(WORKER_CONTROL_SERVICE_ID),
                    "Remote observation requires Worker control authority",
                )
                .with_version(ServiceVersionReq::exact(WORKER_CONTROL_SERVICE_VERSION)),
            )
        } else {
            descriptor
        }
    }

    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        context
            .instructions()
            .register(FeatureInstructionContribution::new(
                observation_instruction(),
            ))?;
        let provider: Arc<dyn WorkerObservationProvider> = if self.remote_enabled {
            let control =
                context
                    .services()
                    .require::<dyn WorkerControlService>(&ServiceId::builtin(
                        WORKER_CONTROL_SERVICE_ID,
                    ))?;
            Arc::new(ControlAuthorizedObservationProvider {
                control,
                inner: self.provider.clone(),
            })
        } else {
            self.provider.clone()
        };
        context.tools().register(ToolContribution::new(
            "ViewSessionOverview",
            overview_definition(provider.clone(), self.self_reader.clone()),
        ))?;
        context.tools().register(ToolContribution::new(
            "SearchSessionEntries",
            search_definition(provider.clone(), self.self_reader.clone()),
        ))?;
        context.tools().register(ToolContribution::new(
            "ReadSessionEntry",
            read_definition(provider, self.self_reader.clone()),
        ))?;
        Ok(())
    }
}

pub struct CompositeWorkerObservationProvider {
    providers: Vec<Arc<dyn WorkerObservationProvider>>,
}

impl CompositeWorkerObservationProvider {
    pub fn new(providers: Vec<Arc<dyn WorkerObservationProvider>>) -> Self {
        Self { providers }
    }
}

#[async_trait]
impl WorkerObservationProvider for CompositeWorkerObservationProvider {
    async fn list_worker_sessions(
        &self,
    ) -> Result<Vec<WorkerObservationSubject>, WorkerObservationError> {
        let mut seen = std::collections::HashSet::new();
        let mut subjects = Vec::new();
        for provider in &self.providers {
            // A failed check cannot be replaced by another provider's list.
            let provider_subjects = provider.list_worker_sessions().await?;
            for subject in provider_subjects {
                if seen.insert(subject.subject.clone()) {
                    subjects.push(subject);
                    if subjects.len() == MAX_SUBJECTS {
                        return Ok(subjects);
                    }
                }
            }
        }
        Ok(subjects)
    }

    async fn capture_worker_session(
        &self,
        subject: &WorkerObservationSubjectRef,
    ) -> Result<WorkerSessionCapture, WorkerObservationError> {
        for provider in &self.providers {
            match provider.capture_worker_session(subject).await {
                Ok(capture) => return Ok(capture),
                Err(WorkerObservationError::UnsupportedSubject) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(WorkerObservationError::NotFound)
    }
}

pub(crate) struct SpawnedSubWorkerObservationProvider {
    registry: Arc<SpawnedWorkerRegistry>,
}

impl SpawnedSubWorkerObservationProvider {
    pub(crate) fn new(registry: Arc<SpawnedWorkerRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl WorkerObservationProvider for SpawnedSubWorkerObservationProvider {
    async fn list_worker_sessions(
        &self,
    ) -> Result<Vec<WorkerObservationSubject>, WorkerObservationError> {
        let subjects = self
            .registry
            .list_observable_internal()
            .into_iter()
            .filter(|record| {
                record.session.visibility()
                    == crate::internal_worker::InternalWorkerVisibility::ParentClient
            })
            .take(MAX_SUBJECTS)
            .map(|record| WorkerObservationSubject {
                subject: WorkerObservationSubjectRef::SubWorker {
                    name: record.worker_name.clone(),
                    session_id: record.session.session_id_string(),
                },
                display_name: record.worker_name,
                relation: "subworker".to_string(),
                status: format!("{:?}", record.session.status()).to_lowercase(),
            })
            .collect();
        Ok(subjects)
    }

    async fn capture_worker_session(
        &self,
        subject: &WorkerObservationSubjectRef,
    ) -> Result<WorkerSessionCapture, WorkerObservationError> {
        let WorkerObservationSubjectRef::SubWorker { name, session_id } = subject else {
            return Err(WorkerObservationError::UnsupportedSubject);
        };
        let record = self
            .registry
            .get_internal_observation(name, session_id)
            .filter(|record| {
                record.session.visibility()
                    == crate::internal_worker::InternalWorkerVisibility::ParentClient
            })
            .ok_or(WorkerObservationError::NotFound)?;
        let entries = record.session.entries();
        Ok(WorkerSessionCapture {
            segment_id: format!("subworker:{session_id}"),
            session: session_store::public_snapshot::project_current_session_snapshot(&entries),
        })
    }
}

fn overview_definition(
    provider: Arc<dyn WorkerObservationProvider>,
    self_reader: Option<SelfSessionReader>,
) -> ToolDefinition {
    Arc::new(move || {
        let schema = serde_json::to_value(schemars::schema_for!(ViewSessionOverviewParams))
            .unwrap_or_else(|_| serde_json::json!({}));
        let meta = ToolMeta::new("ViewSessionOverview")
            .description("Show a sparse bounded index of your own saved Session (target kind self, when enabled) or a granted Worker Session.")
            .input_schema(schema);
        let tool: Arc<dyn Tool> = Arc::new(ViewSessionOverviewTool {
            provider: provider.clone(),
            self_reader: self_reader.clone(),
        });
        (meta, tool)
    })
}

fn search_definition(
    provider: Arc<dyn WorkerObservationProvider>,
    self_reader: Option<SelfSessionReader>,
) -> ToolDefinition {
    Arc::new(move || {
        let schema = serde_json::to_value(schemars::schema_for!(SearchSessionEntriesParams))
            .unwrap_or_else(|_| serde_json::json!({}));
        let meta = ToolMeta::new("SearchSessionEntries")
            .description("Search saved history in your own Session (target kind self, when enabled) or a granted Worker Session.")
            .input_schema(schema);
        let tool: Arc<dyn Tool> = Arc::new(SearchSessionEntriesTool {
            provider: provider.clone(),
            self_reader: self_reader.clone(),
        });
        (meta, tool)
    })
}

fn read_definition(
    provider: Arc<dyn WorkerObservationProvider>,
    self_reader: Option<SelfSessionReader>,
) -> ToolDefinition {
    Arc::new(move || {
        let schema = serde_json::to_value(schemars::schema_for!(ReadSessionEntryParams))
            .unwrap_or_else(|_| serde_json::json!({}));
        let meta = ToolMeta::new("ReadSessionEntry")
            .description("Read one saved entry by SessionEntryRef from your own Session (target kind self, when enabled) or a granted Worker Session. Returns a bounded compact or full public text projection, not the raw record. projection_byte_range is a half-open UTF-8 byte range excluding the inserted truncation marker; max_text_bytes includes that marker. A truncated projection has no continuation in this tool.")
            .input_schema(schema);
        let tool: Arc<dyn Tool> = Arc::new(ReadSessionEntryTool {
            provider: provider.clone(),
            self_reader: self_reader.clone(),
        });
        (meta, tool)
    })
}

// Self is a local read target only, never a Worker-control or Workspace target.
#[derive(Debug, serde::Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SessionReadTarget {
    #[serde(rename = "self")]
    CurrentSession {},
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
struct ViewSessionOverviewParams {
    target: SessionReadTarget,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchSessionEntriesParams {
    target: SessionReadTarget,
    #[serde(default)]
    query: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    tool_part: Option<String>,
    #[serde(default)]
    tool_name: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    through: Option<String>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadSessionEntryParams {
    target: SessionReadTarget,
    entry_ref: String,
    #[serde(default = "default_read_mode")]
    mode: String,
}

fn default_read_mode() -> String {
    "compact".to_string()
}

struct ViewSessionOverviewTool {
    provider: Arc<dyn WorkerObservationProvider>,
    self_reader: Option<SelfSessionReader>,
}

#[async_trait]
impl Tool for ViewSessionOverviewTool {
    async fn execute(
        &self,
        input_json: &str,
        context: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: ViewSessionOverviewParams = parse_input("ViewSessionOverview", input_json)?;
        let view = latest_view(
            &*self.provider,
            self.self_reader.as_ref(),
            &params.target,
            context.logical_call_id,
        )
        .await?;
        let limit = bounded_limit(params.limit);
        let entries = view
            .overview()
            .iter()
            .skip(params.offset)
            .take(limit)
            .map(|entry| {
                serde_json::json!({
                    "entry_ref": entry.id,
                    "origin": entry.origin,
                    "entry_range": entry.entry_range,
                    "kind": entry.kind.as_str(),
                    "label": entry.label,
                    "text": entry.text,
                    "intervening_entries": entry.intervening_entries,
                })
            })
            .collect::<Vec<_>>();
        let has_more = params.offset.saturating_add(entries.len()) < view.overview().len();
        json_output(
            format!(
                "Showing {} Worker session overview entrie(s).",
                entries.len()
            ),
            serde_json::json!({
                "target": params.target,
                "entries": entries,
                "next_offset": has_more.then_some(params.offset + entries.len()),
            }),
        )
    }
}

struct SearchSessionEntriesTool {
    provider: Arc<dyn WorkerObservationProvider>,
    self_reader: Option<SelfSessionReader>,
}

#[async_trait]
impl Tool for SearchSessionEntriesTool {
    async fn execute(
        &self,
        input_json: &str,
        context: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: SearchSessionEntriesParams = parse_input("SearchSessionEntries", input_json)?;
        let view = latest_view(
            &*self.provider,
            self.self_reader.as_ref(),
            &params.target,
            context.logical_call_id,
        )
        .await?;
        let from = params.from.as_deref().map(parse_entry_ref).transpose()?;
        let through = params.through.as_deref().map(parse_entry_ref).transpose()?;
        let entries = view
            .search_checked(&SearchOptions {
                query: params.query,
                kind: params.kind.as_deref().map(parse_kind).transpose()?,
                tool_part: params
                    .tool_part
                    .as_deref()
                    .map(parse_tool_part)
                    .transpose()?,
                tool_name: params.tool_name,
                limit: Some(bounded_limit(params.limit)),
                min_entry_index: None,
                from,
                through,
                offset: params.offset,
            })
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?
            .into_iter()
            .map(|entry| {
                serde_json::json!({
                    "entry_ref": entry.id,
                    "origin": entry.origin,
                    "entry_range": entry.entry_range,
                    "kind": entry.kind.as_str(),
                    "tool_part": entry.tool_part.map(|part| format!("{part:?}").to_lowercase()),
                    "tool_name": entry.tool_name,
                    "label": entry.label,
                    "text": entry.summary,
                    "text_kind": "preview",
                })
            })
            .collect::<Vec<_>>();
        json_output(
            format!("Found {} Worker session entrie(s).", entries.len()),
            serde_json::json!({ "target": params.target, "entries": entries }),
        )
    }
}

struct ReadSessionEntryTool {
    provider: Arc<dyn WorkerObservationProvider>,
    self_reader: Option<SelfSessionReader>,
}

#[async_trait]
impl Tool for ReadSessionEntryTool {
    async fn execute(
        &self,
        input_json: &str,
        context: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: ReadSessionEntryParams = parse_input("ReadSessionEntry", input_json)?;
        let entry_ref = parse_entry_ref(&params.entry_ref)?;
        let detail = match params.mode.as_str() {
            "compact" => ReadDetail::Compact,
            "full" => ReadDetail::Full,
            other => {
                return Err(ToolError::InvalidArgument(format!(
                    "invalid mode {other:?}; expected compact or full"
                )));
            }
        };
        let view = latest_view(
            &*self.provider,
            self.self_reader.as_ref(),
            &params.target,
            context.logical_call_id,
        )
        .await?;
        let read = view.read(
            ReadSelector::Id(entry_ref.as_str()),
            ReadOptions {
                include_tools: true,
                tool_part: ToolPart::Both,
                detail,
                max_items: 1,
                max_bytes: MAX_READ_BYTES,
            },
        );
        let entries = read
            .entries
            .into_iter()
            .map(|entry| {
                serde_json::json!({
                    "entry_ref": entry.id,
                    "origin": entry.origin,
                    "entry_range": entry.entry_range,
                    "kind": entry.kind.as_str(),
                    "tool_part": entry.tool_part.map(|part| format!("{part:?}").to_lowercase()),
                    "tool_name": entry.tool_name,
                    "label": entry.label,
                    "text": entry.text,
                    "projection_byte_range": [0, entry.projection_prefix_bytes],
                    "tool_body": entry.tool_body,
                })
            })
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return Err(ToolError::ExecutionFailed(
                "worker session was not found or is not accessible".to_string(),
            ));
        }
        json_output(
            format!("Read {} Worker session entry.", entries.len()),
            serde_json::json!({
                "target": params.target,
                "entries": entries,
                "mode": params.mode,
                "max_text_bytes": MAX_READ_BYTES,
                "truncated": read.truncated,
                "continuation": if read.truncated { "not_supported" } else { "not_needed_for_projection" },
            }),
        )
    }
}

async fn latest_view(
    provider: &dyn WorkerObservationProvider,
    self_reader: Option<&SelfSessionReader>,
    target: &SessionReadTarget,
    logical_call_id: Option<String>,
) -> Result<SessionCapture, ToolError> {
    let remote = match target {
        SessionReadTarget::CurrentSession {} => {
            return self_reader
                .ok_or_else(|| {
                    ToolError::ExecutionFailed("Self Session reading is disabled".into())
                })?
                .capture()
                .map_err(ToolError::ExecutionFailed);
        }
        SessionReadTarget::RuntimeWorker {
            runtime_id,
            worker_id,
        } => WorkerObservationSubjectRef::RuntimeWorker {
            runtime_id: runtime_id.clone(),
            worker_id: worker_id.clone(),
        },
        SessionReadTarget::SubWorker { name, session_id } => {
            WorkerObservationSubjectRef::SubWorker {
                name: name.clone(),
                session_id: session_id.clone(),
            }
        }
    };
    let diagnostic = ObservationDiagnostic {
        logical_call_id,
        ..Default::default()
    };
    let capture = OBSERVATION_DIAGNOSTIC
        .scope(diagnostic, async {
            provider
                .capture_worker_session(&remote)
                .await
                .map_err(|error| {
                    OBSERVATION_DIAGNOSTIC.with(|diagnostic| tool_error(error, diagnostic))
                })
        })
        .await?;
    // Observation providers expose a stable subject scope rather than a raw
    // Session handle. This scope is never used to select recording material.
    SessionCapture::from_session_snapshot(
        format!("observation:{}", capture.segment_id),
        capture.segment_id,
        capture.session,
    )
    .map_err(|error| {
        ToolError::ExecutionFailed(format!("capture observed Worker session: {error}"))
    })
}

fn parse_input<T: serde::de::DeserializeOwned>(
    tool_name: &str,
    input_json: &str,
) -> Result<T, ToolError> {
    serde_json::from_str(input_json)
        .map_err(|error| ToolError::InvalidArgument(format!("invalid {tool_name} input: {error}")))
}

fn parse_entry_ref(value: &str) -> Result<SessionEntryRef, ToolError> {
    SessionEntryRef::parse(value)
        .ok_or_else(|| ToolError::InvalidArgument(format!("invalid SessionEntryRef {value:?}")))
}

fn parse_kind(value: &str) -> Result<ReferenceKind, ToolError> {
    ReferenceKind::parse(value)
        .ok_or_else(|| ToolError::InvalidArgument(format!("invalid entry kind {value:?}")))
}

fn parse_tool_part(value: &str) -> Result<ToolPart, ToolError> {
    ToolPart::parse(value)
        .ok_or_else(|| ToolError::InvalidArgument(format!("invalid tool_part {value:?}")))
}

fn bounded_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT)
}

fn tool_error(error: WorkerObservationError, diagnostic: &ObservationDiagnostic) -> ToolError {
    match error {
        WorkerObservationError::NotFound | WorkerObservationError::UnsupportedSubject => {
            ToolError::ExecutionFailed(format!(
                "worker session was not found or is not accessible; this does not prove absence. Verify current authority and re-query the same target through the observation tool (reference: {})",
                diagnostic.failure_ref()
            ))
        }
        WorkerObservationError::Unavailable(message) => ToolError::ExecutionFailed(message),
    }
}

fn json_output(summary: String, value: serde_json::Value) -> Result<ToolOutput, ToolError> {
    let content = serde_json::to_string_pretty(&value)
        .map_err(|error| ToolError::ExecutionFailed(format!("serialize tool output: {error}")))?;
    Ok(ToolOutput {
        summary,
        content: Some(content),
        attachments: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use agen::Role;

    use crate::feature::{FeatureRegistryBuilder, HookRegistryBuilder};

    use super::*;

    struct FakeProvider {
        captures: Mutex<Vec<Item>>,
    }

    fn granted_subject() -> WorkerObservationSubjectRef {
        WorkerObservationSubjectRef::RuntimeWorker {
            runtime_id: "runtime-1".to_string(),
            worker_id: "granted".to_string(),
        }
    }

    #[async_trait]
    impl WorkerObservationProvider for FakeProvider {
        async fn list_worker_sessions(
            &self,
        ) -> Result<Vec<WorkerObservationSubject>, WorkerObservationError> {
            Ok(vec![WorkerObservationSubject {
                subject: granted_subject(),
                display_name: "Granted".to_string(),
                relation: "peer".to_string(),
                status: "idle".to_string(),
            }])
        }

        async fn capture_worker_session(
            &self,
            subject: &WorkerObservationSubjectRef,
        ) -> Result<WorkerSessionCapture, WorkerObservationError> {
            if subject != &granted_subject() {
                return Err(WorkerObservationError::NotFound);
            }
            let entries = self
                .captures
                .lock()
                .unwrap()
                .clone()
                .into_iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    let data = match item {
                        Item::Message { role, content, .. } => {
                            let role = match role {
                                Role::User => protocol::SessionMessageRole::User,
                                Role::Assistant => protocol::SessionMessageRole::Assistant,
                                Role::System => return None,
                            };
                            protocol::SessionSnapshotEntryData::Message {
                                role,
                                content: content
                                    .into_iter()
                                    .map(|part| match part {
                                        agen::ContentPart::Text { text } => {
                                            protocol::SessionContentPart::Text { text }
                                        }
                                        agen::ContentPart::Refusal { refusal } => {
                                            protocol::SessionContentPart::Refusal { refusal }
                                        }
                                    })
                                    .collect(),
                            }
                        }
                        _ => return None,
                    };
                    Some(protocol::SessionSnapshotEntry {
                        use_policy: None,
                        entry_id: format!("fake-{index:08}"),
                        timestamp: index as u64,
                        provenance: protocol::SessionEntryProvenance::LegacyUnknown,
                        derived_from: Vec::new(),
                        data,
                    })
                })
                .collect();
            Ok(WorkerSessionCapture {
                segment_id: "segment".to_string(),
                session: protocol::SessionSnapshot {
                    pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                    entries,
                },
            })
        }
    }

    // Integration through Tool execution, real saved log rereads, public projection and capture.
    // Only the Host observation provider/grant is substituted; no live Worker is started.
    struct SavedLogProvider {
        _directory: tempfile::TempDir,
        store: session_store::FsStore,
        session_id: session_store::SessionId,
        segment_id: session_store::SegmentId,
        readable: std::sync::atomic::AtomicBool,
    }

    impl SavedLogProvider {
        fn new() -> Self {
            Self::with_history(Vec::new())
        }

        fn with_history(history: Vec<session_store::LoggedHistoryEntry>) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let store = session_store::FsStore::new(directory.path()).unwrap();
            let (session_id, segment_id) = session_store::create_segment(
                &store,
                session_store::SegmentStartState {
                    system_prompt: Some("private system prompt"),
                    config: &Default::default(),
                    history,
                    user_segments: Vec::new(),
                },
            )
            .unwrap();
            Self {
                _directory: directory,
                store,
                session_id,
                segment_id,
                readable: std::sync::atomic::AtomicBool::new(true),
            }
        }

        fn save_error(&self, message: &str) -> String {
            use session_store::Store;
            session_store::save_run_errored(
                &self.store,
                self.session_id,
                self.segment_id,
                message.into(),
                false,
            )
            .unwrap();
            let log = self
                .store
                .read_all(self.session_id, self.segment_id)
                .unwrap();
            let session_store::LogEntry::RunErrored {
                entry_id: Some(id), ..
            } = log.last().unwrap()
            else {
                panic!("saved RunErrored must retain its entry identity");
            };
            format!("E{}", id.0)
        }
    }

    #[async_trait]
    impl WorkerObservationProvider for SavedLogProvider {
        async fn list_worker_sessions(
            &self,
        ) -> Result<Vec<WorkerObservationSubject>, WorkerObservationError> {
            Ok(Vec::new())
        }

        async fn capture_worker_session(
            &self,
            subject: &WorkerObservationSubjectRef,
        ) -> Result<WorkerSessionCapture, WorkerObservationError> {
            use session_store::Store;
            let child = WorkerObservationSubjectRef::SubWorker {
                name: "child".into(),
                session_id: self.session_id.to_string(),
            };
            if !self.readable.load(std::sync::atomic::Ordering::SeqCst)
                || (subject != &granted_subject() && subject != &child)
            {
                return Err(WorkerObservationError::NotFound);
            }
            let entries = self
                .store
                .read_all(self.session_id, self.segment_id)
                .unwrap();
            Ok(WorkerSessionCapture {
                segment_id: self.segment_id.to_string(),
                session: session_store::public_snapshot::project_current_session_snapshot(&entries),
            })
        }
    }

    async fn execute_json(tool: &Arc<dyn Tool>, input: serde_json::Value) -> serde_json::Value {
        let output = tool
            .execute(
                &input.to_string(),
                agen::tool::ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        serde_json::from_str(output.content.as_deref().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn saved_run_error_is_observable_through_worker_tools_with_stable_refs_and_bounded_reads()
    {
        let provider = Arc::new(SavedLogProvider::new());
        let message = "SSE error: overloaded_error: retry later";
        let entry_ref = provider.save_error(message);
        let overview = overview_definition(provider.clone(), None)().1;
        let search = search_definition(provider.clone(), None)().1;
        let read = read_definition(provider.clone(), None)().1;
        for target in [
            serde_json::json!({"kind":"runtime_worker", "runtime_id":"runtime-1", "worker_id":"granted"}),
            serde_json::json!({"kind":"sub_worker", "name":"child", "session_id":provider.session_id.to_string()}),
        ] {
            let output = execute_json(&overview, serde_json::json!({"target":target})).await;
            assert_eq!(output["entries"][0]["entry_ref"], entry_ref);
            assert_eq!(output["entries"][0]["kind"], "run_error");
            assert!(!output.to_string().contains("private system prompt"));
            let output = execute_json(&search, serde_json::json!({"target":target, "kind":"run_error", "query":"overloaded_error"})).await;
            assert_eq!(output["entries"].as_array().unwrap().len(), 1);
            assert_eq!(output["entries"][0]["entry_ref"], entry_ref);
            for mode in ["compact", "full"] {
                let output = execute_json(
                    &read,
                    serde_json::json!({"target":target, "entry_ref":entry_ref, "mode":mode}),
                )
                .await;
                assert_eq!(output["entries"][0]["kind"], "run_error");
                assert!(
                    output["entries"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains(message)
                );
                assert_eq!(output["truncated"], false);
            }
        }

        let target = serde_json::json!({"kind":"sub_worker", "name":"child", "session_id":provider.session_id.to_string()});
        let long_ref = provider.save_error(&format!("overload {}", "負荷".repeat(MAX_READ_BYTES)));
        let output = execute_json(
            &overview,
            serde_json::json!({"target":target, "offset":1, "limit":1}),
        )
        .await;
        assert_eq!(output["entries"][0]["entry_ref"], long_ref);
        assert!(
            output["entries"][0]["text"]
                .as_str()
                .unwrap()
                .chars()
                .count()
                < 260
        );
        let output = execute_json(&search, serde_json::json!({"target":target, "from":entry_ref, "through":long_ref, "kind":"run_error"})).await;
        assert_eq!(output["entries"].as_array().unwrap().len(), 2);
        assert_eq!(output["entries"][0]["entry_ref"], entry_ref);
        for mode in ["compact", "full"] {
            let output = execute_json(
                &read,
                serde_json::json!({"target":target, "entry_ref":long_ref, "mode":mode}),
            )
            .await;
            assert_eq!(output["truncated"], true);
            assert!(output["entries"][0]["text"].as_str().unwrap().len() <= MAX_READ_BYTES);
        }
        let output = execute_json(
            &read,
            serde_json::json!({"target":target, "entry_ref":entry_ref}),
        )
        .await;
        assert!(
            output["entries"][0]["text"]
                .as_str()
                .unwrap()
                .contains(message)
        );

        let stale_target = serde_json::json!({
            "kind":"sub_worker", "name":"child", "session_id":"replaced-session"
        });
        for (tool, input) in [
            (&overview, serde_json::json!({"target":stale_target})),
            (
                &search,
                serde_json::json!({"target":stale_target, "kind":"run_error"}),
            ),
            (
                &read,
                serde_json::json!({"target":stale_target, "entry_ref":entry_ref}),
            ),
        ] {
            let error = tool
                .execute(
                    &input.to_string(),
                    agen::tool::ToolExecutionContext::direct(),
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("not found or is not accessible"));
        }
        provider
            .readable
            .store(false, std::sync::atomic::Ordering::SeqCst);
        for (tool, input) in [
            (&overview, serde_json::json!({"target":target})),
            (
                &search,
                serde_json::json!({"target":target,"kind":"run_error"}),
            ),
            (
                &read,
                serde_json::json!({"target":target,"entry_ref":entry_ref}),
            ),
        ] {
            let error = tool
                .execute(
                    &input.to_string(),
                    agen::tool::ToolExecutionContext::direct(),
                )
                .await
                .unwrap_err();
            assert!(format!("{error:?}").contains("not found or is not accessible"));
            assert!(!format!("{error:?}").contains(message));
        }
    }

    #[tokio::test]
    async fn worker_entry_read_reports_only_the_utf8_prefix_of_the_selected_projection() {
        use session_store::{
            LoggedContentPart, LoggedHistoryEntry, LoggedItem, LoggedRole,
            LoggedSessionHistoryEntryId, LoggedSessionHistoryMetadata, LoggedSessionHistoryOrigin,
        };

        fn saved(id: &str, item: LoggedItem) -> LoggedHistoryEntry {
            LoggedHistoryEntry {
                item,
                metadata: LoggedSessionHistoryMetadata {
                    input_metadata: None,
                    entry_id: LoggedSessionHistoryEntryId(id.into()),
                    origin: LoggedSessionHistoryOrigin::LegacyUnknown,
                    derivation: None,
                },
            }
        }

        fn tool_result(content: Option<String>) -> LoggedItem {
            LoggedItem::ToolResult {
                call_id: "fixture-call".into(),
                summary: "合成結果".into(),
                content,
                attachments: Vec::new(),
                disposition: agen::tool::ToolResultDisposition::Success,
                is_error: false,
            }
        }

        let cases = [("below", 16383), ("exact", 16384), ("above", 16385)];
        let mut history = Vec::new();
        let mut projections = Vec::new();
        for (id, bytes) in cases {
            let header = format!("[E{id} Assistant] ");
            let body_bytes = bytes - header.len();
            let body = format!(
                "{}{}",
                "日".repeat(body_bytes / 3),
                "x".repeat(body_bytes % 3)
            );
            projections.push((id, format!("{header}{body}")));
            history.push(saved(
                id,
                LoggedItem::Message {
                    role: LoggedRole::Assistant,
                    content: vec![LoggedContentPart::Text { text: body }],
                },
            ));
        }
        let long_tool_body = "日本語".repeat(3000);
        history.extend([
            saved("tool-long", tool_result(Some(long_tool_body.clone()))),
            saved("tool-summary-only", tool_result(None)),
            saved("tool-empty", tool_result(Some(String::new()))),
            saved(
                "tool-existing-marker",
                tool_result(Some("合成… [truncated]".into())),
            ),
            saved(
                "hidden",
                LoggedItem::Message {
                    role: LoggedRole::System,
                    content: vec![LoggedContentPart::Text {
                        text: "private fixture".into(),
                    }],
                },
            ),
        ]);

        let provider = Arc::new(SavedLogProvider::with_history(history));
        let read = read_definition(provider.clone(), None)().1;
        let target = serde_json::json!({"kind":"runtime_worker", "runtime_id":"runtime-1", "worker_id":"granted"});
        let input = |id: &str, mode: &str| serde_json::json!({"target":target, "entry_ref":format!("E{id}"), "mode":mode});
        let assert_projection = |output: &serde_json::Value, expected: &str, mode: &str| {
            let clipped = expected.len() > 16384;
            let marker = "… [truncated]";
            let end = if clipped {
                expected.floor_char_boundary(16384 - marker.len())
            } else {
                expected.len()
            };
            assert_eq!(output["mode"], mode);
            assert_eq!(output["max_text_bytes"], 16384);
            assert_eq!(output["truncated"], clipped);
            assert_eq!(
                output["continuation"],
                if clipped {
                    "not_supported"
                } else {
                    "not_needed_for_projection"
                }
            );
            let entry = &output["entries"][0];
            assert_eq!(entry["projection_byte_range"], serde_json::json!([0, end]));
            let text = entry["text"].as_str().unwrap();
            assert!(text.len() <= 16384);
            assert_eq!(&text[..end], &expected[..end]);
            assert_eq!(&text[end..], if clipped { marker } else { "" });
        };

        for (id, expected) in projections {
            let output = execute_json(&read, input(id, "full")).await;
            assert_projection(&output, &expected, "full");
            assert!(output["entries"][0]["tool_body"].is_null());
        }
        let full_input = input("tool-long", "full");
        let full = execute_json(&read, full_input.clone()).await;
        assert_projection(
            &full,
            &format!("[Etool-long ToolOutput]\nsummary: 合成結果\ncontent: {long_tool_body}"),
            "full",
        );
        assert_eq!(full["entries"][0]["tool_body"], "selected");
        let compact = execute_json(&read, input("tool-long", "compact")).await;
        assert_projection(
            &compact,
            "[Etool-long ToolOutput]\nsummary: 合成結果\ncontent: (omitted)",
            "compact",
        );
        assert_eq!(compact["entries"][0]["tool_body"], "omitted_by_mode");

        for (id, body, state) in [
            ("tool-summary-only", "", "not_in_projection"),
            ("tool-empty", "", "selected"),
            ("tool-existing-marker", "合成… [truncated]", "selected"),
        ] {
            let output = execute_json(&read, input(id, "full")).await;
            assert_projection(
                &output,
                &format!("[E{id} ToolOutput]\nsummary: 合成結果\ncontent: {body}"),
                "full",
            );
            assert_eq!(output["entries"][0]["tool_body"], state);
        }

        provider.save_error("synthetic append");
        assert_eq!(execute_json(&read, full_input.clone()).await, full);
        for id in ["hidden", "unknown"] {
            let error = read
                .execute(
                    &input(id, "full").to_string(),
                    ToolExecutionContext::direct(),
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("not found or is not accessible"));
            assert!(!error.to_string().contains("private fixture"));
        }
        provider
            .readable
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let error = read
            .execute(&full_input.to_string(), ToolExecutionContext::direct())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not found or is not accessible"));
        assert!(!error.to_string().contains("合成結果"));
    }

    fn message(_id: &str, role: Role, content: &str) -> Item {
        match role {
            Role::User => Item::user_message(content),
            Role::Assistant => Item::assistant_message(content),
            Role::System => Item::system_message(content),
        }
    }

    #[test]
    fn subworker_session_read_inputs_require_session_identity() {
        fn check<I: for<'de> Deserialize<'de> + JsonSchema>(input: serde_json::Value) {
            let schema = serde_json::to_value(schemars::schema_for!(I)).unwrap();
            assert!(jsonschema::is_valid(&schema, &input));
            assert!(serde_json::from_value::<I>(input.clone()).is_ok());
            let mut missing = input.clone();
            missing["target"]
                .as_object_mut()
                .unwrap()
                .remove("session_id");
            let mut null = input;
            null["target"]["session_id"] = serde_json::Value::Null;
            for invalid in [missing, null] {
                assert!(!jsonschema::is_valid(&schema, &invalid));
                assert!(serde_json::from_value::<I>(invalid).is_err());
            }
        }
        let target = serde_json::json!({
            "kind":"sub_worker", "name":"child", "session_id":"child-session"
        });
        check::<ViewSessionOverviewParams>(serde_json::json!({"target":target}));
        check::<SearchSessionEntriesParams>(serde_json::json!({"target":target}));
        check::<ReadSessionEntryParams>(serde_json::json!({"target":target, "entry_ref":"Eentry"}));
    }

    #[test]
    fn worker_observation_requires_worker_control_service() {
        let provider = Arc::new(FakeProvider {
            captures: Mutex::new(Vec::new()),
        });
        let mut pending_tools = Vec::new();
        let mut hook_builder = HookRegistryBuilder::default();
        let report = FeatureRegistryBuilder::new()
            .with_module(WorkerObservationFeature::new(provider))
            .install_into_pending(&mut pending_tools, &mut hook_builder);
        assert!(!report.reports[0].installed);
        assert!(report.installed_tool_names().is_empty());
        let descriptor = WorkerObservationFeature::new(Arc::new(FakeProvider {
            captures: Mutex::new(Vec::new()),
        }))
        .descriptor();
        assert_eq!(
            descriptor.requires_services[0].id,
            ServiceId::builtin(WORKER_CONTROL_SERVICE_ID)
        );
    }

    #[tokio::test]
    async fn provider_grants_hide_unauthorized_subjects_and_latest_capture_preserves_refs() {
        let provider = Arc::new(FakeProvider {
            captures: Mutex::new(vec![message("u1", Role::User, "first")]),
        });
        let read = read_definition(provider.clone(), None)().1;
        let hidden = read
            .execute(
                r#"{"target":{"kind":"runtime_worker","runtime_id":"runtime-1","worker_id":"unauthorized"},"entry_ref":"Efake-00000000"}"#,
                agen::tool::ToolExecutionContext::direct(),
            )
            .await
            .unwrap_err();
        assert!(format!("{hidden:?}").contains("not found or is not accessible"));

        provider
            .captures
            .lock()
            .unwrap()
            .push(message("a1", Role::Assistant, "second"));
        let output = read
            .execute(
                r#"{"target":{"kind":"runtime_worker","runtime_id":"runtime-1","worker_id":"granted"},"entry_ref":"Efake-00000000"}"#,
                agen::tool::ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        assert!(output.content.unwrap().contains("first"));

        let output = read
            .execute(
                r#"{"target":{"kind":"runtime_worker","runtime_id":"runtime-1","worker_id":"granted"},"entry_ref":"Efake-00000001"}"#,
                agen::tool::ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        assert!(output.content.unwrap().contains("second"));
    }
}

#[cfg(test)]
mod authorization_tests;
