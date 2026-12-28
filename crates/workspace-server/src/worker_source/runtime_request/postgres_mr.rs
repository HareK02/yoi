//! Product MR admission and persistence share the same catalog transaction.
//! Runtime reads provide evidence; they never confer a catalog grant.
use std::{future::Future, sync::Arc};

use chrono::Utc;
use merge_request::{
    MergeRequest, MergeRequestAuth, MergeRequestError, MergeRequestReviewSubject, OpenMergeRequest,
};
use server_api::authorization::{OperationAuthorizationRequest, PermissionResource};
use server_api::{OpenMergeRequestRequest, RequestActor};
use tokio_postgres::Transaction;
use uuid::Uuid;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    catalog::PostgresCatalog,
    managed_workdirs,
    mr_authority::MrWorkerAuthority,
    mr_read,
    mr_source::{
        ConfirmedCheckoutRejection, PublishedSourceCheck, SourceWorkdirs, TicketSourceObservation,
        TicketSourceReads,
    },
    mr_write, ticket_store, unavailable, workdir, workspace_bootstrap,
};
use crate::{
    Error, Result,
    store::{RepositoryRecord, WorkdirRegistrySource, WorkspaceRuntimeBinding},
    worker_source::VerifiedRuntimeRequestSource,
};

pub(super) fn denied() -> Error {
    Error::WorkspacePermissionDenied("Current MR operation grant required".into())
}

fn operation(operation: &str, resource: PermissionResource) -> OperationAuthorizationRequest {
    OperationAuthorizationRequest {
        operation: operation.into(),
        resource,
    }
}

fn mr_operation(ws: &str, id: &str, name: &str) -> OperationAuthorizationRequest {
    operation(
        name,
        PermissionResource::MergeRequest {
            workspace_id: ws.into(),
            merge_request_id: id.into(),
        },
    )
}

async fn require_reader(
    tx: &Transaction<'_>,
    ws: &str,
    actor: Option<&RequestActor>,
    authority: Option<&MrWorkerAuthority<'_, '_>>,
    request: OperationAuthorizationRequest,
) -> Result<()> {
    match (actor, authority) {
        (None, Some(authority)) => authority.require(&[request]).await,
        (Some(actor), None) => ticket_store::require_workspace_access(tx, ws, actor).await,
        _ => Err(denied()),
    }
}

