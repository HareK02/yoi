//! Retained MR writes in a caller-owned READ COMMITTED transaction. The caller
//! must authenticate and perform current application admission in this same
//! transaction, including on replay. On any error, roll back the transaction;
//! these helpers neither commit nor retry. They take the storage locks below,
//! but the caller takes the same lock earlier if its own checks need that fence.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use merge_request::{
    CommentEvent, MergeRequest, MergeRequestAuth, MergeRequestError, OpenMergeRequest,
    SetMergeRequestWorker, WorkerAssignedEvent, WorkerIdentity,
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

pub(super) enum OpenOutcome {
    Opened(MergeRequest),
    /// Request validation or a business conflict, before any new MR writes.
    Rejected(MergeRequestError),
}

impl OpenOutcome {
    pub(super) fn into_result(self) -> Result<MergeRequest> {
        match self {
            Self::Opened(mr) => Ok(mr),
            Self::Rejected(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
pub(crate) async fn open(
    tx: &Transaction<'_>,
    i: OpenMergeRequest,
    initial_subject_ref: &str,
) -> Result<MergeRequest> {
    try_open(tx, i, initial_subject_ref).await?.into_result()
}

/// Caller admits the authenticated Worker, validates the Ticket's live target
/// and the published selectors, and fences the current source Workdir in `tx`.
/// `initial_subject_ref` is the caller's verified published source, not a claim
/// taken from user input. OPEN does not use a Ticket assignment or replay key.
/// Ticket targets read by the caller must be checked after `lock_open_ticket`.
/// Only an explicit pre-write `Rejected` outcome may preserve the caller's
/// earlier source observations; authorization and storage errors roll back.
pub(super) async fn try_open(
    tx: &Transaction<'_>,
    i: OpenMergeRequest,
    initial_subject_ref: &str,
) -> Result<OpenOutcome> {
    i.auth.require_repository_scope(&i.repository_id)?;
    i.auth.validate_open_actor(&i.ticket_id)?;
    let ws = i.auth.workspace_id.as_str();
    let id = i.merge_request_id.as_str();
    lock_open_ticket(tx, ws, &i.ticket_id).await?;
    if let Err(rejection) = i.validate() {
        return Ok(OpenOutcome::Rejected(rejection));
    }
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
        return Ok(OpenOutcome::Rejected(OpenMergeRequest::open_conflict()));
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
    // The event outbox needs the relation and current owner.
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
    mr_read::get(tx, ws, id).await.map(OpenOutcome::Opened)
}

pub(super) type SourceHeads = BTreeMap<String, Option<i64>>;

/// Fence observations and OPEN for the same Repository selector, including
/// when no MR exists yet. Take all needed group locks before any MR row lock.
/// Hash collisions can only serialize unrelated groups; sort and deduplicate
/// the actual lock keys so even those groups cannot invert the lock order.
pub(super) async fn lock_source_groups(
    tx: &Transaction<'_>,
    ws: &str,
    repositories: &[String],
    selectors: &[String],
) -> Result<()> {
    let keys = tx.query(
        "SELECT DISTINCT hashtextextended(json_build_array('mr-source', $1::text, repo, selector)::text, 0) AS key
         FROM unnest($2::text[], $3::text[]) AS s(repo, selector) ORDER BY key",
        &[&ws, &repositories, &selectors],
    ).await.map_err(unavailable)?;
    for row in keys {
        let key: i64 = row.try_get(0).map_err(unavailable)?;
        tx.query_one("SELECT pg_advisory_xact_lock($1)", &[&key])
            .await
            .map_err(unavailable)?;
    }
    Ok(())
}

pub(super) async fn lock_source_group(
    tx: &Transaction<'_>,
    ws: &str,
    repo: &String,
    selector: &String,
) -> Result<()> {
    lock_source_groups(
        tx,
        ws,
        std::slice::from_ref(repo),
        std::slice::from_ref(selector),
    )
    .await?;
    lock_source_group_rows(
        tx,
        ws,
        std::slice::from_ref(repo),
        std::slice::from_ref(selector),
    )
    .await
}

/// Take row locks only after all advisory group locks, in global MR ID order.
pub(super) async fn lock_source_group_rows(
    tx: &Transaction<'_>,
    ws: &str,
    repositories: &[String],
    selectors: &[String],
) -> Result<()> {
    tx.query(
        "SELECT m.merge_request_id FROM merge_requests m
         WHERE m.workspace_id=$1 AND m.lifecycle::json ->> 'kind' IN ('implementation','integration')
           AND EXISTS (SELECT 1 FROM unnest($2::text[], $3::text[]) AS g(repo, selector)
                       WHERE g.repo=m.repository_id AND g.selector=m.selector_from)
         ORDER BY m.merge_request_id FOR NO KEY UPDATE",
        &[&ws, &repositories, &selectors],
    ).await.map_err(unavailable)?;
    Ok(())
}

pub(super) async fn source_heads(
    tx: &Transaction<'_>,
    ws: &str,
    repo: &str,
    selector: &str,
) -> Result<SourceHeads> {
    tx.query(
        "SELECT m.merge_request_id, (SELECT max(s.sequence) FROM merge_request_source_observations s
                  WHERE s.workspace_id=m.workspace_id AND s.merge_request_id=m.merge_request_id)
         FROM merge_requests m
         WHERE m.workspace_id=$1 AND m.repository_id=$2 AND m.selector_from=$3
           AND m.lifecycle::json ->> 'kind' IN ('implementation','integration')
         ORDER BY m.merge_request_id",
        &[&ws, &repo, &selector],
    ).await.map_err(unavailable)?.into_iter()
      .map(|row| Ok((row.try_get(0).map_err(unavailable)?, row.try_get(1).map_err(unavailable)?)))
      .collect()
}

/// Publish one provider observation to all fenced, currently open sibling
/// MRs. A split observation (manual completion) uses its pre-provider heads
/// as a CAS and skips every MR inserted or advanced in the meantime.
pub(super) async fn record_source_group(
    tx: &Transaction<'_>,
    ws: &str,
    repo: &str,
    selector: &str,
    subject: &str,
    expected: Option<&SourceHeads>,
) -> Result<()> {
    for (id, head) in source_heads(tx, ws, repo, selector).await? {
        if expected.is_none_or(|heads| heads.get(&id) == Some(&head)) {
            record_source(tx, ws, &id, subject).await?;
        }
    }
    Ok(())
}

/// Source movement does not advance the MR thread or pagination cursor.
async fn record_source(tx: &Transaction<'_>, ws: &str, id: &str, subject: &str) -> Result<()> {
    let previous: Option<String> = tx
        .query_opt(
            "SELECT subject_ref FROM merge_request_source_observations
         WHERE workspace_id=$1 AND merge_request_id=$2 ORDER BY sequence DESC LIMIT 1",
            &[&ws, &id],
        )
        .await
        .map_err(unavailable)?
        .map(|row| row.try_get(0))
        .transpose()
        .map_err(unavailable)?;
    let previous = match previous {
        Some(previous) => Some(previous),
        None => {
            // V13 can contain retained MR history without observation rows.
            // Decode the relevant payload in Rust; PG JSON extraction rejects
            // escaped NUL even in unrelated free-text fields.
            #[derive(serde::Deserialize)]
            struct PriorSubject {
                subject_ref: String,
            }
            tx.query_opt(
                "SELECT payload_json FROM merge_request_thread_events
                 WHERE workspace_id=$1 AND merge_request_id=$2
                   AND kind IN ('review_requested','review','review_revoked','review_cancelled')
                 ORDER BY sequence DESC LIMIT 1",
                &[&ws, &id],
            )
            .await
            .map_err(unavailable)?
            .map(|row| {
                let payload: &str = row.try_get(0).map_err(unavailable)?;
                let prior: PriorSubject = serde_json::from_str(payload)
                    .map_err(|error| MergeRequestError::Operation(error.to_string()))?;
                Ok::<_, Error>(prior.subject_ref)
            })
            .transpose()?
        }
    };
    if previous.as_deref() != Some(subject) {
        tx.execute(
            "INSERT INTO merge_request_source_observations
                 (workspace_id,merge_request_id,subject_ref,previous_subject_ref,observed_at)
             VALUES ($1,$2,$3,$4,$5)",
            &[&ws, &id, &subject, &previous, &Utc::now().to_rfc3339()],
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
        // assignment fingerprint check. The losing INSERT emits no outbox row.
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
    let (kind, event_id, sequence, op, at, payload, actor) = match event {
        Event::Comment(event) => (
            "comment",
            &event.event_id,
            event.sequence,
            event.operation_id.as_deref(),
            event.created_at,
            serde_json::to_string(event),
            event.author.as_ref(),
        ),
        Event::WorkerAssigned(event) => (
            "worker_assigned",
            &event.event_id,
            event.sequence,
            Some(event.operation_id.as_str()),
            event.created_at,
            serde_json::to_string(event),
            Some(&event.assigned_by),
        ),
    };
    let payload = payload.map_err(|error| MergeRequestError::Operation(error.to_string()))?;
    let sequence = i64::try_from(sequence).map_err(|_| Error::DbExecutorUnavailable)?;
    let inserted = tx
        .execute(
            "INSERT INTO merge_request_thread_events
                 (workspace_id,merge_request_id,event_id,sequence,kind,payload_json,operation_id,created_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
             ON CONFLICT (workspace_id,operation_id) WHERE operation_id IS NOT NULL DO NOTHING",
            &[&ws, &id, event_id, &sequence, &kind, &payload, &op, &at.to_rfc3339()],
        )
        .await
        .map_err(unavailable)?
        == 1;
    if inserted {
        capture_event_notification(tx, ws, id, event_id, kind, actor).await?;
    }
    Ok(inserted)
}

/// Call only after inserting a new thread event, in the same transaction and
/// under the same write fence. The helper sees the newly saved owner on an
/// assignment/release; a replay or losing insert must not call it.
pub(super) async fn capture_event_notification(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    event_id: &str,
    kind: &str,
    actor: Option<&WorkerIdentity>,
) -> Result<()> {
    let source_id = format!("mr-event:{id}:{event_id}");
    let source_kind = format!("mr_{kind}");
    let actor = actor.map(|worker| format!("worker:{}/{}", worker.runtime_id, worker.worker_id));
    tx.query_one(
        "SELECT emit_merge_request_notification($1,$2,$3,$4,$5)",
        &[&ws, &id, &source_id, &source_kind, &actor],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}
