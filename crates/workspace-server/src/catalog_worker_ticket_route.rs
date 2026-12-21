//! Signed Worker access to the existing Ticket parent-link read.

use super::*;
use server_api::server_api_operations::TicketParentGet;

#[derive(Clone)]
struct WorkerTicketRoute {
    store: Arc<crate::worker_source::PostgresCatalog>,
    audience: String,
}

pub(in crate::server) fn postgres_worker_ticket_router(
    store: Arc<crate::worker_source::PostgresCatalog>,
    listen: std::net::SocketAddr,
) -> Router {
    Router::new()
        .route(
            TicketParentGet::METADATA.path,
            axum::routing::get(get_parent),
        )
        .with_state(WorkerTicketRoute {
            store,
            audience: format!("http://{listen}"),
        })
}

async fn get_parent(
    State(route): State<WorkerTicketRoute>,
    AxumPath(ScopedRecordPath { workspace_id, id }): AxumPath<ScopedRecordPath>,
    mut request: Request,
) -> Response {
    let target = signed_request_target(request.uri()).to_owned();
    let method = request.method().as_str().to_owned();
    let deny = || {
        repository_api_rejection(
            &target,
            StatusCode::FORBIDDEN,
            "Ticket parent reads require a verified Runtime Worker",
        )
    };
    let Some(proof) = request
        .headers()
        .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        .and_then(|header| header.to_str().ok())
        .map(str::to_owned)
    else {
        return deny();
    };
    let digest = match runtime_request_body_digest(&mut request).await {
        Ok(digest) => digest,
        Err(rejection) => return rejection,
    };
    let source = match route
        .store
        .verify_workspace_worker_source(
            &route.audience,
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
    let Some(worker) = source.worker_id.as_deref() else {
        return deny();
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
        return deny();
    }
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