async fn repo_key(tx: &Transaction<'_>, ws: &str, id: &str) -> Result<String> {
    tx.query_opt(
        "SELECT repository_key FROM repositories WHERE workspace_id=$1 AND repository_id=$2",
        &[&ws, &id],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(|| Error::UnknownRepository(id.into()))?
    .try_get(0)
    .map_err(unavailable)
}

async fn resource_key(
    tx: &Transaction<'_>,
    ws: &str,
    kind: &str,
    id: &str,
) -> Result<Option<String>> {
    tx.query_opt("SELECT resource_key FROM workspace_resource_keys WHERE workspace_id=$1 AND resource_kind=$2 AND resource_id=$3", &[&ws,&kind,&id]).await.map_err(unavailable)?.map(|r| r.try_get(0)).transpose().map_err(unavailable)
}

async fn worker_key(tx: &Transaction<'_>, mr: &MergeRequest) -> Result<Option<String>> {
    let Some(worker) = mr.current_worker().and_then(|a| a.worker.as_ref()) else {
        return Ok(None);
    };
    let worker = RuntimeWorkerRef::new(&worker.runtime_id, &worker.worker_id);
    resource_key(
        tx,
        &mr.workspace_id,
        "worker",
        &crate::store::worker_resource_id(&worker),
    )
    .await
}

pub(crate) struct CatalogMrSnapshot {
    pub mr: MergeRequest,
    pub repository: RepositoryRecord,
    pub worker_key: Option<String>,
    pub tickets: Vec<server_api::MergeRequestLinkedTicketResponse>,
    pub config_digest: String,
    pub ticket_digest: Option<String>,
    pub review_grant: Option<merge_request::ReviewGrantState>,
    pub review_linked_subjects: Option<Vec<MergeRequestReviewSubject>>,
}

pub(super) async fn repository_for_mr(
    tx: &Transaction<'_>,
    mr: &MergeRequest,
) -> Result<RepositoryRecord> {
    let key = repo_key(tx, &mr.workspace_id, &mr.repository_id).await?;
    workspace_bootstrap::read_repository(tx, &mr.workspace_id, &key)
        .await?
        .filter(|r| r.repository_id == mr.repository_id)
        .ok_or(Error::UnknownRepository(key))
}

impl PostgresCatalog {
    pub(crate) async fn open_catalog_mr<F>(
        self: &Arc<Self>,
        ws: &str,
        reference: &str,
        source: &VerifiedRuntimeRequestSource,
        request: OpenMergeRequestRequest,
        observe: impl FnOnce(RepositoryRecord, String, RuntimeWorkerRef, SourceWorkdirs) -> F
        + Send
        + 'static,
    ) -> Result<(MergeRequest, String)>
    where
        F: Future<Output = Result<PublishedSourceCheck>> + Send,
    {
        let (workspace, reference) = (ws.to_owned(), reference.to_owned());
        let outcome = self.with_mr_authority(ws, Some(source), move |tx, authority| Box::pin(async move {
            let ws = workspace.as_str();
            let authority = authority.ok_or_else(denied)?;
            let worker = authority.worker().clone();
            let links = managed_workdirs::require_managed_workdir_admission_for_worker(tx, ws, &worker, &[]).await?;
            let ticket = ticket_store::resolve_ticket_id(tx, ws, &reference, ticket_store::AmbiguousReference::ReportConflict).await?;
            mr_write::lock_open_ticket(tx, ws, &ticket).await?;
            authority.require(&[operation("merge_request.open", PermissionResource::Ticket {
                workspace_id: ws.into(), ticket_id: ticket.clone(),
            })]).await?;
            if request.repository_key.contains('\0') || request.selector_to.trim().is_empty() || request.selector_to.contains('\0') {
                return Err(MergeRequestError::Validation("invalid Repository or target selector".into()).into());
            }
            let key = request.repository_key;
            tx.query_opt("SELECT 1 FROM repositories WHERE workspace_id=$1 AND repository_key=$2 FOR SHARE", &[&ws,&key]).await.map_err(unavailable)?.ok_or_else(|| Error::UnknownRepository(key.clone()))?;
            let repo = workspace_bootstrap::read_repository(tx, ws, &key).await?.ok_or_else(|| Error::UnknownRepository(key.clone()))?;
            let target: bool = tx.query_one("SELECT EXISTS(SELECT 1 FROM typed_ticket_targets WHERE workspace_id=$1 AND ticket_id=$2 AND repository_key=$3 AND ref_selector=$4 AND access='read_write')", &[&ws,&ticket,&key,&request.selector_to]).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
            if !target { return Err(Error::InvalidInput("repository and selector must match a declared Ticket read_write target".into())); }
            let mut workdirs = Vec::new();
            for link in links {
                let row = workdir::load_registry(tx, ws, &link.workdir_id).await?.ok_or_else(denied)?;
                if matches!(&row.source, WorkdirRegistrySource::Repository { runtime_id, repository_id } if runtime_id == &worker.runtime_id && repository_id == &repo.repository_id)
                    && row.materialization_status == "present" {
                    let read = ::workdir::WorkdirSessionCapabilities::READ_ONLY;
                    if link.capabilities.intersection(read) != read { return Err(denied()); }
                    authority.require(&[operation("filesystem.read", PermissionResource::Workdir {
                        working_directory_id: link.workdir_id.clone(), path: ".".into(), recursive: true,
                    })]).await?;
                }
                workdirs.push((link, row));
            }
            let id = repo.repository_id.clone();
            let digest = workspace_bootstrap::read_config(tx, ws).await?.projection_digest;
            if request.selector_from.contains('\0') {
                return Err(MergeRequestError::Validation("invalid source selector".into()).into());
            }
            mr_write::lock_source_group(tx, ws, &id, &request.selector_from).await?;
            let observed = observe(repo, digest, worker.clone(), workdirs).await?;
            let observed = match observed.record_in_group(tx, ws, &id, &request.selector_from).await? {
                Ok(subject) => subject,
                Err(rejection) => return Ok(Err(rejection)),
            };
            let outcome = mr_write::try_open(tx, OpenMergeRequest {
                merge_request_id: Uuid::now_v7().to_string(), ticket_id: ticket, repository_id: id.clone(),
                selector_from: request.selector_from, selector_to: request.selector_to, summary: request.summary,
                auth: MergeRequestAuth { workspace_id: ws.into(), repository_id: id, runtime_id: worker.runtime_id, worker_id: worker.worker_id, assignment_id: String::new() }, now: Utc::now(),
            }, &observed).await?;
            Ok(Ok((outcome, key)))
        })).await?;
        // A confirmed pre-write rejection creates nothing. Return its error
        // only after the authorized group movement and notification commit.
        let (outcome, key) = outcome.map_err(ConfirmedCheckoutRejection::into_error)?;
        outcome.into_result().map(|mr| (mr, key))
    }

    pub(crate) async fn cancel_catalog_mr(
        &self,
        ws: &str,
        id: &str,
        actor: &RequestActor,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                ticket_store::require_workspace_access(tx, ws, actor).await?;
                super::mr_completion::cancel(tx, ws, id).await
            })
            .await
    }

    pub(crate) async fn comment_catalog_mr(
        self: &Arc<Self>,
        ws: &str,
        id: &str,
        source: &VerifiedRuntimeRequestSource,
        request: server_api::CommentMergeRequestRequest,
    ) -> Result<merge_request::CommentEvent> {
        let (workspace, mr_id) = (ws.to_owned(), id.to_owned());
        self.with_mr_authority(ws, Some(source), move |tx, authority| {
            Box::pin(async move {
                let (ws, id) = (workspace.as_str(), mr_id.as_str());
                let authority = authority.ok_or_else(denied)?;
                authority
                    .require(&[mr_operation(ws, id, "merge_request.comment")])
                    .await?;
                let worker = authority.worker().clone();
                let mr = mr_read::get(tx, ws, id).await?;
                mr_write::comment(
                    tx,
                    &MergeRequestAuth {
                        workspace_id: ws.into(),
                        repository_id: mr.repository_id,
                        runtime_id: worker.runtime_id,
                        worker_id: worker.worker_id,
                        assignment_id: request.expected_owner_operation_id,
                    },
                    id,
                    &request.operation_id,
                    &request.body,
                    Utc::now(),
                )
                .await
            })
        })
        .await
    }

    pub(crate) async fn assign_catalog_mr<F>(
        self: &Arc<Self>,
        ws: &str,
        id: &str,
        source: &VerifiedRuntimeRequestSource,
        request: server_api::SetMergeRequestWorkerRequest,
        check_target: impl FnOnce(RuntimeWorkerRef) -> F + Send + 'static,
    ) -> Result<merge_request::WorkerAssignedEvent>
    where
        F: Future<Output = Result<()>> + Send,
    {
        let (workspace, mr_id) = (ws.to_owned(), id.to_owned());
        self.with_mr_authority(ws, Some(source), move |tx, authority| {
            Box::pin(async move {
                let (ws, id) = (workspace.as_str(), mr_id.as_str());
                let authority = authority.ok_or_else(denied)?;
                authority
                    .require(&[mr_operation(ws, id, "merge_request.assign")])
                    .await?;
                let worker = authority.worker().clone();
                let target = request
                    .worker
                    .map(|w| RuntimeWorkerRef::new(w.runtime_id, w.worker_id));
                if let Some(target) = &target {
                    check_target(target.clone()).await?;
                }
                mr_write::set_worker(
                    tx,
                    merge_request::SetMergeRequestWorker {
                        workspace_id: ws.into(),
                        merge_request_id: id.into(),
                        operation_id: request.operation_id,
                        expected_operation_id: request.expected_operation_id,
                        worker: target.map(|w| merge_request::WorkerIdentity {
                            runtime_id: w.runtime_id,
                            worker_id: w.worker_id,
                        }),
                        assigned_by: merge_request::WorkerIdentity {
                            runtime_id: worker.runtime_id,
                            worker_id: worker.worker_id,
                        },
                        now: Utc::now(),
                    },
                )
                .await
            })
        })
        .await
    }

    /// The SQL lock precedes the provider read so a delayed response from a
    /// competing reader cannot append an older source after a newer one.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn capture_catalog_mr_source<T: Send + 'static, F>(
        self: &Arc<Self>,
        expected: &MergeRequest,
        actor: Option<&RequestActor>,
        source: Option<&VerifiedRuntimeRequestSource>,
        runtime: &str,
        binding: &str,
        observe: impl FnOnce(RepositoryRecord, String, String) -> F + Send + 'static,
    ) -> Result<T>
    where
        F: Future<Output = Result<(String, T)>> + Send,
    {
        let expected = expected.clone();
        let workspace = expected.workspace_id.clone();
        let (runtime, binding, actor) = (runtime.to_owned(), binding.to_owned(), actor.cloned());
        self.with_mr_authority(&workspace, source, move |tx, authority| {
            Box::pin(async move {
                let (ws, id) = (&expected.workspace_id, &expected.merge_request_id);
                require_reader(
                    tx,
                    ws,
                    actor.as_ref(),
                    authority.as_ref(),
                    mr_operation(ws, id, "merge_request.read"),
                )
                .await?;
                tx.query_opt(
                    "SELECT 1 FROM workspace_runtime_bindings
                 WHERE workspace_id=$1 AND runtime_id=$2 AND binding_id=$3 AND revoked_at IS NULL
                   AND authentication_mode='workspace_identity' FOR SHARE",
                    &[ws, &runtime, &binding],
                )
                .await
                .map_err(unavailable)?
                .ok_or_else(denied)?;
                let selector = expected.selector_from.clone().ok_or_else(|| {
                    MergeRequestError::Conflict("selector_from requires repair".into())
                })?;
                mr_write::lock_source_group(tx, ws, &expected.repository_id, &selector).await?;
                let current = mr_read::get(tx, ws, id).await?;
                if !current.state.is_open()
                    || current.repository_id != expected.repository_id
                    || current.selector_from.as_ref() != Some(&selector)
                {
                    return Err(MergeRequestError::Conflict(
                        "MR is no longer open for source observation".into(),
                    )
                    .into());
                }
                if current.current_worker() != expected.current_worker()
                    || !current
                        .current_worker()
                        .and_then(|a| a.worker.as_ref())
                        .is_some_and(|w| w.runtime_id == runtime)
                {
                    return Err(MergeRequestError::Conflict(
                        "MR Worker changed before source observation".into(),
                    )
                    .into());
                }
                let repo = repository_for_mr(tx, &current).await?;
                let digest = workspace_bootstrap::read_config(tx, ws)
                    .await?
                    .projection_digest;
                let (resolved, output) = observe(repo, digest, selector.clone()).await?;
                mr_write::record_source_group(
                    tx,
                    ws,
                    &current.repository_id,
                    &selector,
                    &resolved,
                    None,
                )
                .await?;
                Ok(output)
            })
        })
        .await
    }

    pub(crate) async fn list_catalog_mrs(
        self: &Arc<Self>,
        ws: &str,
        actor: Option<&RequestActor>,
        source: Option<&VerifiedRuntimeRequestSource>,
        query: server_api::MergeRequestListQuery,
    ) -> Result<(
        Vec<(MergeRequest, RepositoryRecord, Option<String>)>,
        Option<String>,
        String,
    )> {
        let (workspace, actor) = (ws.to_owned(), actor.cloned());
        self.with_mr_authority(ws, source, move |tx, authority| {
            Box::pin(async move {
                let ws = workspace.as_str();
                require_reader(
                    tx,
                    ws,
                    actor.as_ref(),
                    authority.as_ref(),
                    operation(
                        "merge_request.query",
                        PermissionResource::Workspace {
                            workspace_id: ws.into(),
                        },
                    ),
                )
                .await?;
                let worker = authority
                    .as_ref()
                    .map(|authority| authority.worker().clone());
                let limit = query.limit.unwrap_or(50);
                if !(1..=100).contains(&limit) {
                    return Err(MergeRequestError::Validation(
                        "limit must be between 1 and 100".into(),
                    )
                    .into());
                }
                let assigned_worker = if query.assigned_to_self == Some(true) {
                    let worker = worker.ok_or_else(|| {
                        MergeRequestError::Validation(
                            "assigned_to_self requires an authenticated Runtime Worker".into(),
                        )
                    })?;
                    Some(merge_request::WorkerIdentity {
                        runtime_id: worker.runtime_id,
                        worker_id: worker.worker_id,
                    })
                } else {
                    None
                };
                let ticket_id = match query.ticket_ref.as_deref() {
                    Some(reference) => Some(
                        ticket_store::resolve_ticket_id(
                            tx,
                            ws,
                            reference,
                            ticket_store::AmbiguousReference::ReportConflict,
                        )
                        .await?,
                    ),
                    None => None,
                };
                let repository_id = match query.repository_key.as_deref() {
                    Some(key) if !key.contains('\0') => Some(
                        workspace_bootstrap::read_repository(tx, ws, key)
                            .await?
                            .ok_or_else(|| Error::UnknownRepository(key.into()))?
                            .repository_id,
                    ),
                    Some(_) => {
                        return Err(
                            MergeRequestError::Validation("invalid Repository key".into()).into(),
                        );
                    }
                    None => None,
                };
                let state = match query.state.as_deref() {
                    Some("open") => Some(merge_request::MergeRequestStateFilter::Open),
                    Some("merged") => Some(merge_request::MergeRequestStateFilter::Merged),
                    Some("closed") => Some(merge_request::MergeRequestStateFilter::Closed),
                    Some(_) => {
                        return Err(MergeRequestError::Validation(
                            "state must be one of open, merged, or closed".into(),
                        )
                        .into());
                    }
                    None => None,
                };
                let phase = query.phase.map(|p| match p {
                    server_api::MergeRequestPhaseFilter::Implementation => {
                        merge_request::MergeRequestPhase::Implementation
                    }
                    server_api::MergeRequestPhaseFilter::Integration => {
                        merge_request::MergeRequestPhase::Integration
                    }
                    server_api::MergeRequestPhaseFilter::Completed => {
                        merge_request::MergeRequestPhase::Completed
                    }
                    server_api::MergeRequestPhaseFilter::Canceled => {
                        merge_request::MergeRequestPhase::Canceled
                    }
                });
                let page = mr_read::list(
                    tx,
                    ws,
                    &merge_request::MergeRequestListQuery {
                        repository_id,
                        ticket_id,
                        assigned_worker,
                        state,
                        phase,
                        selector_from: query.selector_from,
                        selector_to: query.selector_to,
                        cursor: query.cursor,
                        limit,
                    },
                )
                .await?;
                if let Some(authority) = authority.as_ref().filter(|_| !page.items.is_empty()) {
                    let reads: Vec<_> = page
                        .items
                        .iter()
                        .map(|mr| mr_operation(ws, &mr.merge_request_id, "merge_request.read"))
                        .collect();
                    authority.require(&reads).await?;
                }
                let digest = workspace_bootstrap::read_config(tx, ws)
                    .await?
                    .projection_digest;
                let mut items = Vec::with_capacity(page.items.len());
                for mr in page.items {
                    let repository = repository_for_mr(tx, &mr).await?;
                    let worker = worker_key(tx, &mr).await?;
                    items.push((mr, repository, worker));
                }
                Ok((items, page.next_cursor, digest))
            })
        })
        .await
    }

    pub(crate) async fn show_catalog_mr<F>(
        self: &Arc<Self>,
        ws: &str,
        id: &str,
        actor: Option<&RequestActor>,
        source: Option<&VerifiedRuntimeRequestSource>,
        binding: WorkspaceRuntimeBinding,
        observe: impl Fn(RepositoryRecord, String, String) -> F + Send + Sync + 'static,
    ) -> Result<CatalogMrSnapshot>
    where
        F: Future<Output = TicketSourceObservation> + Send,
    {
        let budget = self.pool().budget;
        let (workspace, mr_id, actor) = (ws.to_owned(), id.to_owned(), actor.cloned());
        self.with_mr_authority(ws, source, move |tx, authority| Box::pin(async move {
                let (ws,id) = (workspace.as_str(), mr_id.as_str());
                require_reader(tx, ws, actor.as_ref(), authority.as_ref(), mr_operation(ws,id,"merge_request.read")).await?;
                let mr = mr_read::get(tx, ws, id).await?;
                let repository = repository_for_mr(tx, &mr).await?;
                let worker_key = worker_key(tx, &mr).await?;
                let mut tickets = Vec::new();
                for id in &mr.ticket_ids {
                    tickets.push(server_api::MergeRequestLinkedTicketResponse {
                        ticket_id: id.clone(),
                        key: resource_key(tx, ws, "ticket", id).await?,
                    });
                }
                let ticket = mr.ticket_ids.first().ok_or_else(|| {
                    MergeRequestError::Conflict("Merge Request has no linked Ticket".into())
                })?;
                let review_request = mr.latest_review_request(None);
                let ticket_digest = if review_request.is_some() || mr
                    .thread
                    .iter()
                    .any(|e| matches!(e, merge_request::MergeRequestThreadEvent::Review(_)))
                {
                    Some(ticket_store::mr_ticket_digest(tx, ws, ticket).await?)
                } else {
                    None
                };
                let config_digest = workspace_bootstrap::read_config(tx, ws)
                    .await?
                    .projection_digest;
                let (review_grant, review_linked_subjects) = if let Some(request) = review_request {
                    let status = tx.query_opt(
                        "SELECT status FROM merge_request_review_grants WHERE workspace_id=$1 AND merge_request_id=$2 AND request_event_id=$3",
                        &[&ws, &id, &request.event_id],
                    ).await.map_err(unavailable)?
                    .map(|row| row.try_get::<_, String>(0)).transpose().map_err(unavailable)?;
                    // Only the state of the known request is projected; neither the token
                    // nor its storage representation is selected.
                    (Some(merge_request::ReviewGrantState::from_stored_status(status.as_deref())),
                     observe_review_links(tx, ws, ticket, id, TicketSourceReads::new(Some(&binding), budget), &observe).await?)
                } else {
                    (None, None)
                };
                Ok(CatalogMrSnapshot {
                    mr,
                    repository,
                    worker_key,
                    tickets,
                    config_digest,
                    ticket_digest,
                    review_grant,
                    review_linked_subjects,
                })
            }))
            .await
    }

    pub(crate) async fn thread_catalog_mr(
        self: &Arc<Self>,
        ws: &str,
        id: &str,
        actor: Option<&RequestActor>,
        source: Option<&VerifiedRuntimeRequestSource>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<merge_request::MergeRequestThreadEvent>> {
        let (workspace, mr_id, actor) = (ws.to_owned(), id.to_owned(), actor.cloned());
        self.with_mr_authority(ws, source, move |tx, authority| {
            Box::pin(async move {
                let (ws, id) = (workspace.as_str(), mr_id.as_str());
                require_reader(
                    tx,
                    ws,
                    actor.as_ref(),
                    authority.as_ref(),
                    mr_operation(ws, id, "merge_request.read"),
                )
                .await?;
                mr_read::thread_page(tx, ws, id, after, limit).await
            })
        })
        .await
    }
}

