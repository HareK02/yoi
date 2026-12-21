//! Classification, hierarchy and relations use the ordinary Ticket routes and
//! unchanged wire types. Browser/account authorization is applied by the caller.

use super::*;
use server_api::server_api_operations::{
    TicketChildrenQuery, TicketLinkSummaryGet, TicketParentSet, TicketRelationQuery,
    TicketRelationRecord, TicketRelationRemove, TicketRelationView, TicketTagsSet,
    WorkspaceTicketTagList, WorkspaceTicketTagMutate,
};

pub(super) fn routes() -> Router<WorkspaceCatalogRoutes> {
    use axum::routing::{get, post, put};
    Router::new()
        .route(WorkspaceTicketTagList::METADATA.path, get(list_tags))
        .route(WorkspaceTicketTagMutate::METADATA.path, post(mutate_tag))
        .route(TicketTagsSet::METADATA.path, put(set_tags))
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
}

async fn list_tags(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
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
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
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
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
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

async fn set_parent(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
    AxumPath((workspace, reference)): AxumPath<(String, String)>,
    Json(request): Json<server_api::TicketParentRequest>,
) -> Response {
    postgres_ticket_page(routes, async |store| {
        let link = store
            .set_ticket_parent(&workspace, &actor, &reference, request.0)
            .await?;
        Ok(server_api::TicketParentSetResponse {
            link,
            binding: None,
        })
    })
    .await
}

async fn children(
    State(routes): State<WorkspaceCatalogRoutes>,
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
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
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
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
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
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
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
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
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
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
    axum::Extension(CatalogTicketActor(actor)): axum::Extension<CatalogTicketActor>,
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
