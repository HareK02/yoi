//! Subjektiv owns Subject identity, attachment authority and lifecycle admission.
//! Common create transport sees only Feature records and opaque singleton leases.
use super::feature_initialization::{
    BackendFeatureInitializationAdapter, ConnectionCaller, ConnectionResolution, CreationAuthority,
    ReservedConnection, initialization_service,
};
use super::*;
use protocol::feature_initialization::{FeatureInitialization, FeatureInitializations};
use subjektiv_api::worker_initialization::{
    FEATURE_ID, ResolvedWorkerConnection, VERSION, WorkerConnectionKind, WorkerConnectionRequest,
};
use worker::feature::{FeatureDescriptor, ServiceDeclaration};

/// Inspect only the authenticated caller's current connection. This does not
/// authorize Session recording or supply protected data; their existing typed
/// operation boundaries still run after the binding has been compared.
pub(super) fn current_connection(
    api: &WorkspaceApi,
    workspace: &str,
    context: &server_api::ServerRequestContext,
) -> ApiResult<ResolvedWorkerConnection> {
    validate_workspace_scope(api, workspace)?;
    let worker = subject_authorization::source_from_context(context)?;
    if let Some(grant) = subjektiv_job::active_grant(api, workspace, &worker)? {
        authorize_subjektiv_operation(
            api,
            &worker,
            workspace,
            &grant.subject_id,
            "memory.consolidation.supply",
        )?;
        return Ok(ResolvedWorkerConnection {
            workspace_id: workspace.into(),
            subject_id: Some(grant.subject_id),
            kind: WorkerConnectionKind::MemoryConsolidation,
        });
    }
    if api
        .store
        .worker_registry_projection(workspace, &worker)?
        .is_some_and(|projection| projection.job.is_some())
    {
        return Err(Error::WorkspacePermissionDenied(
            "Job has no current Subjektiv connection".into(),
        )
        .into());
    }
    current_subject_connection(api.store.as_ref(), workspace, &worker)
}

fn current_subject_connection(
    store: &dyn ControlPlaneStore,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> ApiResult<ResolvedWorkerConnection> {
    let lease = store
        .require_current_worker_singleton_owner(workspace, worker)?
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied(
                "current Worker has no keyed singleton ownership".into(),
            )
        })?;
    subject_body_connection(workspace, &lease.key).map_err(Into::into)
}

/// A projection of an already validated current lease, not operation authority.
pub(crate) fn subject_body_connection(
    workspace: &str,
    key: &str,
) -> Result<ResolvedWorkerConnection> {
    let (subject_id, authority) = subjektiv_scope_from_singleton_key(key).map_err(|e| e.error)?;
    if !matches!(authority, SubjektivWorkerAuthority::Subject) {
        return Err(Error::WorkspacePermissionDenied(
            "legacy consolidator has no versioned connection".into(),
        ));
    }
    Ok(ResolvedWorkerConnection {
        workspace_id: workspace.into(),
        subject_id: Some(subject_id.into()),
        kind: WorkerConnectionKind::SubjectBody,
    })
}

/// Store-only connection inspection for embedded Subject bodies. The same proof,
/// current Runtime trust, catalog membership and singleton checks as HTTP run on
/// every call. No API or Runtime is retained, and no restore guard is bypassed.
/// Jobs keep their existing HTTP operation/policy boundary; this adapter does not
/// turn their independent attempt grant into Subject-body authority.
#[derive(Clone)]
pub(super) struct EmbeddedConnectionDispatcher {
    config: ServerConfig,
    store: Arc<dyn ControlPlaneStore>,
}

impl std::fmt::Debug for EmbeddedConnectionDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmbeddedConnectionDispatcher")
    }
}

impl EmbeddedConnectionDispatcher {
    pub(super) fn new(config: ServerConfig, store: Arc<dyn ControlPlaneStore>) -> Self {
        Self { config, store }
    }
}

