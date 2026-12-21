//! Account access and the effect share one PostgreSQL transaction. Operation
//! history binds the authenticated account/user, not mutable membership roles.

use std::collections::BTreeMap;

use server_api::RequestActor;
use ticket::{
    NewTicketRelation, TagListRequest, TicketChildrenPage, TicketChildrenRequest, TicketIdOrSlug,
    TicketLinkSummary, TicketParentLink, TicketParentSetRequest, TicketRelation,
    TicketRelationKind, TicketRelationView, TicketTagSetRequest, WorkspaceTag,
    WorkspaceTagMutation,
};

use super::{
    AmbiguousReference::ReportConflict, PostgresCatalog, links, require_workspace_access,
    resolve_ticket_id,
};
use crate::Result;

fn context(actor: &RequestActor) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("source_account_id".into(), actor.account_id.clone()),
        ("source_user_id".into(), actor.user_id.clone()),
    ])
}

impl PostgresCatalog {
    pub(crate) async fn list_workspace_tags(
        &self,
        workspace: &str,
        actor: &RequestActor,
        request: TagListRequest,
    ) -> Result<Vec<WorkspaceTag>> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                self.list_workspace_tags_in_transaction(tx, workspace, request)
                    .await
            })
            .await
    }

    pub(crate) async fn mutate_workspace_tag(
        &self,
        workspace: &str,
        actor: &RequestActor,
        request: WorkspaceTagMutation,
    ) -> Result<WorkspaceTag> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                self.mutate_workspace_tag_in_transaction(tx, workspace, &context(actor), request)
                    .await
            })
            .await
    }

    pub(crate) async fn set_ticket_tags(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        request: TicketTagSetRequest,
    ) -> Result<Vec<WorkspaceTag>> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                self.set_ticket_tags_in_transaction(
                    tx,
                    workspace,
                    &context(actor),
                    &TicketIdOrSlug::Query(reference.to_owned()),
                    None,
                    request,
                )
                .await
            })
            .await
    }

    pub(crate) async fn ticket_parent(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
    ) -> Result<TicketParentLink> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let child = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                links::read_parent_link(tx, workspace, &child).await
            })
            .await
    }

    pub(crate) async fn set_ticket_parent(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        request: TicketParentSetRequest,
    ) -> Result<TicketParentLink> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                links::set_parent_link(
                    tx,
                    workspace,
                    &TicketIdOrSlug::Query(reference.to_owned()),
                    &request,
                    &context(actor),
                )
                .await
            })
            .await
    }

    pub(crate) async fn ticket_children(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        request: TicketChildrenRequest,
    ) -> Result<TicketChildrenPage> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let parent = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                links::read_children_page(tx, workspace, &parent, &request).await
            })
            .await
    }

    pub(crate) async fn ticket_link_summary(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
    ) -> Result<TicketLinkSummary> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let id = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                links::read_link_summary(tx, workspace, &id).await
            })
            .await
    }

    pub(crate) async fn ticket_relation_view(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
    ) -> Result<TicketRelationView> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                links::read_relation_view(
                    tx,
                    workspace,
                    &resolve_ticket_id(tx, workspace, reference, ReportConflict).await?,
                )
                .await
            })
            .await
    }

    pub(crate) async fn query_ticket_relations(
        &self,
        workspace: &str,
        actor: &RequestActor,
        selector: Option<TicketIdOrSlug>,
        kind: Option<TicketRelationKind>,
    ) -> Result<Vec<TicketRelation>> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let id = match selector.as_ref() {
                    Some(
                        TicketIdOrSlug::Id(reference)
                        | TicketIdOrSlug::Slug(reference)
                        | TicketIdOrSlug::Query(reference),
                    ) => Some(resolve_ticket_id(tx, workspace, reference, ReportConflict).await?),
                    None => None,
                };
                links::query_relations(tx, workspace, id.as_deref(), kind).await
            })
            .await
    }

    pub(crate) async fn record_ticket_relation(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        request: NewTicketRelation,
    ) -> Result<TicketRelation> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let id = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                let target =
                    resolve_ticket_id(tx, workspace, &request.target, ReportConflict).await?;
                links::record_relation(
                    tx,
                    workspace,
                    &id,
                    &target,
                    request.kind,
                    request.note.as_deref(),
                    request.author.as_deref(),
                )
                .await
            })
            .await
    }

    pub(crate) async fn remove_ticket_relation(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        kind: TicketRelationKind,
        target: &str,
    ) -> Result<TicketRelation> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let id = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                let target = resolve_ticket_id(tx, workspace, target, ReportConflict).await?;
                links::remove_relation(tx, workspace, &id, &target, kind).await
            })
            .await
    }
}
