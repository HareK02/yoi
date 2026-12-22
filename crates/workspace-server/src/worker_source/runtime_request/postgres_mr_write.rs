//! Retained MR writes in a caller-owned READ COMMITTED transaction. The caller
//! must authenticate and perform current application admission in this same
//! transaction, including on replay. On any error, roll back the transaction;
//! these helpers neither commit nor retry. They take the storage locks below,
//! but the caller takes the same lock earlier if its own checks need that fence.

use chrono::{DateTime, Utc};
use merge_request::{
    CommentEvent, MergeRequest, MergeRequestAuth, MergeRequestError, OpenMergeRequest,
    SetMergeRequestWorker, WorkerAssignedEvent,
};
use tokio_postgres::Transaction;

use super::{mr_read, unavailable};
use crate::{Error, Result};

/// Lock the canonical Ticket row before checking any mutable Ticket target.
/// OPEN can reacquire this lock in the same transaction. All competing OPENs
/// serialize on this row even before an MR or relation exists.
pub(crate) async fn lock_open_ticket(
    tx: &Transaction<'_>,
    ws: &str,
    ticket_id: &str,
) -> Result<()> {
    tx.query_opt(
        "SELECT 1 FROM typed_tickets WHERE workspace_id=$1 AND ticket_id=$2 FOR NO KEY UPDATE",
        &[&ws, &ticket_id],
    )
    .await
    .map_err(unavailable)?
    .ok_or_else(|| ticket::TicketError::NotFound(ticket_id.into()))?;
    Ok(())
}

/// Caller admits the authenticated Worker, validates the Ticket's live target
/// and the published selectors, and fences the current source Workdir in `tx`.
/// `initial_subject_ref` is the caller's verified published source, not a claim
/// taken from user input. OPEN does not use a Ticket assignment or replay key.
/// Ticket targets read by the caller must be checked after `lock_open_ticket`.
pub(crate) async fn open(
    tx: &Transaction<'_>,
    i: OpenMergeRequest,
    initial_subject_ref: &str,
) -> Result<MergeRequest> {
    i.validate()?;
    i.auth.require_repository_scope(&i.repository_id)?;
    i.auth.validate_open_actor(&i.ticket_id)?;
    let ws = i.auth.workspace_id.as_str();
    let id = i.merge_request_id.as_str();
    lock_open_ticket(tx, ws, &i.ticket_id).await?;
    // Separate statement: after waiting, READ COMMITTED sees the previous OPEN.
    let conflict: bool = tx
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM merge_request_ticket_relations rel
                 JOIN merge_requests mr USING (workspace_id, merge_request_id)
                 WHERE rel.workspace_id=$1 AND rel.ticket_id=$2 AND mr.repository_id=$3
                   AND mr.lifecycle::json ->> 'kind' IN ('implementation','integration')
             )",
            &[&ws, &i.ticket_id, &i.repository_id],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if conflict {
        return Err(OpenMergeRequest::open_conflict().into());
    }
    let now = i.now.to_rfc3339();
    tx.execute(
        "INSERT INTO merge_requests
             (workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$6)",
        &[&ws, &id, &i.repository_id, &i.selector_from, &i.selector_to, &now],
    )
    .await
    .map_err(unavailable)?;
    // The event notification trigger needs the relation and current owner.
    tx.execute(
        "INSERT INTO merge_request_ticket_relations
             (workspace_id,merge_request_id,ticket_id,relation_kind,created_at)
         VALUES ($1,$2,$3,'implements',$4)",
        &[&ws, &id, &i.ticket_id, &now],
    )
    .await
    .map_err(unavailable)?;
    let owner = i.initial_worker_event();
    insert_new_event(tx, ws, id, Event::WorkerAssigned(&owner)).await?;
    if let Some(summary) = i.summary_event() {
        insert_new_event(tx, ws, id, Event::Comment(&summary)).await?;
    }
    tx.execute(
        "INSERT INTO merge_request_source_observations
             (workspace_id,merge_request_id,subject_ref,previous_subject_ref,observed_at)
         VALUES ($1,$2,$3,NULL,$4)",
        &[&ws, &id, &initial_subject_ref, &now],
    )
    .await
    .map_err(unavailable)?;
    mr_read::get(tx, ws, id).await
}

