//! Classification, hierarchy and relations use the ordinary Ticket routes and
//! unchanged wire types. Authentication is distinct from operation authority.

use super::*;
use crate::worker_source::TicketClassificationActor;
use server_api::server_api_operations::{
    TicketChildrenQuery, TicketGet, TicketImplementationResult, TicketImplementationResultBrowser,
    TicketImplementationResultGet, TicketLinkSummaryGet, TicketParentGet, TicketParentSet,
    TicketRelationQuery, TicketRelationRecord, TicketRelationRemove, TicketRelationView,
    TicketTagsSet, WorkspaceTicketTagList, WorkspaceTicketTagMutate,
};

pub(in crate::server) fn postgres_ticket_classification_router(
    routes: WorkspaceCatalogRoutes,
    worker_audience: Option<String>,
) -> Router {
    use axum::routing::{get, post, put};
    Router::new()
        .route(TicketGet::METADATA.path, get(get_ticket))
        .route(
            TicketImplementationResult::METADATA.path,
            post(record_implementation_result),
        )
        .route(
            TicketImplementationResultBrowser::METADATA.path,
            post(record_implementation_result),
        )
        .route(
            TicketImplementationResultGet::METADATA.path,
            get(read_implementation_result),
        )
        .route(WorkspaceTicketTagList::METADATA.path, get(list_tags))
        .route(WorkspaceTicketTagMutate::METADATA.path, post(mutate_tag))
        .route(TicketTagsSet::METADATA.path, put(set_tags))
        .route(TicketParentGet::METADATA.path, get(get_parent))
        .route(TicketParentSet::METADATA.path, put(set_parent))
        .route(TicketChildrenQuery::METADATA.path, get(children))
        .route(TicketLinkSummaryGet::METADATA.path, get(link_summary))
        .route(TicketRelationView::METADATA.path, get(relation_view))
        .route(TicketRelationQuery::METADATA.path, post(relation_query))
        .route(TicketRelationRecord::METADATA.path, post(record_relation))
        .route(
            TicketRelationRemove::METADATA.path,
            axum::routing::delete(remove_relation),
        )
        .route_layer(middleware::from_fn_with_state(
            (routes.clone(), worker_audience),
            authenticate,
        ))
        .with_state(routes)
}

async fn authenticate(
    State((routes, audience)): State<(WorkspaceCatalogRoutes, Option<String>)>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
    next: Next,
) -> Response {
    let WorkspaceCatalogRoutes::Postgres { store, .. } = &routes else {
        return server_error_response(Error::Config(
            "PostgreSQL Ticket router has no PostgreSQL store".into(),
        ));
    };
    let headers = request.headers();
    let actor = if headers.contains_key(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        || headers.contains_key("x-yoi-runtime-id")
        || headers.contains_key("x-yoi-worker-id")
    {
        let Some(audience) = audience else {
            return repository_api_rejection(
                request.uri().path(),
                StatusCode::FORBIDDEN,
                "Runtime Ticket requests are not available on this PostgreSQL catalog",
            );
        };
        match super::worker_read::verify_worker_source(
            store,
            &audience,
            &workspace_id,
            &mut request,
            "Ticket classification and links require a verified Runtime Worker",
        )
        .await
        {
            Ok(source) => TicketClassificationActor::Worker(source),
            Err(rejection) => return rejection,
        }
    } else {
        match catalog_actor_for_request(&routes, headers, request.method()).await {
            Ok(Some(actor)) => TicketClassificationActor::Account(actor),
            Ok(None) => {
                return repository_api_rejection(
                    request.uri().path(),
                    StatusCode::UNAUTHORIZED,
                    "authentication required",
                );
            }
            Err(rejection) => return *rejection,
        }
    };
    request.extensions_mut().insert(actor);
    next.run(request).await
}

async fn get_ticket(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath(path): AxumPath<ScopedRecordPath>,
) -> Response {
    if let TicketClassificationActor::Account(account) = actor {
        return ticket_detail(routes, account, path, Default::default()).await;
    }
    let ticket_source_runtime = match &routes {
        WorkspaceCatalogRoutes::Postgres {
            ticket_source_runtime,
            ..
        } => ticket_source_runtime.clone(),
        _ => None,
    };
    let binding = ticket_source_runtime
        .as_ref()
        .map(|native| native.binding.clone());
    postgres_ticket_page(routes, async move |store| {
        store
            .get_ticket_for_classification(
                &path.workspace_id,
                &actor,
                &path.id,
                binding,
                move |repository, digest, selector| {
                    let native = ticket_source_runtime.clone();
                    async move {
                        observe_ticket_source(native.as_ref(), repository, digest, selector).await
                    }
                },
            )
            .await
    })
    .await
}

async fn list_tags(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Query(request): Query<server_api::WorkspaceTicketTagListRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .list_workspace_tags(&workspace_id, &actor, request.0)
            .await
            .map(server_api::WorkspaceTicketTagList)
    })
    .await
}