#[async_trait::async_trait]
impl worker_runtime::workspace_request::EmbeddedWorkspaceRequestDispatcher
    for EmbeddedConnectionDispatcher
{
    async fn dispatch(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        headers: &axum::http::HeaderMap,
    ) -> Option<std::result::Result<worker::WorkspaceResponse, String>> {
        let expected_path = format!(
            "/api/w/{}/subjektiv/worker-connection",
            encode_path_segment(&self.config.workspace_id)
        );
        if method != "GET" || path != expected_path {
            return None;
        }
        // Hints only select the Job transport. They never establish authority.
        // No proof has been consumed when declining the route.
        if let (Some(runtime), Some(worker)) = (
            headers
                .get("x-yoi-runtime-id")
                .and_then(|h| h.to_str().ok()),
            headers.get("x-yoi-worker-id").and_then(|h| h.to_str().ok()),
        ) {
            let store = self.store.clone();
            let workspace = self.config.workspace_id.clone();
            let worker = RuntimeWorkerRef::new(runtime, worker);
            match self
                .store
                .db_executor()
                .run(move || store.worker_registry_projection(&workspace, &worker))
                .await
            {
                Ok(Some(projection)) if projection.job.is_some() => return None,
                Err(_) => return Some(Err("connection authority unavailable".into())),
                _ => {}
            }
        }
        let Some(proof) = headers
            .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
            .and_then(|h| h.to_str().ok())
        else {
            return Some(Ok(connection_rejected()));
        };
        let verified = match crate::worker_source::verify_runtime_request_source_proof_with_store(
            self.store.clone(),
            &self.config,
            proof,
            &self.config.workspace_id,
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
            method,
            path,
            &worker_runtime::auth::request_body_digest(body),
        )
        .await
        {
            Ok(verified) => verified,
            Err(error) if error.is_availability_error() => {
                return Some(Err("connection authority unavailable".into()));
            }
            Err(_) => return Some(Ok(connection_rejected())),
        };
        let Some(worker) = verified.worker_id else {
            return Some(Ok(connection_rejected()));
        };
        if let Err(response) =
            require_active_scoped_workspace(self.store.as_ref(), &self.config.workspace_id, path)
                .await
        {
            return Some(Ok(worker::WorkspaceResponse {
                status: response.status().as_u16(),
                content_type: None,
                body: String::new(),
            }));
        }
        let store = self.store.clone();
        let workspace = self.config.workspace_id.clone();
        Some(
            self.store
                .db_executor()
                .run(move || {
                    let worker = RuntimeWorkerRef::new(verified.runtime_id, worker);
                    match current_subject_connection(store.as_ref(), &workspace, &worker) {
                        Ok(connection) => serde_json::to_string(&connection)
                            .map(|body| worker::WorkspaceResponse {
                                status: 200,
                                content_type: Some("application/json".into()),
                                body,
                            })
                            .map_err(|_| Error::Store("connection encoding unavailable".into())),
                        Err(error) => Ok(worker::WorkspaceResponse {
                            status: error.into_response().status().as_u16(),
                            content_type: None,
                            body: String::new(),
                        }),
                    }
                })
                .await
                .map_err(|_: Error| "connection authority unavailable".into()),
        )
    }
}

fn connection_rejected() -> worker::WorkspaceResponse {
    worker::WorkspaceResponse {
        status: 403,
        content_type: None,
        body: String::new(),
    }
}

pub(super) struct SubjektivBackendAdapter;

pub(crate) fn subject_connection(subject_id: String) -> Result<FeatureInitializations> {
    let record =
        FeatureInitialization::encode(FEATURE_ID, VERSION, &WorkerConnectionRequest { subject_id })
            .map_err(Error::InvalidInput)?;
    FeatureInitializations::new(vec![record]).map_err(Error::InvalidInput)
}

pub(super) fn consolidation_connection(
    workspace: &str,
    subject: String,
) -> Result<FeatureInitializations> {
    resolved_connection(
        workspace,
        Some(subject),
        WorkerConnectionKind::MemoryConsolidation,
    )
}
#[cfg(test)]
pub(crate) fn fixture_subject_initialization(
    workspace: &str,
    subject: &str,
) -> Result<FeatureInitializations> {
    resolved_connection(
        workspace,
        Some(subject.into()),
        WorkerConnectionKind::SubjectBody,
    )
}

pub(crate) fn resolved_connection(
    workspace: &str,
    subject: Option<String>,
    kind: WorkerConnectionKind,
) -> Result<FeatureInitializations> {
    let record = FeatureInitialization::encode(
        FEATURE_ID,
        VERSION,
        &ResolvedWorkerConnection {
            workspace_id: workspace.into(),
            subject_id: subject,
            kind,
        },
    )
    .map_err(Error::InvalidInput)?;
    FeatureInitializations::new(vec![record]).map_err(Error::InvalidInput)
}

