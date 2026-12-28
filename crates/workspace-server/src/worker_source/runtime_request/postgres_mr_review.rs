//! Retained formal review in caller-owned READ COMMITTED transactions. These
//! helpers do not authenticate callers, mint capabilities, observe Git, or
//! authorize publication. Bearer inputs are raw; only their existing Host
//! `token_hash` representation enters the retained grant table. Lock the
//! canonical Ticket before the MR, and take multiple MR locks in ID order.
//! Callers must take those locks *before* reading
//! mutable admission preimages or collecting provider evidence that will be
//! supplied to a write. Roll back on `Err`; a source-move cancellation is a
//! successful storage outcome and must commit before the Host reports rejection.

use chrono::{DateTime, Utc};
use merge_request::{
    CurrentReviewSnapshot, MergeRequest, MergeRequestAuth, MergeRequestError, MergeRequestState,
    MergeRequestThreadEvent, RegisterReviewerChildSession, RequestMergeRequestReview,
    RequestedMergeRequestReview, ReviewAttemptStatus, ReviewDecision, ReviewEvent,
    ReviewGrantState, ReviewRequestStage, ReviewRevokedEvent, ReviewSubmissionAuthorization,
    ReviewSubmissionEvent, ReviewVerdictState, RevokeMergeRequestReview, SubmitMergeRequestReview,
    WorkerIdentity,
};
use serde::Serialize;
use tokio_postgres::Transaction;
use uuid::Uuid;

use super::{mr_read, mr_write, ticket_store, unavailable};
use crate::{Error, Result, auth::token_hash};

const REVIEWER_PROFILE: &str = "builtin:reviewer";

