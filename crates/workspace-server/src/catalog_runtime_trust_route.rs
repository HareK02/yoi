//! Owner-authorized Runtime trust changes without Runtime lifecycle effects.
use super::*;
use api_macros::HttpError;
use axum::Extension;
use server_api::{
    RevokeRuntimeTrustKeyRequest, RuntimeManagementApiError, RuntimeTrustConflictKind,
    RuntimeTrustConflictResponse,
    server_api_operations::{RuntimeCreate, RuntimeTrustKeyRevoke},
};

#[derive(Clone, Copy)]
enum Registration {
    LocalInitial,
    ReauthorizeImported,
}

type RegistrationState = (
    Arc<crate::worker_source::PostgresCatalog>,
    Arc<dyn WorkspaceSigningMaterialStore>,
    Registration,
);

impl WorkspaceCatalogRoutes {
    pub(in crate::server) fn postgres_local_runtime_trust_routes(&self) -> Router {
        self.runtime_trust_routes(Some(Registration::LocalInitial))
    }

    pub(in crate::server) fn postgres_runtime_trust_routes(
        &self,
        runtime_detached: bool,
    ) -> Router {
        // Never replace a key backing an attached validation Runtime.
        self.runtime_trust_routes(runtime_detached.then_some(Registration::ReauthorizeImported))
    }

    fn runtime_trust_routes(&self, registration: Option<Registration>) -> Router {
        let Self::Postgres {
            store,
            signing_materials,
            ..
        } = self
        else {
            unreachable!("only the PostgreSQL catalog mounts these routes");
        };
        let router = Router::new().route(
            RuntimeTrustKeyRevoke::METADATA.path,
            axum::routing::delete(revoke),
        );
        let router = match registration {
            Some(mode) => router.merge(
                Router::new()
                    .route(RuntimeCreate::METADATA.path, axum::routing::post(register))
                    .with_state((store.clone(), signing_materials.clone(), mode)),
            ),
            None => router,
        };
        let service = Arc::new(ServerApiContractService::PostgresRuntimeRemoval(
            store.clone(),
        ));
        router
            .with_state(store.clone())
            .merge(server_api::server_api_axum::runtime_remove(service))
            .route_layer(middleware::from_fn_with_state(
                self.clone(),
                super::membership::authorize,
            ))
    }

    pub(in crate::server) async fn replay_postgres_runtime_removal(
        store: &crate::worker_source::PostgresCatalog,
        actor: &RequestActor,
        workspace: &str,
        runtime: &str,
        request: RemoveRuntimeRequest,
    ) -> ApiResult<RuntimeRemovalOperationResponse> {
        if runtime == EMBEDDED_WORKER_RUNTIME_ID {
            return Err(settings_bad_request(
                "embedded_runtime_not_config_managed",
                "the embedded Runtime is built in and cannot be removed",
            ));
        }
        if request.operation_id.is_empty() || request.operation_id.len() > 128 {
            return Err(Error::InvalidInput(
                "operation_id must contain between 1 and 128 bytes".into(),
            )
            .into());
        }
        let receipt = store
            .replay_legacy_runtime_removal(
                workspace,
                runtime,
                actor,
                &request.operation_id,
                &request.expected_binding_id,
            )
            .await?;
        Ok(runtime_removal_response(receipt))
    }
}

async fn register(
    State((store, materials, registration)): State<RegistrationState>,
    Extension(actor): Extension<RequestActor>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Json(request): Json<CreateRemoteRuntimeRequest>,
) -> Response {
    match register_runtime(
        store,
        materials,
        &actor,
        workspace_id,
        request,
        registration,
    )
    .await
    {
        Ok((status, resource)) => api_macros::axum::json_response(status, resource),
        Err(error) => {
            let error = error.into_repository_api_error();
            api_macros::axum::json_response(api_macros::axum::status(error.status_code()), error)
        }
    }
}

