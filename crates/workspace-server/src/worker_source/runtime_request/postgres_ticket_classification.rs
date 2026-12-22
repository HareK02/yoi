//! Current authority and the effect share one PostgreSQL transaction. Replay
//! history binds the authenticated principal and never supplies authority.

use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};

use server_api::{
    ServerRuntimeSource,
    authorization::{
        OperationAuthorizationRequest, OperationAuthorizationResponse, PermissionResource,
    },
};

use ticket::{
    NewTicketRelation, TagListRequest, TicketChildrenPage, TicketChildrenRequest, TicketError,
    TicketIdOrSlug, TicketLinkSummary, TicketParentLink, TicketParentSetRequest, TicketRelation,
    TicketRelationKind, TicketRelationView, TicketTagSetRequest, WorkspaceTag, WorkspaceTagAction,
    WorkspaceTagMutation,
};
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

use super::super::{drive::WorkerPolicyEffect, unavailable};
use super::{
    AmbiguousReference::{HideAsNotFound, ReportConflict},
    PostgresCatalog, links,
    read::{self, TicketSourceObservation, TicketSourceReads},
    require_workspace_access, resolve_ticket_id,
};
use crate::{
    Error, Result,
    store::{RepositoryRecord, WorkspaceRuntimeBinding},
    worker_source::TicketClassificationActor,
};

/// Existing Host preflight pairs for these routes, not a generic Ticket
/// authorization endpoint. Effect admission still checks actual endpoints.
pub(crate) fn classification_authorization_pair(input: &OperationAuthorizationRequest) -> bool {
    match &input.resource {
        PermissionResource::Workspace { .. } => matches!(
            input.operation.as_str(),
            "ticket.tag.list"
                | "ticket.tag.create"
                | "ticket.tag.rename"
                | "ticket.tag.delete"
                | "ticket.relation.query"
        ),
        PermissionResource::Ticket { .. } => matches!(
            input.operation.as_str(),
            "ticket.read"
                | "ticket.implementation_result.read"
                | "ticket.implementation_result.write"
                | "ticket.tags.set"
                | "ticket.relation.read"
                | "ticket.relation.record"
                | "ticket.relation.remove"
                | "ticket.relation.query"
        ),
        _ => false,
    }
}

#[path = "postgres_ticket_implementation_result.rs"]
mod implementation_results;

impl TicketClassificationActor {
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

struct Admission<'a>(Option<WorkerPolicyEffect<'a>>);

impl Admission<'_> {
    async fn require(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        requests: &[(&str, Option<&str>)],
    ) -> Result<()> {
        if let Some(worker) = &self.0 {
            let requests: Vec<_> = requests
                .iter()
                .map(|(key, id)| OperationAuthorizationRequest {
                    operation: (*key).into(),
                    resource: match id {
                        Some(id) => PermissionResource::Ticket {
                            workspace_id: workspace.into(),
                            ticket_id: (*id).into(),
                        },
                        None => PermissionResource::Workspace {
                            workspace_id: workspace.into(),
                        },
                    },
                })
                .collect();
            worker.require(tx, &requests).await?;
        }
        Ok(())
    }
}

