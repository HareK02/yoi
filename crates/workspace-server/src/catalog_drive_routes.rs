//! PG caller admission for existing Drive HTTP operations. A signed Worker
//! source is not a grant and cannot fall back to browser credentials.

use super::{catalog_worker_create::PostgresWorkerCreate, *};
use axum::{
    Extension,
    extract::{DefaultBodyLimit, Query},
};
use server_api::{
    DriveGrantCreateRequest, DriveGrantListQuery, DriveHttpOperation, ServerRequestContext,
    authorization::{
        OperationAuthorizationRequest, OperationAuthorizationResponse, PermissionResource,
    },
    server_api_operations as operations,
};

impl WorkspaceCatalogRoutes {
    pub(in crate::server) fn postgres_drive_routes(
        &self,
        listen: std::net::SocketAddr,
        worker_runtime: Arc<PostgresWorkerCreate>,
    ) -> Router {
        let Self::Postgres { store, .. } = self else {
            unreachable!("only PostgreSQL startup mounts these Drive routes");
        };
        Router::new()
            .route(operations::DriveGrantList::METADATA.path, get(list))
            .route(operations::DriveGrantCreate::METADATA.path, post(create))
            .route(
                operations::DriveGrantRevoke::METADATA.path,
                axum::routing::delete(revoke),
            )
            .route(operations::DriveRoot::METADATA.path, get(root))
            .route(
                operations::DriveCapabilities::METADATA.path,
                get(capabilities),
            )
            .route(operations::DriveMetadata::METADATA.path, get(metadata))
            .route(operations::DriveList::METADATA.path, get(children))
            .route(operations::DriveSearch::METADATA.path, get(search))
            .route(operations::DriveReadText::METADATA.path, get(read_text))
            .route(operations::DriveReadChunk::METADATA.path, get(read_chunk))
            .route(operations::DriveMutate::METADATA.path, post(mutate))
            .route(
                operations::DriveRequestStatus::METADATA.path,
                get(request_status),
            )
            .merge(drive::streaming_router(drive::StreamingBackend::Postgres(
                store.clone(),
            )))
            .layer(middleware::from_fn(drive::normalize_rejections))
            .route_layer(middleware::from_fn_with_state(
                (self.clone(), format!("http://{listen}"), worker_runtime),
                authenticate,
            ))
            .layer(DefaultBodyLimit::max(512 * 1024))
            .with_state(store.clone())
    }
}

