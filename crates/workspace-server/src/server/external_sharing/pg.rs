//! The PostgreSQL account and durable-state adapter for the shared provider pump.
use super::*;
use crate::server::catalog_hosting_routes::WorkspaceCatalogRoutes;
use crate::worker_source::{ExternalProviderOwnership, PostgresCatalog};
use server_api::WebSocketOperation;
use server_api::server_api_operations::{
    ExternalWorkdirGrantCreate, ExternalWorkdirGrantRevoke, ExternalWorkdirProviderWebSocket,
};
use workdir::management_failure::WorkdirManagementOperation as Op;

pub(in crate::server) struct PostgresExternalSharing {
    pub(super) store: Arc<PostgresCatalog>,
    pub(super) providers: Mutex<ExternalProviderRegistry>,
    attachments: std::sync::OnceLock<std::sync::Weak<postgres_attachment::PostgresAttachmentHost>>,
}

/// Owns the database session for exactly the lifetime of the shared pump.
/// This is not the process-wide host used by the other HTTP routes.
pub(in crate::server) struct PostgresProviderPump {
    host: Arc<PostgresExternalSharing>,
    owner: std::sync::OnceLock<ExternalProviderOwnership>,
    connected: std::sync::OnceLock<Arc<ExternalProviderConnection>>,
}

impl std::ops::Deref for PostgresProviderPump {
    type Target = Arc<PostgresExternalSharing>;

    fn deref(&self) -> &Self::Target {
        &self.host
    }
}