/// Caller admits the authenticated parent Worker and verifies the trusted launch
/// attestation for exactly this Workspace, parent, child session and effective
/// builtin Reviewer profile. Client-supplied identity/profile is not evidence.
/// Registration is insert-only: it never reactivates an existing attestation.
pub(super) async fn register_reviewer_child_session(
    tx: &Transaction<'_>,
    i: RegisterReviewerChildSession,
) -> Result<()> {
    if i.reviewer_profile != REVIEWER_PROFILE {
        return Err(MergeRequestError::Unauthorized("reviewer profile mismatch".into()).into());
    }
    tx.execute(
        "INSERT INTO merge_request_reviewer_child_sessions
             (workspace_id,child_session_id,parent_runtime_id,parent_worker_id,
              reviewer_profile,registered_at,status)
         VALUES ($1,$2,$3,$4,$5,$6,'active')",
        &[
            &i.workspace_id,
            &i.child_session_id,
            &i.parent_runtime_id,
            &i.parent_worker_id,
            &i.reviewer_profile,
            &i.now.to_rfc3339(),
        ],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

/// Caller admits the current review-request operation, Repository scope and
/// trusted launch for the authenticated owner. Supply canonical Ticket/MR IDs,
/// an exact owner operation, a trusted private grant credential, and source
/// and linked-subject evidence from the configured provider (or retained
/// completion for completed MRs). The Ticket row and relevant MR rows must
/// already fence that preimage, including selector/owner checks and required
/// Workdir evidence. IDs alone do not attest the linked subject values.
/// The storage rechecks Ticket digest, link, ownership, reviewability and
/// linked IDs, then atomically records the event, grant and child consumption.
pub(super) async fn require_active_reviewer_child(
    tx: &Transaction<'_>,
    ws: &str,
    auth: &MergeRequestAuth,
    child_session_id: &str,
) -> Result<()> {
    // An attestation may be tried against different MRs/Tickets concurrently.
    // The MR lock cannot protect that race; lock the active child row as well.
    let child = tx
        .query_opt(
            "SELECT reviewer_profile FROM merge_request_reviewer_child_sessions
             WHERE workspace_id=$1 AND child_session_id=$2 AND parent_runtime_id=$3
               AND parent_worker_id=$4 AND status='active' FOR UPDATE",
            &[&ws, &child_session_id, &auth.runtime_id, &auth.worker_id],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| {
            MergeRequestError::Unauthorized("reviewer child attestation missing".into())
        })?;
    if child.try_get::<_, &str>(0).map_err(unavailable)? != REVIEWER_PROFILE {
        return Err(MergeRequestError::Unauthorized("reviewer profile mismatch".into()).into());
    }
    Ok(())
}

#[cfg(test)]
pub(super) async fn request_review(
    tx: &Transaction<'_>,
    i: RequestMergeRequestReview,
) -> Result<RequestedMergeRequestReview> {
    try_request_review(tx, i).await?
}

/// The outer result must propagate unavailable evidence, authority or storage.
/// Only pure pre-write validation can keep already-confirmed observations.
pub(super) async fn try_request_review(
    tx: &Transaction<'_>,
    mut i: RequestMergeRequestReview,
) -> Result<Result<RequestedMergeRequestReview>> {
    let workspace_id = i.auth.workspace_id.clone();
    let merge_request_id = i.merge_request_id.clone();
    let (ws, id) = (workspace_id.as_str(), merge_request_id.as_str());
    mr_write::lock_open_ticket(tx, ws, &i.ticket_id)
        .await
        .map_err(|error| match error {
            Error::Ticket(ticket::TicketError::NotFound(_)) => MergeRequestError::NotFound.into(),
            error => error,
        })?;
    mr_write::lock_mr(tx, ws, id).await?;
    let digest = ticket_store::mr_ticket_digest(tx, ws, &i.ticket_id).await?;
    i.validate_ticket_digest(Some(&digest))?;
    let mr = mr_read::get(tx, ws, id).await?;
    require_linked_owner(&mr, &i.ticket_id, &i.auth)?;
    i.require_reviewable(&mr, ReviewRequestStage::InTransaction)?;
    require_active_reviewer_child(tx, ws, &i.auth, &i.child_session_id).await?;
    if let Err(rejection) = i.validate() {
        return Ok(Err(rejection.into()));
    }
    i.validate_linked_ids(&linked_ids(tx, ws, &i.ticket_id).await?)?;
    let event = i.event(
        Uuid::now_v7().to_string(),
        mr_write::next_sequence(tx, ws, id).await?,
        WorkerIdentity {
            runtime_id: i.auth.runtime_id.clone(),
            worker_id: i.child_session_id.clone(),
        },
    );
    append_event(tx, &mr, FormalEvent::Requested(&event)).await?;
    tx.execute(
        "INSERT INTO merge_request_review_grants
             (workspace_id,merge_request_id,request_event_id,subject_ref,reviewer_runtime_id,
              reviewer_worker_id,capability_token,issued_at,status)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'issued')",
        &[
            &ws,
            &id,
            &event.event_id,
            &event.subject_ref,
            &event.reviewer.runtime_id,
            &event.reviewer.worker_id,
            &token_hash(&i.capability_token),
            &i.now.to_rfc3339(),
        ],
    )
    .await
    .map_err(unavailable)?;
    let changed = tx
        .execute(
            "UPDATE merge_request_reviewer_child_sessions SET status='consumed'
             WHERE workspace_id=$1 AND child_session_id=$2 AND status='active'",
            &[&ws, &i.child_session_id],
        )
        .await
        .map_err(unavailable)?;
    require_one(changed)?;
    Ok(Ok(RequestedMergeRequestReview {
        request_event: event,
    }))
}

/// Read-only bearer routing preflight for the addressed Workspace/MR. Caller
/// supplies the raw private credential and a canonical route; unbound,
/// inactive and canceled cases are indistinguishable.
/// This is not a submit receipt or a lock on the returned Ticket/source. Take
/// Ticket then MR locks and recheck scope, the actual request and current provider
/// evidence in the effect transaction before admitting a submit.
pub(super) async fn authorize_review_submission(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    capability_token: &str,
) -> Result<ReviewSubmissionAuthorization> {
    if [ws, id].iter().any(|value| value.contains('\0')) {
        return Err(invalid_grant().into());
    }
    let capability_hash = token_hash(capability_token);
    let row = tx
        .query_opt(
            "SELECT rel.ticket_id,g.subject_ref
             FROM merge_request_review_grants g
             JOIN merge_request_ticket_relations rel USING (workspace_id,merge_request_id)
             JOIN merge_requests mr USING (workspace_id,merge_request_id)
             WHERE g.workspace_id=$1 AND g.merge_request_id=$2 AND g.capability_token=$3
               AND g.status='issued' AND rel.relation_kind='implements'
               AND mr.lifecycle::json ->> 'kind' IN ('implementation','integration','completed')
             ORDER BY rel.ticket_id LIMIT 1",
            &[&ws, &id, &capability_hash],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(invalid_grant)?;
    Ok(ReviewSubmissionAuthorization {
        workspace_id: ws.into(),
        merge_request_id: id.into(),
        ticket_id: row.try_get(0).map_err(unavailable)?,
        subject_ref: row.try_get(1).map_err(unavailable)?,
    })
}

/// Non-secret status for the exact Workspace/MR-bound bearer; foreign and
/// unknown credentials return `None`. Caller supplies trusted current snapshot
/// evidence or `None`, and must hold the MR lock for a coherent mutable
/// preimage (mandatory when used for submit admission). A status is not a grant.
pub(super) async fn review_capability_status(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    capability_token: &str,
    current: Option<&CurrentReviewSnapshot>,
) -> Result<Option<ReviewAttemptStatus>> {
    let capability_hash = token_hash(capability_token);
    let Some(grant) = find_grant_by_hash(tx, ws, id, &capability_hash).await? else {
        return Ok(None);
    };
    let mr = mr_read::get(tx, ws, id).await?;
    Ok(Some(grant.status(&mr, current)?))
}

/// Result of storage, not of commit. Map `Cancelled` to the legacy attempt
/// rejection only after the caller's transaction successfully commits.
pub(super) enum SubmitReviewOutcome {
    Saved(ReviewEvent),
    Cancelled(ReviewAttemptStatus),
}

/// Caller holds the canonical Ticket then MR locks before checking submit
/// admission. Admit possession only for the exact routed Workspace/MR/Ticket
/// and current issued request; enforce the Host's requirements/linked-subject
/// snapshot guard when the source is unchanged. `i.current_subject_ref` must
/// come from a fresh provider observation of the locked selector (or retained
/// completion), not Reviewer input. Allow a source move to reach cancellation.
/// Rechecks the bound grant, linked Ticket, lifecycle and exact request event;
/// consumes either verdict once. Only a qualifying approval can start
/// Integration, and an existing Integration/terminal phase is never rewritten.
pub(super) async fn submit_review(
    tx: &Transaction<'_>,
    ws: &str,
    i: SubmitMergeRequestReview,
) -> Result<SubmitReviewOutcome> {
    let id = i.merge_request_id.as_str();
    let capability_hash = token_hash(&i.capability_token);
    let Some(grant) = find_grant_by_hash(tx, ws, id, &capability_hash).await? else {
        return Err(invalid_grant().into());
    };
    let mut mr = mr_read::get(tx, ws, id).await?;
    if !mr.ticket_ids.contains(&i.ticket_id) {
        return Err(invalid_grant().into());
    }
    let status = grant.status(&mr, None)?;
    if grant.state != ReviewGrantState::Issued
        || status.verdict != ReviewVerdictState::NotSaved
        || mr.state.is_canceled()
    {
        return Err(MergeRequestError::ReviewAttemptRejected(Box::new(status)).into());
    }
    let event = i.event(
        Uuid::now_v7().to_string(),
        mr_write::next_sequence(tx, ws, id).await?,
        grant.request(&mr)?,
        grant.subject_ref.clone(),
        grant.reviewer.clone(),
    );
    match event {
        ReviewSubmissionEvent::Cancelled(event) => {
            append_event(tx, &mr, FormalEvent::Cancelled(&event)).await?;
            finish_grant(tx, &mr, &capability_hash, GrantFinish::Revoke, i.now).await?;
            mr.thread
                .push(MergeRequestThreadEvent::ReviewCancelled(event));
            let status = ReviewAttemptStatus::for_observation(
                &mr,
                grant.request(&mr)?,
                ReviewGrantState::Revoked,
                None,
            );
            Ok(SubmitReviewOutcome::Cancelled(status))
        }
        ReviewSubmissionEvent::Review(event) => {
            append_event(tx, &mr, FormalEvent::Review(&event)).await?;
            finish_grant(tx, &mr, &capability_hash, GrantFinish::Consume, i.now).await?;
            if event.decision == ReviewDecision::Approve {
                let digest = ticket_store::mr_ticket_digest(tx, ws, &i.ticket_id).await?;
                if event.allows_integration_for_digest(Some(&digest))
                    && event.matches_linked_ids(&linked_ids(tx, ws, &i.ticket_id).await?)
                {
                    let next = serde_json::to_string(&MergeRequestState::Integration {
                        started_by: event.event_id.clone(),
                    })
                    .map_err(|error| MergeRequestError::Operation(error.to_string()))?;
                    // The lifecycle trigger requires the saved approval above.
                    tx.execute(
                        "UPDATE merge_requests SET lifecycle=$3,updated_at=$4
                         WHERE workspace_id=$1 AND merge_request_id=$2
                           AND lifecycle::json ->> 'kind'='implementation'",
                        &[&ws, &id, &next, &i.now.to_rfc3339()],
                    )
                    .await
                    .map_err(unavailable)?;
                }
            }
            Ok(SubmitReviewOutcome::Saved(event))
        }
    }
}

/// Caller admits the authenticated revoker (including required explicit
/// confirmation), Repository scope and canonical Ticket/MR route. This helper
/// rechecks Ticket linkage, the current owner and its operation, and the exact
/// saved verdict under the MR lock. No grant or lifecycle is reset by revocation.
pub(super) async fn revoke_review(
    tx: &Transaction<'_>,
    i: RevokeMergeRequestReview,
) -> Result<ReviewRevokedEvent> {
    i.validate()?;
    let ws = i.auth.workspace_id.as_str();
    let id = i.merge_request_id.as_str();
    mr_write::lock_mr(tx, ws, id).await?;
    let mr = mr_read::get(tx, ws, id).await?;
    require_linked_owner(&mr, &i.ticket_id, &i.auth)?;
    let event = i.event(
        Uuid::now_v7().to_string(),
        mr_write::next_sequence(tx, ws, id).await?,
        i.review_to_revoke(&mr)?,
    );
    append_event(tx, &mr, FormalEvent::Revoked(&event)).await?;
    Ok(event)
}

fn require_linked_owner(mr: &MergeRequest, ticket: &str, auth: &MergeRequestAuth) -> Result<()> {
    if !mr.ticket_ids.iter().any(|id| id == ticket) {
        return Err(MergeRequestError::NotFound.into());
    }
    auth.require_repository_scope(&mr.repository_id)?;
    mr.require_worker_owner(auth)?;
    Ok(())
}

async fn linked_ids(tx: &Transaction<'_>, ws: &str, ticket: &str) -> Result<Vec<String>> {
    tx.query(
        "SELECT merge_request_id FROM merge_request_ticket_relations
         JOIN merge_requests m USING (workspace_id, merge_request_id)
         WHERE workspace_id=$1 AND ticket_id=$2 AND relation_kind='implements'
           AND m.lifecycle::json ->> 'kind' <> 'canceled'
         ORDER BY merge_request_id",
        &[&ws, &ticket],
    )
    .await
    .map_err(unavailable)?
    .into_iter()
    .map(|row| row.try_get(0).map_err(unavailable))
    .collect()
}

fn invalid_grant() -> MergeRequestError {
    MergeRequestError::Unauthorized("review grant invalid".into())
}

struct Grant {
    request_event_id: String,
    subject_ref: String,
    reviewer: WorkerIdentity,
    state: ReviewGrantState,
}

impl Grant {
    fn request<'a>(&self, mr: &'a MergeRequest) -> Result<&'a merge_request::ReviewRequestedEvent> {
        mr.review_request_event(&self.request_event_id)
            .ok_or_else(|| MergeRequestError::Corrupt("review request event missing".into()).into())
    }

    fn status(
        &self,
        mr: &MergeRequest,
        current: Option<&CurrentReviewSnapshot>,
    ) -> Result<ReviewAttemptStatus> {
        Ok(ReviewAttemptStatus::for_observation(
            mr,
            self.request(mr)?,
            self.state,
            current,
        ))
    }
}

