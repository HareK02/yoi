//! Product MR admission and persistence share the same catalog transaction.
//! Runtime reads provide evidence; they never confer a catalog grant.
use chrono::Utc;
use merge_request::{MergeRequest, MergeRequestAuth, MergeRequestError, OpenMergeRequest};
use server_api::{OpenMergeRequestRequest, RequestActor};
use tokio_postgres::Transaction;
use uuid::Uuid;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    catalog::PostgresCatalog, managed_workdirs, mr_read, mr_write, ticket_store, unavailable,
    workdir, worker_ticket, workspace_bootstrap,
};
use crate::{
    Error, Result,
    store::{
        RepositoryRecord, WorkdirRegistryRecord, WorkdirRegistrySource, WorkerWorkdirLinkRecord,
    },
    worker_source::VerifiedRuntimeRequestSource,
};

fn denied() -> Error {
    Error::WorkspacePermissionDenied("Current MR operation grant required".into())
}

async fn require_worker(
    tx: &Transaction<'_>,
    ws: &str,
    source: &VerifiedRuntimeRequestSource,
    operations: &[&str],
) -> Result<RuntimeWorkerRef> {
    let worker = source.worker_id.as_deref().ok_or_else(denied)?;
    let grant = worker_ticket::current_account_grant(
        tx,
        ws,
        &source.runtime_id,
        worker,
        &source.authentication_binding_id,
        true,
    )
    .await?;
    let config = workspace_bootstrap::read_config(tx, ws).await?;
    if !crate::server::account_grant_allows_operations(ws, config, &grant, operations)? {
        return Err(denied());
    }
    Ok(RuntimeWorkerRef::new(&source.runtime_id, worker))
}

