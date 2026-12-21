//! Ordinary scoped membership endpoints for the PostgreSQL catalog slice.

use super::*;
use axum::{Extension, extract::Query};
use server_api::{
    WorkspaceMemberAddRequest, WorkspaceMemberListQuery, WorkspaceMemberRemoveRequest,
    server_api_operations::{WorkspaceMembersAdd, WorkspaceMembersList, WorkspaceMembersRemove},
};

impl WorkspaceCatalogRoutes {
    pub(in crate::server) fn postgres_membership_routes(&self) -> Router {
        let Self::Postgres { store, .. } = self else {
            unreachable!("only PostgreSQL startup mounts the catalog membership router");
        };
        Router::new()
            .route(
                WorkspaceMembersList::METADATA.path,
                axum::routing::get(list),
            )
            .route(WorkspaceMembersAdd::METADATA.path, axum::routing::post(add))
            .route(
                WorkspaceMembersRemove::METADATA.path,
                axum::routing::delete(remove),
            )
            .route_layer(middleware::from_fn_with_state(self.clone(), authorize))
            .with_state(store.clone())
    }
}

pub(super) async fn authorize(
    State(routes): State<WorkspaceCatalogRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let path = request.uri().path();
    if headers.contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        || headers.contains_key("x-yoi-runtime-id")
        || headers.contains_key("x-yoi-worker-id")
    {
        return repository_api_rejection(
            path,
            StatusCode::FORBIDDEN,
            "Runtime user-management access denied",
        );
    }
    let actor = match routes.actor(headers).await {
        Ok(Some(actor)) => actor,
        Ok(None) => {
            return repository_api_rejection(
                path,
                StatusCode::UNAUTHORIZED,
                "authentication required",
            );
        }
        Err(error) => return server_error_response(error),
    };
    // Isolated PostgreSQL has no configured Browser origin. In particular PUT/POST
    // and DELETE must not use an ambient session as authorization to mutate.
    if matches!(actor.auth_method, ActorAuthMethod::BrowserSession)
        && (!matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        ) || headers.contains_key(axum::http::header::UPGRADE))
    {
        return repository_api_rejection(
            path,
            StatusCode::FORBIDDEN,
            "cross-origin browser mutation denied",
        );
    }
    let WorkspaceCatalogRoutes::Postgres { store, .. } = routes else {
        unreachable!("only PostgreSQL startup mounts the catalog membership router");
    };
    match store
        .authorize_membership_management(&workspace_id, &actor)
        .await
    {
        Ok(()) => {}
        Err(Error::WorkspacePermissionDenied(message)) => {
            return repository_api_rejection(path, StatusCode::FORBIDDEN, &message);
        }
        Err(Error::RepositoryConflict(message)) => {
            return repository_api_rejection(path, StatusCode::CONFLICT, &message);
        }
        Err(error) => return server_error_response(error),
    }
    request.extensions_mut().insert(actor);
    next.run(request).await
}

type Store = Arc<crate::worker_source::PostgresCatalog>;

async fn list(
    State(store): State<Store>,
    Extension(actor): Extension<RequestActor>,
    AxumPath(workspace): AxumPath<String>,
    Query(query): Query<WorkspaceMemberListQuery>,
) -> Response {
    membership_response(
        store
            .list_workspace_members(&workspace, &actor, &query)
            .await,
    )
}

async fn add(
    State(store): State<Store>,
    Extension(actor): Extension<RequestActor>,
    AxumPath(workspace): AxumPath<String>,
    Json(request): Json<WorkspaceMemberAddRequest>,
) -> Response {
    membership_response(
        store
            .add_workspace_member(&workspace, &actor, &request)
            .await,
    )
}

async fn remove(
    State(store): State<Store>,
    Extension(actor): Extension<RequestActor>,
    AxumPath((workspace, account)): AxumPath<(String, String)>,
    Json(request): Json<WorkspaceMemberRemoveRequest>,
) -> Response {
    membership_response(
        store
            .remove_workspace_member(&workspace, &actor, &account, &request)
            .await,
    )
}

fn membership_response(body: Result<impl serde::Serialize>) -> Response {
    match body {
        Ok(body) => api_macros::axum::json_response(StatusCode::OK, body),
        Err(error) => catalog_error_response(contract_error(error)),
    }
}