fn decode(
    record: &FeatureInitialization,
    api: &WorkspaceApi,
) -> ApiResult<ResolvedWorkerConnection> {
    let connection: ResolvedWorkerConnection = record
        .decode(FEATURE_ID, VERSION)
        .map_err(Error::InvalidInput)?;
    connection.validate().map_err(Error::InvalidInput)?;
    if connection.workspace_id != api.workspace_id() {
        return Err(Error::WorkspacePermissionDenied(
            "Subjektiv initialization belongs to another Workspace".into(),
        )
        .into());
    }
    match connection.kind {
        WorkerConnectionKind::SubjectBody
            if connection
                .subject_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty()) =>
        {
            return Err(Error::InvalidInput(
                "Subject body initialization requires a Subject identity".into(),
            )
            .into());
        }
        _ => {}
    }
    Ok(connection)
}

impl BackendFeatureInitializationAdapter for SubjektivBackendAdapter {
    fn feature_id(&self) -> &'static str {
        FEATURE_ID
    }
    fn version(&self) -> u32 {
        VERSION
    }
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::builtin(
            "subjektiv-backend-initialization",
            "Subjektiv Backend initialization",
        )
        .with_provided_service(ServiceDeclaration::new(
            initialization_service(FEATURE_ID),
            VERSION.to_string(),
            "Host-resolved Subjektiv connection",
        ))
    }

    fn authorize(
        &self,
        caller: &ConnectionCaller<'_>,
        record: &FeatureInitialization,
    ) -> ApiResult<CreationAuthority> {
        let request: WorkerConnectionRequest = record
            .decode(FEATURE_ID, VERSION)
            .map_err(Error::InvalidInput)?;
        request.validate().map_err(Error::InvalidInput)?;
        if caller.source.is_some() {
            return Err(Error::WorkspacePermissionDenied(
                "delegated Workers cannot acquire Subject body identity".into(),
            )
            .into());
        }
        if caller.singleton_key.is_some() {
            return Err(Error::InvalidInput(
                "singleton_key must be omitted when a subjektiv subject connection is requested"
                    .into(),
            )
            .into());
        }
        if !matches!(
            caller.authorization,
            server_api::launch_policy::WorkerCreationAuthorization::Assignment { assignment: None }
        ) {
            return Err(Error::WorkspacePermissionDenied(
                "Subject body attachment has dedicated authority, not an ordinary initial grant"
                    .into(),
            )
            .into());
        }
        let account = caller.account.ok_or_else(|| {
            Error::WorkspacePermissionDenied(
                "Subject attachment requires the Workspace owner".into(),
            )
        })?;
        caller.api.config_store.with_conn(|connection| {
            crate::launch_policy::require_owner(connection, caller.api.workspace_id(), account)
        })?;
        Ok(CreationAuthority::FeatureOwned)
    }

    fn resolve(
        &self,
        api: &WorkspaceApi,
        profile: &manifest::WorkerManifest,
        record: &FeatureInitialization,
    ) -> ApiResult<ConnectionResolution> {
        let connection: WorkerConnectionRequest = record
            .decode(FEATURE_ID, VERSION)
            .map_err(Error::InvalidInput)?;
        let attachment = open_subjektiv_store(api)?
            .authorize_worker_attachment(&connection.subject_id, profile)
            .map_err(subjektiv_store_error)?;
        let records = resolved_connection(
            api.workspace_id(),
            Some(connection.subject_id),
            WorkerConnectionKind::SubjectBody,
        )?;
        Ok(ConnectionResolution {
            initialization: records
                .iter()
                .next()
                .expect("one encoded connection")
                .clone(),
            singleton_key: Some(attachment.singleton_key),
        })
    }

    fn validate_resolved(
        &self,
        api: &WorkspaceApi,
        request: &WorkerSpawnRequest,
        record: &FeatureInitialization,
    ) -> ApiResult<CreationAuthority> {
        let connection = decode(record, api)?;
        let bundle = request.resolved_config_bundle.as_ref().ok_or_else(|| {
            Error::Config("Subjektiv initialization requires the resolved Profile bundle".into())
        })?;
        let profile = match &request.profile {
            ProfileSelector::Builtin(name) | ProfileSelector::Named(name) => name,
        };
        let manifest =
            crate::profile_settings::resolve_profile_manifest_from_config_bundle(bundle, profile)?;
        if !manifest.feature.subjektiv.profile.enabled {
            return Err(subjektiv_store_error(subjektiv::SubjektivError::ProfileDisabled).into());
        }
        match connection.kind {
            WorkerConnectionKind::SubjectBody => {
                let subject = connection
                    .subject_id
                    .as_deref()
                    .expect("validated Subject identity");
                let attachment = open_subjektiv_store(api)?
                    .authorize_worker_attachment(subject, &manifest)
                    .map_err(subjektiv_store_error)?;
                if request.singleton_key.as_deref() != Some(attachment.singleton_key.as_str()) {
                    return Err(Error::WorkspacePermissionDenied(
                        "Subjektiv initialization singleton identity mismatch".into(),
                    )
                    .into());
                }
                let requested = request.feature_connections.get(FEATURE_ID).ok_or_else(|| {
                    Error::WorkspacePermissionDenied(
                        "Subject initialization has no authenticated connection intent".into(),
                    )
                })?;
                let requested: WorkerConnectionRequest = requested
                    .decode(FEATURE_ID, VERSION)
                    .map_err(Error::InvalidInput)?;
                if requested.subject_id != subject {
                    return Err(Error::WorkspacePermissionDenied(
                        "Subject request and resolved identity differ".into(),
                    )
                    .into());
                }
                Ok(CreationAuthority::FeatureOwned)
            }
            WorkerConnectionKind::MemoryConsolidation => {
                if request.singleton_key.is_some()
                    || !matches!(
                        &request.intent,
                        WorkerSpawnIntent::BackendJob {
                            subjektiv_consolidation: true,
                            ..
                        }
                    )
                {
                    return Err(Error::WorkspacePermissionDenied("Memory consolidation initialization requires the existing dedicated Job authority".into()).into());
                }
                if let WorkerSpawnIntent::BackendJob {
                    job_id,
                    input_digest,
                    ..
                } = &request.intent
                {
                    let job = api
                        .store
                        .get_backend_job(api.workspace_id(), job_id)?
                        .ok_or_else(|| {
                            Error::WorkspacePermissionDenied(
                                "Subjektiv Job intent is missing".into(),
                            )
                        })?;
                    let job_request = job.load_executable_request()?;
                    let grant = job_request
                        .grants
                        .subjektiv_consolidation
                        .as_ref()
                        .ok_or_else(|| {
                            Error::WorkspacePermissionDenied(
                                "Subjektiv Job grant is missing".into(),
                            )
                        })?;
                    if connection.subject_id.as_deref() != Some(grant.subject_id.as_str())
                        || job_request.input_digest()? != *input_digest
                    {
                        return Err(Error::WorkspacePermissionDenied(
                            "Subjektiv connection differs from its frozen Job intent".into(),
                        )
                        .into());
                    }
                }
                Ok(CreationAuthority::Ordinary)
            }
        }
    }

    fn admit_reservation(
        &self,
        api: &WorkspaceApi,
        record: &FeatureInitialization,
        reserve: &mut dyn FnMut() -> ApiResult<crate::store::WorkerCreateReservation>,
    ) -> ApiResult<crate::store::WorkerCreateReservation> {
        let connection = decode(record, api)?;
        if connection.kind != WorkerConnectionKind::SubjectBody {
            return reserve();
        }
        let Some(subject) = connection.subject_id.as_deref() else {
            return reserve();
        };
        subjektiv_journal::recover_failed_subject_create(api, subject)?;
        let gate = subjektiv_journal::lifecycle_lock(api, subject)?;
        let _guard = gate
            .lock()
            .map_err(|_| Error::Store("Journal lifecycle lock poisoned".into()))?;
        subjektiv_deletion::require_available(api, subject)?;
        subjektiv_journal::check_start_allowed(api, subject)?;
        reserve()
    }

    fn reserved(
        &self,
        context: &ReservedConnection<'_>,
        record: &FeatureInitialization,
    ) -> ApiResult<()> {
        let connection = decode(record, context.api)?;
        if connection.kind == WorkerConnectionKind::SubjectBody
            && let Some(subject) = connection.subject_id.as_deref()
        {
            let attachment_key =
                format!("{}{}", subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX, subject);
            if !context
                .reservation
                .singleton
                .as_ref()
                .is_some_and(|lease| lease.worker == *context.worker && lease.key == attachment_key)
            {
                return Err(Error::WorkspacePermissionDenied(
                    "reserved Subjektiv connection does not own its Subject singleton lease".into(),
                )
                .into());
            }
            // A new public operation may alias an existing singleton allocation.
            // Use its canonical saved allocation, not the replay's operation key.
            let owner = context
                .api
                .config_store
                .management_owner_connection(context.api.workspace_id(), &attachment_key)?
                .filter(|owner| {
                    owner.controller == *context.worker
                        && owner.owner_generation
                            == context
                                .reservation
                                .singleton
                                .as_ref()
                                .expect("checked lease")
                                .generation
                })
                .ok_or_else(|| {
                    Error::WorkspacePermissionDenied(
                        "Reserved management owner was superseded".into(),
                    )
                })?;
            connect_management(context.api, subject, Some(owner), None)?;
        }
        Ok(())
    }

    fn spawned(
        &self,
        api: &WorkspaceApi,
        _controller: &RuntimeWorkerRef,
        spawn_grant_id: &str,
        record: &FeatureInitialization,
    ) -> ApiResult<()> {
        let connection = decode(record, api)?;
        if connection.kind == WorkerConnectionKind::SubjectBody {
            if let Some(subject) = connection.subject_id.as_deref() {
                connect_management(api, subject, None, Some(spawn_grant_id))?;
            }
        }
        Ok(())
    }

    fn accepted(
        &self,
        api: &WorkspaceApi,
        record: &FeatureInitialization,
        result: WorkerSpawnResult,
    ) -> ApiResult<WorkerSpawnResult> {
        let connection = decode(record, api)?;
        if connection.kind != WorkerConnectionKind::SubjectBody {
            return Ok(result);
        }
        restore_reused_subject_worker(api, result)
    }
}