impl Drop for PostgresProviderPump {
    fn drop(&mut self) {
        if let Some(connection) = self.connected.get() {
            self.disconnect_exact(connection);
        }
        // After the local fence, the session is dropped and PostgreSQL can
        // grant ownership to a reconciler or successor.
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn unavailable() -> Error {
    Error::RuntimeOperationFailed {
        runtime_id: "external-workdir-provider".into(),
        code: "external_workdir_unavailable".into(),
        message: "External Workdir provider is unavailable".into(),
    }
}

fn grant_missing(operation: Op) -> ApiError {
    ApiError::workdir_management_source(
        Error::InvalidInput("Unknown External Workdir grant".into()),
        operation,
        Reason::GrantNotFound,
    )
}

fn creator_required(operation: Op) -> ApiError {
    ApiError::workdir_management_source(
        Error::WorkspacePermissionDenied(
            "External Workdir operation requires the grant creator".into(),
        ),
        operation,
        Reason::GrantCreatorRequired,
    )
}

impl PostgresExternalSharing {
    pub(in crate::server) fn new(store: Arc<PostgresCatalog>) -> Arc<Self> {
        Arc::new(Self {
            store,
            providers: Mutex::default(),
            attachments: Default::default(),
        })
    }

    pub(in crate::server) fn bind_attachments(
        &self,
        attachments: &Arc<postgres_attachment::PostgresAttachmentHost>,
    ) {
        assert!(
            self.attachments.set(Arc::downgrade(attachments)).is_ok(),
            "External Workdir Runtime already selected"
        );
    }

    pub(in crate::server) fn router(self: &Arc<Self>, accounts: WorkspaceCatalogRoutes) -> Router {
        use api_macros::Operation;
        let state = Routes {
            host: self.clone(),
            accounts,
        };
        let router = Router::new()
            .route(ExternalWorkdirGrantCreate::METADATA.path, post(create))
            .route(
                ExternalWorkdirGrantRevoke::METADATA.path,
                axum::routing::delete(revoke),
            )
            .route(
                ExternalWorkdirProviderWebSocket::METADATA.path,
                get(connect),
            );
        router.with_state(state)
    }

    pub(in crate::server) async fn recover(
        self: &Arc<Self>,
        workspaces: &[WorkspaceRecord],
    ) -> Result<()> {
        for workspace in workspaces {
            for grant in self
                .store
                .list_external_workdir_grants(&workspace.workspace_id)
                .await?
            {
                let result = self.recover_grant(&grant).await;
                if let Err(error) = result {
                    external_grant_failure::cleanup_telemetry(&error);
                }
            }
        }
        Ok(())
    }

    async fn recover_grant(self: &Arc<Self>, grant: &ExternalWorkdirGrantRecord) -> ApiResult<()> {
        if matches!(grant.status.as_str(), "revoked" | "expired") {
            return self.cleanup(grant).await;
        }
        if external_workdir_grant_is_expired(grant)? {
            return self.expire(grant).await;
        }
        self.schedule(grant)?;
        if grant.status == "online" {
            let resolution = self
                .store
                .reconcile_external_workdir_provider(grant, &now())
                .await?;
            if resolution.recovered() {
                self.refresh_timer(grant).await?;
            } else if resolution.owner_present() {
                self.watch_previous_owner(grant.clone());
            }
        }
        Ok(())
    }

    fn watch_previous_owner(self: &Arc<Self>, observed: ExternalWorkdirGrantRecord) {
        let host = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let Some(host) = host.upgrade() else {
                    return;
                };
                let result: ApiResult<bool> = async {
                    let Some(current) = host
                        .store
                        .get_external_workdir_grant(&observed.workspace_id, &observed.grant_id)
                        .await?
                    else {
                        return Ok(false);
                    };
                    if current.status != "online"
                        || current.generation != observed.generation
                        || current.updated_at != observed.updated_at
                        || current.workdir_id != observed.workdir_id
                        || current.provider_instance_id != observed.provider_instance_id
                        || current.created_by != observed.created_by
                        || external_workdir_grant_is_expired(&current)?
                    {
                        return Ok(false);
                    }
                    let resolution = host
                        .store
                        .reconcile_external_workdir_provider(&observed, &now())
                        .await?;
                    if resolution.recovered() {
                        host.refresh_timer(&observed).await?;
                    }
                    Ok(resolution.owner_present())
                }
                .await;
                match result {
                    Ok(true) => (),
                    Ok(false) => return,
                    Err(error) => {
                        // An uncertain write outcome never causes another dispatch.
                        external_grant_failure::cleanup_telemetry(&error);
                        return;
                    }
                }
            }
        });
    }

    pub(super) async fn require_membership(
        &self,
        grant: &ExternalWorkdirGrantRecord,
    ) -> Result<()> {
        if self
            .store
            .external_workdir_account_has_access(&grant.workspace_id, &grant.created_by)
            .await?
        {
            Ok(())
        } else {
            Err(Error::WorkspacePermissionDenied(
                "External provider creator membership revoked".into(),
            ))
        }
    }

    pub(in crate::server) async fn connected(
        &self,
        workspace: &str,
        grant: &str,
        workdir: &str,
    ) -> Result<(ExternalWorkdirGrantRecord, Arc<ExternalProviderConnection>)> {
        let row = self
            .store
            .get_external_workdir_grant(workspace, grant)
            .await?
            .ok_or_else(unavailable)?;
        if row.status != "online"
            || row.workdir_id != workdir
            || external_workdir_grant_is_expired(&row)?
        {
            return Err(unavailable());
        }
        self.require_membership(&row).await?;
        let live = self
            .providers
            .lock()
            .expect("external provider registry poisoned")
            .connection(grant)
            .ok_or_else(unavailable)?;
        if live.generation != row.generation
            || live.workdir_id != workdir
            || live.provider_instance_id != row.provider_instance_id
            || live.access_fenced.load(Ordering::Acquire)
        {
            return Err(unavailable());
        }
        Ok((row, live))
    }

    pub(super) async fn save_connection(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        generation: u64,
        reason: Closed,
        mut primary: Option<ApiError>,
    ) -> Option<ApiError> {
        let encoded = external_grant_failure::encode(
            &primary
                .as_ref()
                .map(external_grant_failure::connection_stored)
                .unwrap_or_default(),
        );
        let written = match encoded {
            Ok(raw) => {
                self.store
                    .record_external_workdir_connection_observation(
                        grant,
                        generation,
                        reason,
                        raw.as_deref(),
                        &now(),
                    )
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = written {
            let detail = external_grant_failure::connection_error(
                error,
                Reason::GrantConnectionPersistenceFailed,
            );
            primary = Some(append(primary, detail));
        }
        if let Some(primary) = &primary {
            external_grant_failure::telemetry(primary);
        }
        primary
    }
}

impl PostgresProviderPump {
    fn disconnect_exact(&self, connection: &Arc<ExternalProviderConnection>) {
        let mut providers = self
            .providers
            .lock()
            .expect("external provider registry poisoned");
        if providers
            .connection(&connection.grant_id)
            .is_some_and(|current| Arc::ptr_eq(&current, connection))
        {
            providers.disconnect(&connection.grant_id, connection.generation);
        }
    }

    pub(super) async fn require_membership(
        &self,
        grant: &ExternalWorkdirGrantRecord,
    ) -> Result<()> {
        match self.owner.get() {
            Some(owner) => owner.require_membership(grant).await,
            None => self.host.require_membership(grant).await,
        }
    }

    pub(super) async fn activate(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        generation: u64,
        capabilities: WorkdirSessionCapabilities,
    ) -> Result<Option<Activated>> {
        let activation = async {
            let expires_at = external_workdir_expires_at(grant)?;
            let Some(owner) = self.store.try_external_provider_ownership(grant).await? else {
                return Ok(None);
            };
            let owner = self.owner.get_or_init(|| owner);
            if !self
                .store
                .activate_external_workdir_grant(owner, grant, generation, &now())
                .await?
            {
                return Ok(None);
            }
            let (sender, commands) = tokio::sync::mpsc::channel(32);
            let connection = Arc::new(ExternalProviderConnection {
                grant_id: grant.grant_id.clone(),
                workdir_id: grant.workdir_id.clone(),
                provider_instance_id: grant.provider_instance_id.clone(),
                generation,
                expires_at,
                capabilities,
                access_fenced: false.into(),
                admission: Arc::new(tokio::sync::Semaphore::new(16)),
                shutdown_confirmed: Arc::new(false.into()),
                sender,
            });
            let mut providers = self
                .providers
                .lock()
                .expect("external provider registry poisoned");
            if let Some(stale) = providers.connection(&grant.grant_id)
                && stale.generation < generation
                && stale.workdir_id == grant.workdir_id
                && stale.provider_instance_id == grant.provider_instance_id
            {
                // A backend/session failure may leave a previous socket in
                // memory; it can no longer own this grant in PostgreSQL.
                providers.disconnect(&grant.grant_id, stale.generation);
            }
            if providers.connected(connection.clone()).is_some() {
                return Err(Error::WorkdirAttachmentConflict(
                    "External provider registry already has a connection".into(),
                ));
            }
            assert!(
                self.connected.set(connection.clone()).is_ok(),
                "provider activated twice"
            );
            Ok(Some((connection, commands)))
        }
        .await;
        match activation {
            Ok(activated) => Ok(activated),
            Err(error) => {
                // Do not let the shared pump disconnect a proposed generation:
                // on an uncertain activation another session may now own it.
                let failure =
                    external_grant_failure::connection_error(error, Reason::GrantActivationFailed);
                if self.owner.get().is_some() && self.require_membership(grant).await.is_ok() {
                    self.save_connection(
                        grant,
                        generation,
                        Closed::ActivationFailed,
                        Some(failure),
                    )
                    .await;
                } else {
                    external_grant_failure::telemetry(&failure);
                }
                Ok(None)
            }
        }
    }

    pub(super) async fn closed(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        connection: &Arc<ExternalProviderConnection>,
        status: &'static str,
        reason: Closed,
        error: Option<Arc<Error>>,
    ) -> Result<(bool, Option<ApiError>)> {
        self.disconnect_exact(connection);
        let mut primary = error.map(|source| {
            external_grant_failure::connection_error(
                Error::ExternalWorkdirConnectionSource(source),
                if reason == Closed::InvalidFrame {
                    Reason::GrantConnectionProtocolFailed
                } else {
                    Reason::GrantConnectionTransportFailed
                },
            )
        });
        let owner = self.owner.get().expect("activated provider has ownership");
        let changed = match self
            .store
            .close_external_workdir_provider(owner, grant, connection.generation, status, &now())
            .await
        {
            Ok(value) => value,
            Err(error) => {
                primary = Some(append(
                    primary,
                    external_grant_failure::connection_error(
                        error,
                        Reason::GrantConnectionStateFailed,
                    ),
                ));
                false
            }
        };
        owner.release().await;
        if changed {
            if let Err(error) = self.refresh_timer(grant).await {
                primary = Some(append(
                    primary,
                    external_grant_failure::connection_error(
                        error,
                        Reason::GrantConnectionStateFailed,
                    ),
                ));
            }
            if let Err(error) = self
                .audit(
                    grant,
                    connection.generation,
                    "external_workdir_provider_disconnected",
                    status,
                    "account",
                    &grant.created_by,
                )
                .await
            {
                primary = Some(append(
                    primary,
                    external_grant_failure::connection_error(error, Reason::GrantAuditFailed),
                ));
            }
        }
        let primary = self
            .save_connection(grant, connection.generation, reason, primary)
            .await;
        Ok((changed, primary))
    }
}

impl PostgresExternalSharing {
    async fn audit(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        generation: u64,
        action: &str,
        outcome: &str,
        kind: &str,
        actor: &str,
    ) -> Result<()> {
        self.store
            .record_external_workdir_audit(
                &grant.workspace_id,
                kind,
                actor,
                action,
                &grant.grant_id,
                None,
                outcome,
                &format!("workdir_id={} generation={generation}", grant.workdir_id),
                &now(),
            )
            .await
    }

    async fn refresh_timer(self: &Arc<Self>, observed: &ExternalWorkdirGrantRecord) -> Result<()> {
        if let Some(row) = self
            .store
            .get_external_workdir_grant(&observed.workspace_id, &observed.grant_id)
            .await?
        {
            self.schedule(&row)?;
        }
        Ok(())
    }

    fn schedule(self: &Arc<Self>, row: &ExternalWorkdirGrantRecord) -> Result<()> {
        if matches!(row.status.as_str(), "revoked" | "expired") {
            return Ok(());
        }
        let Some(deadline) = external_workdir_session_deadline(row)? else {
            return Ok(());
        };
        let host = Arc::downgrade(self);
        let workspace = row.workspace_id.clone();
        let grant = row.grant_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep((deadline - Utc::now()).to_std().unwrap_or_default()).await;
            let Some(host) = host.upgrade() else {
                return;
            };
            let result = async {
                if let Some(row) = host
                    .store
                    .get_external_workdir_grant(&workspace, &grant)
                    .await?
                    && external_workdir_grant_is_expired(&row)?
                {
                    host.expire(&row).await?;
                }
                Ok::<_, ApiError>(())
            }
            .await;
            if let Err(error) = result {
                external_grant_failure::cleanup_telemetry(&error);
            }
        });
        Ok(())
    }

    async fn expire(&self, row: &ExternalWorkdirGrantRecord) -> ApiResult<()> {
        if self
            .store
            .expire_external_workdir_grant_if_due(row, &now())
            .await?
        {
            self.stop(row, workdir::external::ExternalWorkdirRevokeReason::Expired)
                .await;
            let audit = self
                .audit(
                    row,
                    row.generation,
                    "external_workdir_grant_expired",
                    "expired",
                    "server",
                    "workspace-backend",
                )
                .await;
            let cleanup = self.cleanup(row).await;
            cleanup?;
            audit?;
        }
        Ok(())
    }

    async fn stop(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        reason: workdir::external::ExternalWorkdirRevokeReason,
    ) {
        let live = self
            .providers
            .lock()
            .expect("external provider registry poisoned")
            .disconnect(&grant.grant_id, grant.generation);
        if let Some(live) = live {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                live.sender.send(ExternalProviderCommand::Revoke { reason }),
            )
            .await;
        }
    }

    pub(super) async fn cleanup(&self, grant: &ExternalWorkdirGrantRecord) -> ApiResult<()> {
        let Some(current) = self
            .store
            .get_external_workdir_grant(&grant.workspace_id, &grant.grant_id)
            .await?
        else {
            return Ok(()); // The live grant is no longer available to clean up.
        };
        let response =
            project_external_workdir_grant(&current, "completed".into(), Vec::new(), Vec::new())?;
        if self
            .store
            .retire_never_attached_external_workdir(&response, &now())
            .await?
        {
            return Ok(());
        }
        if let Some(host) = self.attachments.get().and_then(std::sync::Weak::upgrade) {
            return host.cleanup_external(&current).await;
        }
        // An occupied or unknown owner needs Runtime/session release evidence.
        Err(external_grant_failure::attributed(Error::WorkdirAttachmentConflict(
            "External Workdir cleanup retains the current reservation and attachment until release is confirmed".into(),
        ), Reason::GrantAttachmentReleaseFailed))
    }
}

