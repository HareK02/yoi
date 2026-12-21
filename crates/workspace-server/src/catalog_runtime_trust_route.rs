//! The existing owner-authorized Runtime revocation, without physical removal.
use super::*;
use api_macros::HttpError;
use axum::Extension;
use server_api::{
    RevokeRuntimeTrustKeyRequest, RuntimeManagementApiError, RuntimeTrustConflictKind,
    RuntimeTrustConflictResponse, server_api_operations::RuntimeTrustKeyRevoke,
};

impl WorkspaceCatalogRoutes {
    pub(in crate::server) fn postgres_runtime_trust_routes(&self) -> Router {
        let Self::Postgres { store, .. } = self else {
            unreachable!("only the PostgreSQL catalog mounts these routes");
        };
        Router::new()
            .route(
                RuntimeTrustKeyRevoke::METADATA.path,
                axum::routing::delete(revoke),
            )
            .route_layer(middleware::from_fn_with_state(
                self.clone(),
                super::membership::authorize,
            ))
            .with_state(store.clone())
    }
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
