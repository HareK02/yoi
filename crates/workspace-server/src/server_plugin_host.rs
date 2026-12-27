//! Both authenticated Remote requests and Embedded Host calls enter this owner.
//! It does not trust human catalog credentials or accept execution identities in
//! JSON. Network dispatch is single-attempt and follows durable effect admission.
use super::*;
use crate::{
    plugin_host::{self as policy, operation_name},
    plugin_https as https, plugin_receipt as receipt,
};
use rusqlite::OptionalExtension;
use server_api::*;
#[path = "server_plugin_data.rs"]
mod data;
#[path = "server_plugin_service.rs"]
pub(super) mod service;
tokio::task_local! { static SERVICE_LEASE: PluginServiceLease; }
fn service_lease() -> Option<PluginServiceLease> {
    SERVICE_LEASE.try_with(Clone::clone).ok()
}

impl WorkspaceApi {
    /// Host plan creation after the canonical reservation and grant/Job binding,
    /// before Runtime dispatch. The reservation is re-read, never trusted as a
    /// caller-issued principal. This derives identity only, not execution rights.
    pub(crate) fn plugin_reserved_execution_identity(
        &self,
        runtime_id: &str,
        reservation: &crate::store::WorkerCreateReservation,
        expected_grant: Option<&server_api::authorization::WorkerExecutionGrant>,
    ) -> crate::Result<crate::plugin_plan::HostExecutionIdentity> {
        let worker = RuntimeWorkerRef::new(runtime_id, reservation.worker_id.to_string());
        self.plugin_reserved_identity(
            &worker,
            Some(&reservation.create_fingerprint),
            expected_grant,
        )
    }