fn append(primary: Option<ApiError>, followup: ApiError) -> ApiError {
    match primary {
        Some(primary) => external_grant_failure::combine(primary, followup),
        None => followup,
    }
}

#[derive(Clone)]
struct Routes {
    host: Arc<PostgresExternalSharing>,
    accounts: WorkspaceCatalogRoutes,
}

impl Routes {
    async fn account(&self, workspace: &str, headers: &HeaderMap) -> ApiResult<RequestActor> {
        if headers.contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
            || headers.contains_key("x-yoi-runtime-id")
            || headers.contains_key("x-yoi-worker-id")
        {
            return Err(Error::WorkspacePermissionDenied(
                "External sharing requires an authenticated account".into(),
            )
            .into());
        }
        let actor = self
            .accounts
            .actor(headers)
            .await?
            .ok_or_else(|| auth_error("auth_required", "current authentication required"))?;
        if let WorkspaceCatalogRoutes::Postgres {
            browser_origins, ..
        } = &self.accounts
            && matches!(actor.auth_method, ActorAuthMethod::BrowserSession)
            && !allowed_request_origin_from(browser_origins, headers)
        {
            return Err(Error::WorkspacePermissionDenied(
                "Browser origin is not allowed for External Workdir changes or upgrades".into(),
            )
            .into());
        }
        if !self
            .host
            .store
            .external_workdir_account_has_access(workspace, &actor.account_id)
            .await?
        {
            return Err(
                Error::WorkspacePermissionDenied("Workspace membership required".into()).into(),
            );
        }
        Ok(actor)
    }
}

