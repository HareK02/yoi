//! Signed reads that expose the verified Worker's current catalog authority.

use super::*;
use crate::worker_source::VerifiedRuntimeRequestSource;
use axum::extract::FromRequest;
use server_api::server_api_operations::{
    BoundOperationAuthorize, OperationAuthorize, SubjektivMemoryBackend,
    SubjektivMemoryConsolidation, SubjektivRecordSession, SubjektivWorkerConnection,
    WorkerControlSpawn,
};

#[derive(Clone)]
struct WorkerReadRoutes {
    store: Arc<crate::worker_source::PostgresCatalog>,
    audience: String,
    workdir_enabled: bool,
    create: Arc<super::catalog_worker_create::PostgresWorkerCreate>,
}

pub(in crate::server) fn postgres_worker_read_router(
    store: Arc<crate::worker_source::PostgresCatalog>,
    listen: std::net::SocketAddr,
    workdir_enabled: bool,
    create: Arc<super::catalog_worker_create::PostgresWorkerCreate>,
) -> Router {
    Router::new()
        .route(
            WorkerControlSpawn::METADATA.path,
            axum::routing::post(spawn_worker),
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
            axum::routing::post(authorize_bound),
        )
        .route(
            OperationAuthorize::METADATA.path,
            axum::routing::post(authorize_operation),
        )
        .route(
            SubjektivMemoryConsolidation::METADATA.path,
            axum::routing::post(consolidate_memory),
        )
        .route(
            SubjektivMemoryBackend::METADATA.path,
            axum::routing::post(execute_subject_memory_operation),
        )
        .route(
            "/api/w/{workspace_id}/subjektiv/journal/startup",
            axum::routing::get(read_subject_journal_startup),
        )
        .route(
            "/api/w/{workspace_id}/subjektiv/journal/recording",
            axum::routing::post(record_journal),
        )
        .route(
            "/api/w/{workspace_id}/subjektiv/journal/job",
            axum::routing::post(run_journal_child),
        )
        .route(
            "/api/w/{workspace_id}/subjektiv/journal/job/finish",
            axum::routing::post(finish_journal_child),
        )
        .with_state(WorkerReadRoutes {
            store,
            audience: format!("http://{listen}"),
            workdir_enabled,
            create,
        })
}

/// Keep the existing admission lease through the native executor, even
/// when a client disconnects after the executor has accepted the work.
async fn with_job_host_admission<T>(
    route: &WorkerReadRoutes,
    workspace: &str,
    source: VerifiedRuntimeRequestSource,
    required: bool,
    run: impl AsyncFnOnce(VerifiedRuntimeRequestSource) -> Result<T>,
) -> Result<T> {
    match route.store.live_job_host_owner(workspace, &source).await? {
        Some(owner) => {
            let (_, lease) = route.create.job_owners.admit(&owner).await?;
            crate::db_executor::with_operation_lifetime(Arc::new(lease), run(source)).await
        }
        None if !required => run(source).await,
        None => Err(Error::WorkspacePermissionDenied(
            "Live Backend Job required".into(),
        )),
    }
}

async fn verified_worker_read(
    route: &WorkerReadRoutes,
    workspace: &str,
    request: &mut Request,
    denial: &str,
) -> std::result::Result<VerifiedRuntimeRequestSource, Response> {
    verify_worker_source(&route.store, &route.audience, workspace, request, denial).await
}

pub(super) async fn verify_worker_source(
    store: &crate::worker_source::PostgresCatalog,
    audience: &str,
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
    let source = store
        .verify_workspace_worker_source(audience, &proof, workspace, &method, &target, &digest)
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
            let values = headers.get_all(*key);
            let mut values = values.iter();
            values
                .next()
                .is_some_and(|header| header.as_bytes() == value.as_bytes())
                && values.next().is_none()
        })
    {
        return Err(deny());
    }
    Ok(source)
}