struct SubjectManagementAdmission<'a> {
    api: &'a WorkspaceApi,
    subject: &'a str,
    operation: Option<&'static str>,
    registry: worker::feature::permissions::FeaturePermissionRegistry,
}
impl worker_management::CurrentManagementOwner for SubjectManagementAdmission<'_> {
    fn authorize_owner(
        &self,
        connection: &rusqlite::Connection,
        workspace: &str,
        owner: &worker::feature::contracts::WorkerManagementOwnerConnection,
    ) -> Result<()> {
        if workspace != self.api.workspace_id() {
            return Err(Error::WorkspaceIdMismatch);
        }
        subject_authorization::authorize_management_owner(
            self.api,
            self.subject,
            connection,
            &owner.owner_key,
            &owner.controller,
        )
        .map_err(|error| error.error)
    }
    fn authorize(
        &self,
        connection: &rusqlite::Connection,
        workspace: &str,
        request: &worker::feature::contracts::WorkerManagementConnection,
    ) -> Result<()> {
        if workspace != self.api.workspace_id() {
            return Err(Error::WorkspaceIdMismatch);
        }
        subject_authorization::authorize_management_connection(
            self.api,
            self.subject,
            connection,
            request,
            &self.registry,
            self.operation,
        )
    }
}

fn connect_management(
    api: &WorkspaceApi,
    subject: &str,
    owner: Option<worker::feature::contracts::WorkerManagementOwnerConnection>,
    spawn_grant_id: Option<&str>,
) -> ApiResult<()> {
    use worker::feature::contracts::WorkerManagementContinuityService;
    let gate = subjektiv_journal::lifecycle_lock(api, subject)?;
    let _guard = gate
        .lock()
        .map_err(|_| Error::Store("Journal lifecycle lock poisoned".into()))?;
    subjektiv_deletion::require_available(api, subject)?;
    let registry = subject_authorization::management_permission_registry(api)?;
    let owner = match owner {
        Some(owner) => owner,
        None => {
            let key = format!("{}{}", subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX, subject);
            let Some(owner) = api
                .config_store
                .management_owner_connection(api.workspace_id(), &key)?
            else {
                return Err(Error::WorkspacePermissionDenied(
                    "Management owner has no current live allocation".into(),
                )
                .into());
            };
            owner
        }
    };
    let service = worker_management::BackendWorkerManagementService::new(
        api.config_store.clone(),
        api.workspace_id().into(),
        SubjectManagementAdmission {
            api,
            subject,
            // Binding a legitimate owner is not public collection use. Current
            // operation policy remains mandatory at every public control/read.
            operation: spawn_grant_id.map(|_| "worker.create"),
            registry,
        },
    );
    let result = match spawn_grant_id {
        Some(grant_id) => {
            service.connect_spawned(&worker::feature::contracts::WorkerManagementConnection {
                allocation_key: owner.allocation_key,
                owner_key: owner.owner_key,
                owner_generation: owner.owner_generation,
                controller: owner.controller,
                spawn_grant_id: grant_id.into(),
            })
        }
        None => service.connect_owner(&owner),
    };
    result.map_err(|error| Error::Store(format!("Subject management connection: {error}")).into())
}