fn response(error: ApiError, op: Op) -> Response {
    let error = error.into_workdir_management_api_error(op);
    api_macros::axum::http_error_response(
        api_macros::axum::status(api_macros::HttpError::status_code(&error)),
        error,
    )
}

async fn create(
    State(routes): State<Routes>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    request: Request,
) -> Response {
    use axum::extract::FromRequest;
    let result = async {
        let actor = routes
            .account(&path.workspace_id, request.headers())
            .await?;
        let digest = external_workdir_session_credential_digest(
            request
                .headers()
                .get_all("x-yoi-external-session-key")
                .iter()
                .map(HeaderValue::as_bytes),
        )?;
        let Json(input) = Json::<ExternalWorkdirGrantCreateRequest>::from_request(request, &())
            .await
            .map_err(|_| Error::InvalidInput("Invalid External Workdir grant request".into()))?;
        let (grant, registry) =
            prepare_external_workdir_grant(&path.workspace_id, &actor.account_id, input, digest)?;
        routes
            .host
            .store
            .create_external_workdir_grant(&actor, &grant, &registry)
            .await?;
        routes.host.schedule(&grant)?;
        Ok::<_, ApiError>(project_external_workdir_grant(
            &grant,
            "not_required".into(),
            Vec::new(),
            Vec::new(),
        )?)
    }
    .await;
    match result {
        Ok(body) => api_macros::axum::json_response(StatusCode::CREATED, body),
        Err(error) => response(error, Op::GrantCreate),
    }
}