async fn mutate_tag(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Json(request): Json<server_api::WorkspaceTicketTagMutationRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .mutate_workspace_tag(&workspace_id, &actor, request.0)
            .await
            .map(server_api::WorkspaceTicketTag)
    })
    .await
}

async fn set_tags(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
    Json(request): Json<server_api::TicketTagsSetRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .set_ticket_tags(&workspace, &actor, &reference, request.0)
            .await
            .map(server_api::WorkspaceTicketTagList)
    })
    .await
}

async fn get_parent(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .ticket_parent(&workspace, &actor, &reference)
            .await
            .map(server_api::TicketParentResponse)
    })
    .await
}

async fn set_parent(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
    Json(request): Json<server_api::TicketParentRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        let child = reference.clone();
        let parent = request.0.parent.clone();
        let operation_key = request.0.operation_key.clone();
        let link = store
            .set_ticket_parent(&workspace, &actor, &reference, request.0)
            .await?;
        let binding = actor
            .worker()
            .is_some()
            .then(|| server_api::TicketParentBinding {
                child,
                child_id: link.ticket_id.clone(),
                parent,
                parent_id: link.observation.parent_ticket_id.clone(),
                parent_key: link
                    .parent
                    .as_ref()
                    .map(|parent| parent.resource_key.clone()),
                operation_key,
            });
        Ok(server_api::TicketParentSetResponse { link, binding })
    })
    .await
}

async fn children(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
    Query(request): Query<server_api::TicketChildrenQuery>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .ticket_children(&workspace, &actor, &reference, request.0)
            .await
            .map(server_api::TicketChildrenResponse)
    })
    .await
}

async fn link_summary(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .ticket_link_summary(&workspace, &actor, &reference)
            .await
            .map(server_api::TicketLinkSummaryResponse)
    })
    .await
}

async fn relation_view(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .ticket_relation_view(&workspace, &actor, &reference)
            .await
            .map(server_api::TicketRelationRecordView)
    })
    .await
}

async fn relation_query(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    Json(request): Json<server_api::TicketRelationSearchRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .query_ticket_relations(&workspace_id, &actor, request.ticket, request.kind)
            .await
            .map(server_api::TicketRelationRecordList)
    })
    .await
}

async fn record_relation(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
    Json(request): Json<server_api::CreateTicketRelationRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .record_ticket_relation(&workspace, &actor, &reference, request.0)
            .await
            .map(server_api::TicketRelationRecord)
    })
    .await
}

async fn remove_relation(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
    Json(request): Json<server_api::TicketRelationRemoveRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .remove_ticket_relation(
                &workspace,
                &actor,
                &reference,
                request.kind,
                &request.target,
            )
            .await
            .map(server_api::TicketRelationRecord)
    })
    .await
}

async fn record_implementation_result(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, ticket)): AxumPath<(String, String)>,
    Json(request): Json<server_api::TicketImplementationResultRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .record_ticket_implementation_result(&workspace, &actor, ticket, request)
            .await
    })
    .await
}

async fn read_implementation_result(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(actor): axum::Extension<TicketClassificationActor>,
    AxumPath((workspace, ticket, result)): AxumPath<(String, String, String)>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        store
            .read_ticket_implementation_result(&workspace, &actor, ticket, result)
            .await
    })
    .await
}