async fn authenticate(
    State((routes, audience, runtime)): State<(
        WorkspaceCatalogRoutes,
        String,
        Arc<PostgresWorkerCreate>,
    )>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let path = request.uri().path().to_owned();
    let rejected =
        || repository_api_rejection(&path, StatusCode::FORBIDDEN, "verified Worker required");
    use worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER;
    if let Some(proof) = headers.get(RUNTIME_REQUEST_SOURCE_PROOF_HEADER) {
        let Ok(proof) = proof.to_str().map(str::to_owned) else {
            return rejected();
        };
        let WorkspaceCatalogRoutes::Postgres { store, .. } = &routes else {
            unreachable!()
        };
        let method = request.method().as_str().to_owned();
        let target = signed_request_target(request.uri()).to_owned();
        let digest = match runtime_request_body_digest(&mut request).await {
            Ok(digest) => digest,
            Err(response) => return response,
        };
        let source = match store
            .verify_workspace_worker_source(
                &audience,
                &proof,
                &workspace_id,
                &method,
                &target,
                &digest,
            )
            .await
        {
            Ok(source) => source,
            Err(error) => {
                return runtime_request_proof_rejection(&method, &target, &workspace_id, &error);
            }
        };
        let Some(worker) = source.worker_id.as_ref() else {
            return rejected();
        };
        let hints = [
            ("x-yoi-runtime-id", &source.runtime_id),
            ("x-yoi-worker-id", worker),
        ];
        if hints
            .iter()
            .any(|(key, _)| request.headers().contains_key(*key))
            && !hints.iter().all(|(key, expected)| {
                request
                    .headers()
                    .get(*key)
                    .is_some_and(|value| value.as_bytes() == expected.as_bytes())
            })
        {
            return rejected();
        }
        if let Err(error) = runtime.observe_runtime_worker(&workspace_id, &source).await {
            return drive::error_response(drive_grants::pre_error(error));
        }
        request.extensions_mut().insert(ServerRequestContext {
            actor: None,
            worker_source: Some(server_api::ServerWorkerSource {
                runtime_id: source.runtime_id.clone(),
                worker_id: worker.clone(),
            }),
            runtime_source: Some(server_api::ServerRuntimeSource {
                runtime_id: source.runtime_id,
                worker_id: source.worker_id,
                authentication_binding_id: source.authentication_binding_id,
            }),
            origin: None,
            transport_headers: Vec::new(),
        });
        return next.run(request).await;
    }
    if headers.contains_key("x-yoi-runtime-id") || headers.contains_key("x-yoi-worker-id") {
        return rejected();
    }
    let actor = match routes.actor(headers).await {
        Ok(Some(actor)) => actor,
        Ok(None) => return rejected(),
        Err(error) => return drive::error_response(drive_grants::pre_error(error)),
    };
    // The isolated catalog has no trusted Browser origin. In particular an
    // ambient session cannot authorize a mutation on these routes.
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

// The Worker client already uses this check before dispatching Drive requests.
// Only Drive's existing operation/resource pairs are wired here; the returned
// scope is a check result, and the content effect must authorize again.
pub(super) async fn authorize_drive_operation(
    store: &Store,
    runtime: &PostgresWorkerCreate,
    workspace_id: &str,
    source: &crate::worker_source::VerifiedRuntimeRequestSource,
    input: OperationAuthorizationRequest,
) -> Response {
    let denied =
        || Error::WorkspacePermissionDenied("current Worker Drive authority required".into());
    let result = async {
        input.validate().map_err(|_| denied())?;
        if input.resource.workspace_id() != Some(workspace_id) || !drive_authorization_pair(&input)
        {
            return Err(denied());
        }
        runtime.observe_runtime_worker(workspace_id, source).await?;
        let runtime_source = server_api::ServerRuntimeSource {
            runtime_id: source.runtime_id.clone(),
            worker_id: source.worker_id.clone(),
            authentication_binding_id: source.authentication_binding_id.clone(),
        };
        store
            .require_worker_drive_authority(
                workspace_id,
                &runtime_source,
                std::slice::from_ref(&input),
            )
            .await?;
        Ok(OperationAuthorizationResponse {
            scope: Some(input.resource),
        })
    }
    .await;
    match result {
        Ok(response) => Json(response).into_response(),
        Err(error) => {
            let public = subject_authorization::http_authorization_error(
                error.into(),
                workdir::authorization::HostAuthorizationVerification::RequestVerified,
            );
            let status = StatusCode::from_u16(api_macros::HttpError::status_code(&public))
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            api_macros::axum::http_error_response(status, public)
        }
    }
}

fn drive_authorization_pair(request: &OperationAuthorizationRequest) -> bool {
    match &request.resource {
        PermissionResource::Workspace { .. } => matches!(
            request.operation.as_str(),
            "drive.capabilities" | "drive.root" | "drive.search"
        ),
        PermissionResource::DriveEntry { .. } => {
            DRIVE_WRITE_OPERATIONS.contains(&request.operation.as_str())
                || matches!(
                    request.operation.as_str(),
                    "drive.metadata" | "drive.list" | "drive.read_text" | "drive.read_chunk"
                )
        }
        PermissionResource::DriveRequest { .. } => request.operation == "drive.request_status",
        _ => false,
    }
}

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

// Match the generated HTTP adapters: typed path/query/body extractors and the
// same public response mapping. Streaming is shared directly with SQLite.
macro_rules! json_content_route {
    ($route:ident, $method:ident, $op:ident $(, $extractor:ident<$ty:ty>)?) => {
        async fn $route(
            State(store): State<Store>,
            Extension(context): Extension<ServerRequestContext>,
            AxumPath(workspace): AxumPath<String>,
            $($extractor(input): $extractor<$ty>,)?
        ) -> Response {
            respond(drive::$method(drive::ContentBackend::Postgres(&store), &context, &workspace $(, json_content_route!(@input $extractor input))?).await, DriveHttpOperation::$op)
        }
    };
    (@input $extractor:ident $input:ident) => { $input };
}

json_content_route!(root, root, Root);
json_content_route!(capabilities, capabilities, Capabilities);
json_content_route!(
    metadata,
    metadata,
    Metadata,
    Query<server_api::DriveEntryQuery>
);
json_content_route!(children, list, List, Query<server_api::DriveListQuery>);
json_content_route!(search, search, Search, Query<server_api::DriveSearchQuery>);
json_content_route!(
    read_text,
    read_text,
    ReadText,
    Query<server_api::DriveReadTextQuery>
);
json_content_route!(
    mutate,
    mutate,
    Mutate,
    Json<server_api::DriveMutationRequest>
);

async fn request_status(
    State(store): State<Store>,
    Extension(context): Extension<ServerRequestContext>,
    AxumPath((workspace, request)): AxumPath<(String, String)>,
) -> Response {
    respond(
        drive::request_status(
            drive::ContentBackend::Postgres(&store),
            &context,
            &workspace,
            request,
        )
        .await,
        DriveHttpOperation::RequestStatus,
    )
}

async fn read_chunk(
    State(store): State<Store>,
    Extension(context): Extension<ServerRequestContext>,
    AxumPath(workspace): AxumPath<String>,
    Query(query): Query<server_api::DriveReadChunkQuery>,
) -> Response {
    match drive::read_chunk(
        drive::ContentBackend::Postgres(&store),
        &context,
        &workspace,
        query,
    )
    .await
    {
        Ok(body) => api_macros::axum::binary_response(StatusCode::OK, body),
        Err(error) => {
            drive::error_response(drive::http_error(error, DriveHttpOperation::ReadChunk))
        }
    }
}
