//! The existing generated Flow routes with PostgreSQL catalog admission.

use super::catalog_hosting_routes::{WorkspaceCatalogRoutes, catalog_actor_for_browser_mutation};
use super::*;
use crate::worker_source::PostgresCatalog;

#[derive(Clone)]
struct FlowAdmission {
    routes: WorkspaceCatalogRoutes,
    catalog: Arc<PostgresCatalog>,
    audience: String,
}

pub(super) fn router(
    routes: WorkspaceCatalogRoutes,
    catalog: Arc<PostgresCatalog>,
    listen: std::net::SocketAddr,
) -> Router {
    generated_flow_source_router(Arc::new(ServerApiContractService::PostgresFlowSources(
        catalog.clone(),
    )))
    .route_layer(axum::middleware::from_fn_with_state(
        FlowAdmission {
            routes,
            catalog,
            audience: format!("http://{listen}"),
        },
        admit,
    ))
}

async fn admit(
    State(admission): State<FlowAdmission>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
    next: axum::middleware::Next,
) -> Response {
    let context = if let Some(proof) = request
        .headers()
        .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
    {
        let path = signed_request_target(request.uri()).to_owned();
        let method = request.method().as_str().to_owned();
        let Ok(proof) = proof.to_str().map(str::to_owned) else {
            return repository_api_rejection(
                &path,
                StatusCode::FORBIDDEN,
                "invalid Runtime source proof",
            );
        };
        let digest = match runtime_request_body_digest(&mut request).await {
            Ok(digest) => digest,
            Err(response) => return response,
        };
        let source = match admission
            .catalog
            .verify_flow_runtime_source(
                &admission.audience,
                &proof,
                &workspace_id,
                &method,
                &path,
                &digest,
            )
            .await
        {
            Ok(source) => source,
            Err(error) => {
                return runtime_request_proof_rejection(&method, &path, &workspace_id, &error);
            }
        };
        server_request_context(
            None,
            None,
            Some(server_api::ServerRuntimeSource {
                runtime_id: source.runtime_id,
                worker_id: source.worker_id,
                authentication_binding_id: source.authentication_binding_id,
            }),
            None,
            request.headers(),
        )
    } else {
        let actor = match catalog_actor_for_browser_mutation(
            &admission.routes,
            request.headers(),
            request.method(),
        )
        .await
        {
            Ok(Some(actor)) => actor,
            Ok(None) => {
                return repository_api_rejection(
                    request.uri().path(),
                    StatusCode::UNAUTHORIZED,
                    "authentication required",
                );
            }
            Err(response) => return *response,
        };
        server_request_context(Some(actor), None, None, None, request.headers())
    };
    request.extensions_mut().insert(context);
    next.run(request).await
}