/// Capture a provider observation under the MR row lock. Source movement
/// does not advance the MR thread or its pagination cursor.
pub(super) async fn record_source(
    tx: &Transaction<'_>,
    mr: &MergeRequest,
    subject: &str,
) -> Result<()> {
    let ws = &mr.workspace_id;
    let id = &mr.merge_request_id;
    let previous: Option<String> = tx
        .query_opt(
            "SELECT subject_ref FROM merge_request_source_observations
         WHERE workspace_id=$1 AND merge_request_id=$2 ORDER BY sequence DESC LIMIT 1",
            &[ws, id],
        )
        .await
        .map_err(unavailable)?
        .map(|row| row.try_get(0))
        .transpose()
        .map_err(unavailable)?;
    let previous = match previous {
        Some(previous) => Some(previous),
        None => tx.query_opt(
            "SELECT payload_json::jsonb ->> 'subject_ref' FROM merge_request_thread_events
             WHERE workspace_id=$1 AND merge_request_id=$2
               AND payload_json::jsonb ->> 'subject_ref' IS NOT NULL ORDER BY sequence DESC LIMIT 1",
            &[ws, id],
        ).await.map_err(unavailable)?.map(|row| row.try_get(0)).transpose().map_err(unavailable)?,
    };
    if previous.as_deref() != Some(subject) {
        tx.execute(
            "INSERT INTO merge_request_source_observations
                 (workspace_id,merge_request_id,subject_ref,previous_subject_ref,observed_at)
             VALUES ($1,$2,$3,$4,$5)",
            &[ws, id, &subject, &previous, &Utc::now().to_rfc3339()],
        )
        .await
        .map_err(unavailable)?;
    }
    Ok(())
}

/// Every writer of existing MR thread or ownership state must take this lock
/// before reading the mutation preimage or allocating a sequence. If a caller
/// needs both the Ticket and MR locks, acquire the Ticket lock first.
pub(crate) async fn lock_mr(tx: &Transaction<'_>, ws: &str, id: &str) -> Result<()> {
    tx.query_opt(
        "SELECT 1 FROM merge_requests WHERE workspace_id=$1 AND merge_request_id=$2 FOR NO KEY UPDATE",
        &[&ws, &id],
    )
    .await
    .map_err(unavailable)?
    .ok_or(MergeRequestError::NotFound)?;
    Ok(())
}

/// Caller admits `merge_request.comment`; this helper independently fences
/// the current retained Worker and operation before even an exact replay.
pub(crate) async fn comment(
    tx: &Transaction<'_>,
    auth: &MergeRequestAuth,
    id: &str,
    operation_id: &str,
    body: &str,
    now: DateTime<Utc>,
) -> Result<CommentEvent> {
    CommentEvent::validate_append(operation_id, body)?;
    let ws = auth.workspace_id.as_str();
    lock_mr(tx, ws, id).await?;
    let mr = mr_read::get(tx, ws, id).await?;
    auth.require_repository_scope(&mr.repository_id)?;
    mr.require_worker_owner(auth)?;
    if let Some(event) = mr.replay_comment(auth, operation_id, body)? {
        return Ok(event.clone());
    }
    let event = CommentEvent::new_append(
        auth,
        next_sequence(tx, ws, id).await?,
        operation_id,
        body,
        now,
    );
    insert_new_event(tx, ws, id, Event::Comment(&event)).await?;
    touch(tx, ws, id, now).await?;
    Ok(event)
}

