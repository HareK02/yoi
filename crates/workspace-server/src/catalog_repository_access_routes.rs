//! Mount the existing Repository SSH settings and unregistration contracts on
//! the PG catalog. Unregistration only replays a retained SQLite receipt.
use super::catalog_hosting_routes::{WorkspaceCatalogRoutes, catalog_actor_for_browser_mutation};
use super::*;

pub(super) fn router(
    routes: WorkspaceCatalogRoutes,
    catalog: Arc<crate::worker_source::PostgresCatalog>,
) -> Router {
    let service = Arc::new(ServerApiContractService::PostgresRepositorySettings(
        catalog,
    ));
    use server_api::server_api_axum as api;
    Router::new()
        .merge(api::repository_unregister(service.clone()))
        .merge(api::repository_access_projection(service.clone()))
        .merge(api::repository_ssh_credential_list(service.clone()))
        .merge(api::repository_ssh_credential_create(service.clone()))
        .merge(api::repository_ssh_credential_generate(service.clone()))
        .merge(api::repository_ssh_credential_get(service.clone()))
        .merge(api::repository_ssh_credential_public_key(service.clone()))
        .merge(api::repository_ssh_host_trust_list(service.clone()))
        .merge(api::repository_ssh_host_trust_put(service.clone()))
        .merge(api::repository_ssh_host_trust_get(service))
        .layer(middleware::from_fn_with_state(routes, authenticate_owner))
}

async fn authenticate_owner(
    State(routes): State<WorkspaceCatalogRoutes>,
    mut request: Request,
    next: middleware::Next,
) -> Response {
    if request
        .headers()
        .contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
    {
        return repository_api_rejection(
            request.uri().path(),
            StatusCode::FORBIDDEN,
            "Runtime cannot manage Repository registration or secrets",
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

pub(super) fn require_unreserved_credential(id: &str) -> Result<()> {
    if id == crate::repository_access::WORKSPACE_DEFAULT_REPOSITORY_SSH_CREDENTIAL_ID {
        return Err(Error::InvalidInput(
            "Workspace default SSH credential id is reserved".to_string(),
        ));
    }
    Ok(())
}
