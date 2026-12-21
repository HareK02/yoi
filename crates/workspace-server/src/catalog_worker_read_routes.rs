//! Signed reads that expose the verified Worker's current catalog authority.

use super::*;
use crate::worker_source::VerifiedRuntimeRequestSource;
use axum::extract::FromRequest;
use server_api::server_api_operations::{
    BoundOperationAuthorize, SubjektivMemoryBackend, SubjektivRecordSession,
    SubjektivWorkerConnection, TicketParentGet,
};

#[derive(Clone)]
struct WorkerReadRoutes {
    store: Arc<crate::worker_source::PostgresCatalog>,
    audience: String,
}

pub(in crate::server) fn postgres_worker_read_router(
    store: Arc<crate::worker_source::PostgresCatalog>,
    listen: std::net::SocketAddr,
) -> Router {
    Router::new()
        .route(
            TicketParentGet::METADATA.path,
            axum::routing::get(get_parent),
        )
        .route(
            SubjektivWorkerConnection::METADATA.path,
            axum::routing::get(get_subject_connection),
        )
        .route(
            SubjektivRecordSession::METADATA.path,
            axum::routing::post(record_subject_session),
        )
        .route(
            BoundOperationAuthorize::METADATA.path,
            axum::routing::post(authorize_subject_resident),
        )
        .route(
            SubjektivMemoryBackend::METADATA.path,
            axum::routing::post(read_subject_resident),
        )
        .with_state(WorkerReadRoutes {
            store,
            audience: format!("http://{listen}"),
        })
}

async fn verified_worker_read(
    route: &WorkerReadRoutes,
    workspace: &str,
    request: &mut Request,
    denial: &str,
) -> std::result::Result<VerifiedRuntimeRequestSource, Response> {
    let target = signed_request_target(request.uri()).to_owned();
    let method = request.method().as_str().to_owned();
    let deny = || repository_api_rejection(&target, StatusCode::FORBIDDEN, denial);
    let Some(proof) = request
        .headers()
        .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        .and_then(|header| header.to_str().ok())
        .map(str::to_owned)
    else {
        return Err(deny());
    };
    let digest = runtime_request_body_digest(request).await?;
    let source = route
        .store
        .verify_workspace_worker_source(
            &route.audience,
            &proof,
            workspace,
            &method,
            &target,
            &digest,
        )
        .await
        .map_err(|error| runtime_request_proof_rejection(&method, &target, workspace, &error))?;
    let Some(worker) = source.worker_id.as_deref() else {
        return Err(deny());
    };
    let headers = request.headers();
    let hints = [
        ("x-yoi-runtime-id", source.runtime_id.as_str()),
        ("x-yoi-worker-id", worker),
    ];
    if hints.iter().any(|(key, _)| headers.contains_key(*key))
        && !hints.iter().all(|(key, value)| {
            headers
                .get(*key)
                .is_some_and(|header| header.as_bytes() == value.as_bytes())
        })
    {
        return Err(deny());
    }
    Ok(source)
}

async fn get_subject_connection(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    let source = match verified_worker_read(
        &route,
        &workspace_id,
        &mut request,
        "Subject connection reads require a verified Runtime Worker",
    )
    .await
    {
        Ok(source) => source,
        Err(rejection) => return rejection,
    };
    match route
        .store
        .read_worker_subject_connection(&workspace_id, &source)
        .await
    {
        Ok(connection) => api_macros::axum::json_response(StatusCode::OK, connection),
        Err(error) => catalog_error_response(contract_error(error)),
    }
}

async fn get_parent(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedRecordPath { workspace_id, id }): AxumPath<ScopedRecordPath>,
    mut request: Request,
) -> Response {
    let source = match verified_worker_read(
        &route,
        &workspace_id,
        &mut request,
        "Ticket parent reads require a verified Runtime Worker",
    )
    .await
    {
        Ok(source) => source,
        Err(rejection) => return rejection,
    };
    match route
        .store
        .read_worker_ticket_parent(&workspace_id, &source, &id)
        .await
    {
        Ok(link) => {
            api_macros::axum::json_response(StatusCode::OK, server_api::TicketParentResponse(link))
        }
        Err(error) => catalog_error_response(contract_error(error)),
    }
}

async fn record_subject_session(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    let source = match verified_worker_read(
        &route,
        &workspace_id,
        &mut request,
        "Session registration requires a verified Runtime Worker",
    )
    .await
    {
        Ok(source) => source,
        Err(rejection) => return rejection,
    };
    let path = request.uri().path().to_owned();
    let Ok(Json(request)) =
        Json::<server_api::SubjektivRecordSessionRequest>::from_request(request, &route).await
    else {
        return repository_api_rejection(&path, StatusCode::BAD_REQUEST, "invalid request body");
    };
    match route
        .store
        .record_subject_session(workspace_id, source, request)
        .await
    {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => catalog_error_response(error.into_repository_api_error()),
    }
}

async fn authorize_subject_resident(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    use server_api::authorization::{
        BoundAuthorizationTarget, BoundOperationAuthorizationRequest,
        OperationAuthorizationResponse,
    };
    let source = match verified_worker_read(
        &route,
        &workspace_id,
        &mut request,
        "Authorization requires a verified Runtime Worker",
    )
    .await
    {
        Ok(source) => source,
        Err(rejection) => return rejection,
    };
    let path = request.uri().path().to_owned();
    let Ok(Json(request)) =
        Json::<BoundOperationAuthorizationRequest>::from_request(request, &route).await
    else {
        return repository_api_rejection(&path, StatusCode::BAD_REQUEST, "invalid request body");
    };
    let authorized = match request.target {
        BoundAuthorizationTarget::Subject {} => {
            route
                .store
                .authorize_subject_resident(workspace_id, source, request.operation)
                .await
        }
        _ => Err(Error::WorkspacePermissionDenied(
            "Bound authorization target is not available on this catalog".into(),
        )),
    };
    match authorized {
        Ok(scope) => api_macros::axum::json_response(
            StatusCode::OK,
            OperationAuthorizationResponse { scope: Some(scope) },
        ),
        Err(error) => catalog_error_response(subject_authorization::http_authorization_error(
            error.into(),
            workdir::authorization::HostAuthorizationVerification::RequestVerified,
        )),
    }
}

async fn read_subject_resident(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    let source = match verified_worker_read(
        &route,
        &workspace_id,
        &mut request,
        "Resident context requires a verified Runtime Worker",
    )
    .await
    {
        Ok(source) => source,
        Err(rejection) => return rejection,
    };
    let path = request.uri().path().to_owned();
    let Ok(Json(request)) =
        Json::<server_api::SubjektivMemoryBackendRequest>::from_request(request, &route).await
    else {
        return repository_api_rejection(&path, StatusCode::BAD_REQUEST, "invalid request body");
    };
    match route
        .store
        .read_subject_resident(workspace_id, source, request.operation)
        .await
    {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => catalog_error_response(ApiError::from(error).into_repository_api_error()),
    }
}
