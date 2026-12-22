//! Product review sequencing. A signed Runtime can attest its trusted child;
//! the resulting private grant, not a general Worker token, admits a verdict.
use std::{future::Future, sync::Arc};

use server_api::authorization::{OperationAuthorizationRequest, PermissionResource};

use chrono::Utc;
use merge_request::{
    CurrentReviewSnapshot, MergeRequest, MergeRequestAuth, MergeRequestError,
    MergeRequestReviewSubject, RegisterReviewerChildSession, RequestMergeRequestReview,
    RequestedMergeRequestReview, ReviewAttemptStatus, ReviewGrantState, ReviewRevokedEvent,
    ReviewSnapshotState, ReviewVerdictState, RevokeMergeRequestReview, SubmitMergeRequestReview,
};
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    catalog::PostgresCatalog,
    managed_workdirs, mr, mr_read, mr_review,
    mr_source::{ConfirmedCheckoutRejection, PublishedSourceCheck, SourceCheckout, SourceWorkdirs},
    mr_write, ticket_store, unavailable, workdir, worker_lifecycle, workspace_bootstrap,
};
use crate::{
    Error, Result,
    store::{RepositoryRecord, WorkdirRegistrySource},
    worker_source::VerifiedRuntimeRequestSource,
};

fn not_ready(message: &str) -> Error {
    MergeRequestError::NotReady(message.into()).into()
}

fn reject_attempt(status: ReviewAttemptStatus) -> Error {
    MergeRequestError::ReviewAttemptRejected(Box::new(status)).into()
}

fn worker_of(mr: &MergeRequest) -> Result<RuntimeWorkerRef> {
    let worker = mr
        .current_worker()
        .and_then(|owner| owner.worker.as_ref())
        .ok_or_else(|| not_ready("MR has no current Worker; assign explicitly"))?;
    Ok(RuntimeWorkerRef::new(&worker.runtime_id, &worker.worker_id))
}

fn owner_auth(mr: &MergeRequest, worker: RuntimeWorkerRef) -> Result<MergeRequestAuth> {
    let auth = MergeRequestAuth {
        workspace_id: mr.workspace_id.clone(),
        repository_id: mr.repository_id.clone(),
        runtime_id: worker.runtime_id,
        worker_id: worker.worker_id,
        assignment_id: mr
            .current_worker()
            .ok_or_else(|| not_ready("MR has no current Worker"))?
            .operation_id
            .clone(),
    };
    mr.require_worker_owner(&auth)?;
    Ok(auth)
}

fn primary_ticket(mr: &MergeRequest) -> Result<&str> {
    mr.ticket_ids
        .first()
        .map(String::as_str)
        .ok_or_else(|| not_ready("Merge Request has no linked Ticket"))
}

/// Caller has fenced the Ticket and linked MR source groups. Formal handoff
/// checks the addressed checkout before visiting any linked subjects, as in
/// the legacy path. Bearer submission does not require a Coder checkout.
async fn current_review_snapshot<F>(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    ticket: &str,
    records: &[MergeRequest],
    workdirs: Option<SourceWorkdirs>,
    observe: &impl Fn(RepositoryRecord, String, RuntimeWorkerRef, String, Option<SourceWorkdirs>) -> F,
) -> Result<SourceCheckout<CurrentReviewSnapshot>>
where
    F: Future<Output = Result<PublishedSourceCheck>> + Send,
{
    let digest = workspace_bootstrap::read_config(tx, ws)
        .await?
        .projection_digest;
    let mut addressed_subject = None;
    if let Some(workdirs) = workdirs {
        let addressed = records
            .iter()
            .find(|mr| mr.merge_request_id == id && mr.state.is_open())
            .ok_or_else(|| {
                not_ready("Review Workdir does not match an open addressed Merge Request")
            })?;
        match read_review_subject(tx, ws, addressed, &digest, Some(workdirs), observe).await? {
            Ok(subject) => addressed_subject = Some(subject),
            Err(rejection) => return Ok(Err(rejection)),
        }
    }
    let mut subjects = Vec::with_capacity(records.len());
    for linked in records {
        let subject_ref =
            if let Some(subject) = addressed_subject.take_if(|_| linked.merge_request_id == id) {
                subject
            } else {
                read_review_subject(tx, ws, linked, &digest, None, observe)
                    .await?
                    .map_err(ConfirmedCheckoutRejection::into_error)?
            };
        subjects.push(MergeRequestReviewSubject {
            merge_request_id: linked.merge_request_id.clone(),
            subject_ref,
        });
    }
    let subject_ref = subjects
        .iter()
        .find(|r| r.merge_request_id == id)
        .ok_or_else(|| not_ready("Review Ticket does not match the addressed Merge Request"))?
        .subject_ref
        .clone();
    Ok(Ok(CurrentReviewSnapshot {
        subject_ref,
        ticket_content_digest: ticket_store::mr_ticket_digest(tx, ws, ticket).await?,
        ticket_merge_request_subjects: subjects,
    }))
}