async fn find_grant_by_hash(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    capability_hash: &str,
) -> Result<Option<Grant>> {
    if [ws, id].iter().any(|value| value.contains('\0')) {
        return Ok(None);
    }
    tx.query_opt(
        "SELECT request_event_id,subject_ref,reviewer_runtime_id,reviewer_worker_id,status
         FROM merge_request_review_grants
         WHERE workspace_id=$1 AND merge_request_id=$2 AND capability_token=$3",
        &[&ws, &id, &capability_hash],
    )
    .await
    .map_err(unavailable)?
    .map(|row| {
        Ok(Grant {
            request_event_id: row.try_get(0).map_err(unavailable)?,
            subject_ref: row.try_get(1).map_err(unavailable)?,
            reviewer: WorkerIdentity {
                runtime_id: row.try_get(2).map_err(unavailable)?,
                worker_id: row.try_get(3).map_err(unavailable)?,
            },
            state: ReviewGrantState::from_stored_status(Some(row.try_get(4).map_err(unavailable)?)),
        })
    })
    .transpose()
}

enum GrantFinish {
    Consume,
    Revoke,
}

async fn finish_grant(
    tx: &Transaction<'_>,
    mr: &MergeRequest,
    capability_hash: &str,
    finish: GrantFinish,
    now: DateTime<Utc>,
) -> Result<()> {
    let sql = match finish {
        GrantFinish::Consume => "UPDATE merge_request_review_grants SET status='consumed',consumed_at=$4
             WHERE workspace_id=$1 AND merge_request_id=$2 AND capability_token=$3 AND status='issued'",
        GrantFinish::Revoke => "UPDATE merge_request_review_grants SET status='revoked',revoked_at=$4
             WHERE workspace_id=$1 AND merge_request_id=$2 AND capability_token=$3 AND status='issued'",
    };
    let changed = tx
        .execute(
            sql,
            &[
                &mr.workspace_id,
                &mr.merge_request_id,
                &capability_hash,
                &now.to_rfc3339(),
            ],
        )
        .await
        .map_err(unavailable)?;
    require_one(changed)
}

