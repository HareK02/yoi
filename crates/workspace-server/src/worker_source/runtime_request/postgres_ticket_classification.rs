//! Current authority and the effect share one PostgreSQL transaction. Replay
//! history binds the authenticated principal and never supplies authority.

use std::collections::BTreeMap;

use ticket::{
    NewTicketRelation, TagListRequest, TicketChildrenPage, TicketChildrenRequest, TicketIdOrSlug,
    TicketLinkSummary, TicketParentLink, TicketParentSetRequest, TicketRelation,
    TicketRelationKind, TicketRelationView, TicketTagSetRequest, WorkspaceTag, WorkspaceTagAction,
    WorkspaceTagMutation,
};
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

use super::super::worker_ticket::{read_worker_parent_on, require_account_ticket_operation};
use super::{
    AmbiguousReference::{HideAsNotFound, ReportConflict},
    PostgresCatalog, links, require_workspace_access, resolve_ticket_id,
};
use crate::{Error, Result, worker_source::TicketClassificationActor};

impl TicketClassificationActor {
    async fn authorize(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        operation: &str,
    ) -> Result<()> {
        match self {
            Self::Account(actor) => require_workspace_access(tx, workspace, actor).await,
            Self::Worker(source) => {
                require_account_ticket_operation(tx, workspace, source, operation).await
            }
        }
    }

    fn worker_ref(
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
    ) -> Result<RuntimeWorkerRef> {
        let worker = source.worker_id.as_deref().ok_or_else(|| {
            Error::WorkspacePermissionDenied("Verified Runtime Worker identity required".into())
        })?;
        Ok(RuntimeWorkerRef::new(&source.runtime_id, worker))
    }

    fn context(&self, operation: &str) -> Result<BTreeMap<String, String>> {
        match self {
            Self::Account(actor) => Ok(BTreeMap::from([
                ("source_account_id".into(), actor.account_id.clone()),
                ("source_user_id".into(), actor.user_id.clone()),
            ])),
            Self::Worker(source) => Ok(crate::server::worker_ticket_attributes(
                &Self::worker_ref(source)?,
                operation,
            )),
        }
    }
}

impl PostgresCatalog {
    pub(crate) async fn list_workspace_tags(
        &self,
        workspace: &str,
        actor: &TicketClassificationActor,
        request: TagListRequest,
    ) -> Result<Vec<WorkspaceTag>> {
        self.pool()
            .transact(async |tx| {
                actor.authorize(tx, workspace, "ticket.tag.list").await?;
                self.list_workspace_tags_in_transaction(tx, workspace, request)
                    .await
            })
            .await
    }

    pub(crate) async fn mutate_workspace_tag(
        &self,
        workspace: &str,
        actor: &TicketClassificationActor,
        request: WorkspaceTagMutation,
    ) -> Result<WorkspaceTag> {
        self.pool()
            .transact(async |tx| {
                actor
                    .authorize(
                        tx,
                        workspace,
                        match &request.action {
                            WorkspaceTagAction::Create { .. } => "ticket.tag.create",
                            WorkspaceTagAction::Rename { .. } => "ticket.tag.rename",
                            WorkspaceTagAction::Delete { .. } => "ticket.tag.delete",
                        },
                    )
                    .await?;
                self.mutate_workspace_tag_in_transaction(
                    tx,
                    workspace,
                    &actor.context("mutate_workspace_tag")?,
                    request,
                )
                .await
            })
            .await
    }

    pub(crate) async fn set_ticket_tags(
        &self,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        request: TicketTagSetRequest,
    ) -> Result<Vec<WorkspaceTag>> {
        self.pool()
            .transact(async |tx| {
                actor.authorize(tx, workspace, "ticket.tags.set").await?;
                let authorized = if actor.worker().is_some() {
                    Some(resolve_ticket_id(tx, workspace, reference, HideAsNotFound).await?)
                } else {
                    None
                };
                self.set_ticket_tags_in_transaction(
                    tx,
                    workspace,
                    &actor.context("set_ticket_tags")?,
                    &TicketIdOrSlug::Query(reference.to_owned()),
                    authorized.as_deref(),
                    request,
                )
                .await
            })
            .await
    }