async fn read_review_subject<F>(
    tx: &Transaction<'_>,
    ws: &str,
    request: &MergeRequest,
    digest: &str,
    workdirs: Option<SourceWorkdirs>,
    observe: &impl Fn(RepositoryRecord, String, RuntimeWorkerRef, String, Option<SourceWorkdirs>) -> F,
) -> Result<SourceCheckout<String>>
where
    F: Future<Output = Result<PublishedSourceCheck>> + Send,
{
    if request.state.is_completed() {
        return Ok(Ok(request
            .merged_result()
            .map_err(|e| not_ready(&e.to_string()))?
            .approved_source_ref
            .clone()));
    }
    let selector = request
        .selector_from
        .as_deref()
        .ok_or_else(|| not_ready("linked MR source requires repair"))?;
    let repository = mr::repository_for_mr(tx, request).await?;
    let evidence = observe(
        repository,
        digest.to_owned(),
        worker_of(request)?,
        selector.to_owned(),
        workdirs,
    )
    .await?;
    if request.state.is_open() {
        evidence
            .record_in_group(tx, ws, &request.repository_id, selector)
            .await
    } else {
        Ok(evidence.checkout.map(|()| evidence.subject_ref))
    }
}

pub(super) async fn fence_linked_mrs(
    tx: &Transaction<'_>,
    ws: &str,
    ticket: &str,
) -> Result<Vec<MergeRequest>> {
    mr_write::lock_open_ticket(tx, ws, ticket).await?;
    // The Ticket lock fences OPEN from adding another linked MR while we
    // choose the groups. Lock the union in one canonical MR row order, not
    // a linked row followed by arbitrary siblings on another Ticket.
    let groups = tx
        .query(
            "SELECT DISTINCT m.repository_id, m.selector_from FROM merge_requests m
         JOIN merge_request_ticket_relations r USING(workspace_id, merge_request_id)
         WHERE r.workspace_id=$1 AND r.ticket_id=$2 AND r.relation_kind='implements'
           AND m.selector_from IS NOT NULL
           AND m.lifecycle::json ->> 'kind' IN ('implementation','integration')",
            &[&ws, &ticket],
        )
        .await
        .map_err(unavailable)?;
    let mut repos = Vec::with_capacity(groups.len());
    let mut selectors = Vec::with_capacity(groups.len());
    for group in groups {
        repos.push(group.try_get::<_, String>(0).map_err(unavailable)?);
        selectors.push(group.try_get::<_, String>(1).map_err(unavailable)?);
    }
    mr_write::lock_source_groups(tx, ws, &repos, &selectors).await?;
    let rows = tx.query(
        "WITH linked AS (
             SELECT merge_request_id FROM merge_request_ticket_relations
             WHERE workspace_id=$1 AND ticket_id=$2 AND relation_kind='implements'
         ), sibling_group AS (
             SELECT * FROM unnest($3::text[], $4::text[]) AS s(repo, selector)
         )
         SELECT m.merge_request_id, m.merge_request_id IN (SELECT * FROM linked) AS is_linked
         FROM merge_requests m
         WHERE m.workspace_id=$1 AND (m.merge_request_id IN (SELECT * FROM linked)
           OR (m.lifecycle::json ->> 'kind' IN ('implementation','integration') AND EXISTS (
               SELECT 1 FROM sibling_group g WHERE g.repo=m.repository_id AND g.selector=m.selector_from
           )))
         ORDER BY m.merge_request_id FOR NO KEY UPDATE OF m",
        &[&ws, &ticket, &repos, &selectors],
    ).await.map_err(unavailable)?;
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let id: String = row.try_get(0).map_err(unavailable)?;
        if row.try_get::<_, bool>(1).map_err(unavailable)? {
            let record = mr_read::get(tx, ws, &id).await?;
            if let Some(selector) = record.selector_from.as_deref() {
                if record.state.is_open()
                    && !repos
                        .iter()
                        .zip(&selectors)
                        .any(|(repo, fenced)| repo == &record.repository_id && fenced == selector)
                {
                    return Err(not_ready(
                        "linked MR source group changed before observation",
                    ));
                }
            }
            records.push(record);
        }
    }
    Ok(records)
}