    pub(super) fn plugin_reserved_identity(
        &self,
        worker: &RuntimeWorkerRef,
        expected_fingerprint: Option<&str>,
        expected_grant: Option<&server_api::authorization::WorkerExecutionGrant>,
    ) -> crate::Result<crate::plugin_plan::HostExecutionIdentity> {
        let refused = || policy::failure(PluginHostErrorCode::Denied);
        let (fingerprint, allocation) = self.config_store.with_conn(|conn| {
            Ok(conn.query_row("SELECT create_fingerprint,allocation_key FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND state='reserved'",
                rusqlite::params![self.workspace_id(), worker.runtime_id, worker.worker_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).optional()?)
        })?.ok_or_else(refused)?;
        // A Job which has not yet acquired its canonical attempt/Worker binding
        // must not accidentally become a legacy ordinary Worker principal.
        if allocation.starts_with("backend-job:")
            && self
                .store
                .worker_registry_projection(self.workspace_id(), worker)?
                .and_then(|projection| projection.job)
                .is_none()
        {
            return Err(refused());
        }
        if expected_fingerprint.is_some_and(|expected| expected != fingerprint) {
            return Err(refused());
        }
        self.config_store
            .get_workspace_runtime_binding(self.workspace_id(), &worker.runtime_id)?
            .filter(|binding| binding.revoked_at.is_none())
            .ok_or_else(refused)?;
        self.store
            .require_current_worker_singleton_owner(self.workspace_id(), worker)?;
        if let Some(expected) = expected_grant {
            let mut expected = expected.clone();
            expected.worker_id = worker.worker_id.clone();
            let actual = open_subjektiv_store(self)
                .map_err(|e| e.error)?
                .worker_execution_grant(&worker.runtime_id, &worker.worker_id)
                .map_err(|_| refused())?;
            if actual.as_ref() != Some(&expected) {
                return Err(refused());
            }
        }
        // This is the same owner as live identity. Do not manufacture a separate
        // principal/delegation spelling or copy policy into the reservation.
        subject_authorization::plugin_execution_identity(self, worker).map_err(|e| e.error)
    }
}

use tokio_util::sync::CancellationToken;

const RECEIPT_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

pub(super) fn router(service: Arc<ServerApiContractService>) -> Router {
    // Vec<u8> uses JSON's numeric array representation (up to four wire bytes
    // per decoded byte). Reserve bounded room for IDs, URL/query and escaped
    // headers; the shared owner still enforces every decoded field/body limit.
    let body_ceiling = crate::plugin_binding::PluginConnectionPolicyCeiling::default()
        .limits
        .max_request_bytes as usize;
    server_api_axum::plugin_host(service)
        .layer(DefaultBodyLimit::max(4 * body_ceiling + 512 * 1024))
}

fn denied() -> PluginHostError {
    policy::map_error(policy::failure(PluginHostErrorCode::Denied))
}
fn validate_log_entry(entry: &PluginLogEntry) -> std::result::Result<(), PluginHostError> {
    if entry.message.len() > 4096
        || entry.event_code.is_empty()
        || entry.event_code.len() > 128
        || !entry
            .event_code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        || entry.fields.len() > 32
        || entry.fields.iter().any(|field| {
            field.name.len() > 128
                || field.name.is_empty()
                || field.name.chars().any(char::is_control)
                || matches!(&field.value, PluginLogScalar::Text(value) if value.len() > 1024)
                || matches!(&field.value, PluginLogScalar::Number(value) if !value.is_finite())
        })
    {
        return Err(policy::map_error(policy::failure(
            PluginHostErrorCode::QuotaExceeded,
        )));
    }
    Ok(())
}
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Retain the physical Subject database only for this synchronous check. Each
/// policy/lineage query still reads its owner; no authorization result or lock
/// survives the closure, and FeatureStorage continues to enforce lifecycle fences.
pub(super) fn with_authority_database<T>(
    api: &WorkspaceApi,
    check: impl FnOnce() -> crate::Result<T>,
) -> crate::Result<T> {
    let database = api
        .feature_storage
        .open(&api.subjektiv_registration)
        .map_err(|error| Error::Store(error.to_string()))?;
    let _guard = database
        .guard(database.identity())
        .map_err(|error| Error::Store(error.to_string()))?;
    check()
}

async fn check(
    api: Arc<WorkspaceApi>,
    context: ServerRequestContext,
    workspace: String,
    plan_id: String,
    installation: String,
    consumer: PluginConsumer,
    operation: PluginHostOperation,
) -> std::result::Result<policy::AdmittedPluginOperation, PluginHostError> {
    if let PluginConsumer::Consumer {
        consumer_id,
        event_id,
        export_name,
    } = &consumer
    {
        return service::check_consumer(
            api,
            context,
            workspace,
            plan_id,
            installation,
            consumer_id,
            event_id,
            export_name,
            operation,
        )
        .await;
    }
    let tools = match consumer {
        PluginConsumer::ToolCall {
            tool_call_id,
            tool_name,
        } if !tool_call_id.is_empty()
            && tool_call_id.len() <= 512
            && !tool_call_id.chars().any(char::is_control) =>
        {
            vec![tool_name]
        }
        _ => {
            return Err(policy::map_error(policy::failure(
                PluginHostErrorCode::Unsupported,
            )));
        }
    };
    check_tools(
        api,
        context,
        workspace,
        plan_id,
        installation,
        tools,
        operation,
        false,
    )
    .await
}

fn with_current_tool_effect<T>(
    api: &WorkspaceApi,
    context: &ServerRequestContext,
    workspace: &str,
    plan_id: &str,
    installation: &str,
    tools: &[String],
    operation: &PluginHostOperation,
    preparing: bool,
    effect: impl FnOnce(&rusqlite::Transaction<'_>, policy::AdmittedPluginOperation) -> crate::Result<T>,
) -> crate::Result<T> {
    crate::server::service_authority::with_service_authority(api, |current, tx| {
        validate_workspace_scope(current, workspace).map_err(|error| error.error)?;
        let worker =
            subject_authorization::source_from_context(context).map_err(|error| error.error)?;
        crate::server::service_authority::require_authenticated_runtime_binding(
            tx,
            workspace,
            context.runtime_source.as_ref(),
        )?;
        let reserved = current
            .store
            .has_active_worker_create_reservation(workspace, &worker)?;
        if current
            .store
            .get_worker_registry(workspace, &worker)?
            .is_none()
            && !reserved
        {
            return Err(policy::failure(PluginHostErrorCode::Denied));
        }
        let execution = if preparing && reserved {
            current.plugin_reserved_identity(&worker, None, None)
        } else {
            subject_authorization::plugin_execution_identity(current, &worker)
                .map_err(|error| error.error)
        }
        .map_err(|error| match error {
            Error::RepositoryConflict(_) => policy::failure(PluginHostErrorCode::Denied),
            error => error,
        })?;
        subject_authorization::authorize_scope(
            current,
            &worker,
            &server_api::authorization::OperationAuthorizationRequest {
                operation: operation_name(operation).into(),
                resource: server_api::authorization::PermissionResource::PluginInstallation {
                    workspace_id: workspace.into(),
                    installation_id: installation.into(),
                },
            },
        )
        .map_err(|error| error.error)?;
        let admitted = policy::authorize(
            tx,
            workspace,
            &execution,
            plan_id,
            installation,
            tools,
            operation,
        )?;
        current.authorize_plugin_entry(&worker, &admitted, tools, None)?;
        effect(tx, admitted)
    })
}

fn with_current_invocation_effect<T>(
    api: &WorkspaceApi,
    context: &ServerRequestContext,
    workspace: &str,
    record: &receipt::InvocationRecord,
    operation: &PluginHostOperation,
    effect: impl FnOnce(&rusqlite::Transaction<'_>, policy::AdmittedPluginOperation) -> crate::Result<T>,
) -> crate::Result<T> {
    let checked_effect = |tx: &rusqlite::Transaction<'_>,
                          admitted: policy::AdmittedPluginOperation| {
        if record.execution != *admitted.plan.plan.execution() {
            return Err(policy::failure(PluginHostErrorCode::Denied));
        }
        receipt::verify_record(tx, record)?;
        effect(tx, admitted)
    };
    match &record.consumer {
        PluginConsumer::ToolCall { tool_name, .. } => with_current_tool_effect(
            api,
            context,
            workspace,
            &record.plan_id,
            &record.installation_id,
            &[tool_name.clone()],
            operation,
            false,
            checked_effect,
        ),
        PluginConsumer::Consumer { export_name, .. } => service::with_current_service_effect(
            api,
            context,
            workspace,
            &record.plan_id,
            &record.installation_id,
            export_name,
            operation,
            |_, _| Ok(()),
            |tx, admitted, ()| checked_effect(tx, admitted),
        ),
    }
}

async fn check_tools(
    api: Arc<WorkspaceApi>,
    context: ServerRequestContext,
    workspace: String,
    plan_id: String,
    installation: String,
    tools: Vec<String>,
    operation: PluginHostOperation,
    preparing: bool,
) -> std::result::Result<policy::AdmittedPluginOperation, PluginHostError> {
    validate_workspace_scope(&api, &workspace).map_err(|e| policy::map_error(e.error))?;
    let worker = subject_authorization::source_from_context(&context)
        .map_err(|e| policy::map_error(e.error))?;
    let reserved = preparing
        && api
            .store
            .has_active_worker_create_reservation(api.workspace_id(), &worker)
            .map_err(policy::map_error)?;
    if !reserved {
        // Runtime availability is preflight only. Resolve persisted identity and
        // policy once below, inside the final native authority reservation.
        let live = api.clone();
        api.host_executors
            .host()
            .map_err(policy::map_error)?
            .run(move || {
                let summary = live
                    .runtime
                    .worker(&worker)
                    .map_err(|_| policy::failure(PluginHostErrorCode::Denied))?;
                if summary.workspace.workspace_id.as_deref() != Some(live.workspace_id()) {
                    return Err(policy::failure(PluginHostErrorCode::Denied));
                }
                Ok(())
            })
            .await
            .map_err(policy::map_error)?;
    }
    let executor = api.config_store.db_executor();
    executor
        .run(move || {
            with_current_tool_effect(
                &api,
                &context,
                &workspace,
                &plan_id,
                &installation,
                &tools,
                &operation,
                preparing,
                |_, admitted| Ok(admitted),
            )
        })
        .await
        .map_err(policy::map_error)
}

async fn invocation(
    api: Arc<WorkspaceApi>,
    context: &ServerRequestContext,
    workspace: &str,
    invocation_id: &str,
    operation: PluginHostOperation,
) -> std::result::Result<
    (receipt::InvocationRecord, policy::AdmittedPluginOperation),
    PluginHostError,
> {
    let store = api.config_store.clone();
    let w = workspace.to_owned();
    let id = invocation_id.to_owned();
    let mut record = store
        .db_executor()
        .run(move || store.with_conn(|conn| receipt::lookup(conn, &w, &id)))
        .await
        .map_err(policy::map_error)?;
    record.service_lease = service_lease();
    let admitted = check(
        api,
        context.clone(),
        workspace.into(),
        record.plan_id.clone(),
        record.installation_id.clone(),
        record.consumer.clone(),
        operation,
    )
    .await?;
    if record.execution != *admitted.plan.plan.execution() {
        return Err(denied());
    }
    require_live_invocation(&record).map_err(policy::map_error)?;
    Ok((record, admitted))
}

fn require_live_invocation(record: &receipt::InvocationRecord) -> crate::Result<()> {
    if record.cancelled {
        return Err(PluginHostError {
            code: PluginHostErrorCode::Cancelled,
            effect: PluginEffectObservation::Indeterminate,
            diagnostic_id: uuid::Uuid::now_v7().to_string(),
        }
        .into());
    }
    if record.expired || record.expires_at_ms <= now_ms() {
        return Err(PluginHostError {
            code: PluginHostErrorCode::ReceiptExpired,
            effect: PluginEffectObservation::Indeterminate,
            diagnostic_id: uuid::Uuid::now_v7().to_string(),
        }
        .into());
    }
    Ok(())
}

/// An Embedded transport retains this context only after the ordinary Runtime
/// source proof verifier has established it. Merely holding WorkspaceApi or human
/// management access does not produce a Host adapter.
#[derive(Clone)]
pub struct EmbeddedPluginHostOwner {
    api: Arc<WorkspaceApi>,
    source: EmbeddedPluginSource,
    workspace: String,
    transport_override: Option<Arc<https::HttpsTransport>>,
}

#[derive(Clone)]
enum EmbeddedPluginSource {
    Signed(Arc<dyn server_api::client_support::RequestAuthorizer>),
    #[cfg(test)]
    Verified(ServerRequestContext),
}

impl EmbeddedPluginHostOwner {
    /// Uses the Runtime's existing signer. Every request is verified by the same
    /// proof owner as Remote; this factory neither creates Worker claims nor
    /// borrows human credentials. No HTTP loopback or standalone fallback.
    pub(crate) fn authenticated(
        api: Arc<WorkspaceApi>,
        workspace: String,
        authorizer: Arc<dyn server_api::client_support::RequestAuthorizer>,
    ) -> Self {
        Self {
            api,
            workspace,
            source: EmbeddedPluginSource::Signed(authorizer),
            transport_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn new(
        api: Arc<WorkspaceApi>,
        context: ServerRequestContext,
        workspace: String,
    ) -> Self {
        Self {
            api,
            source: EmbeddedPluginSource::Verified(context),
            workspace,
            transport_override: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn with_transport(
        mut self,
        transport: impl Into<Arc<https::HttpsTransport>>,
    ) -> Self {
        self.transport_override = Some(transport.into());
        self
    }
}
#[async_trait]
impl yoi_plugin_runtime::owner::PluginHostOwner for EmbeddedPluginHostOwner {
    async fn call(
        &self,
        request: PluginHostRequest,
    ) -> std::result::Result<PluginHostResponse, PluginHostError> {
        let context = match &self.source {
            #[cfg(test)]
            EmbeddedPluginSource::Verified(context) => context.clone(),
            EmbeddedPluginSource::Signed(authorizer) => {
                let body = serde_json::to_vec(&request).map_err(|_| denied())?;
                let mut url =
                    url::Url::parse("https://plugin-owner.invalid/").map_err(|_| denied())?;
                url.path_segments_mut().map_err(|_| denied())?.extend([
                    "api",
                    "w",
                    &self.workspace,
                    "plugin-host",
                ]);
                let path = url.path();
                let headers = authorizer
                    .authorize(server_api::client_support::AuthorizerRequest {
                        method: &reqwest::Method::POST,
                        path_and_query: path,
                        body: &body,
                    })
                    .map_err(|_| denied())?;
                let proof = headers
                    .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(denied)?;
                let source = crate::worker_source::verify_runtime_request_source_proof(
                    &self.api,
                    proof,
                    &self.workspace,
                    worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
                    "POST",
                    path,
                    &worker_runtime::auth::request_body_digest(&body),
                )
                .await
                .map_err(|_| denied())?;
                server_request_context(
                    None,
                    None,
                    Some(ServerRuntimeSource {
                        authentication_binding_id: source.authentication_binding_id,
                        runtime_id: source.runtime_id,
                        worker_id: source.worker_id,
                    }),
                    None,
                    &headers,
                )
            }
        };
        execute_with_transport(
            self.api.clone(),
            context,
            self.workspace.clone(),
            request,
            self.transport_override.clone(),
        )
        .await
    }
}

pub(super) async fn execute(
    api: Arc<WorkspaceApi>,
    context: ServerRequestContext,
    workspace: String,
    request: PluginHostRequest,
) -> std::result::Result<PluginHostResponse, PluginHostError> {
    #[cfg(test)]
    let transport_override = api.plugin_https_transport.clone();
    #[cfg(not(test))]
    let transport_override = None;
    execute_with_transport(api, context, workspace, request, transport_override).await
}

async fn execute_with_transport(
    api: Arc<WorkspaceApi>,
    context: ServerRequestContext,
    workspace: String,
    request: PluginHostRequest,
    transport_override: Option<Arc<https::HttpsTransport>>,
) -> std::result::Result<PluginHostResponse, PluginHostError> {
    // Human management and a Runtime-only (no Worker) source both fail closed.
    subject_authorization::source_from_context(&context).map_err(|_| denied())?;
    match request {
        PluginHostRequest::Service { request } => {
            if service_lease().is_some() {
                return Err(denied());
            }
            service::execute(api, context, workspace, request, transport_override)
                .await
                .map(|response| PluginHostResponse::Service { response })
        }
        request @ (PluginHostRequest::ResolveTicket { .. }
        | PluginHostRequest::ReadTicket { .. }
        | PluginHostRequest::DataGet { .. }
        | PluginHostRequest::DataMutate { .. }
        | PluginHostRequest::DataList { .. }
        | PluginHostRequest::DataLookupMutation { .. }) => {
            data::execute(api, context, workspace, request).await
        }
        PluginHostRequest::Prepare {
            plan_id,
            installation_id,
            tools,
        } => {
            check_tools(
                api,
                context,
                workspace,
                plan_id,
                installation_id,
                tools,
                PluginHostOperation::Admit,
                true,
            )
            .await?;
            Ok(PluginHostResponse::Authorized)
        }
        PluginHostRequest::Begin {
            plan_id,
            installation_id,
            consumer,
        } => {
            let tools = match &consumer {
                PluginConsumer::ToolCall { tool_name, .. } => vec![tool_name.clone()],
                PluginConsumer::Consumer { .. } => return Err(denied()),
            };
            let admitted = check(
                api.clone(),
                context.clone(),
                workspace.clone(),
                plan_id,
                installation_id.clone(),
                consumer.clone(),
                PluginHostOperation::Admit,
            )
            .await?;
            let store = api.config_store.clone();
            let record = store
                .db_executor()
                .run(move || {
                    #[cfg(test)]
                    service::boundary_observation::observe(&admitted.plan.plan_id, "begin");
                    with_current_tool_effect(
                        &api,
                        &context,
                        &workspace,
                        &admitted.plan.plan_id,
                        &installation_id,
                        &tools,
                        &PluginHostOperation::Admit,
                        false,
                        |tx, current| {
                            receipt::begin(
                                tx,
                                &current.plan,
                                &installation_id,
                                &consumer,
                                now_ms(),
                                RECEIPT_RETENTION_MS,
                            )
                        },
                    )
                })
                .await
                .map_err(policy::map_error)?;
            if record.cancelled || record.expired || record.expires_at_ms <= now_ms() {
                return Err(PluginHostError {
                    code: if record.cancelled {
                        PluginHostErrorCode::Cancelled
                    } else {
                        PluginHostErrorCode::ReceiptExpired
                    },
                    effect: PluginEffectObservation::Indeterminate,
                    diagnostic_id: uuid::Uuid::now_v7().to_string(),
                });
            }
            Ok(PluginHostResponse::Invocation {
                invocation_id: record.invocation_id,
                expires_at_ms: record.expires_at_ms,
            })
        }
        PluginHostRequest::Cancel { invocation_id } => {
            if service_lease().is_some() {
                return Err(denied());
            }
            // Do not use invocation(): exact cancellation replay must work after
            // the irreversible bit has already been committed.
            let store = api.config_store.clone();
            let w = workspace.clone();
            let id = invocation_id.clone();
            let record = store
                .db_executor()
                .run(move || store.with_conn(|conn| receipt::lookup(conn, &w, &id)))
                .await
                .map_err(policy::map_error)?;
            check(
                api.clone(),
                context.clone(),
                workspace.clone(),
                record.plan_id.clone(),
                record.installation_id.clone(),
                record.consumer.clone(),
                PluginHostOperation::Admit,
            )
            .await?;
            let store = api.config_store.clone();
            store
                .db_executor()
                .run(move || {
                    with_current_invocation_effect(
                        &api,
                        &context,
                        &workspace,
                        &record,
                        &PluginHostOperation::Admit,
                        |tx, _| receipt::cancel(tx, &workspace, &invocation_id),
                    )
                })
                .await
                .map_err(policy::map_error)?;
            Ok(PluginHostResponse::Authorized)
        }
        PluginHostRequest::Authorize {
            invocation_id,
            operation,
        } => {
            invocation(api, &context, &workspace, &invocation_id, operation).await?;
            Ok(PluginHostResponse::Authorized)
        }
        PluginHostRequest::Open {
            invocation_id,
            slot,
        } => {
            invocation(
                api,
                &context,
                &workspace,
                &invocation_id,
                PluginHostOperation::Open { slot },
            )
            .await?;
            Ok(PluginHostResponse::Opened)
        }
        PluginHostRequest::Log {
            invocation_id,
            entry,
        } => {
            invocation(
                api,
                &context,
                &workspace,
                &invocation_id,
                PluginHostOperation::Log,
            )
            .await?;
            // Guest text/fields are untrusted and may contain echoed credentials.
            // Standard diagnostics retain only this safe event, not their payload.
            validate_log_entry(&entry)?;
            tracing::debug!(invocation = %invocation_id, "plugin log event admitted");
            Ok(PluginHostResponse::Logged)
        }
        PluginHostRequest::Send {
            invocation_id,
            slot,
            request,
        } => {
            let operation = PluginHostOperation::Send { slot: slot.clone() };
            let (record, admitted) = invocation(
                api.clone(),
                &context,
                &workspace,
                &invocation_id,
                operation.clone(),
            )
            .await?;
            let (prepared, fingerprint) =
                prepare_send(&admitted, &slot, &request).map_err(policy::map_error)?;
            let binding = admitted.binding.as_ref().ok_or_else(denied)?;
            let store = api.config_store.clone();
            let r = record.clone();
            let fp = fingerprint.clone();
            let key = request.effect_key.clone();
            let effect_workspace = workspace.clone();
            let effect_api = api.clone();
            let effect_context = context.clone();
            let effect_operation = operation.clone();
            let previous = admitted.clone();
            let admission = store
                .db_executor()
                .run(move || {
                    #[cfg(test)]
                    service::boundary_observation::observe(&r.plan_id, "effect");
                    with_current_invocation_effect(
                        &effect_api,
                        &effect_context,
                        &effect_workspace,
                        &r,
                        &effect_operation,
                        |tx, current| {
                            if current.plan != previous.plan
                                || current.pin != previous.pin
                                || current.binding != previous.binding
                                || current.data_collections != previous.data_collections
                                || current.services != previous.services
                            {
                                return Err(policy::failure(PluginHostErrorCode::Denied));
                            }
                            receipt::effect_admit(tx, &r, &key, &fp, now_ms())
                        },
                    )
                })
                .await
                .map_err(policy::map_error)?;
            let result = match admission {
                receipt::EffectAdmission::Replay(result) => result,
                receipt::EffectAdmission::Dispatch => {
                    // A second current check fences cancellation/revocation that
                    // happened while waiting for durable admission. Any lost
                    // acknowledgement from this point remains indeterminate.
                    invocation(
                        api.clone(),
                        &context,
                        &workspace,
                        &invocation_id,
                        operation.clone(),
                    )
                    .await?;
                    let secret = load_send_secret(&api.config.data_root, &workspace, binding)?;
                    let transport = match transport_override {
                        Some(transport) => transport,
                        None => Arc::new(transport(&api).await?),
                    };
                    let result =
                        send_with_authority(&transport, binding, prepared, secret, || async {
                            invocation(
                                api.clone(),
                                &context,
                                &workspace,
                                &invocation_id,
                                operation.clone(),
                            )
                            .await
                            .map(|_| ())
                        })
                        .await;
                    let store = api.config_store.clone();
                    let r = record;
                    let fp = fingerprint;
                    let key = request.effect_key;
                    let saved = result.clone();
                    store
                        .db_executor()
                        .run(move || {
                            store.with_immediate_transaction(|tx| {
                                receipt::effect_complete(tx, &r, &key, &fp, &saved)
                            })
                        })
                        .await
                        .map_err(|_| PluginHostError {
                            code: PluginHostErrorCode::Indeterminate,
                            effect: PluginEffectObservation::Indeterminate,
                            diagnostic_id: uuid::Uuid::now_v7().to_string(),
                        })?;
                    result
                }
            };
            // Both saved response replay and new network results require current
            // read/publication authority. No denied payload reaches the Runtime.
            let observation = result
                .as_ref()
                .map(|_| PluginEffectObservation::ResponseObserved)
                .unwrap_or_else(|error| error.effect);
            invocation(api.clone(), &context, &workspace, &invocation_id, operation)
                .await
                .map_err(|mut error| {
                    error.effect = observation;
                    error
                })?;
            invocation(
                api,
                &context,
                &workspace,
                &invocation_id,
                PluginHostOperation::Publish,
            )
            .await
            .map_err(|mut error| {
                error.effect = observation;
                error
            })?;
            result.map(|response| PluginHostResponse::Response { response })
        }
    }
}

fn prepare_send(
    admitted: &policy::AdmittedPluginOperation,
    slot: &str,
    request: &PluginHttpRequest,
) -> crate::Result<(https::PreparedRequest, String)> {
    let binding = admitted.binding.as_ref().ok_or_else(denied)?;
    let prepared = https::prepare(
        binding,
        https::HttpsRequest {
            method: request.method.clone(),
            path: request.path.clone(),
            query: request.query.clone(),
            headers: request.headers.clone(),
            body: request.body.clone(),
            timeout_ms: request.timeout_ms,
            effect_key: request.effect_key.clone(),
        },
    )
    .map_err(transport_error)?;
    let normalized = prepared.normalized();
    let normalized_dto = PluginHttpRequest {
        method: normalized.method.clone(),
        path: normalized.path.clone(),
        query: normalized.query.clone(),
        headers: normalized.headers.clone(),
        body: normalized.body.clone(),
        timeout_ms: normalized.timeout_ms,
        effect_key: normalized.effect_key.clone(),
    };
    let fingerprint = policy::request_fingerprint(admitted, slot, &normalized_dto)?;
    Ok((prepared, fingerprint))
}

fn load_send_secret(
    data_root: &std::path::Path,
    workspace: &str,
    binding: &crate::plugin_binding::PluginConnectionBinding,
) -> std::result::Result<Option<zeroize::Zeroizing<String>>, PluginHostError> {
    if binding.secret_ref.is_empty() {
        return Ok(None);
    }
    let root = ServerConfig::workspace_backend_data_root_for_data_dir(data_root, workspace);
    let value = secrets::SecretStore::new(root)
        .get(&format!("plugin/{}", binding.secret_ref))
        .map_err(|_| denied())?;
    Ok(Some(zeroize::Zeroizing::new(value.into_string())))
}

async fn send_with_authority<F, Fut>(
    transport: &https::HttpsTransport,
    binding: &crate::plugin_binding::PluginConnectionBinding,
    prepared: https::PreparedRequest,
    secret: Option<zeroize::Zeroizing<String>>,
    check: F,
) -> std::result::Result<PluginHttpResponse, PluginHostError>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: std::future::Future<Output = std::result::Result<(), PluginHostError>> + Send,
{
    let cancellation = CancellationToken::new();
    let check = &check;
    let sending = transport.execute_with_guard(
        binding,
        prepared,
        secret.as_deref().map(String::as_str),
        &cancellation,
        || async move { check().await.map_err(|_| https::TransportError::Denied) },
    );
    // Dropping the single-use transport on revocation or a stalled owner
    // cannot establish that the remote effect rolled back.
    tokio::select! {
        result = sending => result.map(|response| PluginHttpResponse {
            status: response.status,
            headers: response.headers,
            body: response.body,
        }).map_err(sent_transport_error),
        error = monitor_invocation(check) => {
            cancellation.cancel();
            Err(error)
        }
    }
}

async fn monitor_invocation<Fut>(check: impl Fn() -> Fut) -> PluginHostError
where
    Fut: std::future::Future<Output = std::result::Result<(), PluginHostError>>,
{
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let checked = tokio::time::timeout(std::time::Duration::from_secs(1), check()).await;
        let error = match checked {
            Ok(Ok(())) => continue,
            Ok(Err(error)) => error,
            Err(_) => policy::map_error(policy::failure(PluginHostErrorCode::Unavailable)),
        };
        // After admission the request may have reached the peer. Neither a
        // failed check nor a local connection shutdown proves remote rollback.
        return PluginHostError {
            effect: PluginEffectObservation::Indeterminate,
            ..error
        };
    }
}

async fn transport(
    api: &WorkspaceApi,
) -> std::result::Result<https::HttpsTransport, PluginHostError> {
    Ok(https::HttpsTransport::new(
        transport_policy(api, resolve_control_plane).await?,
    ))
}

async fn resolve_control_plane(
    host: String,
    port: u16,
) -> std::result::Result<Vec<std::net::SocketAddr>, https::TransportError> {
    tokio::net::lookup_host((host, port))
        .await
        .map(|addresses| addresses.take(65).collect())
        .map_err(|_| https::TransportError::Dns)
}

pub(super) async fn transport_policy<F, Fut>(
    api: &WorkspaceApi,
    resolve: F,
) -> std::result::Result<https::TransportPolicy, PluginHostError>
where
    F: Fn(String, u16) -> Fut,
    Fut: std::future::Future<
            Output = std::result::Result<Vec<std::net::SocketAddr>, https::TransportError>,
        >,
{
    // Current server-owned bindings include dynamically registered endpoints in
    // other Workspaces, even when they were absent from the startup config.
    let store = api.config_store.clone();
    let registered = store
        .db_executor()
        .run(move || {
            store.with_conn(|conn| {
                let mut statement =
                    conn.prepare("SELECT DISTINCT base_url FROM workspace_runtime_bindings")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
        })
        .await
        .map_err(policy::map_error)?;
    control_plane_policy(
        api.config
            .plugin_control_plane_endpoints()
            .iter()
            .chain(registered.iter())
            .cloned()
            .collect(),
        resolve,
    )
    .await
}

async fn control_plane_policy<F, Fut>(
    endpoints: Vec<String>,
    resolve: F,
) -> std::result::Result<https::TransportPolicy, PluginHostError>
where
    F: Fn(String, u16) -> Fut,
    Fut: std::future::Future<
            Output = std::result::Result<Vec<std::net::SocketAddr>, https::TransportError>,
        >,
{
    let mut hosts = std::collections::BTreeSet::new();
    let mut ips = std::collections::BTreeSet::new();
    for address in endpoints {
        if let Ok(url) = url::Url::parse(&address) {
            if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
                continue;
            }
            if let Some(host) = url.host_str() {
                let host = host.trim_start_matches('[').trim_end_matches(']');
                hosts.insert(host.to_ascii_lowercase());
                if let Ok(ip) = host.parse() {
                    ips.insert(ip);
                } else {
                    let port = url.port_or_known_default().ok_or_else(denied)?;
                    let resolved = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        resolve(host.to_owned(), port),
                    )
                    .await
                    .map_err(|_| transport_error(https::TransportError::Dns))?
                    .map_err(|_| transport_error(https::TransportError::Dns))?;
                    if resolved.is_empty() {
                        return Err(transport_error(https::TransportError::Dns));
                    }
                    for (index, address) in resolved.into_iter().enumerate() {
                        if index >= 64 {
                            return Err(transport_error(https::TransportError::Dns));
                        }
                        ips.insert(address.ip());
                    }
                }
            }
        }
    }
    Ok(https::TransportPolicy {
        denied_addresses: ips,
        denied_hosts: hosts,
    })
}
fn sent_transport_error(error: https::TransportError) -> PluginHostError {
    match error {
        https::TransportError::ResponseLimit => PluginHostError {
            code: PluginHostErrorCode::QuotaExceeded,
            effect: PluginEffectObservation::ResponseObserved,
            diagnostic_id: uuid::Uuid::now_v7().to_string(),
        },
        https::TransportError::UnsupportedEncoding => PluginHostError {
            code: PluginHostErrorCode::Unsupported,
            effect: PluginEffectObservation::ResponseObserved,
            diagnostic_id: uuid::Uuid::now_v7().to_string(),
        },
        https::TransportError::HeaderLimit => PluginHostError {
            code: PluginHostErrorCode::QuotaExceeded,
            effect: PluginEffectObservation::Indeterminate,
            diagnostic_id: uuid::Uuid::now_v7().to_string(),
        },
        https::TransportError::Unavailable
        | https::TransportError::DeadlineExceeded
        | https::TransportError::Cancelled => PluginHostError {
            code: PluginHostErrorCode::Indeterminate,
            effect: PluginEffectObservation::Indeterminate,
            diagnostic_id: uuid::Uuid::now_v7().to_string(),
        },
        other => transport_error(other),
    }
}
fn transport_error(error: https::TransportError) -> PluginHostError {
    let code = match error {
        https::TransportError::Denied | https::TransportError::InvalidBinding => {
            PluginHostErrorCode::Denied
        }
        https::TransportError::InvalidRequest => PluginHostErrorCode::InvalidInput,
        https::TransportError::HeaderLimit
        | https::TransportError::RequestLimit
        | https::TransportError::ResponseLimit => PluginHostErrorCode::QuotaExceeded,
        https::TransportError::DeadlineExceeded => PluginHostErrorCode::DeadlineExceeded,
        https::TransportError::Cancelled => PluginHostErrorCode::Cancelled,
        _ => PluginHostErrorCode::Unavailable,
    };
    PluginHostError {
        code,
        effect: PluginEffectObservation::NotDispatched,
        diagnostic_id: uuid::Uuid::now_v7().to_string(),
    }
}

#[cfg(unix)]
#[path = "catalog_plugin_host_route.rs"]
mod postgres_route;
#[cfg(all(test, unix))]
pub(crate) use postgres_route::postgres_plugin_host_test_router;
#[cfg(unix)]
pub(super) use postgres_route::router as postgres_router;
#[cfg(unix)]
#[path = "catalog_plugin_host_send.rs"]
mod postgres_send;
#[cfg(unix)]
pub(super) use postgres_send::PostgresPluginHost;

#[cfg(unix)]
pub(super) async fn execute_postgres(
    host: &PostgresPluginHost,
    context: ServerRequestContext,
    workspace: String,
    request: PluginHostRequest,
) -> std::result::Result<PluginHostResponse, PluginHostError> {
    let catalog = &host.catalog;
    let source = context
        .runtime_source
        .filter(|source| source.worker_id.is_some())
        .ok_or_else(denied)?;
    match request {
        PluginHostRequest::Service { request } => {
            let response = match request {
                PluginServiceRequest::Prepare {
                    plan_id,
                    installation_id,
                    service_name,
                    operation,
                } => {
                    let operation = match operation {
                        server_api::PluginServiceLifecycleOperation::Admit => {
                            PluginHostOperation::Admit
                        }
                        server_api::PluginServiceLifecycleOperation::Publish => {
                            PluginHostOperation::Publish
                        }
                    };
                    catalog
                        .check_plugin_service_lifecycle(
                            workspace,
                            source,
                            plan_id,
                            installation_id,
                            service_name,
                            operation,
                        )
                        .await
                        .map_err(policy::map_error)?;
                    PluginServiceResponse::Prepared
                }
                PluginServiceRequest::LifecycleLog {
                    plan_id,
                    installation_id,
                    service_name,
                    entry,
                } => {
                    catalog
                        .check_plugin_service_lifecycle(
                            workspace,
                            source,
                            plan_id.clone(),
                            installation_id,
                            service_name,
                            PluginHostOperation::Log,
                        )
                        .await
                        .map_err(policy::map_error)?;
                    validate_log_entry(&entry)?;
                    tracing::debug!(plan = %plan_id, "plugin service lifecycle log admitted");
                    PluginServiceResponse::Logged
                }
                PluginServiceRequest::Diagnostics { consumer_id } => {
                    let diagnostics = catalog
                        .worker_plugin_service_diagnostics(workspace, source, consumer_id)
                        .await
                        .map_err(policy::map_error)?;
                    PluginServiceResponse::Diagnostics { diagnostics }
                }
                PluginServiceRequest::Acquire {
                    plan_id,
                    installation_id,
                    service_name,
                } => {
                    let lease = catalog
                        .acquire_plugin_service(
                            workspace,
                            source,
                            plan_id,
                            installation_id,
                            service_name,
                        )
                        .await
                        .map_err(policy::map_error)?;
                    PluginServiceResponse::Acquired { lease }
                }
                PluginServiceRequest::Release { lease } => {
                    catalog
                        .release_plugin_service(&workspace, &source, &lease)
                        .await
                        .map_err(policy::map_error)?;
                    PluginServiceResponse::Released
                }
                PluginServiceRequest::ObserveLifecycle { lease, observation } => {
                    catalog
                        .observe_plugin_service_lifecycle(&workspace, &source, &lease, &observation)
                        .await
                        .map_err(policy::map_error)?;
                    PluginServiceResponse::LifecycleObserved
                }
                request @ (PluginServiceRequest::Poll { .. }
                | PluginServiceRequest::Complete { .. }) => catalog
                    .run_plugin_service_delivery(workspace, source, request)
                    .await
                    .map_err(policy::map_error)?,
                PluginServiceRequest::Host { lease, request } => {
                    let response =
                        execute_postgres_invocation(host, workspace, source, *request, Some(lease))
                            .await?;
                    PluginServiceResponse::Host {
                        response: Box::new(response.try_into().map_err(|_| denied())?),
                    }
                }
            };
            Ok(PluginHostResponse::Service { response })
        }
        PluginHostRequest::Prepare {
            plan_id,
            installation_id,
            tools,
        } => {
            catalog
                .with_plugin_tool_authority(
                    workspace,
                    source,
                    crate::worker_source::PluginToolAdmission {
                        plan_id,
                        installation_id,
                        tools,
                        operation: PluginHostOperation::Admit,
                    },
                    true,
                    |_, _| Box::pin(async { Ok(()) }),
                )
                .await
                .map_err(policy::map_error)?;
            Ok(PluginHostResponse::Authorized)
        }
        PluginHostRequest::Begin {
            plan_id,
            installation_id,
            consumer,
        } => {
            let PluginConsumer::ToolCall { tool_name, .. } = &consumer else {
                return Err(denied());
            };
            let tools = vec![tool_name.clone()];
            let record = catalog
                .with_plugin_tool_authority(
                    workspace,
                    source,
                    crate::worker_source::PluginToolAdmission {
                        plan_id,
                        installation_id: installation_id.clone(),
                        tools,
                        operation: PluginHostOperation::Admit,
                    },
                    false,
                    move |tx, admitted| {
                        Box::pin(async move {
                            receipt::postgres::InvocationLedger::new(tx)
                                .await?
                                .begin(
                                    &admitted.plan,
                                    &installation_id,
                                    &consumer,
                                    now_ms(),
                                    RECEIPT_RETENTION_MS,
                                )
                                .await
                        })
                    },
                )
                .await
                .map_err(policy::map_error)?;
            require_live_invocation(&record).map_err(policy::map_error)?;
            Ok(PluginHostResponse::Invocation {
                invocation_id: record.invocation_id,
                expires_at_ms: record.expires_at_ms,
            })
        }
        PluginHostRequest::Cancel { invocation_id } => {
            catalog
                .with_plugin_invocation_authority(
                    workspace,
                    source,
                    invocation_id,
                    None,
                    PluginHostOperation::Admit,
                    false,
                    |tx, record, _| {
                        Box::pin(async move {
                            receipt::postgres::InvocationLedger::new(tx)
                                .await?
                                .cancel(&record)
                                .await
                        })
                    },
                )
                .await
                .map_err(policy::map_error)?;
            Ok(PluginHostResponse::Authorized)
        }
        request => {
            let invocation = request.try_into().map_err(|_| denied())?;
            execute_postgres_invocation(host, workspace, source, invocation, None).await
        }
    }
}

#[cfg(unix)]
async fn execute_postgres_invocation(
    host: &PostgresPluginHost,
    workspace: String,
    source: ServerRuntimeSource,
    request: PluginInvocationRequest,
    service_lease: Option<PluginServiceLease>,
) -> std::result::Result<PluginHostResponse, PluginHostError> {
    let catalog = &host.catalog;
    match request {
        PluginInvocationRequest::Authorize {
            invocation_id,
            operation,
        } => {
            catalog
                .with_plugin_invocation_authority(
                    workspace,
                    source,
                    invocation_id,
                    service_lease,
                    operation,
                    false,
                    |_, record, _| Box::pin(async move { require_live_invocation(&record) }),
                )
                .await
                .map_err(policy::map_error)?;
            Ok(PluginHostResponse::Authorized)
        }
        PluginInvocationRequest::Open {
            invocation_id,
            slot,
        } => {
            catalog
                .with_plugin_invocation_authority(
                    workspace,
                    source,
                    invocation_id,
                    service_lease,
                    PluginHostOperation::Open { slot },
                    false,
                    |_, record, _| Box::pin(async move { require_live_invocation(&record) }),
                )
                .await
                .map_err(policy::map_error)?;
            Ok(PluginHostResponse::Opened)
        }
        PluginInvocationRequest::Log {
            invocation_id,
            entry,
        } => {
            catalog
                .with_plugin_invocation_authority(
                    workspace,
                    source,
                    invocation_id.clone(),
                    service_lease,
                    PluginHostOperation::Log,
                    false,
                    |_, record, _| Box::pin(async move { require_live_invocation(&record) }),
                )
                .await
                .map_err(policy::map_error)?;
            validate_log_entry(&entry)?;
            tracing::debug!(invocation = %invocation_id, "plugin log event admitted");
            Ok(PluginHostResponse::Logged)
        }
        PluginInvocationRequest::Send {
            invocation_id,
            slot,
            request,
        } => {
            host.send(
                workspace,
                source,
                invocation_id,
                service_lease,
                slot,
                request,
            )
            .await
        }
        request @ (PluginInvocationRequest::ResolveTicket { .. }
        | PluginInvocationRequest::ReadTicket { .. }
        | PluginInvocationRequest::DataGet { .. }
        | PluginInvocationRequest::DataMutate { .. }
        | PluginInvocationRequest::DataList { .. }
        | PluginInvocationRequest::DataLookupMutation { .. }) => {
            data::execute_postgres(catalog, source, workspace, request.into(), service_lease).await
        }
    }
}
