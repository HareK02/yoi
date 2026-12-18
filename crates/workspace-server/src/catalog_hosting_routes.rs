//! Catalog HTTP boundaries common to normal startup and the migration slice.

use super::*;
use api_macros::Operation;
use server_api::server_api_operations::{Health, HostingAccess};

#[derive(Clone)]
pub(super) enum CatalogStore {
    Current(Arc<dyn ControlPlaneStore>),
    #[cfg(unix)]
    Postgres(Arc<crate::worker_source::PostgresCatalog>),
}

#[derive(Clone)]
struct AccessState {
    store: CatalogStore,
    cookie_name: String,
}

pub(super) async fn lookup_hosting_access(
    store: CatalogStore,
    headers: &HeaderMap,
    cookie_name: &str,
) -> ApiResult<server_api::HostingAccess> {
    let bearer = crate::auth::parse_bearer(headers);
    let session = parse_cookie(headers, cookie_name);
    let authenticated_role = if bearer.is_none() && session.is_none() {
        None
    } else {
        match store {
            CatalogStore::Current(store) => {
                store
                    .db_executor()
                    .run(move || {
                        crate::auth::resolve_request_actor_sync(store.as_ref(), bearer, session)?
                            .map(|actor| store.is_hosting_admin(&actor.user_id))
                            .transpose()
                    })
                    .await?
            }
            #[cfg(unix)]
            CatalogStore::Postgres(store) => store.hosting_access(bearer, session).await?,
        }
    };
    let is_admin = authenticated_role
        .ok_or_else(|| auth_error("auth_required", "current authentication required"))?;
    Ok(server_api::HostingAccess { is_admin })
}

// Use the existing operation metadata and response codec. Only these two
// operations are mounted by catalog validation; it does not implement other
// operations with placeholders just to satisfy the full ServerApi trait.
pub(super) fn access_router(store: CatalogStore, cookie_name: String) -> Router {
    Router::new()
        .route(HostingAccess::METADATA.path, axum::routing::get(access))
        .with_state(AccessState { store, cookie_name })
}

async fn access(State(state): State<AccessState>, headers: HeaderMap) -> Response {
    let result = lookup_hosting_access(state.store, &headers, &state.cookie_name).await;
    let mut response = match result {
        Ok(access) => api_macros::axum::json_response(StatusCode::OK, access),
        Err(error) => {
            let error = error.into_repository_api_error();
            let status = api_macros::HttpError::status_code(&error);
            api_macros::axum::http_error_response(api_macros::axum::status(status), error)
        }
    };
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(super) fn health() -> server_api::HealthResponse {
    server_api::HealthResponse {
        status: "ok".to_string(),
    }
}

pub(super) fn health_router() -> Router {
    Router::new().route(
        Health::METADATA.path,
        axum::routing::get(|| async { Json(health()) }),
    )
}

pub(super) fn catalog_router(store: CatalogStore, cookie_name: String) -> Router {
    health_router().merge(access_router(store, cookie_name))
}