async fn begin_provider_pump(
    host: &Arc<PostgresExternalSharing>,
    observed: ExternalWorkdirGrantRecord,
    creator: &str,
    digest: &str,
) -> ApiResult<ExternalWorkdirGrantRecord> {
    if observed.status == "online"
        && host
            .store
            .reconcile_external_workdir_provider(&observed, &now())
            .await?
            .recovered()
    {
        host.refresh_timer(&observed).await?;
    }
    let busy = || {
        Error::WorkdirAttachmentConflict(
            "External Workdir provider still has an owner or its absence is unproven".into(),
        )
    };
    let current = host
        .store
        .get_external_workdir_grant(&observed.workspace_id, &observed.grant_id)
        .await?
        .ok_or_else(|| grant_missing(Op::GrantConnect))?;
    if current.created_by != creator || current.session_credential_digest.as_deref() != Some(digest)
    {
        return Err(creator_required(Op::GrantConnect));
    }
    if !matches!(current.status.as_str(), "pending" | "offline")
        || external_workdir_grant_is_expired(&current)?
    {
        return Err(busy().into());
    }
    host.require_membership(&current).await?;
    Ok(current)
}

async fn connect(
    State(routes): State<Routes>,
    AxumPath((workspace, grant)): AxumPath<(String, String)>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let result = async {
        let actor = routes.account(&workspace, &headers).await?;
        let digest = external_workdir_session_credential_digest(
            headers
                .get_all("x-yoi-external-session-key")
                .iter()
                .map(HeaderValue::as_bytes),
        )?;
        let row = routes
            .host
            .store
            .get_external_workdir_grant(&workspace, &grant)
            .await?
            .ok_or_else(|| grant_missing(Op::GrantConnect))?;
        if row.created_by != actor.account_id
            || row.session_credential_digest.as_deref() != Some(digest.as_str())
        {
            return Err(creator_required(Op::GrantConnect));
        }
        let expired = external_workdir_grant_is_expired(&row)?;
        if expired || matches!(row.status.as_str(), "revoked" | "expired") {
            if expired && !matches!(row.status.as_str(), "revoked" | "expired") {
                routes.host.expire(&row).await?;
            }
            return Err(ApiError::workdir_management_source(
                Error::InvalidInput("External Workdir grant is terminal".into()),
                Op::GrantConnect,
                if expired || row.status == "expired" {
                    Reason::GrantExpired
                } else {
                    Reason::GrantRevoked
                },
            ));
        }
        let row = begin_provider_pump(&routes.host, row, &actor.account_id, &digest).await?;
        Ok(ws
            .max_message_size(workdir::external::MAX_EXTERNAL_PROVIDER_FRAME_BYTES)
            .max_frame_size(workdir::external::MAX_EXTERNAL_PROVIDER_FRAME_BYTES)
            .on_upgrade(move |socket| {
                serve_external_workdir_provider(
                    ExternalSharingHost::Postgres(PostgresProviderPump {
                        host: routes.host,
                        owner: Default::default(),
                        connected: Default::default(),
                    }),
                    row,
                    socket,
                )
            }))
    }
    .await;
    match result {
        Ok(response) => response,
        Err(error) => response(error, Op::GrantConnect),
    }
}