/// Caller admits `merge_request.assign` and verifies the proposed Worker (if
/// any) before replay. A retained replay is a historical receipt, not an owner
/// or permission grant. Release remains an assignment event with no Worker.
pub(crate) async fn set_worker(
    tx: &Transaction<'_>,
    i: SetMergeRequestWorker,
) -> Result<WorkerAssignedEvent> {
    i.validate()?;
    let ws = i.workspace_id.as_str();
    let id = i.merge_request_id.as_str();
    lock_mr(tx, ws, id).await?;
    let mr = mr_read::get(tx, ws, id).await?;
    if let Some(event) = assignment_replay(tx, &i).await? {
        return Ok(event);
    }
    i.require_expected_owner(&mr)?;
    let event = i.event(next_sequence(tx, ws, id).await?);
    if !insert_event(tx, ws, id, Event::WorkerAssigned(&event)).await? {
        // A different MR can claim the workspace-wide key under a different
        // row lock. A fresh snapshot sees the winner and applies SQLite's
        // assignment fingerprint check; the losing INSERT fires no trigger.
        return assignment_replay(tx, &i)
            .await?
            .ok_or(Error::DbExecutorUnavailable);
    }
    touch(tx, ws, id, i.now).await?;
    Ok(event)
}

async fn assignment_replay(
    tx: &Transaction<'_>,
    i: &SetMergeRequestWorker,
) -> Result<Option<WorkerAssignedEvent>> {
    let existing = tx
        .query_opt(
            "SELECT merge_request_id,kind,payload_json FROM merge_request_thread_events
             WHERE workspace_id=$1 AND operation_id=$2",
            &[&i.workspace_id, &i.operation_id],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = existing else { return Ok(None) };
    let mr_id: &str = row.try_get(0).map_err(unavailable)?;
    let kind: &str = row.try_get(1).map_err(unavailable)?;
    let payload: &str = row.try_get(2).map_err(unavailable)?;
    Ok(Some(i.replay(mr_id, kind, payload)?))
}

pub(super) async fn next_sequence(tx: &Transaction<'_>, ws: &str, id: &str) -> Result<u64> {
    let sequence: i64 = tx
        .query_one(
            "SELECT COALESCE(MAX(sequence),0)+1 FROM merge_request_thread_events
             WHERE workspace_id=$1 AND merge_request_id=$2",
            &[&ws, &id],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    u64::try_from(sequence).map_err(|_| Error::DbExecutorUnavailable)
}

pub(super) async fn touch(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    tx.execute(
        "UPDATE merge_requests SET updated_at=$3 WHERE workspace_id=$1 AND merge_request_id=$2",
        &[&ws, &id, &now.to_rfc3339()],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

enum Event<'a> {
    Comment(&'a CommentEvent),
    WorkerAssigned(&'a WorkerAssignedEvent),
}

async fn insert_new_event(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    event: Event<'_>,
) -> Result<()> {
    if !insert_event(tx, ws, id, event).await? {
        // No replay at this point. Preserve the shared key's uniqueness as a
        // storage failure (like SQLite), not someone else's successful receipt.
        return Err(Error::DbExecutorUnavailable);
    }
    Ok(())
}

async fn insert_event(tx: &Transaction<'_>, ws: &str, id: &str, event: Event<'_>) -> Result<bool> {
    let (kind, event_id, sequence, op, at, payload) = match event {
        Event::Comment(event) => (
            "comment",
            &event.event_id,
            event.sequence,
            event.operation_id.as_deref(),
            event.created_at,
            serde_json::to_string(event),
        ),
        Event::WorkerAssigned(event) => (
            "worker_assigned",
            &event.event_id,
            event.sequence,
            Some(event.operation_id.as_str()),
            event.created_at,
            serde_json::to_string(event),
        ),
    };
    let payload = payload.map_err(|error| MergeRequestError::Operation(error.to_string()))?;
    let sequence = i64::try_from(sequence).map_err(|_| Error::DbExecutorUnavailable)?;
    Ok(tx
        .execute(
            "INSERT INTO merge_request_thread_events
                 (workspace_id,merge_request_id,event_id,sequence,kind,payload_json,operation_id,created_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
             ON CONFLICT (workspace_id,operation_id) WHERE operation_id IS NOT NULL DO NOTHING",
            &[&ws, &id, event_id, &sequence, &kind, &payload, &op, &at.to_rfc3339()],
        )
        .await
        .map_err(unavailable)?
        == 1)
}