async fn require_reader(
    tx: &Transaction<'_>,
    ws: &str,
    actor: Option<&RequestActor>,
    source: Option<&VerifiedRuntimeRequestSource>,
    operations: &[&str],
) -> Result<Option<RuntimeWorkerRef>> {
    match (actor, source) {
        (None, Some(source)) => Ok(Some(require_worker(tx, ws, source, operations).await?)),
        (Some(actor), None) => {
            ticket_store::require_workspace_access(tx, ws, actor).await?;
            Ok(None)
        }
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
}

async fn repository_for_mr(tx: &Transaction<'_>, mr: &MergeRequest) -> Result<RepositoryRecord> {
    let key = repo_key(tx, &mr.workspace_id, &mr.repository_id).await?;
    workspace_bootstrap::read_repository(tx, &mr.workspace_id, &key)
        .await?
        .filter(|r| r.repository_id == mr.repository_id)
        .ok_or(Error::UnknownRepository(key))
}

impl PostgresCatalog {
    /// No unnumbered DDL executes on startup. This is a read-only availability
    /// check during the independent MR/numbered Ticket migration combination.
    pub(crate) async fn mr_storage_available(&self) -> Result<bool> {
        self.pool().transact(async |tx| {
            tx.query_one("SELECT to_regclass('yoi_catalog.merge_request_source_observations') IS NOT NULL AND to_regclass('yoi_catalog.merge_request_review_grants') IS NOT NULL", &[]).await.map_err(unavailable)?.try_get(0).map_err(unavailable)
        }).await
    }

    pub(crate) async fn open_catalog_mr(
        &self,
        ws: &str,
        reference: &str,
        source: &VerifiedRuntimeRequestSource,
        request: OpenMergeRequestRequest,
        observe: impl AsyncFnOnce(
            RepositoryRecord,
            String,
            RuntimeWorkerRef,
            Vec<(WorkerWorkdirLinkRecord, WorkdirRegistryRecord)>,
        ) -> Result<String>
        + Send,
    ) -> Result<(MergeRequest, String)> {
        self.pool().transact(async move |tx| {
            let worker_id = source.worker_id.as_deref().ok_or_else(denied)?;
            // Match managed attachment writers' Worker -> Workdir lock order.
            super::worker_lifecycle::lock_worker_authority(tx, ws, worker_id).await?;
            let worker = require_worker(tx, ws, source, &["merge_request.open", "filesystem.read"]).await?;
            let links = managed_workdirs::require_managed_workdir_admission_for_worker(tx, ws, &worker, &[]).await?;
            let ticket = ticket_store::resolve_ticket_id(tx, ws, reference, ticket_store::AmbiguousReference::ReportConflict).await?;
            // Serializes duplicate OPEN and changes to the target requirements.
            mr_write::lock_open_ticket(tx, ws, &ticket).await?;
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
                    && row.materialization_status == "present"
                    && link.capabilities.intersection(::workdir::WorkdirSessionCapabilities::READ_ONLY) != ::workdir::WorkdirSessionCapabilities::READ_ONLY {
                    return Err(denied());
                }
                workdirs.push((link, row));
            }
            let id = repo.repository_id.clone();
            let digest = workspace_bootstrap::read_config(tx, ws).await?.projection_digest;
            let observed = observe(repo, digest, worker.clone(), workdirs).await?;
            let result = mr_write::open(tx, OpenMergeRequest {
                merge_request_id: Uuid::now_v7().to_string(), ticket_id: ticket, repository_id: id.clone(),
                selector_from: request.selector_from, selector_to: request.selector_to, summary: request.summary,
                auth: MergeRequestAuth { workspace_id: ws.into(), repository_id: id, runtime_id: worker.runtime_id, worker_id: worker.worker_id, assignment_id: String::new() }, now: Utc::now(),
            }, &observed).await?;
            Ok((result, key))
        }).await
    }

    pub(crate) async fn comment_catalog_mr(
        &self,
        ws: &str,
        id: &str,
        source: &VerifiedRuntimeRequestSource,
        request: server_api::CommentMergeRequestRequest,
    ) -> Result<merge_request::CommentEvent> {
        self.pool()
            .transact(async |tx| {
                let worker = require_worker(tx, ws, source, &["merge_request.comment"]).await?;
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
            .await
    }

    pub(crate) async fn assign_catalog_mr(
        &self,
        ws: &str,
        id: &str,
        source: &VerifiedRuntimeRequestSource,
        request: server_api::SetMergeRequestWorkerRequest,
        check_target: impl AsyncFnOnce(RuntimeWorkerRef) -> Result<()> + Send,
    ) -> Result<merge_request::WorkerAssignedEvent> {
        self.pool()
            .transact(async move |tx| {
                let worker = require_worker(tx, ws, source, &["merge_request.assign"]).await?;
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
            .await
    }

    /// The SQL lock precedes the provider read so a delayed response from a
    /// competing reader cannot append an older source after a newer one.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn capture_catalog_mr_source<T>(
        &self,
        expected: &MergeRequest,
        actor: Option<&RequestActor>,
        source: Option<&VerifiedRuntimeRequestSource>,
        runtime: &str,
        binding: &str,
        observe: impl AsyncFnOnce(RepositoryRecord, String, String) -> Result<(String, T)> + Send,
    ) -> Result<T> {
        let ws = &expected.workspace_id;
        let id = &expected.merge_request_id;
        self.pool()
            .transact(async move |tx| {
                require_reader(tx, ws, actor, source, &["merge_request.read"]).await?;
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
                let rows = tx
                    .query(
                        "SELECT merge_request_id FROM merge_requests
                 WHERE workspace_id=$1 AND repository_id=$2 AND selector_from=$3
                   AND lifecycle::json ->> 'kind' IN ('implementation','integration')
                 ORDER BY merge_request_id FOR NO KEY UPDATE",
                        &[ws, &expected.repository_id, &selector],
                    )
                    .await
                    .map_err(unavailable)?;
                let mut records = Vec::with_capacity(rows.len());
                for row in rows {
                    let other_id: String = row.try_get(0).map_err(unavailable)?;
                    records.push(mr_read::get(tx, ws, &other_id).await?);
                }
                let current = records
                    .iter()
                    .find(|mr| &mr.merge_request_id == id)
                    .ok_or_else(|| {
                        MergeRequestError::Conflict(
                            "MR is no longer open for source observation".into(),
                        )
                    })?;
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
                let repo = repository_for_mr(tx, current).await?;
                let digest = workspace_bootstrap::read_config(tx, ws)
                    .await?
                    .projection_digest;
                let (resolved, output) = observe(repo, digest, selector).await?;
                for mr in records {
                    mr_write::record_source(tx, &mr, &resolved).await?;
                }
                Ok(output)
            })
            .await
    }

    pub(crate) async fn list_catalog_mrs(
        &self,
        ws: &str,
        actor: Option<&RequestActor>,
        source: Option<&VerifiedRuntimeRequestSource>,
        query: server_api::MergeRequestListQuery,
    ) -> Result<(
        Vec<(MergeRequest, RepositoryRecord, Option<String>)>,
        Option<String>,
        String,
    )> {
        self.pool()
            .transact(async move |tx| {
                // Account-root grants carry no resource scope. Require both keys in
                // the effect transaction before returning any requested MR rows.
                let worker =
                    require_reader(tx, ws, actor, source, &["merge_request.query"]).await?;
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
                if let Some(source) = source.filter(|_| !page.items.is_empty()) {
                    require_worker(tx, ws, source, &["merge_request.read"]).await?;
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
            .await
    }

    pub(crate) async fn show_catalog_mr(
        &self,
        ws: &str,
        id: &str,
        actor: Option<&RequestActor>,
        source: Option<&VerifiedRuntimeRequestSource>,
    ) -> Result<CatalogMrSnapshot> {
        self.pool()
            .transact(async |tx| {
                require_reader(tx, ws, actor, source, &["merge_request.read"]).await?;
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
                let ticket_digest = if mr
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
                Ok(CatalogMrSnapshot {
                    mr,
                    repository,
                    worker_key,
                    tickets,
                    config_digest,
                    ticket_digest,
                })
            })
            .await
    }

    pub(crate) async fn thread_catalog_mr(
        &self,
        ws: &str,
        id: &str,
        actor: Option<&RequestActor>,
        source: Option<&VerifiedRuntimeRequestSource>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Vec<merge_request::MergeRequestThreadEvent>> {
        self.pool()
            .transact(async |tx| {
                require_reader(tx, ws, actor, source, &["merge_request.read"]).await?;
                mr_read::thread_page(tx, ws, id, after, limit).await
            })
            .await
    }
}
