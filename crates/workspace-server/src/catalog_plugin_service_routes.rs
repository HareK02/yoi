//! Human Service diagnostics and recovery are not part of the signed Plugin Host route.
use super::catalog_hosting_routes::{WorkspaceCatalogRoutes, catalog_actor_for_browser_mutation};
use super::*;

pub(super) fn router(
    routes: WorkspaceCatalogRoutes,
    catalog: Arc<crate::worker_source::PostgresCatalog>,
) -> Router {
    let service = Arc::new(ServerApiContractService::PostgresPluginService(catalog));
    Router::new()
        .merge(server_api::server_api_axum::plugin_service_diagnostics(
            service.clone(),
        ))
        .merge(server_api::server_api_axum::plugin_service_recover(service))
        .layer(middleware::from_fn(plugin::normalize_rejections))
        .route_layer(middleware::from_fn_with_state(routes, authenticate))
}

async fn authenticate(
    State(routes): State<WorkspaceCatalogRoutes>,
    mut request: Request,
    next: Next,
) -> Response {
    if request
        .headers()
        .contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
    {
        return repository_api_rejection(
            request.uri().path(),
            StatusCode::FORBIDDEN,
            "Runtime cannot manage Plugin services",
        );
    }
    let actor = match catalog_actor_for_browser_mutation(
        &routes,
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
        Err(rejection) => return *rejection,
    };
    request.extensions_mut().insert(actor);
    next.run(request).await
}