impl PostgresCatalog {
    async fn classification<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        allow_reserved_account: bool,
        effect: impl for<'a> FnOnce(
            &'a PostgresCatalog,
            &'a Transaction<'_>,
            &'a str,
            Admission<'a>,
        ) -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>
        + Send
        + 'static,
    ) -> Result<T> {
        match actor {
            TicketClassificationActor::Account(actor) => {
                self.pool()
                    .transact(async |tx| {
                        require_workspace_access(tx, workspace, actor).await?;
                        effect(self, tx, workspace, Admission(None)).await
                    })
                    .await
            }
            TicketClassificationActor::Worker(source) => {
                let source = ServerRuntimeSource {
                    runtime_id: source.runtime_id.clone(),
                    worker_id: source.worker_id.clone(),
                    authentication_binding_id: source.authentication_binding_id.clone(),
                };
                let catalog = self.clone();
                let effect_workspace = workspace.to_owned();
                self.with_worker_policy_effect(
                    workspace.to_owned(),
                    source,
                    true,
                    allow_reserved_account,
                    move |tx, authority| {
                        Box::pin(async move {
                            effect(&catalog, tx, &effect_workspace, Admission(Some(authority)))
                                .await
                        })
                    },
                )
                .await
            }
        }
    }

    pub(crate) async fn get_ticket_for_classification<F>(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        binding: Option<WorkspaceRuntimeBinding>,
        observe: impl Fn(RepositoryRecord, String, String) -> F + Send + Sync + 'static,
    ) -> Result<server_api::TicketDetail>
    where
        F: Future<Output = TicketSourceObservation> + Send + 'static,
    {
        if let TicketClassificationActor::Account(account) = actor {
            return self
                .read_ticket_detail(workspace, account, reference, Default::default())
                .await;
        }
        let reference = reference.to_owned();
        self.classification(
            workspace,
            actor,
            false,
            move |store, tx, workspace, admission| {
                Box::pin(async move {
                    let id = resolve_ticket_id(tx, workspace, &reference, HideAsNotFound).await?;
                    admission
                        .require(
                            tx,
                            workspace,
                            &[
                                ("ticket.read", Some(&id)),
                                ("ticket.relation.read", Some(&id)),
                            ],
                        )
                        .await?;
                    let core = read::load_core_by_id(tx, workspace, &id).await?;
                    // The old detail route also authorizes exposed parent metadata.
                    if let Some(parent) = &core.parent_link.parent {
                        admission
                            .require(tx, workspace, &[("ticket.relation.read", Some(&parent.id))])
                            .await?;
                    }
                    let mut sources = TicketSourceReads::new(binding.as_ref(), store.pool().budget);
                    let mut detail = core
                        .into_detail_with_sources(
                            tx,
                            workspace,
                            Default::default(),
                            &mut sources,
                            &observe,
                        )
                        .await?;
                    read::project_post_identities(tx, workspace, &mut detail).await?;
                    // Do not project Account-only actions for a Worker.
                    detail.action_eligibility.can_set_parent = false;
                    sources.flush(tx, workspace).await?;
                    Ok(detail)
                })
            },
        )
        .await
    }

    pub(crate) async fn authorize_ticket_classification(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        input: OperationAuthorizationRequest,
    ) -> Result<OperationAuthorizationResponse> {
        let denied = || {
            Error::WorkspacePermissionDenied(
                "Current Ticket classification authority required".into(),
            )
        };
        input.validate().map_err(|_| denied())?;
        if actor.worker().is_none()
            || input.resource.workspace_id() != Some(workspace)
            || !classification_authorization_pair(&input)
        {
            return Err(denied());
        }
        let read = input.operation == "ticket.relation.read";
        self.classification(
            workspace,
            actor,
            read,
            move |_, tx, workspace, admission| {
                Box::pin(async move {
                    let id = match &input.resource {
                        PermissionResource::Ticket { ticket_id, .. } => {
                            match resolve_ticket_id(tx, workspace, ticket_id, HideAsNotFound).await
                            {
                                Ok(id) => Some(id),
                                Err(Error::Ticket(TicketError::NotFound(_))) => {
                                    return Err(denied());
                                }
                                Err(error) => return Err(error),
                            }
                        }
                        _ => None,
                    };
                    admission
                        .require(tx, workspace, &[(input.operation.as_str(), id.as_deref())])
                        .await?;
                    Ok(OperationAuthorizationResponse {
                        scope: Some(input.resource),
                    })
                })
            },
        )
        .await
    }

    pub(crate) async fn list_workspace_tags(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        request: TagListRequest,
    ) -> Result<Vec<WorkspaceTag>> {
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    admission
                        .require(tx, workspace, &[("ticket.tag.list", None)])
                        .await?;
                    _store
                        .list_workspace_tags_in_transaction(tx, workspace, request)
                        .await
                })
            },
        )
        .await
    }

    pub(crate) async fn mutate_workspace_tag(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        request: WorkspaceTagMutation,
    ) -> Result<WorkspaceTag> {
        let context = actor.context("mutate_workspace_tag")?;
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let op = match &request.action {
                        WorkspaceTagAction::Create { .. } => "ticket.tag.create",
                        WorkspaceTagAction::Rename { .. } => "ticket.tag.rename",
                        WorkspaceTagAction::Delete { .. } => "ticket.tag.delete",
                    };
                    admission.require(tx, workspace, &[(op, None)]).await?;
                    _store
                        .mutate_workspace_tag_in_transaction(tx, workspace, &context, request)
                        .await
                })
            },
        )
        .await
    }

    pub(crate) async fn set_ticket_tags(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        request: TicketTagSetRequest,
    ) -> Result<Vec<WorkspaceTag>> {
        let reference = reference.to_owned();
        let context = actor.context("set_ticket_tags")?;
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let authorized = if admission.0.is_some() {
                        let id =
                            resolve_ticket_id(tx, workspace, &reference, HideAsNotFound).await?;
                        admission
                            .require(tx, workspace, &[("ticket.tags.set", Some(&id))])
                            .await?;
                        Some(id)
                    } else {
                        None
                    };
                    _store
                        .set_ticket_tags_in_transaction(
                            tx,
                            workspace,
                            &context,
                            &TicketIdOrSlug::Query(reference.to_owned()),
                            authorized.as_deref(),
                            request,
                        )
                        .await
                })
            },
        )
        .await
    }

    pub(crate) async fn ticket_parent(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
    ) -> Result<TicketParentLink> {
        let reference = reference.to_owned();
        self.classification(
            workspace,
            actor,
            true,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let link = if admission.0.is_some() {
                        read_worker_parent_on(tx, workspace, &reference).await?
                    } else {
                        let child =
                            resolve_ticket_id(tx, workspace, &reference, ReportConflict).await?;
                        links::read_parent_link(tx, workspace, &child).await?
                    };
                    let mut requests =
                        vec![("ticket.relation.read", Some(link.ticket_id.as_str()))];
                    if let Some(parent) = &link.parent {
                        requests.push(("ticket.relation.read", Some(&parent.id)));
                    }
                    admission.require(tx, workspace, &requests).await?;
                    Ok(link)
                })
            },
        )
        .await
    }

    pub(crate) async fn set_ticket_parent(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        request: TicketParentSetRequest,
    ) -> Result<TicketParentLink> {
        let reference = reference.to_owned();
        let context = actor.context("set_parent")?;
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let binding = if admission.0.is_some() {
                        let child =
                            resolve_ticket_id(tx, workspace, &reference, ReportConflict).await?;
                        let parent = match request.parent.as_deref() {
                            Some(reference) => Some(
                                resolve_ticket_id(tx, workspace, reference, ReportConflict).await?,
                            ),
                            None => None,
                        };
                        let old = if parent.is_none()
                            || (request.expected.parent_ticket_id.is_some()
                                && request.expected.parent_ticket_id != parent)
                        {
                            match request.expected.parent_ticket_id.as_deref() {
                                Some(old) => Some(
                                    resolve_ticket_id(tx, workspace, old, ReportConflict).await?,
                                ),
                                None => None,
                            }
                        } else {
                            None
                        };
                        let mut requests = vec![("ticket.relation.read", Some(child.as_str()))];
                        if let Some(desired) = parent.as_deref() {
                            requests.extend([
                                ("ticket.relation.read", Some(desired)),
                                ("ticket.relation.record", Some(child.as_str())),
                                ("ticket.relation.record", Some(desired)),
                            ]);
                        }
                        if parent.is_none() || old.is_some() {
                            requests.push(("ticket.relation.remove", Some(&child)));
                            if let Some(old) = old.as_deref() {
                                requests.push(("ticket.relation.remove", Some(old)));
                            }
                        }
                        admission.require(tx, workspace, &requests).await?;
                        Some((child, parent))
                    } else {
                        None
                    };
                    links::set_parent_link(
                        tx,
                        workspace,
                        &TicketIdOrSlug::Query(reference.to_owned()),
                        &request,
                        &context,
                        binding.as_ref(),
                    )
                    .await
                })
            },
        )
        .await
    }

    pub(crate) async fn ticket_children(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        request: TicketChildrenRequest,
    ) -> Result<TicketChildrenPage> {
        let reference = reference.to_owned();
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let parent =
                        resolve_ticket_id(tx, workspace, &reference, ReportConflict).await?;
                    let page = links::read_children_page(tx, workspace, &parent, &request).await?;
                    let mut reads = vec![("ticket.relation.read", Some(parent.as_str()))];
                    reads.extend(
                        page.items
                            .iter()
                            .map(|child| ("ticket.relation.read", Some(child.id.as_str()))),
                    );
                    admission.require(tx, workspace, &reads).await?;
                    Ok(page)
                })
            },
        )
        .await
    }

    pub(crate) async fn ticket_link_summary(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
    ) -> Result<TicketLinkSummary> {
        let reference = reference.to_owned();
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let id = resolve_ticket_id(tx, workspace, &reference, ReportConflict).await?;
                    admission
                        .require(tx, workspace, &[("ticket.relation.read", Some(&id))])
                        .await?;
                    links::read_link_summary(tx, workspace, &id).await
                })
            },
        )
        .await
    }

    pub(crate) async fn ticket_relation_view(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
    ) -> Result<TicketRelationView> {
        let reference = reference.to_owned();
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let id = resolve_ticket_id(tx, workspace, &reference, ReportConflict).await?;
                    admission
                        .require(tx, workspace, &[("ticket.relation.read", Some(&id))])
                        .await?;
                    links::read_relation_view(tx, workspace, &id).await
                })
            },
        )
        .await
    }

    pub(crate) async fn query_ticket_relations(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        selector: Option<TicketIdOrSlug>,
        kind: Option<TicketRelationKind>,
    ) -> Result<Vec<TicketRelation>> {
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let id = match selector.as_ref() {
                        Some(
                            TicketIdOrSlug::Id(reference)
                            | TicketIdOrSlug::Slug(reference)
                            | TicketIdOrSlug::Query(reference),
                        ) => {
                            Some(resolve_ticket_id(tx, workspace, reference, ReportConflict).await?)
                        }
                        None => None,
                    };
                    admission
                        .require(tx, workspace, &[("ticket.relation.query", id.as_deref())])
                        .await?;
                    links::query_relations(tx, workspace, id.as_deref(), kind).await
                })
            },
        )
        .await
    }

    pub(crate) async fn record_ticket_relation(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        request: NewTicketRelation,
    ) -> Result<TicketRelation> {
        let reference = reference.to_owned();
        let worker_author = actor
            .worker()
            .map(TicketClassificationActor::worker_ref)
            .transpose()?
            .map(|worker| format!("worker:{}/{}", worker.runtime_id, worker.worker_id));
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let id = resolve_ticket_id(tx, workspace, &reference, ReportConflict).await?;
                    let target =
                        resolve_ticket_id(tx, workspace, &request.target, ReportConflict).await?;
                    admission
                        .require(
                            tx,
                            workspace,
                            &[
                                ("ticket.relation.record", Some(&id)),
                                ("ticket.relation.record", Some(&target)),
                            ],
                        )
                        .await?;
                    let author = worker_author.or(request.author);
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
            },
        )
        .await
    }

    pub(crate) async fn remove_ticket_relation(
        self: &Arc<Self>,
        workspace: &str,
        actor: &TicketClassificationActor,
        reference: &str,
        kind: TicketRelationKind,
        target: &str,
    ) -> Result<TicketRelation> {
        let reference = reference.to_owned();
        let target = target.to_owned();
        self.classification(
            workspace,
            actor,
            false,
            move |_store, tx, workspace, admission| {
                Box::pin(async move {
                    let id = resolve_ticket_id(tx, workspace, &reference, ReportConflict).await?;
                    let target = resolve_ticket_id(tx, workspace, &target, ReportConflict).await?;
                    admission
                        .require(
                            tx,
                            workspace,
                            &[
                                ("ticket.relation.remove", Some(&id)),
                                ("ticket.relation.remove", Some(&target)),
                            ],
                        )
                        .await?;
                    links::remove_relation(tx, workspace, &id, &target, kind).await
                })
            },
        )
        .await
    }
}

// Preserve the signed read's bounded ambiguity and select the actual edge in
// one statement, then check both canonical endpoints before returning it.
async fn read_worker_parent_on(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket: &str,
) -> Result<TicketParentLink> {
    if ticket.contains('\0') {
        return Err(TicketError::NotFound(ticket.into()).into());
    }
    let row = tx
        .query_opt(
            include_str!("postgres_ticket_parent.sql"),
            &[&workspace, &ticket],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| TicketError::NotFound(ticket.to_owned()))?;
    let link: TicketParentLink = serde_json::from_str(row.try_get(0).map_err(unavailable)?)
        .map_err(|_| Error::Store("invalid stored Ticket parent link".into()))?;
    if link.observation.parent_ticket_id.as_deref()
        != link.parent.as_ref().map(|parent| parent.id.as_str())
    {
        return Err(Error::Store("incomplete stored Ticket parent link".into()));
    }
    Ok(link)
}