/// Linked observations supply a snapshot comparison, not authority or a new
/// source write. If any linked observation is missing, freshness is unknown.
async fn observe_review_links<F>(
    tx: &Transaction<'_>,
    ws: &str,
    ticket: &str,
    current_id: &str,
    mut sources: TicketSourceReads<'_>,
    observe: &(impl Fn(RepositoryRecord, String, String) -> F + Sync),
) -> Result<Option<Vec<MergeRequestReviewSubject>>>
where
    F: Future<Output = TicketSourceObservation> + Send,
{
    let rows = tx.query(
        "SELECT merge_request_id FROM merge_request_ticket_relations
         JOIN merge_requests m USING (workspace_id, merge_request_id)
         WHERE workspace_id=$1 AND ticket_id=$2 AND relation_kind='implements' AND merge_request_id<>$3
           AND m.lifecycle::json ->> 'kind' <> 'canceled'
         ORDER BY merge_request_id",
        &[&ws, &ticket, &current_id],
    ).await.map_err(unavailable)?;
    let mut subjects = Vec::with_capacity(rows.len());
    let mut all_known = true;
    for row in rows {
        let id: String = row.try_get(0).map_err(unavailable)?;
        let linked = mr_read::get(tx, ws, &id).await?;
        let subject = if linked.state.is_completed() {
            linked
                .merged_result()
                .ok()
                .map(|result| result.approved_source_ref.clone())
        } else {
            sources
                .read(tx, ws, ticket, &linked, observe)
                .await?
                .and_then(|observation| observation.ok())
        };
        if let Some(subject_ref) = subject {
            subjects.push(MergeRequestReviewSubject {
                merge_request_id: id,
                subject_ref,
            });
        } else {
            all_known = false;
        }
    }
    sources.flush(tx, ws).await?;
    Ok(all_known.then_some(subjects))
}
