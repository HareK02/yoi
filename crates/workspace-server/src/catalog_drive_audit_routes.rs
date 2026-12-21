//! Only the shared audit slice is routable here. No Drive contents, new grant
//! issuance or fallback to SQLite authority is enabled by catalog startup.

use super::*;
use axum::{
    Extension,
    extract::{DefaultBodyLimit, Query},
};
use server_api::{
    DriveGrantCreateRequest, DriveGrantListQuery, DriveHttpOperation, ServerRequestContext,
    server_api_operations::{DriveGrantCreate, DriveGrantList, DriveGrantRevoke},
};

impl WorkspaceCatalogRoutes {
    pub(in crate::server) fn postgres_drive_audit_routes(&self) -> Router {
        let Self::Postgres { store, .. } = self else {
            unreachable!("only PostgreSQL startup mounts these audit routes");
        };
        Router::new()
            .route(DriveGrantList::METADATA.path, get(list))
            .route(DriveGrantCreate::METADATA.path, post(create))
            .route(
                DriveGrantRevoke::METADATA.path,
                axum::routing::delete(revoke),
            )
            .route_layer(middleware::from_fn_with_state(self.clone(), authenticate))
            .layer(DefaultBodyLimit::max(512 * 1024))
            .layer(middleware::from_fn(drive::normalize_rejections))
            .with_state(store.clone())
    }
}

async fn authenticate(
    State(routes): State<WorkspaceCatalogRoutes>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let rejected = || drive::error_response(drive::failure(403));
    if headers.contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        || headers.contains_key("x-yoi-runtime-id")
        || headers.contains_key("x-yoi-worker-id")
    {
        return rejected();
    }
    let actor = match routes.actor(headers).await {
        Ok(Some(actor)) => actor,
        Ok(None) => return rejected(),
        Err(error) => return drive::error_response(drive_grants::pre_error(error)),
    };
    // The isolated catalog has no trusted Browser origin. In particular an
    // ambient session cannot authorize a mutation on these audit routes.
    if matches!(actor.auth_method, ActorAuthMethod::BrowserSession)
        && !matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        )
    {
        return rejected();
    }
    request.extensions_mut().insert(ServerRequestContext {
        actor: Some(actor),
        worker_source: None,
        runtime_source: None,
        origin: None,
        transport_headers: Vec::new(),
    });
    next.run(request).await
}

type Store = Arc<crate::worker_source::PostgresCatalog>;

async fn list(
    State(store): State<Store>,
    Extension(context): Extension<ServerRequestContext>,
    AxumPath(workspace): AxumPath<String>,
    Query(query): Query<DriveGrantListQuery>,
) -> Response {
    respond(
        drive_grants::list_grants(
            drive_grants::AuditBackend::Postgres(&store),
            &context,
            &workspace,
            query,
        )
        .await,
        DriveHttpOperation::GrantList,
    )
}

async fn create(
    State(store): State<Store>,
    Extension(context): Extension<ServerRequestContext>,
    AxumPath(workspace): AxumPath<String>,
    Json(request): Json<DriveGrantCreateRequest>,
) -> Response {
    respond(
        drive_grants::create_grant(
            drive_grants::AuditBackend::Postgres(&store),
            &context,
            &workspace,
            request,
        )
        .await,
        DriveHttpOperation::GrantCreate,
    )
}

async fn revoke(
    State(store): State<Store>,
    Extension(context): Extension<ServerRequestContext>,
    AxumPath((workspace, grant)): AxumPath<(String, String)>,
) -> Response {
    respond(
        drive_grants::revoke_grant(
            drive_grants::AuditBackend::Postgres(&store),
            &context,
            &workspace,
            &grant,
        )
        .await,
        DriveHttpOperation::GrantRevoke,
    )
}

fn respond(
    result: std::result::Result<impl serde::Serialize, server_api::DriveHttpApiError>,
    op: DriveHttpOperation,
) -> Response {
    match result {
        Ok(value) => api_macros::axum::json_response(StatusCode::OK, value),
        Err(error) => drive::error_response(drive::http_error(error, op)),
    }
}