fn require_one(changed: u64) -> Result<()> {
    if changed != 1 {
        return Err(Error::DbExecutorUnavailable);
    }
    Ok(())
}

enum FormalEvent<'a> {
    Requested(&'a merge_request::ReviewRequestedEvent),
    Review(&'a ReviewEvent),
    Cancelled(&'a merge_request::ReviewCancelledEvent),
    Revoked(&'a ReviewRevokedEvent),
}

async fn append_event(
    tx: &Transaction<'_>,
    mr: &MergeRequest,
    event: FormalEvent<'_>,
) -> Result<()> {
    fn encode<T: Serialize>(event: &T) -> Result<String> {
        serde_json::to_string(event)
            .map_err(|error| MergeRequestError::Operation(error.to_string()).into())
    }
    let (kind, event_id, sequence, created_at, payload, actor) = match event {
        FormalEvent::Requested(e) => (
            "review_requested",
            &e.event_id,
            e.sequence,
            e.created_at,
            encode(e)?,
            Some(&e.requested_by),
        ),
        FormalEvent::Review(e) => (
            "review",
            &e.event_id,
            e.sequence,
            e.created_at,
            encode(e)?,
            Some(&e.reviewer),
        ),
        FormalEvent::Cancelled(e) => (
            "review_cancelled",
            &e.event_id,
            e.sequence,
            e.created_at,
            encode(e)?,
            None,
        ),
        FormalEvent::Revoked(e) => (
            "review_revoked",
            &e.event_id,
            e.sequence,
            e.created_at,
            encode(e)?,
            Some(&e.revoked_by),
        ),
    };
    let sequence = i64::try_from(sequence).map_err(|_| Error::DbExecutorUnavailable)?;
    tx.execute(
        "INSERT INTO merge_request_thread_events
             (workspace_id,merge_request_id,event_id,sequence,kind,payload_json,operation_id,created_at)
         VALUES ($1,$2,$3,$4,$5,$6,NULL,$7)",
        &[
            &mr.workspace_id,
            &mr.merge_request_id,
            event_id,
            &sequence,
            &kind,
            &payload,
            &created_at.to_rfc3339(),
        ],
    )
    .await
    .map_err(unavailable)?;
    // Like SQLite, formal thread events alone do not change MR updated_at.
    mr_write::capture_event_notification(
        tx,
        &mr.workspace_id,
        &mr.merge_request_id,
        event_id,
        kind,
        actor,
    )
    .await
}
