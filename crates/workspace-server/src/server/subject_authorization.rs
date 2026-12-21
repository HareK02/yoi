//! Host binding for cooperative Feature authorization. Profile configuration requests
//! capabilities; it never issues them. Non-Subject Workers retain their existing
//! Backend/provider contracts. Subject bodies with no assignment deny by default.
//!
//! Bindings here are execution grants, not another Worker registry. Current body
//! ownership remains the singleton store. Legacy scoped grants are fenced by policy
//! replacement; core grants require uninterrupted authority across saved policy changes.
//! Body succession alone does not revoke a core grant, and restore cannot refresh a
//! revoked grant or expand its issuance ceiling.
//! Checks refuse new effects; they do not undo effects already committed. Trusted
//! Features must call the operation boundary themselves, including alternate surfaces.
//!
//! Subject delegation uses the normal Worker control lifecycle, which binds stable
//! operation identity to the authenticated origin and recovers control-grant writes.
//! Generic Worker creation rejects Subject delegation before reservation, even if
//! the payload supplies an operation ID; its manual allocations are not replay-safe.

use super::*;
use server_api::authorization::{
    OperationAuthorizationRequest, PermissionResource, ScopedPermission, SubjectPermissions,
    WorkerDelegationRequest, WorkerExecutionGrant, canonical_worker_operation,
};
use std::collections::BTreeSet;

mod core_grants;
pub(super) use core_grants::{
    prepare_core_policy_grant, revalidate_core_grant, validate_bound_worker,
};

/// Policy representation is chosen by the adopted authority, never by whether a
/// legacy read happens to succeed. An empty/missing canonical policy stays empty.
enum CurrentSubjectPolicy {
    Legacy(SubjectPermissions),
    Canonical(server_api::authorization::CurrentSubjectPolicy),
}

impl CurrentSubjectPolicy {
    fn change_id(&self) -> &str {
        match self {
            Self::Legacy(policy) => &policy.change_id,
            Self::Canonical(policy) => &policy.change_id,
        }
    }

    fn allows(
        &self,
        authority: &WorkerAuthorityView,
        needed: &ScopedPermission,
        delegation: bool,
        subject_id: &str,
    ) -> ApiResult<bool> {
        self.allows_with(
            authority,
            needed,
            delegation,
            subject_id,
            |operation, assignment| current_key_allowed(authority, operation, assignment),
        )
    }

    fn allows_in_registry(
        &self,
        authority: &WorkerAuthorityView,
        needed: &ScopedPermission,
        delegation: bool,
        subject_id: &str,
        registry: &worker::feature::permissions::FeaturePermissionRegistry,
    ) -> ApiResult<bool> {
        self.allows_with(
            authority,
            needed,
            delegation,
            subject_id,
            |operation, assignment| {
                key_allowed_in_registry(authority, registry, operation, assignment)
            },
        )
    }

    fn allows_with(
        &self,
        authority: &WorkerAuthorityView,
        needed: &ScopedPermission,
        delegation: bool,
        subject_id: &str,
        key_allowed: impl Fn(
            &str,
            Option<&feature_permissions::PermissionAssignment>,
        ) -> ApiResult<bool>,
    ) -> ApiResult<bool> {
        self.allows_using(
            needed,
            delegation,
            subject_id,
            key_allowed,
            |granted, requested| authority.resources_cover(granted, requested),
        )
    }