pub(super) async fn review_workdirs(
    tx: &Transaction<'_>,
    ws: &str,
    worker: &RuntimeWorkerRef,
) -> Result<SourceWorkdirs> {
    let links =
        managed_workdirs::require_managed_workdir_admission_for_worker(tx, ws, worker, &[]).await?;
    let mut workdirs = Vec::with_capacity(links.len());
    for link in links {
        let row = workdir::load_registry(tx, ws, &link.workdir_id)
            .await?
            .ok_or_else(mr::denied)?;
        workdirs.push((link, row));
    }
    Ok(workdirs)
}

impl PostgresCatalog {
    pub(crate) async fn register_catalog_reviewer_child(
        self: &Arc<Self>,
        ws: &str,
        source: &VerifiedRuntimeRequestSource,
        input: server_api::RegisterReviewerChildSessionRequest,
    ) -> Result<()> {
        let workspace = ws.to_owned();
        let ws = workspace.clone();
        self.with_mr_authority(&workspace, Some(source), move |tx, authority| {
            Box::pin(async move {
                let ws = ws.as_str();
                let authority = authority.ok_or_else(mr::denied)?;
                authority.require_current_origin().await?;
                let worker = authority.worker().clone();
                mr_review::register_reviewer_child_session(
                    tx,
                    RegisterReviewerChildSession {
                        workspace_id: ws.into(),
                        parent_runtime_id: worker.runtime_id,
                        parent_worker_id: worker.worker_id,
                        child_session_id: input.child_session_id,
                        reviewer_profile: "builtin:reviewer".into(),
                        now: Utc::now(),
                    },
                )
                .await
            })
        })
        .await
    }