async fn revoke(
    State(routes): State<Routes>,
    AxumPath((workspace, grant)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let actor = routes.account(&workspace, &headers).await?;
        let mut primary = None;
        if let Some(row) = routes
            .host
            .store
            .get_external_workdir_grant(&workspace, &grant)
            .await?
        {
            if row.created_by != actor.account_id {
                return Err(creator_required(Op::GrantRevoke));
            }
            if !matches!(row.status.as_str(), "revoked" | "expired") {
                if !routes
                    .host
                    .store
                    .revoke_external_workdir_grant(&actor, &row, &now())
                    .await?
                {
                    return Err(Error::WorkdirAttachmentConflict(
                        "External Workdir grant changed before revocation".into(),
                    )
                    .into());
                }
                routes
                    .host
                    .stop(
                        &row,
                        workdir::external::ExternalWorkdirRevokeReason::UserRequested,
                    )
                    .await;
                if let Err(error) = routes
                    .host
                    .audit(
                        &row,
                        row.generation,
                        "external_workdir_grant_revoked",
                        "revoked",
                        "account",
                        &actor.account_id,
                    )
                    .await
                {
                    primary = Some(external_grant_failure::attributed(
                        error,
                        Reason::GrantAuditFailed,
                    ));
                }
            }
            if let Err(error) = routes.host.cleanup(&row).await {
                primary = Some(append(primary, error));
            }
        }
        let mut response = catalog_hosting_routes::external_workdir_inspection(
            &routes.host.store,
            &workspace,
            &grant,
            &actor,
        )
        .await?;
        if let Some(error) = primary {
            external_grant_failure::append_live(&mut response, &error);
        }
        Ok(response)
    }
    .await;
    match result {
        Ok(body) => api_macros::axum::json_response(StatusCode::OK, body),
        Err(error) => response(error, Op::GrantRevoke),
    }
}
