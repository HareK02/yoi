//! Authenticate classification and link requests before parsing operation input.

use super::*;
use crate::worker_source::TicketClassificationActor;

#[derive(Clone)]
struct WorkerTicketRoute {
    store: Arc<crate::worker_source::PostgresCatalog>,
    audience: String,
    routes: WorkspaceCatalogRoutes,
}

pub(in crate::server) fn postgres_worker_ticket_router(
    store: Arc<crate::worker_source::PostgresCatalog>,
    listen: std::net::SocketAddr,
    routes: WorkspaceCatalogRoutes,
) -> Router {
    super::ticket_classification::routes()
        .route_layer(middleware::from_fn_with_state(
            WorkerTicketRoute {
                store,
                routes: routes.clone(),
                audience: format!("http://{listen}"),
            },
            authenticate,
        ))
        .with_state(routes)
}

async fn authenticate(
    State(route): State<WorkerTicketRoute>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
    next: Next,
) -> Response {
    let target = signed_request_target(request.uri()).to_owned();
    let method = request.method().as_str().to_owned();
    let deny = || {
        repository_api_rejection(
            &target,
            StatusCode::FORBIDDEN,
            "Ticket classification and links require a verified Runtime Worker",
        )
    };
    let proof_header = worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER;
    let headers = request.headers();
    if !headers.contains_key(proof_header) {
        if headers.contains_key("x-yoi-runtime-id") || headers.contains_key("x-yoi-worker-id") {
            return deny();
        }
        let actor = match catalog_actor_for_request(&route.routes, headers, request.method()).await
        {
            Ok(Some(actor)) => actor,
            Ok(None) => {
                return repository_api_rejection(
                    &target,
                    StatusCode::UNAUTHORIZED,
                    "authentication required",
                );
            }
            Err(rejection) => return *rejection,
        };
        request
            .extensions_mut()
            .insert(TicketClassificationActor::Account(actor));
        return next.run(request).await;
    }
    let Some(proof) = headers
        .get(proof_header)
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
        .verify_ticket_worker_source(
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
    request
        .extensions_mut()
        .insert(TicketClassificationActor::Worker(source));
    next.run(request).await
}