    pub(crate) async fn request_catalog_mr_review<F>(
        self: &Arc<Self>,
        ws: &str,
        id: &str,
        source: &VerifiedRuntimeRequestSource,
        input: server_api::RegisterMergeRequestReviewCapabilityRequest,
        observe: impl Fn(
            RepositoryRecord,
            String,
            RuntimeWorkerRef,
            String,
            Option<SourceWorkdirs>,
        ) -> F
        + Send
        + Sync
        + 'static,
    ) -> Result<RequestedMergeRequestReview>
    where
        F: Future<Output = Result<PublishedSourceCheck>> + Send,
    {
        let workspace = ws.to_owned();
        let ws = workspace.clone();
        let id = id.to_owned();
        self.with_mr_authority(&workspace, Some(source), move |tx, authority| Box::pin(async move {
                let ws = ws.as_str();
                let id = id.as_str();
                let authority = authority.ok_or_else(mr::denied)?;
                authority.require_current_origin().await?;
                let worker = authority.worker().clone();
                worker_lifecycle::lock_worker_authority(tx, ws, &worker.worker_id).await?;
                let preliminary = mr_read::get(tx, ws, id).await?;
                let ticket = primary_ticket(&preliminary)?;
                let reference = ticket_store::resolve_ticket_id(
                    tx,
                    ws,
                    &input.ticket_id,
                    ticket_store::AmbiguousReference::ReportConflict,
                )
                .await?;
                if reference != ticket {
                    return Err(not_ready(
                        "Reviewer handoff Ticket does not match the addressed Merge Request",
                    ));
                }
                owner_auth(&preliminary, worker.clone())?;
                let links = if preliminary.state.is_open() {
                    let links = review_workdirs(tx, ws, &worker).await?;
                    for (link, record) in &links {
                        if matches!(&record.source, WorkdirRegistrySource::Repository { runtime_id, repository_id }
                        if runtime_id == &worker.runtime_id && repository_id == &preliminary.repository_id)
                            && record.materialization_status == "present"
                        {
                            authority.require(&[OperationAuthorizationRequest {
                                operation: "filesystem.read".into(),
                                resource: PermissionResource::Workdir {
                                    working_directory_id: link.workdir_id.clone(),
                                    path: ".".into(),
                                    recursive: true,
                                },
                            }]).await?;
                        }
                    }
                    Some(links)
                } else {
                    None
                };
                mr_write::lock_open_ticket(tx, ws, ticket).await?;
                // Pin the addressed Repository before the source-group locks,
                // as OPEN does, through the evidence-only or review commit.
                if links.is_some() && tx.query_opt(
                    "SELECT 1 FROM repositories WHERE workspace_id=$1 AND repository_id=$2 FOR SHARE",
                    &[&ws, &preliminary.repository_id],
                ).await.map_err(unavailable)?.is_none() {
                    return Err(not_ready("Review Repository changed before observation"));
                }
                let records = fence_linked_mrs(tx, ws, ticket).await?;
                let current = records
                    .iter()
                    .find(|mr| mr.merge_request_id == id)
                    .ok_or(MergeRequestError::NotFound)?;
                if current.state.is_canceled()
                    || current.state.is_open() != preliminary.state.is_open()
                    || current.repository_id != preliminary.repository_id
                {
                    return Err(not_ready("Merge Request changed before review request"));
                }
                let auth = owner_auth(current, worker)?;
                let snapshot = match current_review_snapshot(tx, ws, id, ticket, &records, links, &observe).await? {
                    Ok(snapshot) => snapshot,
                    // Keep the verified source observations, but never admit a
                    // handoff or consume the registered child on a refusal.
                    Err(rejection) => {
                        // The provider and checkout are proven, but an unbound
                        // child is still not a valid handoff actor. The read
                        // neither consumes the child nor issues a grant.
                        mr_review::require_active_reviewer_child(tx, ws, &auth, &input.child_session_id).await?;
                        return Ok(Err(rejection));
                    }
                };
                mr_review::request_review(
                    tx,
                    RequestMergeRequestReview {
                        merge_request_id: id.into(),
                        ticket_id: ticket.into(),
                        ticket_content_digest: snapshot.ticket_content_digest,
                        ticket_merge_request_subjects: snapshot.ticket_merge_request_subjects,
                        subject_ref: snapshot.subject_ref,
                        child_session_id: input.child_session_id,
                        capability_token: input.capability_token,
                        auth,
                        now: Utc::now(),
                    },
                )
                .await
                .map(Ok)
            }))
            .await?
            .map_err(ConfirmedCheckoutRejection::into_error)
    }

