//! Owner-authorized Runtime trust changes without Runtime lifecycle effects.
use super::*;
use api_macros::HttpError;
use axum::Extension;
use server_api::{
    RevokeRuntimeTrustKeyRequest, RuntimeManagementApiError, RuntimeTrustConflictKind,
    RuntimeTrustConflictResponse,
    server_api_operations::{RuntimeCreate, RuntimeTrustKeyRevoke},
};

impl WorkspaceCatalogRoutes {
    pub(in crate::server) fn postgres_runtime_trust_routes(
        &self,
        runtime_detached: bool,
    ) -> Router {
        let Self::Postgres {
            store,
            signing_materials,
        } = self
        else {
            unreachable!("only the PostgreSQL catalog mounts these routes");
        };
        let router = Router::new().route(
            RuntimeTrustKeyRevoke::METADATA.path,
            axum::routing::delete(revoke),
        );
        // Do not rotate a connection in use. Like SQLite registration, this
        // path must not displace observed active Workers. The cold catalog
        // has no live client and does not attach one during this operation.
        let router = if runtime_detached {
            router.merge(
                Router::new()
                    .route(RuntimeCreate::METADATA.path, axum::routing::post(reconnect))
                    .with_state((store.clone(), signing_materials.clone())),
            )
        } else {
            router
        };
        router
            .route_layer(middleware::from_fn_with_state(
                self.clone(),
                super::membership::authorize,
            ))
            .with_state(store.clone())
    }
}

async fn reconnect(
    State((store, materials)): State<(
        Arc<crate::worker_source::PostgresCatalog>,
        Arc<dyn WorkspaceSigningMaterialStore>,
    )>,
    Extension(actor): Extension<RequestActor>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Json(request): Json<CreateRemoteRuntimeRequest>,
) -> Response {
    match reconnect_imported_runtime(store, materials, &actor, workspace_id, request).await {
        Ok(resource) => api_macros::axum::json_response(StatusCode::OK, resource),
        Err(error) => {
            let error = error.into_repository_api_error();
            api_macros::axum::json_response(api_macros::axum::status(error.status_code()), error)
        }
    }
}

async fn reconnect_imported_runtime(
    store: Arc<crate::worker_source::PostgresCatalog>,
    materials: Arc<dyn WorkspaceSigningMaterialStore>,
    actor: &RequestActor,
    workspace_id: String,
    request: CreateRemoteRuntimeRequest,
) -> ApiResult<WorkspaceRuntimeResource> {
    if !crate::hosts::is_loopback_runtime_origin(&request.endpoint) {
        return Err(Error::InvalidInput(
            "The isolated catalog requires a loopback Runtime origin".into(),
        )
        .into());
    }
    let endpoint = validate_runtime_connection_request(&request).await?;
    // Isolated startup matches the stored origin against an explicit socket
    // address. Url normalizes even an explicit :80 away, so do not consume the
    // one-time replacement with an origin that startup cannot select.
    if endpoint.scheme() != "http" || endpoint.port().is_none_or(|port| port == 0) {
        return Err(Error::InvalidInput(
            "The isolated catalog requires a loopback HTTP Runtime origin with a nonzero, non-default port".into(),
        )
        .into());
    }
    let runtime_id = request.public_bundle.identity_id.trim().to_string();
    if runtime_id == EMBEDDED_WORKER_RUNTIME_ID {
        return Err(Error::InvalidInput(
            "The embedded Runtime is not a remote registration".into(),
        )
        .into());
    }
    let expected = request.expected_binding_id.as_deref().ok_or_else(|| {
        Error::InvalidInput(
            "The current historical Runtime registration generation is required".into(),
        )
    })?;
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
    let binding = store
        .replace_imported_runtime_key(proposed, expected, actor, materials.as_ref())
        .await?;
    Ok(unconnected_runtime_binding_resource(&binding))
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
    // This limited catalog mounts no live Runtime clients or subscriptions.
    // The result is a durable trust observation, not a Runtime stop receipt.
    Ok(WorkspaceRuntimeDetail {
        workspace_id,
        runtime: unconnected_runtime_binding_resource(&binding),
        endpoint: Some(binding.base_url.clone()),
        trust_key: project_runtime_trust_key(&binding),
        recent_audit: audit,
    })
}