    fn allows_using(
        &self,
        needed: &ScopedPermission,
        delegation: bool,
        subject_id: &str,
        key_allowed: impl Fn(
            &str,
            Option<&feature_permissions::PermissionAssignment>,
        ) -> ApiResult<bool>,
        resources_cover: impl Fn(&PermissionResource, &PermissionResource) -> ApiResult<bool>,
    ) -> ApiResult<bool> {
        let constraints = match self {
            Self::Legacy(policy) => {
                if !key_allowed(&needed.operation, None)? {
                    return Ok(false);
                }
                Some(policy)
            }
            Self::Canonical(policy) => {
                let assignment = if delegation {
                    &policy.delegation
                } else {
                    &policy.execution
                };
                if !key_allowed(&needed.operation, Some(assignment))? {
                    return Ok(false);
                }
                if policy.legacy_constraints.is_none()
                    && matches!(&needed.resource, PermissionResource::Subject { subject_id: requested, .. } if requested != subject_id)
                {
                    return Ok(false);
                }
                policy.legacy_constraints.as_ref()
            }
        };
        let Some(constraints) = constraints else {
            // The Feature key permits operation use. Its caller still owns the
            // domain checks (assignment, provider scope, attempt/writer, CAS).
            return Ok(true);
        };
        let lane = if delegation {
            &constraints.delegation
        } else {
            &constraints.execution
        };
        for granted in lane {
            if granted.validate().is_ok()
                && canonical_worker_operation(&granted.operation).unwrap_or(&granted.operation)
                    == canonical_worker_operation(&needed.operation).unwrap_or(&needed.operation)
                && resources_cover(&granted.resource, &needed.resource)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn legacy_read(&self, authority: &WorkerAuthorityView) -> ApiResult<SubjectPermissions> {
        match self {
            Self::Legacy(policy) => {
                let filter = |lane: &[ScopedPermission]| -> ApiResult<Vec<ScopedPermission>> {
                    let mut output = Vec::new();
                    for permission in lane {
                        if current_key_allowed(authority, &permission.operation, None)? {
                            output.push(permission.clone());
                        }
                    }
                    Ok(output)
                };
                Ok(SubjectPermissions {
                    change_id: policy.change_id.clone(),
                    execution: filter(&policy.execution)?,
                    delegation: filter(&policy.delegation)?,
                })
            }
            Self::Canonical(policy) => {
                authority.refresh_permission_registry()?;
                let registry = authority.permission_registry.read().map_err(|_| {
                    Error::Config("current Feature permission registry is unavailable".into())
                })?;
                let host = authority
                    .config_store
                    .configured_permission_host(&authority.workspace_id, registry.host())?;
                let filter = |assignment: &feature_permissions::PermissionAssignment,
                              constraints: &[ScopedPermission]|
                 -> ApiResult<Vec<ScopedPermission>> {
                    let resolved = host.resolve(Some(assignment));
                    let mut represented = BTreeSet::new();
                    let mut output = Vec::new();
                    for permission in constraints {
                        let operation = canonical_worker_operation(&permission.operation)
                            .unwrap_or(&permission.operation);
                        if let Ok(key) = feature_permissions::PermissionKey::parse(operation) {
                            if resolved.projection().allowed.contains_key(&key) {
                                represented.insert(key);
                                output.push(permission.clone());
                            }
                        }
                    }
                    if resolved
                        .projection()
                        .allowed
                        .keys()
                        .any(|key| !represented.contains(key))
                    {
                        return Err(denied(
                            "current key policy requires the per-operation consumer; no legacy all-target fallback is available",
                        ));
                    }
                    Ok(output)
                };
                let constraints = policy.legacy_constraints.as_ref();
                Ok(SubjectPermissions {
                    change_id: policy.change_id.clone(),
                    execution: filter(
                        &policy.execution,
                        constraints
                            .map(|policy| policy.execution.as_slice())
                            .unwrap_or_default(),
                    )?,
                    delegation: filter(
                        &policy.delegation,
                        constraints
                            .map(|policy| policy.delegation.as_slice())
                            .unwrap_or_default(),
                    )?,
                })
            }
        }
    }
}

/// Legacy vectors keep exact domain limits but cannot keep a removed/disabled
/// Feature key alive. Scalar activation names remain the legacy-only exception
/// (including MCP); they never imply any dotted operation.
fn current_key_allowed(
    authority: &WorkerAuthorityView,
    operation: &str,
    assignment: Option<&feature_permissions::PermissionAssignment>,
) -> ApiResult<bool> {
    let operation = canonical_worker_operation(operation).unwrap_or(operation);
    if !operation.contains('.') {
        return Ok(assignment.is_none());
    }
    authority.refresh_permission_registry()?;
    let registry = authority
        .permission_registry
        .read()
        .map_err(|_| Error::Config("current Feature permission registry is unavailable".into()))?;
    key_allowed_in_registry(authority, &registry, operation, assignment)
}

fn key_allowed_in_registry(
    authority: &WorkerAuthorityView,
    registry: &worker::feature::permissions::FeaturePermissionRegistry,
    operation: &str,
    assignment: Option<&feature_permissions::PermissionAssignment>,
) -> ApiResult<bool> {
    let operation = canonical_worker_operation(operation).unwrap_or(operation);
    if !operation.contains('.') {
        return Ok(assignment.is_none());
    }
    let host = authority
        .config_store
        .configured_permission_host(&authority.workspace_id, registry.host())?;
    key_allowed_with_host(
        &authority.workspace_id,
        registry,
        &host,
        operation,
        assignment,
    )
}

pub(super) fn key_allowed_with_host(
    workspace: &str,
    registry: &worker::feature::permissions::FeaturePermissionRegistry,
    host: &feature_permissions::PermissionHost,
    operation: &str,
    assignment: Option<&feature_permissions::PermissionAssignment>,
) -> ApiResult<bool> {
    let key = feature_permissions::PermissionKey::parse(operation).map_err(Error::InvalidInput)?;
    let catalog = host.catalog();
    if catalog.workspace.as_str() != workspace {
        return Err(denied(
            "Feature permission registry belongs to another Workspace",
        ));
    }
    let namespace_id = key.namespace();
    let Some(owner) = catalog
        .namespaces
        .iter()
        .find(|entry| entry.namespace == namespace_id)
    else {
        return Ok(false);
    };
    // Trusted registration metadata chooses the callee owner, never wire claims.
    let feature = worker::feature::FeatureId::new(owner.feature.as_str())
        .map_err(|error| denied(error.to_string()))?;
    let Some(namespace) = registry.namespace_handle(&feature, &namespace_id) else {
        return Ok(false);
    };
    let exact = feature_permissions::PermissionAssignment {
        grants: vec![feature_permissions::PermissionReference::Namespace(
            feature_permissions::NamespacePermissions {
                namespace: namespace_id,
                keys: vec![key.clone()],
            },
        )],
        ..Default::default()
    };
    let resolved = host.resolve(Some(assignment.unwrap_or(&exact)));
    host.allows(namespace, &resolved, &key)
        .map_err(|error| Error::Config(error.to_string()).into())
}

fn denied(message: impl Into<String>) -> ApiError {
    Error::WorkspacePermissionDenied(message.into()).into()
}

/// Minimal shared authority for Worker control and removal. In particular this
/// must not retain WorkspaceApi or Runtime: the embedded removal dispatcher is
/// itself owned by Runtime. Policy, lineage and body ownership keep one checker.
#[derive(Clone)]
pub(super) struct WorkerAuthorityView {
    workspace_id: String,
    store: Arc<dyn ControlPlaneStore>,
    config_store: Arc<crate::SqliteWorkspaceStore>,
    feature_storage: crate::WorkspaceFeatureStorage,
    subjektiv_registration: crate::RegisteredFeature,
    plugin_artifact_root: PathBuf,
    subject_authority_store: Option<crate::subjektiv::SubjektivStore>,
    permission_registry:
        Arc<std::sync::RwLock<worker::feature::permissions::FeaturePermissionRegistry>>,
}

impl From<&WorkspaceApi> for WorkerAuthorityView {
    fn from(api: &WorkspaceApi) -> Self {
        Self {
            workspace_id: api.workspace_id().into(),
            store: api.store.clone(),
            config_store: api.config_store.clone(),
            feature_storage: api.feature_storage.clone(),
            subjektiv_registration: api.subjektiv_registration.clone(),
            plugin_artifact_root: ServerConfig::server_data_root_for_data_dir(
                &api.config.data_root,
            )
            .join("plugin-artifacts"),
            permission_registry: api.permission_registry.clone(),
            subject_authority_store: api.subject_authority_store.clone(),
        }
    }
}

impl WorkerAuthorityView {
    fn refresh_permission_registry(&self) -> ApiResult<()> {
        let mut registry = self.permission_registry.write().map_err(|_| {
            Error::Config("current Feature permission registry is unavailable".into())
        })?;
        self.config_store.sync_plugin_permission_registry(
            &self.plugin_artifact_root,
            &self.workspace_id,
            &mut registry,
        )?;
        Ok(())
    }

    fn subject_store(&self) -> ApiResult<crate::subjektiv::SubjektivStore> {
        if let Some(reader) = &self.subject_authority_store {
            return Ok(reader.clone());
        }
        crate::subjektiv::SubjektivStore::open(&self.feature_storage, &self.subjektiv_registration)
            .map_err(|error| subjektiv_store_error(error).into())
    }

    fn require_not_deleted(&self, worker: &RuntimeWorkerRef) -> ApiResult<()> {
        let deleting = self.config_store.with_conn(|connection| {
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM subject_deletion_workers WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3)",
                rusqlite::params![self.workspace_id, worker.runtime_id, worker.worker_id],
                |row| row.get::<_, bool>(0),
            )?)
        })?;
        if deleting {
            return Err(denied("Worker belonged to an explicitly deleted Subject"));
        }
        // A core binding is positive provenance, not a failed Subject lookup.
        // Its lineage checks consult the Subject provider only for Subject roots;
        // Account-root Workers must not depend on that provider being available.
        // Retained legacy Workers still need the provider's deletion tombstone.
        if self.core_grant(worker)?.is_none()
            && self
                .subject_store()?
                .worker_subject_deleted(&worker.runtime_id, &worker.worker_id)
                .map_err(subjektiv_store_error)?
        {
            return Err(denied("Worker belonged to an explicitly deleted Subject"));
        }
        Ok(())
    }

    fn policy(&self, subject_id: &str) -> ApiResult<Option<CurrentSubjectPolicy>> {
        let store = self.subject_store()?;
        let subject = store
            .subject(subject_id)
            .map_err(subjektiv_store_error)?
            .ok_or_else(|| denied("Subject permission source no longer exists"))?;
        if subject.state != crate::subjektiv::SubjectState::Active {
            return Err(denied("Subject permission source is retired"));
        }
        Ok(self
            .config_store
            .current_subject_permission_policy(&self.workspace_id, subject_id)?
            .map(CurrentSubjectPolicy::Canonical))
    }

    fn resources_cover(
        &self,
        granted: &PermissionResource,
        requested: &PermissionResource,
    ) -> ApiResult<bool> {
        resources_cover_store(self.store.as_ref(), granted, requested)
    }

    fn current_body_subject(&self, worker: &RuntimeWorkerRef) -> ApiResult<Option<String>> {
        let retained = self
            .store
            .retained_worker_singleton_lease(&self.workspace_id, worker)?;
        let Some(retained) = retained else {
            return Ok(None);
        };
        let Some(subject) = retained.key.strip_prefix(SUBJEKTIV_SINGLETON_PREFIX) else {
            return Ok(None);
        };
        // This also rejects a retained lease from a released/replaced body. Never
        // fall through to non-Subject compatibility after ownership has ended.
        let current = self
            .store
            .require_current_worker_singleton_owner(&self.workspace_id, worker)?
            .ok_or_else(|| denied("Subject body no longer owns its singleton"))?;
        if current.key != retained.key {
            return Err(denied("Subject body ownership changed"));
        }
        Ok(Some(subject.to_owned()))
    }

    fn live_child_grant(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> ApiResult<Option<WorkerExecutionGrant>> {
        let store = self.subject_store()?;
        let Some(grant) = store
            .worker_execution_grant(&worker.runtime_id, &worker.worker_id)
            .map_err(subjektiv_store_error)?
        else {
            return Ok(None);
        };
        let source = self
            .policy(&grant.subject_id)?
            .ok_or_else(|| denied("Subject permissions are unset"))?;
        if source.change_id() != grant.source_change_id {
            return Err(denied(
                "delegated execution grant was revoked by permission replacement",
            ));
        }
        let mut current = grant.clone();
        let mut visited = HashSet::new();
        for _ in 0..64 {
            if !visited.insert((current.runtime_id.clone(), current.worker_id.clone())) {
                return Err(denied("cyclic execution grant lineage"));
            }
            if current.subject_id != grant.subject_id
                || current.source_change_id != source.change_id()
            {
                return Err(denied("delegated execution source changed"));
            }
            for permission in current
                .permissions
                .iter()
                .chain(current.redelegation.iter())
            {
                if !source.allows(self, permission, true, &grant.subject_id)? {
                    return Err(denied(
                        "delegated execution exceeds the current Subject ceiling",
                    ));
                }
            }
            let origin =
                RuntimeWorkerRef::new(&current.origin_runtime_id, &current.origin_worker_id);
            match store
                .worker_execution_grant(&origin.runtime_id, &origin.worker_id)
                .map_err(subjektiv_store_error)?
            {
                Some(parent) => {
                    if current
                        .permissions
                        .iter()
                        .chain(current.redelegation.iter())
                        .any(|permission| {
                            !parent
                                .redelegation
                                .iter()
                                .any(|ceiling| ceiling.covers(permission))
                        })
                    {
                        return Err(denied(
                            "execution grant exceeds its immediate parent's redelegation ceiling",
                        ));
                    }
                    current = parent;
                }
                None => {
                    if self.current_body_subject(&origin)?.as_deref()
                        != Some(grant.subject_id.as_str())
                    {
                        return Err(denied(
                            "delegation origin is no longer the current Subject body",
                        ));
                    }
                    return Ok(Some(grant));
                }
            }
        }
        Err(denied(
            "execution grant lineage exceeds the bounded delegation depth",
        ))
    }

    #[cfg(test)]
    fn subject_permissions(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> ApiResult<Option<Vec<ScopedPermission>>> {
        if let Some(grant) = self.live_child_grant(worker)? {
            return Ok(Some(grant.permissions));
        }
        let Some(subject) = self.current_body_subject(worker)? else {
            return Ok(None);
        };
        Ok(Some(match self.policy(&subject)? {
            Some(policy) => policy.legacy_read(self)?.execution,
            None => Vec::new(),
        }))
    }

    /// Saved individual-Worker permissions remain unchanged. Their canonical
    /// projection authorizes operation use only; without an explicit current
    /// WorkerOperation capability, the original exact target still restricts
    /// Backend control. Neither covers nor delegation ceilings are widened.
    fn authorize_control_use(
        &self,
        controller: &RuntimeWorkerRef,
        target: &RuntimeWorkerRef,
        permission: &str,
    ) -> ApiResult<()> {
        self.require_not_deleted(controller)?;
        if self
            .store
            .worker_registry_projection(&self.workspace_id, controller)?
            .is_some_and(|record| record.job.is_some())
        {
            return Err(denied("Job domain grants do not authorize Worker control"));
        }
        let operation = if permission == "notify" {
            "worker.messaging".to_owned()
        } else {
            format!("worker.{permission}")
        };
        let requested = ScopedPermission {
            operation: operation.clone(),
            resource: PermissionResource::WorkerOperation {
                workspace_id: self.workspace_id.clone(),
            },
        };
        if let Some(grant) = self.live_core_grant(controller)? {
            if self.core_key_allowed(&grant, &operation)? {
                return Ok(());
            }
            return Err(denied(format!(
                "Worker operation {operation} is not granted"
            )));
        }
        let permissions = if let Some(grant) = self.live_child_grant(controller)? {
            grant.permissions
        } else if let Some(subject) = self.current_body_subject(controller)? {
            if let Some(policy) = self.policy(&subject)? {
                if policy.allows(self, &requested, false, &subject)?
                    || policy.allows(
                        self,
                        &ScopedPermission {
                            operation: operation.clone(),
                            resource: PermissionResource::Worker {
                                runtime_id: target.runtime_id.clone(),
                                worker_id: target.worker_id.clone(),
                            },
                        },
                        false,
                        &subject,
                    )?
                {
                    return Ok(());
                }
            }
            return Err(denied(format!(
                "Worker operation {operation} is not granted for this target"
            )));
        } else {
            return Err(denied("Worker execution authority is unbound"));
        };
        if permissions.iter().any(|granted| granted.covers(&requested)) {
            return Ok(());
        }
        if permissions.iter().any(|granted| {
            granted.validate().is_ok()
                && canonical_worker_operation(&granted.operation) == Some(operation.as_str())
                && matches!(&granted.resource, PermissionResource::Worker { runtime_id, worker_id }
                    if runtime_id == &target.runtime_id && worker_id == &target.worker_id)
        }) {
            return Ok(());
        }
        Err(denied(format!(
            "Worker operation {operation} is not granted for this target"
        )))
    }

    pub(super) fn authorize_control_permission(
        &self,
        controller: &RuntimeWorkerRef,
        target: &RuntimeWorkerRef,
        permission: &str,
    ) -> Result<WorkerControlGrantRecord> {
        self.authorize_control_use(controller, target, permission)
            .map_err(|error| error.error)?;
        let grant = self
            .store
            .get_active_worker_control_grant(&self.workspace_id, controller, target)?
            .ok_or_else(|| Error::UnknownWorker {
                worker: target.clone(),
            })?;
        if !grant
            .permissions
            .iter()
            .any(|candidate| candidate == permission)
        {
            return Err(Error::InvalidInput(format!(
                "worker control permission {permission} was not granted"
            )));
        }
        Ok(grant)
    }
}

fn policy(api: &WorkspaceApi, subject_id: &str) -> ApiResult<Option<CurrentSubjectPolicy>> {
    WorkerAuthorityView::from(api).policy(subject_id)
}

/// Read admission for a conversation recipient does not issue an execution grant.
pub(super) fn authorize_subject_operation(
    api: &WorkspaceApi,
    subject: &str,
    request: &OperationAuthorizationRequest,
) -> ApiResult<()> {
    request.validate().map_err(denied)?;
    if request.resource.workspace_id() != Some(api.workspace_id()) {
        return Err(denied(
            "conversation recipient belongs to another Workspace",
        ));
    }
    let authority = WorkerAuthorityView::from(api);
    let record = authority
        .subject_store()?
        .subject(subject)
        .map_err(subjektiv_store_error)?
        .ok_or_else(|| denied("conversation recipient is unavailable"))?;
    if record.state != subjektiv::SubjectState::Active {
        return Err(denied("conversation recipient is unavailable"));
    }
    let policy = authority
        .policy(subject)?
        .ok_or_else(|| denied("Subject permissions are unset"))?;
    let needed = ScopedPermission {
        operation: request.operation.clone(),
        resource: request.resource.clone(),
    };
    if !policy.allows(&authority, &needed, false, subject)? {
        return Err(denied("Subject is not authorized to receive this Ticket"));
    }
    Ok(())
}

pub(super) fn current_body_subject(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<Option<String>> {
    WorkerAuthorityView::from(api).current_body_subject(worker)
}

fn live_child_grant(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<Option<WorkerExecutionGrant>> {
    WorkerAuthorityView::from(api).live_child_grant(worker)
}

/// Job domain capabilities attenuate this policy; they are never non-Subject
/// compatibility. A missing frozen origin cannot mint new operation permissions.
fn job_permissions(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<Option<Vec<ScopedPermission>>> {
    job_permissions_with_policy(api, worker, |subject| policy(api, subject), None)
}

fn job_permissions_with_policy(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    current_policy: impl FnOnce(&str) -> ApiResult<Option<CurrentSubjectPolicy>>,
    registry: Option<&worker::feature::permissions::FeaturePermissionRegistry>,
) -> ApiResult<Option<Vec<ScopedPermission>>> {
    let Some(binding) = api
        .store
        .worker_registry_projection(api.workspace_id(), worker)?
        .and_then(|projection| projection.job)
    else {
        return Ok(None);
    };
    let job = api
        .store
        .get_backend_job(api.workspace_id(), &binding.job_id)?
        .ok_or_else(|| denied("Job authorization binding has no intent"))?;
    job.load_executable_request()?;
    let subject_id = job
        .request
        .grants
        .subjektiv_consolidation
        .as_ref()
        .map(|grant| &grant.subject_id)
        .or_else(|| {
            job.request
                .grants
                .subjektiv_journal
                .as_ref()
                .map(|grant| &grant.subject_id)
        });
    let Some(subject_id) = subject_id else {
        // Generic Jobs have no Subject operation capability, even if their Profile
        // exposes a protected Feature or their source owns a Subject body.
        return Ok(Some(Vec::new()));
    };
    // This shared check validates current attempt, worker, input digest and deadline
    // for both Job kinds, independently of its optional consolidation payload.
    subjektiv_job::active_grant(api, api.workspace_id(), worker)?;
    let origin = job
        .request
        .source_worker
        .as_ref()
        .ok_or_else(|| denied("saved Job has no frozen operation-authority origin"))?;
    if job.request.grants.subjektiv_journal.is_none()
        && current_body_subject(api, origin)?.as_deref() != Some(subject_id.as_str())
    {
        return Err(denied("Job origin is no longer the current Subject body"));
    }
    let Some(policy) = current_policy(subject_id)? else {
        return Ok(Some(Vec::new()));
    };
    // Domain grants are immutable capabilities, not policy snapshots. Resolve
    // only this Job kind's operations against current policy, never a whole Set.
    let operations: &[&str] = if job.request.grants.subjektiv_consolidation.is_some() {
        &[
            "memory.consolidation.supply",
            "memory.staging.list",
            "memory.staging.read",
            "memory.read",
            "memory.query",
            "memory.resident.read",
            "memory.resident.supply",
            "memory.candidate.decide",
            "memory.proposal.validate",
            "memory.changes.list",
            "memory.receipt.read",
            "memory.surface.prepare",
            "memory.surface.supply",
            "memory.surface.publish",
            "memory.surface.fail",
        ]
    } else {
        &[
            "journal.job.input.read",
            "journal.job.input.supply",
            "journal.state.read",
            "journal.text.read",
            "journal.operation.query",
            "journal.operation.list",
            "journal.operation.coverage.read",
            "journal.entry.create",
            "journal.entry.fix",
            "journal.entry.rewrite",
            "journal.position.update",
            "journal.unchanged.confirm",
            "journal.checkpoint",
            "journal.finish",
        ]
    };
    let authority = WorkerAuthorityView::from(api);
    // Only native admission supplies a registry. Its write guard and query-only
    // Host writer reservation hold declarations and materialized source fixed
    // throughout this loop, so the configured overlay can be rebuilt once.
    // Keep it local to this call; ordinary callers must still resolve live state
    // through `allows`, and later admissions must rebuild after authority changes.
    let reserved_host = registry
        .map(|registry| {
            api.config_store
                .configured_permission_host(api.workspace_id(), registry.host())
                .map(|host| (registry, host))
        })
        .transpose()?;
    let mut permissions = Vec::new();
    for operation in operations {
        let permission = ScopedPermission {
            operation: (*operation).into(),
            resource: PermissionResource::Subject {
                workspace_id: api.workspace_id().into(),
                subject_id: subject_id.clone(),
            },
        };
        if match &reserved_host {
            Some((registry, host)) => policy.allows_with(
                &authority,
                &permission,
                false,
                subject_id,
                |operation, assignment| {
                    key_allowed_with_host(api.workspace_id(), registry, host, operation, assignment)
                },
            )?,
            None => policy.allows(&authority, &permission, false, subject_id)?,
        } {
            permissions.push(permission);
        }
    }
    Ok(Some(permissions))
}

/// Resolve only Host-held Job identity; authorization still validates the live
/// attempt, frozen origin and current policy before returning the resource.
pub(super) fn job_subject(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<Option<String>> {
    let Some(binding) = api
        .store
        .worker_registry_projection(api.workspace_id(), worker)?
        .and_then(|projection| projection.job)
    else {
        return Ok(None);
    };
    let job = api
        .store
        .get_backend_job(api.workspace_id(), &binding.job_id)?
        .ok_or_else(|| denied("Job authorization binding has no intent"))?;
    Ok(job
        .request
        .grants
        .subjektiv_consolidation
        .map(|grant| grant.subject_id)
        .or_else(|| {
            job.request
                .grants
                .subjektiv_journal
                .map(|grant| grant.subject_id)
        }))
}

pub(super) fn authorize_job_input(
    api: &WorkspaceApi,
    request: &BackendJobRequest,
) -> ApiResult<()> {
    api.config_store.with_conn(|connection| {
        crate::store::require_journal_job_recording_admission(
            connection,
            api.workspace_id(),
            request,
        )
    })?;
    authorize_saved_job_authority(api, request)
}

/// Reconcile only already-issued delivery/completion receipts. This retains the
/// existing provenance and policy checks but does not admit input or new effects.
/// Callers must use native ConfirmInputDelivery/ReconcileCompletion authority.
pub(super) fn authorize_job_reconciliation(
    api: &WorkspaceApi,
    request: &BackendJobRequest,
) -> ApiResult<()> {
    authorize_saved_job_authority(api, request)
}

fn authorize_saved_job_authority(api: &WorkspaceApi, request: &BackendJobRequest) -> ApiResult<()> {
    if let Some(grant) = &request.grants.subjektiv_journal {
        let saved = api
            .store
            .get_backend_job(api.workspace_id(), &request.job_id)?
            .ok_or_else(|| denied("Journal input has no saved Job grant"))?;
        if saved.workspace_id != api.workspace_id() || &saved.request != request {
            return Err(denied("Journal input differs from its saved Job grant"));
        }
        saved.load_executable_request()?;
        let store = open_subjektiv_store(api)?;
        let attr = store
            .session_attribution(&grant.session_id)
            .map_err(subjektiv_store_error)?
            .filter(|attr| attr.subject_id == grant.subject_id)
            .ok_or_else(|| denied("Journal source attribution missing"))?;
        if request.source_worker.as_ref()
            != Some(&RuntimeWorkerRef::new(&attr.runtime_id, &attr.worker_id))
        {
            return Err(denied("Journal saved source provenance mismatch"));
        }
        if subjektiv_journal::session_erased(api, request)? {
            return Err(denied("Journal source was explicitly erased"));
        }
        let policy = policy(api, &grant.subject_id)?
            .ok_or_else(|| denied("Subject permissions are unset"))?;
        let authority = WorkerAuthorityView::from(api);
        for operation in ["journal.job.input.read", "journal.job.input.supply"] {
            let permission = ScopedPermission {
                operation: operation.into(),
                resource: PermissionResource::Subject {
                    workspace_id: api.workspace_id().into(),
                    subject_id: grant.subject_id.clone(),
                },
            };
            if !policy.allows(&authority, &permission, false, &grant.subject_id)? {
                return Err(denied(format!("Current Subject policy denies {operation}")));
            }
        }
        return Ok(());
    }
    let binding = request
        .grants
        .subjektiv_consolidation
        .as_ref()
        .map(|grant| (&grant.subject_id, "memory.consolidation.supply"));
    let Some((subject_id, operation)) = binding else {
        return Ok(());
    };
    let origin = request
        .source_worker
        .as_ref()
        .ok_or_else(|| denied("saved Job has no frozen operation-authority origin"))?;
    if current_body_subject(api, origin)?.as_deref() != Some(subject_id.as_str()) {
        return Err(denied("Job origin is no longer the current Subject body"));
    }
    authorize(
        api,
        origin,
        &OperationAuthorizationRequest {
            operation: operation.into(),
            resource: PermissionResource::Subject {
                workspace_id: api.workspace_id().into(),
                subject_id: subject_id.clone(),
            },
        },
    )
}

pub(super) fn has_subject_authority(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<bool> {
    validate_worker(api, worker)?;
    let authority = WorkerAuthorityView::from(api);
    let mut core = authority.live_core_grant(worker)?;
    // Subject provenance is a domain restriction, not an inherited operation grant.
    for _ in 0..64 {
        let Some(grant) = core else { break };
        use server_api::authorization::{CoreWorkerGrantParent, CoreWorkerGrantSource};
        match grant.source {
            CoreWorkerGrantSource::Account { .. } => return Ok(false),
            CoreWorkerGrantSource::LaunchPolicy { parent, .. }
            | CoreWorkerGrantSource::Delegation { parent } => match parent {
                CoreWorkerGrantParent::SubjectBody { .. }
                | CoreWorkerGrantParent::LegacySubjectGrant { .. } => return Ok(true),
                CoreWorkerGrantParent::WorkerGrant {
                    grant_id,
                    runtime_id,
                    worker_id,
                } => {
                    core = Some(
                        api.config_store
                            .core_worker_execution_grant(
                                api.workspace_id(),
                                &runtime_id,
                                &worker_id,
                            )?
                            .filter(|parent| parent.grant_id == grant_id)
                            .ok_or_else(|| {
                                denied("Subject provenance parent grant is unavailable")
                            })?,
                    );
                }
            },
        }
    }
    Ok(api
        .store
        .worker_registry_projection(api.workspace_id(), worker)?
        .is_some_and(|projection| projection.job.is_some())
        || authority.live_child_grant(worker)?.is_some()
        || authority.current_body_subject(worker)?.is_some())
}

#[cfg(test)]
pub(super) fn worker_permissions(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<Option<Vec<ScopedPermission>>> {
    let authority = WorkerAuthorityView::from(api);
    authority.require_not_deleted(worker)?;
    if let Some(permissions) = job_permissions(api, worker)? {
        return Ok(Some(permissions));
    }
    authority.subject_permissions(worker)
}

/// Coarse connection capabilities are attenuated by current issued execution
/// authority. This does not convert a path grant into a root grant: the live
/// source policy and provider still check every access and Restore.
pub(super) fn workdir_connection_capabilities(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    workdir: &str,
    ceiling: workdir::WorkdirSessionCapabilities,
) -> ApiResult<workdir::WorkdirSessionCapabilities> {
    use workdir::WorkdirSessionCapabilities as Caps;
    let authority = WorkerAuthorityView::from(api);
    authority.require_not_deleted(worker)?;
    if let Some(permissions) = job_permissions(api, worker)? {
        return Ok(super::workdir_authorization::intersect_capabilities(
            &permissions,
            workdir,
            ceiling,
        ));
    }
    if let Some(grant) = authority.live_core_grant(worker)? {
        let mut permitted = Caps::EMPTY;
        for (operation, capabilities) in [
            ("filesystem.read", Caps::READ_ONLY),
            ("filesystem.write", Caps::WRITE_ONLY),
            ("bash.execute", Caps::COMMAND_ONLY),
        ] {
            if authority.core_key_allowed(&grant, operation)? {
                permitted = permitted.union(capabilities);
            }
        }
        return Ok(ceiling.intersection(permitted));
    }
    let permissions = if let Some(grant) = authority.live_child_grant(worker)? {
        grant.permissions
    } else if let Some(subject) = authority.current_body_subject(worker)? {
        authority
            .policy(&subject)?
            .ok_or_else(|| denied("Subject permissions are unset"))?
            .legacy_read(&authority)?
            .execution
    } else {
        return Err(denied("Worker execution authority is unbound"));
    };
    Ok(super::workdir_authorization::intersect_capabilities(
        &permissions,
        workdir,
        ceiling,
    ))
}

fn validate_worker(api: &WorkspaceApi, worker: &RuntimeWorkerRef) -> ApiResult<()> {
    validate_bound_worker(api, worker)
}

/// Host-only identity shared by plan creation and live Plugin operations. The
/// identity is an immutable ceiling, not a permission: recheck the live lineage
/// on every use, including byte delivery and cache hits.
pub(super) fn plugin_execution_identity(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<crate::plugin_plan::HostExecutionIdentity> {
    validate_worker(api, worker)?;
    let (principal_id, delegation_id) = if WorkerAuthorityView::from(api)
        .live_core_grant(worker)?
        .is_some()
    {
        (
            format!("worker:{}/{}", worker.runtime_id, worker.worker_id),
            None,
        )
    } else if let Some(grant) = live_child_grant(api, worker)? {
        (
            format!("subject:{}", grant.subject_id),
            Some(grant.source_change_id),
        )
    } else if let Some(subject) = current_body_subject(api, worker)? {
        (format!("subject:{subject}"), None)
    } else if let Some(subject) = job_subject(api, worker)? {
        (format!("subject:{subject}"), None)
    } else {
        (
            format!("worker:{}/{}", worker.runtime_id, worker.worker_id),
            None,
        )
    };
    Ok(crate::plugin_plan::HostExecutionIdentity {
        runtime_id: worker.runtime_id.clone(),
        worker_id: worker.worker_id.clone(),
        principal_id,
        delegation_id,
    })
}

pub(super) fn authorize(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    request: &OperationAuthorizationRequest,
) -> ApiResult<()> {
    authorize_scope(api, worker, request).map(|_| ())
}

fn resources_cover(
    api: &WorkspaceApi,
    granted: &PermissionResource,
    requested: &PermissionResource,
) -> ApiResult<bool> {
    resources_cover_store(api.store.as_ref(), granted, requested)
}

fn resources_cover_store(
    store: &dyn ControlPlaneStore,
    granted: &PermissionResource,
    requested: &PermissionResource,
) -> ApiResult<bool> {
    if granted.covers(requested) {
        return Ok(true);
    }
    let (workspace_id, granted_id, requested_id, kind) = match (granted, requested) {
        (
            PermissionResource::Ticket {
                workspace_id: a,
                ticket_id: ai,
            },
            PermissionResource::Ticket {
                workspace_id: b,
                ticket_id: bi,
            },
        ) if a == b => (a, ai, bi, WorkspaceResourceKind::Ticket),
        _ => return Ok(false),
    };
    // Resolve public aliases using identity metadata only. Never fetch Ticket
    // or MR bodies to answer an authorization query. Missing aliases
    // and unrelated resources have the same refusal.
    let granted_id = store.resolve_resource_reference(workspace_id, kind, granted_id)?;
    let requested_id = store.resolve_resource_reference(workspace_id, kind, requested_id)?;
    Ok(granted_id.is_some() && granted_id == requested_id)
}

pub(super) struct MergeCompletionSubject {
    subject: String,
    lease: crate::store::WorkerSingletonLease,
}

pub(super) fn merge_completion_subject(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> ApiResult<MergeCompletionSubject> {
    let subject = current_body_subject(api, worker)?
        .ok_or_else(|| denied("MR completion requires the current Subject body"))?;
    let lease = api
        .store
        .require_current_worker_singleton_owner(api.workspace_id(), worker)?
        .ok_or_else(|| denied("MR completion requires the current Subject body"))?;
    Ok(MergeCompletionSubject { subject, lease })
}

impl MergeCompletionSubject {
    pub(super) fn complete(
        &self,
        api: &WorkspaceApi,
        source: &server_api::ServerRuntimeSource,
        store: &merge_request::MergeRequestStore,
        completion: merge_request::CompleteMergeRequest,
    ) -> ApiResult<merge_request::MergeEvent> {
        let gate = subjektiv_journal::lifecycle_lock(api, &self.subject)?;
        let _gate = gate
            .lock()
            .map_err(|_| Error::Store("Subject lifecycle lock poisoned".into()))?;
        let authority = WorkerAuthorityView::from(api);
        authority.refresh_permission_registry()?;
        let feature = open_subjektiv_store(api)?;
        feature.with_chat_transaction(&self.subject, |native| {
            Ok((|| -> ApiResult<_> {
                let registry = api.permission_registry.read().map_err(|_| Error::Config("current Feature registry unavailable".into()))?;
                let needed = ScopedPermission {
                    operation: "merge_request.complete".into(),
                    resource: PermissionResource::MergeRequest { workspace_id: api.workspace_id().into(), merge_request_id: completion.merge_request_id.clone() },
                };
                let admit = |connection: &rusqlite::Connection| -> std::result::Result<(), merge_request::MergeRequestError> {
                    let check = || -> ApiResult<()> {
                        let policy = crate::SqliteWorkspaceStore::subject_body_policy_on_connection(
                            connection, api.workspace_id(), &self.subject, &self.lease, native.policy_source(), source,
                        )?;
                        let policy = match policy {
                            server_api::authorization::SubjectPolicySource::Legacy(value) => CurrentSubjectPolicy::Legacy(value),
                            server_api::authorization::SubjectPolicySource::Feature(value) => CurrentSubjectPolicy::Canonical(value),
                        };
                        if !policy.allows_in_registry(&authority, &needed, false, &self.subject, &registry)? {
                            return Err(denied("Current Subject policy denies MR completion"));
                        }
                        Ok(())
                    };
                    check().map_err(|error| merge_request::MergeRequestError::Unauthorized(error.error.to_string()))
                };
                store.complete_with_admission(completion.clone(), admit).map_err(Error::from).map_err(Into::into)
            })())
        }).map_err(chat::domain)?
    }
}

pub(super) fn authorize_scope(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
    request: &OperationAuthorizationRequest,
) -> ApiResult<Option<PermissionResource>> {
    request.validate().map_err(denied)?;
    if let Some(workspace_id) = request.resource.workspace_id() {
        if workspace_id != api.config.workspace_id {
            return Err(denied("resource belongs to another Workspace"));
        }
    }
    let needed = ScopedPermission {
        operation: request.operation.clone(),
        resource: request.resource.clone(),
    };
    let authority = WorkerAuthorityView::from(api);
    authority.require_not_deleted(worker)?;
    let permissions = if let Some(permissions) = job_permissions(api, worker)? {
        permissions
    } else if let Some(grant) = authority.live_core_grant(worker)? {
        if authority.core_key_allowed(&grant, &needed.operation)? {
            return Ok(Some(needed.resource));
        }
        return Err(denied(format!(
            "operation `{}` is not granted by the current execution binding",
            needed.operation
        )));
    } else if let Some(grant) = authority.live_child_grant(worker)? {
        grant.permissions
    } else if let Some(subject) = authority.current_body_subject(worker)? {
        let Some(policy) = authority.policy(&subject)? else {
            return Err(denied("Subject permissions are unset"));
        };
        if matches!(policy, CurrentSubjectPolicy::Canonical(_)) {
            if policy.allows(&authority, &needed, false, &subject)? {
                // A key does not issue a broader resource capability. Return the
                // concrete operation context, leaving domain/provider checks intact.
                return Ok(Some(needed.resource));
            }
            if matches!(&needed.resource, PermissionResource::WorkerOperation { .. }) {
                if let CurrentSubjectPolicy::Canonical(ref canonical) = policy {
                    if let Some(constraints) = &canonical.legacy_constraints {
                        for permission in &constraints.execution {
                            if canonical_worker_operation(&permission.operation)
                                == Some(needed.operation.as_str())
                                && matches!(permission.resource, PermissionResource::Worker { .. })
                                && policy.allows(&authority, permission, false, &subject)?
                            {
                                return Ok(Some(needed.resource));
                            }
                        }
                    }
                }
            }
            return Err(denied(format!(
                "operation `{}` is not granted for the requested resource",
                request.operation
            )));
        }
        policy.legacy_read(&authority)?.execution
    } else {
        return Err(denied(
            "Worker execution authority is unbound; no ordinary-Worker compatibility allow",
        ));
    };
    // Read-only migration of saved target-scoped permissions. Do not mutate the
    // assignment/grant or use this projection for delegation; Backend separately
    // checks the original exact target at every control effect.
    if matches!(&needed.resource, PermissionResource::WorkerOperation { workspace_id }
        if workspace_id == api.workspace_id())
        && permissions.iter().any(|permission| {
            permission.validate().is_ok()
                && canonical_worker_operation(&permission.operation)
                    == Some(needed.operation.as_str())
                && matches!(permission.resource, PermissionResource::Worker { .. })
        })
    {
        return Ok(Some(needed.resource));
    }
    for permission in &permissions {
        if permission.operation == needed.operation
            && resources_cover(api, &permission.resource, &needed.resource)?
        {
            return Ok(Some(if permission.resource.covers(&needed.resource) {
                permission.resource.clone()
            } else {
                // Alias resolution proved exact identity; return the spelling the
                // caller requested rather than a scope it cannot lexically match.
                needed.resource.clone()
            }));
        }
    }
    Err(denied(format!(
        "operation `{}` is not granted for the requested resource",
        request.operation
    )))
}

pub(super) fn source_from_context(
    context: &server_api::ServerRequestContext,
) -> ApiResult<RuntimeWorkerRef> {
    let source = context
        .runtime_source
        .as_ref()
        .ok_or_else(|| denied("authorization requires a verified Runtime source"))?;
    let worker_id = source
        .worker_id
        .as_deref()
        .ok_or_else(|| denied("authorization requires Runtime-bound Worker identity"))?;
    Ok(RuntimeWorkerRef::new(&source.runtime_id, worker_id))
}

/// Resolves authority from the authenticated origin, independently of its enabled
/// Feature/tool set. A model cannot nominate a Subject or inherit body identity.
pub(super) fn prepare_delegation(
    api: &WorkspaceApi,
    source: &RuntimeWorkerRef,
    requested: Option<&WorkerDelegationRequest>,
    runtime_id: &str,
    profile: &str,
    profile_digest: &str,
    singleton_key: Option<&str>,
    subject_connection: bool,
) -> ApiResult<Option<WorkerExecutionGrant>> {
    // A deleted grant must never become an ordinary non-Subject delegation source.
    validate_worker(api, source)?;
    let child = live_child_grant(api, source)?;
    let body = if child.is_none() {
        current_body_subject(api, source)?
    } else {
        None
    };
    if child.is_none() && body.is_none() {
        if requested.is_some() {
            return Err(denied(
                "only an authenticated Subject delegation source can issue an execution grant",
            ));
        }
        return Ok(None);
    }
    if singleton_key.is_some() || subject_connection {
        return Err(denied(
            "delegated Workers cannot acquire a Subject body or singleton identity",
        ));
    }
    let requested = requested.ok_or_else(|| {
        denied("Subject delegation requires explicit least-authority permissions")
    })?;
    requested.validate().map_err(denied)?;
    enum Ceiling {
        Scoped(Vec<ScopedPermission>),
        Subject(CurrentSubjectPolicy),
    }
    let (subject_id, origin_runtime_id, origin_worker_id, source_change_id, ceiling) = match child {
        Some(grant) => (
            grant.subject_id,
            source.runtime_id.clone(),
            source.worker_id.clone(),
            grant.source_change_id,
            Ceiling::Scoped(grant.redelegation),
        ),
        None => {
            let subject = body.expect("checked Subject body");
            let source_policy = policy(api, &subject)?.ok_or_else(|| {
                denied(
                    "Subject permissions are unset; an authorized administrator must assign them",
                )
            })?;
            (
                subject,
                source.runtime_id.clone(),
                source.worker_id.clone(),
                source_policy.change_id().to_owned(),
                Ceiling::Subject(source_policy),
            )
        }
    };
    let authority = WorkerAuthorityView::from(api);
    for permission in requested
        .permissions
        .iter()
        .chain(requested.redelegation.iter())
    {
        let allowed = match &ceiling {
            Ceiling::Scoped(ceiling) => ceiling.iter().any(|allowed| allowed.covers(permission)),
            Ceiling::Subject(policy) => policy.allows(&authority, permission, true, &subject_id)?,
        };
        if !allowed {
            return Err(denied(
                "requested delegation exceeds explicit operations, resources or redelegation ceiling",
            ));
        }
    }
    if requested.redelegation.iter().any(|permission| {
        !requested
            .permissions
            .iter()
            .any(|allowed| allowed.covers(permission))
    }) {
        return Err(denied(
            "redelegation must be within this Worker's effective grant",
        ));
    }
    Ok(Some(WorkerExecutionGrant {
        subject_id,
        origin_runtime_id,
        origin_worker_id,
        source_change_id,
        runtime_id: runtime_id.to_owned(),
        worker_id: String::new(),
        profile: profile.to_owned(),
        profile_digest: profile_digest.to_owned(),
        permissions: requested.permissions.clone(),
        redelegation: requested.redelegation.clone(),
    }))
}

pub(super) fn revalidate_execution_grant(
    api: &WorkspaceApi,
    grant: &WorkerExecutionGrant,
) -> ApiResult<()> {
    let origin = RuntimeWorkerRef::new(&grant.origin_runtime_id, &grant.origin_worker_id);
    let requested = WorkerDelegationRequest {
        permissions: grant.permissions.clone(),
        redelegation: grant.redelegation.clone(),
    };
    let mut current = prepare_delegation(
        api,
        &origin,
        Some(&requested),
        &grant.runtime_id,
        &grant.profile,
        &grant.profile_digest,
        None,
        false,
    )?
    .ok_or_else(|| denied("execution grant origin lost its Subject authority"))?;
    current.worker_id = grant.worker_id.clone();
    if &current != grant {
        return Err(denied(
            "execution grant source or immutable delegation changed before use",
        ));
    }
    Ok(())
}

pub(super) fn bind_reserved_grant(
    api: &WorkspaceApi,
    grant: &WorkerExecutionGrant,
    worker_id: &str,
) -> ApiResult<()> {
    bind_reserved_grant_observed(api, grant, worker_id, || {})
}

fn bind_reserved_grant_observed(
    api: &WorkspaceApi,
    grant: &WorkerExecutionGrant,
    worker_id: &str,
    before_feature: impl FnOnce(),
) -> ApiResult<()> {
    let mut bound = grant.clone();
    bound.worker_id = worker_id.to_owned();
    revalidate_execution_grant(api, &bound)?;
    let store = open_subjektiv_store(api)?;
    before_feature();
    store
        .bind_worker_execution_grant_with_host_lease(&bound, || {
            // The Feature owner has acquired its actual connection/IMMEDIATE
            // transaction. Retain registry fencing through its COMMIT.
            let registry = api.permission_registry.read().map_err(|_| {
                subjektiv::SubjektivError::AuthorizationDenied(
                    "current Feature permission registry is unavailable".into(),
                )
            })?;
            let host = registry.host().clone();
            Ok((registry, host))
        })
        .map_err(subjektiv_store_error)?;
    Ok(())
}

#[cfg(test)]
pub(super) fn bind_reserved_grant_before_feature(
    api: &WorkspaceApi,
    grant: &WorkerExecutionGrant,
    worker_id: &str,
    observe: impl FnOnce(),
) -> ApiResult<()> {
    bind_reserved_grant_observed(api, grant, worker_id, observe)
}

/// Persist only the confirmed execution delegation's reply direction, never an
/// inferred inverse of an ordinary A -> B control grant. A reservation is not a
/// Worker registry row: this runs after normal creation has committed that row.
/// Initial Runtime execution may already have started; replies are unavailable
/// until this write, and initial input is not queued or redispatched to hide that
/// window. Spawn replay repairs a failed write under the same allocation identity
/// without replacing the Worker or reissuing a revoked saved grant.
pub(super) fn persist_reply_grant(
    api: &WorkspaceApi,
    controller: &RuntimeWorkerRef,
    child: &RuntimeWorkerRef,
    allocation_key: &str,
) -> ApiResult<()> {
    let authority = WorkerAuthorityView::from(api);
    authority.require_not_deleted(child)?;
    let origin = if let Some(bound) = authority.live_core_grant(child)? {
        use server_api::authorization::{CoreWorkerGrantParent, CoreWorkerGrantSource};
        let parent = match &bound.source {
            CoreWorkerGrantSource::LaunchPolicy { parent, .. }
            | CoreWorkerGrantSource::Delegation { parent } => parent,
            CoreWorkerGrantSource::Account { .. } => return Ok(()),
        };
        let (runtime_id, worker_id) = match parent {
            CoreWorkerGrantParent::SubjectBody {
                runtime_id,
                worker_id,
                ..
            }
            | CoreWorkerGrantParent::LegacySubjectGrant {
                runtime_id,
                worker_id,
                ..
            }
            | CoreWorkerGrantParent::WorkerGrant {
                runtime_id,
                worker_id,
                ..
            } => (runtime_id, worker_id),
        };
        RuntimeWorkerRef::new(runtime_id, worker_id)
    } else if let Some(bound) = authority.live_child_grant(child)? {
        RuntimeWorkerRef::new(&bound.origin_runtime_id, &bound.origin_worker_id)
    } else {
        return Ok(()); // Unbound Workers do not acquire reverse control.
    };
    if &origin != controller {
        return Err(denied(
            "reply grant origin does not match authenticated spawn source",
        ));
    }
    if api
        .store
        .get_worker_registry(api.workspace_id(), child)?
        .is_none()
    {
        return Err(denied(
            "reply grant requires the committed Worker registry identity",
        ));
    }
    api.store
        .create_worker_control_grant(&WorkerControlGrantRecord {
            workspace_id: api.workspace_id().into(),
            grant_id: new_id("wcg"),
            controller: child.clone(),
            subject: origin,
            relation: "reply".into(),
            origin: "execution_grant".into(),
            permissions: vec!["notify".into()],
            operation_id: format!("worker-reply:{allocation_key}"),
            created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            revoked_at: None,
        })?;
    Ok(())
}

/// Host-owned binding for an already authenticated Backend operation. No model
/// input can choose the captured Worker or turn a shared client into a grant.
#[derive(Clone)]
struct BoundOperationClient {
    api: WorkspaceApi,
    worker: RuntimeWorkerRef,
}
impl std::fmt::Debug for BoundOperationClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundOperationClient")
            .field("worker", &self.worker)
            .finish_non_exhaustive()
    }
}
// Both bindings select closed facts from typed authority errors, never Display
// text or HTTP status. Private causes share a reference with public diagnostics.
pub(super) fn authorization_failure(
    error: &ApiError,
    verification: workdir::authorization::HostAuthorizationVerification,
) -> workdir::authorization::HostAuthorizationFailure {
    use workdir::authorization::{
        HostAuthorizationClassification as C, HostAuthorizationFailure as F,
        HostAuthorizationReason as R,
    };
    let (classification, reason, private_cause) = match &error.error {
        Error::WorkspacePermissionDenied(_) => (C::Denied, R::HostDenied, "permission_denied"),
        Error::DbCapacityExceeded => (C::Unavailable, R::HostUnavailable, "db_capacity_exceeded"),
        Error::DbExecutorUnavailable => (
            C::Unavailable,
            R::HostUnavailable,
            "db_executor_unavailable",
        ),
        Error::DbOperationOutcomeUnknown => (
            C::Unavailable,
            R::HostUnavailable,
            "db_operation_outcome_unknown",
        ),
        Error::Sqlite(_) => (C::Unavailable, R::HostUnavailable, "sqlite_unavailable"),
        Error::SubjektivStorage(_) => (
            C::Unavailable,
            R::HostUnavailable,
            "subject_storage_unavailable",
        ),
        Error::Io(_) => (
            C::Unavailable,
            R::HostUnavailable,
            "authority_io_unavailable",
        ),
        Error::Config(_) => (
            C::Unavailable,
            R::HostUnavailable,
            "authority_configuration_unavailable",
        ),
        Error::Store(_) => (
            C::Unavailable,
            R::HostUnavailable,
            "authority_store_unavailable",
        ),
        _ => (C::RequestFailed, R::RequestFailed, "other"),
    };
    let diagnostic = F {
        classification,
        reason,
        verification,
        request_ref: Some(workdir::diagnostic::OperationRef::fresh()),
    };
    tracing::warn!(
        event = "host_operation_authorization_failed",
        operation_ref = ?workdir::diagnostic::current(),
        correlation = ?workdir::diagnostic::correlation(),
        request_ref = ?diagnostic.request_ref,
        reason = diagnostic.reason.as_str(),
        verification = diagnostic.verification.as_str(),
        classification = ?diagnostic.classification,
        private_cause,
        "Host authorization was not established; provider not dispatched"
    );
    diagnostic
}

pub(super) fn bound_authorization_error(error: ApiError) -> worker::WorkspaceClientError {
    worker::WorkspaceClientError::AuthorizationFailed(authorization_failure(
        &error,
        workdir::authorization::HostAuthorizationVerification::Unverified,
    ))
}

pub(super) fn http_authorization_error(
    error: ApiError,
    verification: workdir::authorization::HostAuthorizationVerification,
) -> server_api::RepositoryApiError {
    use workdir::authorization::HostAuthorizationClassification as C;
    let diagnostic = authorization_failure(&error, verification);
    let status = match diagnostic.classification {
        C::Denied => 403,
        C::Unavailable => 503,
        _ => 500,
    };
    let mut response = server_api::RepositoryApiError::new(
        status,
        "Host authorization failed",
        "Host authorization was not established; this response does not grant execution authority",
        Vec::new(),
    );
    response.authorization = Some(diagnostic);
    response
}

impl worker::WorkspaceClient for BoundOperationClient {
    fn workspace_id(&self) -> Option<&str> {
        Some(&self.api.config.workspace_id)
    }
    fn kind(&self) -> &str {
        "backend-bound-operation"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        _: worker::WorkspaceRequest,
    ) -> std::result::Result<worker::WorkspaceResponse, worker::WorkspaceClientError> {
        Err(worker::WorkspaceClientError::Unavailable(
            "this binding provides authorization only".into(),
        ))
    }
    fn authorize_operation(
        &self,
        operation: &str,
        resource: &PermissionResource,
    ) -> std::result::Result<(), worker::WorkspaceClientError> {
        authorize(
            &self.api,
            &self.worker,
            &OperationAuthorizationRequest {
                operation: operation.into(),
                resource: resource.clone(),
            },
        )
        .map_err(bound_authorization_error)
    }
    fn authorize_operation_scope(
        &self,
        operation: &str,
        resource: &PermissionResource,
    ) -> std::result::Result<Option<PermissionResource>, worker::WorkspaceClientError> {
        authorize_scope(
            &self.api,
            &self.worker,
            &OperationAuthorizationRequest {
                operation: operation.into(),
                resource: resource.clone(),
            },
        )
        .map_err(bound_authorization_error)
    }
}

pub(super) fn bind_operation_client(
    api: &WorkspaceApi,
    worker: &RuntimeWorkerRef,
) -> Arc<dyn worker::WorkspaceClient> {
    Arc::new(BoundOperationClient {
        api: api.clone(),
        worker: worker.clone(),
    })
}

pub(super) async fn interrupt_subject_workers(
    api: &WorkspaceApi,
    subject_id: &str,
) -> Vec<server_api::SubjectPermissionInterruption> {
    let mut workers = BTreeSet::new();
    let collected = (|| -> ApiResult<()> {
        for grant in open_subjektiv_store(api)?
            .list_subject_worker_execution_grants(subject_id)
            .map_err(subjektiv_store_error)?
        {
            workers.insert((grant.runtime_id, grant.worker_id));
        }
        let key = crate::subjektiv::subject_worker_singleton_key(subject_id)
            .map_err(subjektiv_store_error)?;
        if let Some(body) = api
            .store
            .current_worker_singleton_owner(&api.config.workspace_id, &key)?
        {
            workers.insert((body.worker.runtime_id, body.worker.worker_id));
        }
        Ok(())
    })();
    if let Err(error) = collected {
        return vec![server_api::SubjectPermissionInterruption {
            runtime_id: String::new(),
            worker_id: String::new(),
            cancellation_accepted: false,
            backend_command_sessions_closed: false,
            diagnostics: vec![format!(
                "permissions committed; interruption targets could not be fully collected: {}",
                error.error
            )],
        }];
    }
    let mut results = Vec::new();
    for (runtime_id, worker_id) in workers {
        let worker = RuntimeWorkerRef::new(&runtime_id, &worker_id);
        let mut evidence = server_api::SubjectPermissionInterruption {
            runtime_id,
            worker_id,
            cancellation_accepted: false,
            backend_command_sessions_closed: false,
            diagnostics: Vec::new(),
        };
        let cancellation_api = api.clone();
        let cancellation_worker = worker.clone();
        let cancellation = match api.host_executors.host() {
            Ok(host) => host.run(move || -> ApiResult<_> {
                Ok(cancellation_api.runtime.cancel_worker(&cancellation_worker, WorkerLifecycleRequest {
                    stop_intent: None,
                    reason: Some("Subject permission assignment changed; new operations are fenced".into()),
                }).map_err(RuntimeRegistryError::into_error)?)
            }).await,
            Err(error) => Err(error.into()),
        };
        match cancellation {
            Ok(result) => {
                evidence.cancellation_accepted =
                    result.state == InternalWorkerOperationState::Accepted;
                evidence.diagnostics.extend(
                    result
                        .diagnostics
                        .into_iter()
                        .map(|diagnostic| diagnostic.message),
                );
            }
            Err(error) => evidence.diagnostics.push(format!(
                "Runtime cancellation acceptance unknown or rejected: {}",
                error.error
            )),
        }
        let session_lock = current_worker_session_lock(api, &worker);
        let _session_guard = session_lock.lock().await;
        match close_worker_workdir_sessions(&api.workdir_sessions, &worker).await {
            Ok(()) => evidence.backend_command_sessions_closed = true,
            Err(error) => evidence
                .diagnostics
                .push(format!("Backend command cleanup not confirmed: {error}")),
        }
        results.push(evidence);
    }
    results
}

impl WorkspaceApi {
    /// Trusted Host plan creation uses the same identity as live Plugin operations.
    /// Principal and delegation are derived here, never accepted from public JSON.
    pub async fn plugin_execution_identity(
        &self,
        worker: &RuntimeWorkerRef,
    ) -> crate::Result<crate::plugin_plan::HostExecutionIdentity> {
        self.store
            .get_workspace_runtime_binding(self.workspace_id(), &worker.runtime_id)
            .await?
            .filter(|binding| binding.revoked_at.is_none())
            .ok_or_else(|| {
                Error::WorkspacePermissionDenied("Plugin Runtime trust revoked".into())
            })?;
        let api = self.clone();
        let worker = worker.clone();
        self.host_executors
            .host()?
            .run(move || {
                let member = api.store.get_worker_registry(api.workspace_id(), &worker)?;
                let reserved = api
                    .store
                    .has_active_worker_create_reservation(api.workspace_id(), &worker)?;
                if member.is_none() && !reserved {
                    return Err(Error::WorkspacePermissionDenied(
                        "Plugin Worker is not registered".into(),
                    ));
                }
                api.store
                    .require_current_worker_singleton_owner(api.workspace_id(), &worker)?;
                let summary = api.runtime.worker(&worker).map_err(|_| {
                    Error::WorkspacePermissionDenied("Plugin Worker unavailable".into())
                })?;
                if summary.workspace.workspace_id.as_deref() != Some(api.workspace_id()) {
                    return Err(Error::WorkspacePermissionDenied(
                        "foreign Plugin Worker".into(),
                    ));
                }
                super::plugin_host::with_authority_database(&api, || {
                    plugin_execution_identity(&api, &worker).map_err(|error| error.error)
                })
            })
            .await
    }
}

pub(super) fn administration_actor(
    context: &server_api::ServerRequestContext,
) -> ApiResult<&RequestActor> {
    if context.runtime_source.is_some() || context.worker_source.is_some() {
        return Err(denied(
            "Subject permission administration is not a Worker capability",
        ));
    }
    context
        .actor
        .as_ref()
        .ok_or_else(|| denied("Subject permission administration requires an authenticated owner"))
}

#[derive(Clone, Copy)]
pub(super) enum JournalAttemptEffect {
    PrepareInput,
    ConfirmInputDelivery,
    ReconcileCompletion,
}

impl JournalAttemptEffect {
    fn operation(self) -> &'static str {
        match self {
            Self::PrepareInput | Self::ConfirmInputDelivery => "journal.job.input.supply",
            Self::ReconcileCompletion => "journal.finish",
        }
    }
}

enum SubjectEffectPrincipal {
    Worker(RuntimeWorkerRef),
    JournalSource {
        worker: RuntimeWorkerRef,
        binding_id: String,
    },
    RecordingJobSource(Box<crate::store::BackendJobRecordingInput>),
    RetainedJournalSource {
        attribution: crate::subjektiv::SubjectSessionAttribution,
        progress: Box<subjektiv_journal::RetainedSourceProgress>,
    },
    JournalAttempt {
        job: Box<crate::backend_job::BackendJobRecord>,
        attempt: Box<BackendJobAttemptRecord>,
        effect: JournalAttemptEffect,
    },
}

struct SubjectEffectAuthority {
    api: WorkspaceApi,
    principal: SubjectEffectPrincipal,
    subject: String,
    operation: String,
    runtime_source: Option<server_api::ServerRuntimeSource>,
    #[cfg(test)]
    before_registry: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    after_reservation: Option<Arc<dyn Fn() + Send + Sync>>,
}
impl subjektiv::effect_admission::SubjectEffectAuthority for SubjectEffectAuthority {
    fn enter<'a>(
        &'a self,
        admission: &subjektiv::effect_admission::SubjectEffectAdmission<'_>,
    ) -> subjektiv::Result<Box<dyn 'a + subjektiv::effect_admission::SubjectEffectLease>> {
        let reject = |error: ApiError| match error.error {
            Error::WorkspacePermissionDenied(message) | Error::RepositoryConflict(message) => {
                subjektiv::SubjektivError::AuthorizationDenied(message)
            }
            error => subjektiv::SubjektivError::Storage(
                feature_storage::FeatureStorageError::operation(error.to_string()),
            ),
        };
        // Admission order: Feature DB -> catalog registry -> Host writer. Resolve
        // through that already held transaction, never a recursive catalog writer.
        #[cfg(test)]
        if let Some(observe) = &self.before_registry {
            observe();
        }
        #[cfg(test)]
        if let Some(observe) = &self.api.subject_effect_admission_observer {
            observe(&self.operation);
        }
        let mut registry = self.api.permission_registry.write().map_err(|_| {
            subjektiv::SubjektivError::AuthorizationDenied("Feature registry is unavailable".into())
        })?;
        let catalog = Arc::new(
            self.api
                .config_store
                .subject_authority_reader()
                .map_err(|error| reject(error.into()))?,
        );
        #[cfg(test)]
        if let Some(observe) = &self.after_reservation {
            observe();
        }
        // All Host reads, including the canonical provider and nested Job/owner
        // checks, must share the reserved connection rather than the ordinary one.
        let mut api = self.api.clone();
        api.config_store = catalog.clone();
        api.store = catalog.clone();
        let authority = WorkerAuthorityView::from(&api);
        if let Some(source) = &self.runtime_source {
            let worker = match &self.principal {
                SubjectEffectPrincipal::Worker(worker)
                | SubjectEffectPrincipal::JournalSource { worker, .. } => worker,
                _ => {
                    return Err(subjektiv::SubjektivError::AuthorizationDenied(
                        "Runtime source cannot authorize internal Journal recovery".into(),
                    ));
                }
            };
            catalog
                .with_conn(|connection| {
                    crate::SqliteWorkspaceStore::require_authenticated_subject_request(
                        connection,
                        api.workspace_id(),
                        source,
                        worker,
                    )
                })
                .map_err(|error| reject(error.into()))?;
        }
        catalog
            .with_conn(|connection| {
                catalog.sync_plugin_permission_registry_in_connection(
                    connection,
                    &authority.plugin_artifact_root,
                    api.workspace_id(),
                    &mut registry,
                )
            })
            .map_err(|error| reject(error.into()))?;
        let source = admission
            .current_policy_with_canonical_source(
                &self.subject,
                Arc::new(crate::subject_policy_source::CanonicalSubjectPolicySource {
                    store: catalog.as_ref().clone(),
                    host: registry.host().clone(),
                }),
            )?
            .ok_or_else(|| {
                subjektiv::SubjektivError::AuthorizationDenied("Subject policy is unset".into())
            })?;
        let requested = ScopedPermission {
            operation: self.operation.clone(),
            resource: PermissionResource::Subject {
                workspace_id: self.api.workspace_id().into(),
                subject_id: self.subject.clone(),
            },
        };
        let worker = match &self.principal {
            SubjectEffectPrincipal::Worker(worker) => {
                if journal_recording_admission_operation(&self.operation) {
                    let binding = api
                        .store
                        .worker_registry_projection(api.workspace_id(), worker)
                        .map_err(|error| reject(error.into()))?
                        .and_then(|projection| projection.job)
                        .ok_or_else(|| {
                            reject(denied(
                                "Journal recording requires exact source binding authority",
                            ))
                        })?;
                    let job = api
                        .store
                        .get_backend_job(api.workspace_id(), &binding.job_id)
                        .map_err(|error| reject(error.into()))?
                        .ok_or_else(|| reject(denied("Journal recording Job is missing")))?;
                    if job.request.grants.subjektiv_journal.is_none() {
                        return Err(reject(denied(
                            "Journal recording requires a saved Journal grant",
                        )));
                    }
                    catalog
                        .with_conn(|connection| {
                            crate::store::require_journal_job_recording_admission(
                                connection,
                                api.workspace_id(),
                                &job.request,
                            )
                        })
                        .map_err(|error| reject(error.into()))?;
                }
                worker
            }
            SubjectEffectPrincipal::JournalSource { worker, binding_id } => {
                if self.operation != "journal.recording.request" {
                    return Err(reject(denied(
                        "Journal source authority cannot mutate recording Jobs",
                    )));
                }
                if !admission.writer_active(&subjektiv::journal::JournalWriterBinding {
                    subject_id: self.subject.clone(),
                    runtime_id: worker.runtime_id.clone(),
                    worker_id: worker.worker_id.clone(),
                    binding_id: binding_id.clone(),
                })? {
                    return Err(reject(denied(
                        "Journal source writer lifetime is not active",
                    )));
                }
                catalog
                    .with_conn(|connection| {
                        crate::store::require_recording_body_admission(
                            connection,
                            api.workspace_id(),
                            &self.subject,
                            worker,
                            binding_id,
                        )
                    })
                    .map_err(|error| reject(error.into()))?;
                worker
            }
            SubjectEffectPrincipal::RecordingJobSource(input) => {
                catalog
                    .with_conn(|connection| {
                        crate::store::require_recording_body_admission(
                            connection,
                            api.workspace_id(),
                            &input.scope.subject_id,
                            &input.scope.worker,
                            &input.scope.binding_id,
                        )
                    })
                    .map_err(|error| reject(error.into()))?;
                let current = api
                    .config_store
                    .get_backend_job_recording_input(api.workspace_id(), &input.job_id)
                    .map_err(|error| reject(error.into()))?;
                let job = api
                    .store
                    .get_backend_job(api.workspace_id(), &input.job_id)
                    .map_err(|error| reject(error.into()))?;
                if current.as_ref() != Some(input.as_ref())
                    || job.is_none_or(|job| job.state != BackendJobState::Pending)
                    || input.scope.subject_id != self.subject
                    || self.operation != "journal.recording.request"
                    || !CurrentSubjectPolicy::Canonical(source)
                        .allows_in_registry(&authority, &requested, false, &self.subject, &registry)
                        .map_err(reject)?
                {
                    return Err(subjektiv::SubjektivError::AuthorizationDenied(
                        "Recording Job input ownership or current policy changed".into(),
                    ));
                }
                return Ok(Box::new((catalog, registry)));
            }
            SubjectEffectPrincipal::RetainedJournalSource {
                attribution,
                progress,
            } => {
                let binding = &progress.binding;
                catalog
                    .with_conn(|connection| {
                        crate::store::require_recording_body_admission(
                            connection,
                            api.workspace_id(),
                            &binding.subject_id,
                            &progress.worker,
                            &binding.writer_binding_id,
                        )
                    })
                    .map_err(|error| reject(error.into()))?;
                let current = subjektiv_journal::retained_source_progress(&api, attribution)
                    .map_err(|error| reject(error.into()))?;
                if &current != progress.as_ref()
                    || self.operation != "journal.recording.request"
                    || !CurrentSubjectPolicy::Canonical(source)
                        .allows_in_registry(&authority, &requested, false, &self.subject, &registry)
                        .map_err(reject)?
                {
                    return Err(subjektiv::SubjektivError::AuthorizationDenied(
                        "Retained Journal source or current policy changed".into(),
                    ));
                }
                return Ok(Box::new((catalog, registry)));
            }
            SubjectEffectPrincipal::JournalAttempt {
                job,
                attempt,
                effect,
            } => {
                let validate = || -> ApiResult<()> {
                    let current = api
                        .store
                        .get_backend_job(api.workspace_id(), &job.request.job_id)?
                        .ok_or_else(|| denied("Journal Job no longer exists"))?;
                    let current_attempt = api
                        .store
                        .get_backend_job_attempt(
                            api.workspace_id(),
                            &job.request.job_id,
                            &attempt.attempt_id,
                        )?
                        .ok_or_else(|| denied("Journal attempt no longer exists"))?;
                    if current.workspace_id != api.workspace_id()
                        || current.request != job.request
                        || current.input_digest != job.input_digest
                        || current.intent_fingerprint != job.intent_fingerprint
                        || current.current_attempt != attempt.attempt
                        || current.state != BackendJobState::Pending
                        || &current_attempt != attempt.as_ref()
                        || current_attempt.state.terminal()
                        || current_attempt.input_digest != current.input_digest
                        || current
                            .request
                            .grants
                            .subjektiv_journal
                            .as_ref()
                            .is_none_or(|grant| grant.subject_id != self.subject)
                        || self.operation != effect.operation()
                    {
                        return Err(denied("Journal saved effect authority changed"));
                    }
                    current.load_executable_request()?;
                    // Receipt confirmation and completion reconciliation may settle
                    // effects already committed before approval. Only preparation
                    // admits new input; authenticated live writes are fenced above.
                    if matches!(effect, JournalAttemptEffect::PrepareInput) {
                        catalog.with_conn(|connection| {
                            crate::store::require_journal_job_recording_admission(
                                connection,
                                api.workspace_id(),
                                &current.request,
                            )
                        })?;
                    }
                    let policy = CurrentSubjectPolicy::Canonical(source.clone());
                    if !policy.allows_in_registry(
                        &authority,
                        &requested,
                        false,
                        &self.subject,
                        &registry,
                    )? {
                        return Err(denied("Current policy denies the saved Journal effect"));
                    }
                    if self.operation == "journal.job.input.supply" {
                        // A saved Runtime delivery receipt remains reconcilable after
                        // the supply deadline; it neither resends input nor extends it.
                        if matches!(effect, JournalAttemptEffect::PrepareInput)
                            && chrono::DateTime::parse_from_rfc3339(&current_attempt.deadline_at)
                                .map_err(|error| Error::Store(error.to_string()))?
                                <= Utc::now()
                        {
                            return Err(denied("Journal input attempt deadline expired"));
                        }
                        let read = ScopedPermission {
                            operation: "journal.job.input.read".into(),
                            resource: requested.resource.clone(),
                        };
                        if !policy.allows_in_registry(
                            &authority,
                            &read,
                            false,
                            &self.subject,
                            &registry,
                        )? {
                            return Err(denied("Current policy denies saved Journal input read"));
                        }
                    }
                    Ok(())
                };
                validate().map_err(reject)?;
                return Ok(Box::new((catalog, registry)));
            }
        };
        let permissions = job_permissions_with_policy(
            &api,
            worker,
            |subject| {
                if subject != self.subject {
                    return Err(denied("Subject Job Subject changed"));
                }
                Ok(Some(CurrentSubjectPolicy::Canonical(source.clone())))
            },
            Some(&registry),
        )
        .map_err(reject)?;
        if let Some(permissions) = permissions {
            if !permissions
                .iter()
                .any(|permission| permission.covers(&requested))
            {
                return Err(subjektiv::SubjektivError::AuthorizationDenied(
                    "Subject operation is outside the live Job grant".into(),
                ));
            }
        } else {
            if authority
                .current_body_subject(worker)
                .map_err(reject)?
                .as_deref()
                != Some(self.subject.as_str())
            {
                let owner = api
                    .store
                    .require_current_worker_singleton_owner(api.workspace_id(), worker)
                    .map_err(|error| {
                        subjektiv::SubjektivError::AuthorizationDenied(error.to_string())
                    })?;
                if owner.is_none_or(|owner| {
                    owner.key
                        != format!("{SUBJEKTIV_CONSOLIDATION_SINGLETON_PREFIX}{}", self.subject)
                }) {
                    return Err(subjektiv::SubjektivError::AuthorizationDenied(
                        "Subject effect Worker ownership changed".into(),
                    ));
                }
            }
            if !CurrentSubjectPolicy::Canonical(source)
                .allows_in_registry(&authority, &requested, false, &self.subject, &registry)
                .map_err(reject)?
            {
                return Err(subjektiv::SubjektivError::AuthorizationDenied(
                    "Current policy denies the Subject operation".into(),
                ));
            }
        }
        Ok(Box::new((catalog, registry)))
    }
}

fn journal_recording_admission_operation(operation: &str) -> bool {
    matches!(
        operation,
        "journal.recording.request"
            | "journal.job.input.read"
            | "journal.job.input.supply"
            | "journal.entry.create"
            | "journal.entry.fix"
            | "journal.entry.rewrite"
            | "journal.position.update"
            | "journal.unchanged.confirm"
            | "journal.checkpoint"
            | "journal.finish"
    )
}

/// Bind live source acceptance to the exact writer lifetime. The native catalog
/// reservation serializes its admission with persisted discard approval; a prior
/// precheck or lifecycle observation alone cannot authorize source acceptance.
pub(super) fn journal_source_effect_store(
    api: &WorkspaceApi,
    store: &subjektiv::SubjektivStore,
    binding: &subjektiv::journal::JournalWriterBinding,
    source: Option<&server_api::ServerRuntimeSource>,
) -> subjektiv::SubjektivStore {
    store.with_subject_effect_authority(Arc::new(SubjectEffectAuthority {
        api: api.clone(),
        principal: SubjectEffectPrincipal::JournalSource {
            worker: RuntimeWorkerRef::new(&binding.runtime_id, &binding.worker_id),
            binding_id: binding.binding_id.clone(),
        },
        subject: binding.subject_id.clone(),
        operation: "journal.recording.request".into(),
        runtime_source: source.cloned(),
        #[cfg(test)]
        before_registry: None,
        #[cfg(test)]
        after_reservation: None,
    }))
}

/// Source admission is bounded by a durable retention handoff and current Subject
/// policy, never by an original or successor body's execution permissions.
pub(super) fn retained_journal_source_store(
    api: &WorkspaceApi,
    store: &subjektiv::SubjektivStore,
    attribution: &crate::subjektiv::SubjectSessionAttribution,
    progress: subjektiv_journal::RetainedSourceProgress,
) -> ApiResult<subjektiv::SubjektivStore> {
    let subject = &attribution.subject_id;
    let permission = ScopedPermission {
        operation: "journal.recording.request".into(),
        resource: PermissionResource::Subject {
            workspace_id: api.workspace_id().into(),
            subject_id: subject.clone(),
        },
    };
    let policy = policy(api, subject)?.ok_or_else(|| denied("Subject permissions are unset"))?;
    if !policy.allows(&WorkerAuthorityView::from(api), &permission, false, subject)? {
        return Err(denied(
            "Current policy denies retained Journal source admission",
        ));
    }
    Ok(
        store.with_subject_effect_authority(Arc::new(SubjectEffectAuthority {
            api: api.clone(),
            principal: SubjectEffectPrincipal::RetainedJournalSource {
                attribution: attribution.clone(),
                progress: Box::new(progress),
            },
            subject: subject.clone(),
            operation: permission.operation,
            runtime_source: None,
            #[cfg(test)]
            before_registry: None,
            #[cfg(test)]
            after_reservation: None,
        })),
    )
}

/// The finite original bytes are owned by a saved Host Job. Neither a removed
/// producer nor a successor body is borrowed as authority for the next prefix.
pub(super) fn recording_job_source_store(
    api: &WorkspaceApi,
    store: &subjektiv::SubjektivStore,
    input: &crate::store::BackendJobRecordingInput,
) -> ApiResult<subjektiv::SubjektivStore> {
    let subject = &input.scope.subject_id;
    let permission = ScopedPermission {
        operation: "journal.recording.request".into(),
        resource: PermissionResource::Subject {
            workspace_id: api.workspace_id().into(),
            subject_id: subject.clone(),
        },
    };
    let current_policy =
        policy(api, subject)?.ok_or_else(|| denied("Subject permissions are unset"))?;
    if !current_policy.allows(&WorkerAuthorityView::from(api), &permission, false, subject)? {
        return Err(denied("Current policy denies Job-owned recording input"));
    }
    Ok(
        store.with_subject_effect_authority(Arc::new(SubjectEffectAuthority {
            api: api.clone(),
            principal: SubjectEffectPrincipal::RecordingJobSource(Box::new(input.clone())),
            subject: subject.clone(),
            operation: permission.operation,
            runtime_source: None,
            #[cfg(test)]
            before_registry: None,
            #[cfg(test)]
            after_reservation: None,
        })),
    )
}

/// Internal prepare/recovery owns a saved attempt, not a source Worker. Native
/// admission holds the same policy/catalog fences as authenticated Job effects.
pub(super) fn journal_attempt_effect_store(
    api: &WorkspaceApi,
    store: &subjektiv::SubjektivStore,
    job: &crate::backend_job::BackendJobRecord,
    attempt: &BackendJobAttemptRecord,
    effect: JournalAttemptEffect,
) -> Result<subjektiv::SubjektivStore> {
    let grant = job
        .request
        .grants
        .subjektiv_journal
        .as_ref()
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied("Journal effect requires a saved grant".into())
        })?;
    Ok(
        store.with_subject_effect_authority(Arc::new(SubjectEffectAuthority {
            api: api.clone(),
            principal: SubjectEffectPrincipal::JournalAttempt {
                job: Box::new(job.clone()),
                attempt: Box::new(attempt.clone()),
                effect,
            },
            subject: grant.subject_id.clone(),
            operation: effect.operation().into(),
            runtime_source: None,
            #[cfg(test)]
            before_registry: None,
            #[cfg(test)]
            after_reservation: None,
        })),
    )
}

#[cfg(test)]
pub(super) fn subject_effect_store(
    api: &WorkspaceApi,
    store: &subjektiv::SubjektivStore,
    worker: &RuntimeWorkerRef,
    subject: &str,
    operation: &str,
) -> subjektiv::SubjektivStore {
    store.with_subject_effect_authority(Arc::new(SubjectEffectAuthority {
        api: api.clone(),
        principal: SubjectEffectPrincipal::Worker(worker.clone()),
        subject: subject.into(),
        operation: operation.into(),
        runtime_source: None,
        #[cfg(test)]
        before_registry: None,
        #[cfg(test)]
        after_reservation: None,
    }))
}

/// Retain the binding from the authenticated request projection, never a fresh
/// trust lookup. Trusted internal/non-request stores do not fabricate this source.
pub(super) fn authenticated_subject_effect_store(
    api: &WorkspaceApi,
    store: &subjektiv::SubjektivStore,
    worker: &RuntimeWorkerRef,
    subject: &str,
    operation: &str,
    source: &server_api::ServerRuntimeSource,
) -> subjektiv::SubjektivStore {
    store.with_subject_effect_authority(Arc::new(SubjectEffectAuthority {
        api: api.clone(),
        principal: SubjectEffectPrincipal::Worker(worker.clone()),
        subject: subject.into(),
        operation: operation.into(),
        runtime_source: Some(source.clone()),
        #[cfg(test)]
        before_registry: None,
        #[cfg(test)]
        after_reservation: None,
    }))
}

#[cfg(test)]
pub(super) fn memory_effect_store_before_registry(
    api: &WorkspaceApi,
    store: &subjektiv::SubjektivStore,
    worker: &RuntimeWorkerRef,
    subject: &str,
    operation: &str,
    observe: Arc<dyn Fn() + Send + Sync>,
) -> subjektiv::SubjektivStore {
    store.with_subject_effect_authority(Arc::new(SubjectEffectAuthority {
        api: api.clone(),
        principal: SubjectEffectPrincipal::Worker(worker.clone()),
        subject: subject.into(),
        operation: operation.into(),
        runtime_source: None,
        before_registry: Some(observe),
        after_reservation: None,
    }))
}

#[cfg(test)]
pub(super) fn memory_effect_store_after_reservation(
    api: &WorkspaceApi,
    store: &subjektiv::SubjektivStore,
    worker: &RuntimeWorkerRef,
    subject: &str,
    operation: &str,
    observe: Arc<dyn Fn() + Send + Sync>,
) -> subjektiv::SubjektivStore {
    store.with_subject_effect_authority(Arc::new(SubjectEffectAuthority {
        api: api.clone(),
        principal: SubjectEffectPrincipal::Worker(worker.clone()),
        subject: subject.into(),
        operation: operation.into(),
        runtime_source: None,
        before_registry: None,
        after_reservation: Some(observe),
    }))
}

/// The caller holds Subject lifecycle ownership. All Server-owned facts and
/// current policy/shared-set resolution use the binding transaction, never a
/// recursive Store read or a cached authorization decision.
pub(super) fn authorize_management_owner(
    api: &WorkspaceApi,
    subject: &str,
    connection: &rusqlite::Connection,
    owner_key: &str,
    controller: &RuntimeWorkerRef,
) -> ApiResult<()> {
    let authority = WorkerAuthorityView::from(api);
    let native = authority.subject_store()?;
    if !native
        .subject(subject)
        .map_err(subjektiv_store_error)?
        .is_some_and(|value| value.state == crate::subjektiv::SubjectState::Active)
    {
        return Err(denied("Management owner Subject is not active"));
    }
    let expected = format!("{}{}", subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX, subject);
    if owner_key != expected {
        return Err(denied("Management owner differs from admitted Subject"));
    }
    let deleting: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM subject_deletion_workers WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3)",
        rusqlite::params![api.workspace_id(),controller.runtime_id,controller.worker_id], |r|r.get(0)).map_err(Error::from)?;
    if deleting {
        return Err(denied("Management owner is being deleted"));
    }
    Ok(())
}