    pub(crate) async fn ticket_parent(
        &self,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
    ) -> Result<TicketParentLink> {
        self.pool()
            .transact(async |tx| {
                actor
                    .authorize(tx, workspace, "ticket.relation.read")
                    .await?;
                if actor.worker().is_some() {
                    return read_worker_parent_on(tx, workspace, reference).await;
                }
                let child = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                links::read_parent_link(tx, workspace, &child).await
            })
            .await
    }

    pub(crate) async fn set_ticket_parent(
        &self,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        request: TicketParentSetRequest,
    ) -> Result<TicketParentLink> {
        self.pool()
            .transact(async |tx| {
                actor
                    .authorize(tx, workspace, "ticket.relation.read")
                    .await?;
                let binding = if actor.worker().is_some() {
                    if request.parent.is_some() {
                        actor
                            .authorize(tx, workspace, "ticket.relation.record")
                            .await?;
                    }
                    let child = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                    let parent = match request.parent.as_deref() {
                        Some(reference) => {
                            Some(resolve_ticket_id(tx, workspace, reference, ReportConflict).await?)
                        }
                        None => None,
                    };
                    if parent.is_none()
                        || (request.expected.parent_ticket_id.is_some()
                            && request.expected.parent_ticket_id != parent)
                    {
                        actor
                            .authorize(tx, workspace, "ticket.relation.remove")
                            .await?;
                        if let Some(old) = request.expected.parent_ticket_id.as_deref() {
                            resolve_ticket_id(tx, workspace, old, ReportConflict).await?;
                        }
                    }
                    Some((child, parent))
                } else {
                    None
                };
                links::set_parent_link(
                    tx,
                    workspace,
                    &TicketIdOrSlug::Query(reference.to_owned()),
                    &request,
                    &actor.context("set_parent")?,
                    binding.as_ref(),
                )
                .await
            })
            .await
    }

    pub(crate) async fn ticket_children(
        &self,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        request: TicketChildrenRequest,
    ) -> Result<TicketChildrenPage> {
        self.pool()
            .transact(async |tx| {
                actor
                    .authorize(tx, workspace, "ticket.relation.read")
                    .await?;
                let parent = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                links::read_children_page(tx, workspace, &parent, &request).await
            })
            .await
    }

    pub(crate) async fn ticket_link_summary(
        &self,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
    ) -> Result<TicketLinkSummary> {
        self.pool()
            .transact(async |tx| {
                actor
                    .authorize(tx, workspace, "ticket.relation.read")
                    .await?;
                let id = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                links::read_link_summary(tx, workspace, &id).await
            })
            .await
    }

    pub(crate) async fn ticket_relation_view(
        &self,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
    ) -> Result<TicketRelationView> {
        self.pool()
            .transact(async |tx| {
                actor
                    .authorize(tx, workspace, "ticket.relation.read")
                    .await?;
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
        actor: &TicketClassificationActor,
        selector: Option<TicketIdOrSlug>,
        kind: Option<TicketRelationKind>,
    ) -> Result<Vec<TicketRelation>> {
        self.pool()
            .transact(async |tx| {
                actor
                    .authorize(tx, workspace, "ticket.relation.query")
                    .await?;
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
        actor: &TicketClassificationActor,
        reference: &str,
        request: NewTicketRelation,
    ) -> Result<TicketRelation> {
        self.pool()
            .transact(async |tx| {
                actor
                    .authorize(tx, workspace, "ticket.relation.record")
                    .await?;
                let id = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                let target =
                    resolve_ticket_id(tx, workspace, &request.target, ReportConflict).await?;
                let author = match actor.worker() {
                    Some(source) => {
                        let source = TicketClassificationActor::worker_ref(source)?;
                        Some(format!("worker:{}/{}", source.runtime_id, source.worker_id))
                    }
                    None => request.author,
                };
                links::record_relation(
                    tx,
                    workspace,
                    &id,
                    &target,
                    request.kind,
                    request.note.as_deref(),
                    author.as_deref(),
                )
                .await
            })
            .await
    }

    pub(crate) async fn remove_ticket_relation(
        &self,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        kind: TicketRelationKind,
        target: &str,
    ) -> Result<TicketRelation> {
        self.pool()
            .transact(async |tx| {
                actor
                    .authorize(tx, workspace, "ticket.relation.remove")
                    .await?;
                let id = resolve_ticket_id(tx, workspace, reference, ReportConflict).await?;
                let target = resolve_ticket_id(tx, workspace, target, ReportConflict).await?;
                links::remove_relation(tx, workspace, &id, &target, kind).await
            })
            .await
    }
}