    pub(crate) async fn submit_catalog_mr_review<F>(
        &self,
        ws: &str,
        id: &str,
        input: server_api::SubmitMergeRequestReviewRequest,
        observe: impl Fn(
            RepositoryRecord,
            String,
            RuntimeWorkerRef,
            String,
            Option<SourceWorkdirs>,
        ) -> F
        + Send
        + Sync,
    ) -> Result<merge_request::ReviewEvent>
    where
        F: Future<Output = Result<PublishedSourceCheck>> + Send,
    {
        let outcome = self
            .pool()
            .transact(async |tx| {
                let capability = &input.capability_token;
                if let Some(status) =
                    mr_review::review_capability_status(tx, ws, id, capability, None).await?
                {
                    if status.grant != ReviewGrantState::Issued
                        || status.verdict != ReviewVerdictState::NotSaved
                    {
                        return Err(reject_attempt(status));
                    }
                }
                let admission =
                    mr_review::authorize_review_submission(tx, ws, id, capability).await?;
                let ticket = &admission.ticket_id;
                let records = fence_linked_mrs(tx, ws, ticket).await?;
                let status = mr_review::review_capability_status(tx, ws, id, capability, None)
                    .await?
                    .ok_or_else(mr::denied)?;
                if status.grant != ReviewGrantState::Issued
                    || status.verdict != ReviewVerdictState::NotSaved
                {
                    return Err(reject_attempt(status));
                }
                mr_review::authorize_review_submission(tx, ws, id, capability).await?;
                let snapshot =
                    current_review_snapshot(tx, ws, id, ticket, &records, None, &observe)
                        .await?
                        .map_err(ConfirmedCheckoutRejection::into_error)?;
                if let Some(status) =
                    mr_review::review_capability_status(tx, ws, id, capability, Some(&snapshot))
                        .await?
                {
                    if status.snapshot == ReviewSnapshotState::Changed
                        && status.subject_ref == snapshot.subject_ref
                    {
                        // No verdict or grant change is admitted. Commit the verified
                        // linked source observations (and notification sources) before
                        // returning the rejection. Storage failures still abort normally.
                        return Ok(Err(status));
                    }
                }
                mr_review::submit_review(
                    tx,
                    ws,
                    SubmitMergeRequestReview {
                        merge_request_id: id.into(),
                        ticket_id: admission.ticket_id,
                        current_subject_ref: snapshot.subject_ref,
                        capability_token: input.capability_token,
                        decision: crate::server::internal_review_decision(input.decision),
                        body: input.body,
                        findings: input
                            .findings
                            .into_iter()
                            .map(crate::server::internal_review_finding)
                            .collect(),
                        now: Utc::now(),
                    },
                )
                .await
                .map(Ok)
            })
            .await?;
        match outcome.map_err(reject_attempt)? {
            mr_review::SubmitReviewOutcome::Saved(event) => Ok(event),
            mr_review::SubmitReviewOutcome::Cancelled(status) => Err(reject_attempt(status)),
        }
    }

    pub(crate) async fn revoke_catalog_mr_review(
        self: &Arc<Self>,
        ws: &str,
        id: &str,
        source: &VerifiedRuntimeRequestSource,
        input: server_api::RevokeMergeRequestReviewRequest,
    ) -> Result<ReviewRevokedEvent> {
        let workspace = ws.to_owned();
        let ws = workspace.clone();
        let id = id.to_owned();
        self.with_mr_authority(&workspace, Some(source), move |tx, authority| {
            Box::pin(async move {
                let ws = ws.as_str();
                let id = id.as_str();
                let authority = authority.ok_or_else(mr::denied)?;
                authority.require_current_origin().await?;
                let worker = authority.worker().clone();
                mr_write::lock_mr(tx, ws, id).await?;
                let mr = mr_read::get(tx, ws, id).await?;
                mr_review::revoke_review(
                    tx,
                    RevokeMergeRequestReview {
                        merge_request_id: id.into(),
                        ticket_id: primary_ticket(&mr)?.into(),
                        review_event_id: input.review_event_id,
                        reason: input.reason,
                        auth: owner_auth(&mr, worker)?,
                        now: Utc::now(),
                    },
                )
                .await
            })
        })
        .await
    }
}