async fn register_runtime(
    store: Arc<crate::worker_source::PostgresCatalog>,
    materials: Arc<dyn WorkspaceSigningMaterialStore>,
    actor: &RequestActor,
    workspace_id: String,
    request: CreateRemoteRuntimeRequest,
    registration: Registration,
) -> ApiResult<(StatusCode, WorkspaceRuntimeResource)> {
    // Reject before the common validator could resolve or contact a remote host.
    if !crate::hosts::is_local_catalog_runtime_origin(&request.endpoint) {
        return Err(Error::InvalidInput(
            "The local catalog requires a loopback HTTP Runtime origin with a nonzero, non-default port".into(),
        ).into());
    }
    let endpoint = validate_runtime_connection_request(&request).await?;
    let runtime_id = request.public_bundle.identity_id.trim().to_string();
    if runtime_id == EMBEDDED_WORKER_RUNTIME_ID {
        return Err(Error::InvalidInput(
            "The embedded Runtime is not a remote registration".into(),
        )
        .into());
    }
    let now = crate::auth::now_rfc3339();
    let proposed = WorkspaceRuntimeBinding {
        workspace_id,
        display_name: request
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&runtime_id)
            .into(),
        runtime_id,
        base_url: endpoint.to_string().trim_end_matches('/').into(),
        public_key: request.public_bundle.public_key.trim().into(),
        public_key_fingerprint: String::new(),
        binding_id: String::new(),
        authentication_mode: StoredRuntimeAuthenticationMode::WorkspaceIdentity,
        created_at: now.clone(),
        updated_at: now,
        revoked_at: None,
    };
    let (status, binding) = match registration {
        Registration::LocalInitial => {
            if request.expected_binding_id.is_some() {
                return Err(Error::InvalidInput(
                    "The local catalog only supports initial Runtime registration".into(),
                )
                .into());
            }
            let (change, binding) = store
                .register_local_runtime_key(proposed, actor, materials.as_ref())
                .await?;
            let status = if change == WorkspaceRuntimeBindingMutation::Created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (status, binding)
        }
        Registration::ReauthorizeImported => {
            let expected = request.expected_binding_id.as_deref().ok_or_else(|| {
                Error::InvalidInput(
                    "The current historical Runtime registration generation is required".into(),
                )
            })?;
            let binding = store
                .replace_imported_runtime_key(proposed, expected, actor, materials.as_ref())
                .await?;
            (StatusCode::OK, binding)
        }
    };
    let mut resource = unconnected_runtime_binding_resource(&binding);
    resource.http_status = status.as_u16();
    Ok((status, resource))
}

async fn revoke(
    State(store): State<Arc<crate::worker_source::PostgresCatalog>>,
    Extension(actor): Extension<RequestActor>,
    AxumPath(ScopedRuntimePath {
        workspace_id,
        runtime_id,
    }): AxumPath<ScopedRuntimePath>,
    Json(request): Json<RevokeRuntimeTrustKeyRequest>,
) -> Response {
    match revoke_trust(store, &actor, workspace_id, runtime_id, request).await {
        Ok(detail) => api_macros::axum::json_response(StatusCode::OK, detail),
        Err(error) => api_macros::axum::json_response(
            StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            error,
        ),
    }
}

async fn revoke_trust(
    store: Arc<crate::worker_source::PostgresCatalog>,
    actor: &RequestActor,
    workspace_id: String,
    runtime_id: String,
    request: RevokeRuntimeTrustKeyRequest,
) -> std::result::Result<WorkspaceRuntimeDetail, RuntimeManagementApiError> {
    validate_runtime_trust_revocation(&runtime_id, &request)
        .map_err(ApiError::into_repository_api_error)?;
    let (binding, audit) = match store
        .revoke_runtime_trust(
            &workspace_id,
            &runtime_id,
            actor,
            &request.expected_binding_id,
        )
        .await
    {
        Ok(result) => result,
        Err(Error::RuntimeBindingIdConflict { .. }) => {
            // This lookup can only supplement the already known refusal. Check
            // owner again instead of exposing binding metadata after owner loss.
            let current = store
                .observe_runtime_trust_for_owner(&workspace_id, &runtime_id, actor)
                .await
                .ok()
                .flatten();
            return Err(RuntimeManagementApiError::trust_conflict(RuntimeTrustConflictResponse {
                error: RuntimeTrustConflictKind::StaleBinding,
                message: "the Runtime trust binding changed; inspect current trust before making a new change".into(),
                current_binding_id: current.as_ref().map(|b| b.binding_id.clone()),
                current_fingerprint: current.map(|b| b.public_key_fingerprint),
            }));
        }
        Err(error) => return Err(error.into()),
    };
    // The result is a durable trust observation, not a Runtime stop receipt.
    Ok(WorkspaceRuntimeDetail {
        workspace_id,
        runtime: unconnected_runtime_binding_resource(&binding),
        endpoint: Some(binding.base_url.clone()),
        trust_key: project_runtime_trust_key(&binding),
        recent_audit: audit,
    })
}