pub(super) fn authorize_management_connection(
    api: &WorkspaceApi,
    subject: &str,
    connection: &rusqlite::Connection,
    request: &worker::feature::contracts::WorkerManagementConnection,
    registry: &worker::feature::permissions::FeaturePermissionRegistry,
    operation: Option<&str>,
) -> Result<()> {
    use server_api::authorization::{CoreWorkerGrantParent, CoreWorkerGrantSource};
    let check = || -> ApiResult<()> {
        authorize_management_owner(
            api,
            subject,
            connection,
            &request.owner_key,
            &request.controller,
        )?;
        if let Some(operation) = operation {
            let policy = crate::subject_policy::current(connection, api.workspace_id(), subject)?
                .ok_or_else(|| denied("Management owner has no current policy"))?;
            let host = crate::subject_policy::configured_host(
                connection,
                api.workspace_id(),
                registry.host(),
            )?;
            let needed = ScopedPermission {
                operation: operation.into(),
                resource: PermissionResource::Workspace {
                    workspace_id: api.workspace_id().into(),
                },
            };
            if !CurrentSubjectPolicy::Canonical(policy).allows_using(
                &needed,
                false,
                subject,
                |operation, assignment| {
                    key_allowed_with_host(
                        api.workspace_id(),
                        registry,
                        &host,
                        operation,
                        assignment,
                    )
                },
                // Both actual collection operations are Workspace-scoped; no alias lookup.
                |granted, requested| Ok(granted.covers(requested)),
            )? {
                return Err(denied(
                    "Current Subject policy denies management connection",
                ));
            }
        }
        let child: (String,String) = connection.query_row(
            "SELECT subject_runtime_id,subject_worker_id FROM worker_control_grants WHERE workspace_id=?1 AND grant_id=?2",
            rusqlite::params![api.workspace_id(),request.spawn_grant_id],|r|Ok((r.get(0)?,r.get(1)?))).map_err(Error::from)?;
        let execution =
            crate::launch_policy::core_grant(connection, api.workspace_id(), &child.0, &child.1)?
                .ok_or_else(|| denied("Management spawn provenance is unavailable"))?;
        match execution.source {
            CoreWorkerGrantSource::Delegation {
                parent: CoreWorkerGrantParent::SubjectBody { subject_id, .. },
            }
            | CoreWorkerGrantSource::LaunchPolicy {
                parent: CoreWorkerGrantParent::SubjectBody { subject_id, .. },
                ..
            } if subject_id == subject => Ok(()),
            _ => Err(denied(
                "Management requires proven direct Subject-body spawn provenance",
            )),
        }
    };
    check().map_err(|error| error.error)
}

pub(super) fn management_permission_registry(
    api: &WorkspaceApi,
) -> ApiResult<worker::feature::permissions::FeaturePermissionRegistry> {
    let authority = WorkerAuthorityView::from(api);
    authority.refresh_permission_registry()?;
    let result = authority
        .permission_registry
        .read()
        .map(|value| value.clone())
        .map_err(|_| {
            Error::Config("current Feature permission registry is unavailable".into()).into()
        });
    result
}