async fn spawn_worker(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    let source = match verified_worker_read(
        &route,
        &workspace_id,
        &mut request,
        "Worker creation requires a verified Runtime Worker",
    )
    .await
    {
        Ok(source) => source,
        Err(rejection) => return rejection,
    };
    let path = request.uri().path().to_owned();
    let Ok(Json(input)) = Json::<CreateWorkspaceWorkerRequest>::from_request(request, &route).await
    else {
        return repository_api_rejection(&path, StatusCode::BAD_REQUEST, "invalid request body");
    };
    match route
        .create
        .create_subject_assignment(workspace_id, source, input)
        .await
    {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => {
            let error = error.into_worker_create_api_error();
            api_macros::axum::http_error_response(
                api_macros::axum::status(api_macros::HttpError::status_code(&error)),
                error,
            )
        }
    }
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

// These transport operations are shared by Features. Verify the signed request
// once and dispatch by the typed resource, never by an alternate credential.
async fn authorize_operation(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    use server_api::authorization::{OperationAuthorizationRequest, PermissionResource};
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
    let Ok(Json(input)) =
        Json::<OperationAuthorizationRequest>::from_request(request, &route).await
    else {
        return repository_api_rejection(&path, StatusCode::BAD_REQUEST, "invalid request body");
    };
    if input.operation == "worker.create"
        && input.resource
            == (PermissionResource::Workspace {
                workspace_id: workspace_id.clone(),
            })
    {
        use server_api::authorization::OperationAuthorizationResponse;
        return match route
            .store
            .require_subject_create_authority(&workspace_id, &source)
            .await
        {
            Ok(()) => Json(OperationAuthorizationResponse {
                scope: Some(input.resource),
            })
            .into_response(),
            Err(error) => {
                let public = subject_authorization::http_authorization_error(
                    error.into(),
                    workdir::authorization::HostAuthorizationVerification::RequestVerified,
                );
                api_macros::axum::http_error_response(
                    api_macros::axum::status(api_macros::HttpError::status_code(&public)),
                    public,
                )
            }
        };
    }
    if crate::worker_source::classification_authorization_pair(&input) {
        return match route
            .store
            .authorize_ticket_classification(
                &workspace_id,
                &crate::worker_source::TicketClassificationActor::Worker(source),
                input,
            )
            .await
        {
            Ok(scope) => Json(scope).into_response(),
            Err(error) => catalog_error_response(subject_authorization::http_authorization_error(
                error.into(),
                workdir::authorization::HostAuthorizationVerification::RequestVerified,
            )),
        };
    }
    match &input.resource {
        PermissionResource::Workdir { .. } | PermissionResource::WorkdirAttachment { .. }
            if route.workdir_enabled =>
        {
            super::workdir_authorization::authorize_workdir_operation(
                &route.store,
                &workspace_id,
                &source,
                input,
            )
            .await
        }
        _ => {
            super::drive_routes::authorize_drive_operation(
                &route.store,
                &route.create,
                &workspace_id,
                &source,
                input,
            )
            .await
        }
    }
}

async fn authorize_bound(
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
    if route.workdir_enabled
        && matches!(
            &request.target,
            BoundAuthorizationTarget::WorkdirAttachment { .. }
        )
    {
        return super::workdir_authorization::authorize_workdir_bound(
            &route.store,
            workspace_id,
            &source,
            request,
        )
        .await;
    }
    let authorized = match request.target {
        BoundAuthorizationTarget::Subject {} => {
            with_job_host_admission(&route, &workspace_id, source, false, async |source| {
                route
                    .store
                    .authorize_subject_bound_operation(
                        workspace_id.clone(),
                        source,
                        request.operation,
                    )
                    .await
            })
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

async fn consolidate_memory(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    let source = match verified_worker_read(
        &route,
        &workspace_id,
        &mut request,
        "Memory consolidation requires a verified Subject Worker",
    )
    .await
    {
        Ok(source) => source,
        Err(rejection) => return rejection,
    };
    let path = request.uri().path().to_owned();
    let Ok(Json(input)) =
        Json::<server_api::MemoryConsolidateStagingRequest>::from_request(request, &route).await
    else {
        return repository_api_rejection(&path, StatusCode::BAD_REQUEST, "invalid request body");
    };
    match route
        .create
        .consolidate_memory(workspace_id, source, input.force)
        .await
    {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => catalog_error_response(ApiError::from(error).into_repository_api_error()),
    }
}

async fn execute_subject_memory_operation(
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
    match with_job_host_admission(
        &route,
        &workspace_id,
        source,
        !matches!(
            &request.operation,
            server_api::SubjektivMemoryBackendOperation::ResidentContext(_)
        ),
        async |source| {
            route
                .store
                .execute_subject_memory_operation(workspace_id.clone(), source, request.operation)
                .await
        },
    )
    .await
    {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => catalog_error_response(ApiError::from(error).into_repository_api_error()),
    }
}

async fn read_subject_journal_startup(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    let source = match verified_worker_read(
        &route,
        &workspace_id,
        &mut request,
        "Journal startup requires a verified Runtime Worker",
    )
    .await
    {
        Ok(source) => source,
        Err(rejection) => return rejection,
    };
    match route
        .store
        .read_subject_journal_startup(workspace_id, source)
        .await
    {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => catalog_error_response(ApiError::from(error).into_repository_api_error()),
    }
}

async fn journal_body<T: serde::de::DeserializeOwned>(
    route: &WorkerReadRoutes,
    workspace: &str,
    mut request: Request,
) -> std::result::Result<(VerifiedRuntimeRequestSource, T), Response> {
    let source = verified_worker_read(
        route,
        workspace,
        &mut request,
        "Journal requires a verified Worker",
    )
    .await?;
    let path = request.uri().path().to_owned();
    let Json(body) = Json::<T>::from_request(request, route).await.map_err(|_| {
        repository_api_rejection(&path, StatusCode::BAD_REQUEST, "invalid request body")
    })?;
    Ok((source, body))
}

async fn record_journal(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    request: Request,
) -> Response {
    use subjektiv::journal::transport::JournalRecordingRequest;
    let source = match journal_body::<JournalRecordingRequest>(&route, &workspace_id, request).await
    {
        Ok((source, _)) => source,
        Err(response) => return response,
    };
    match route.create.record_journal(workspace_id, source).await {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => catalog_error_response(ApiError::from(error).into_repository_api_error()),
    }
}

async fn run_journal_child(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    request: Request,
) -> Response {
    let (source, body) = match journal_body(&route, &workspace_id, request).await {
        Ok(input) => input,
        Err(response) => return response,
    };
    match with_job_host_admission(&route, &workspace_id, source, true, async |source| {
        route
            .store
            .execute_journal_child(workspace_id.clone(), source, body)
            .await
    })
    .await
    {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => catalog_error_response(ApiError::from(error).into_repository_api_error()),
    }
}

async fn finish_journal_child(
    State(route): State<WorkerReadRoutes>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    request: Request,
) -> Response {
    let source =
        match journal_body::<super::subjektiv_journal::Empty>(&route, &workspace_id, request).await
        {
            Ok((source, _)) => source,
            Err(response) => return response,
        };
    match with_job_host_admission(&route, &workspace_id, source, true, async |source| {
        route
            .store
            .finish_journal_child(workspace_id.clone(), source)
            .await
    })
    .await
    {
        Ok(response) => api_macros::axum::json_response(StatusCode::OK, response),
        Err(error) => catalog_error_response(ApiError::from(error).into_repository_api_error()),
    }
}
