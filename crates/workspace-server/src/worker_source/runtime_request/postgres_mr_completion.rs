//! Retained publication evidence in caller-owned READ COMMITTED transactions.
//! The caller admits the live operation (including on manual replay) and
//! verifies provider evidence; these helpers neither contact a provider nor
//! authorize dispatch. Roll back on error. Historical attempt rows are never
//! written, reserved, or used to resume publication.

use chrono::{DateTime, Utc};
use merge_request::{
    CommentEvent, ConfirmedMergeRequestPublication, ConflictResolution, MergeEvent, MergeRequest,
    MergeRequestCompletion, MergeRequestError, MergeRequestState, MergeRequestThreadEvent,
    MergeStrategy, Publication, PublicationBinding, ReviewDecision,
};
use serde::Serialize;
use tokio_postgres::Transaction;
use uuid::Uuid;

use super::{mr_read, mr_write, ticket_store, unavailable};
use crate::{Error, Result};

pub(super) async fn cancel(tx: &Transaction<'_>, ws: &str, id: &str) -> Result<()> {
    let current: String = tx.query_opt(
        "SELECT lifecycle FROM merge_requests WHERE workspace_id=$1 AND merge_request_id=$2 FOR NO KEY UPDATE",
        &[&ws, &id],
    ).await.map_err(unavailable)?.ok_or(MergeRequestError::NotFound)?.try_get(0).map_err(unavailable)?;
    let current: MergeRequestState =
        serde_json::from_str(&current).map_err(|e| MergeRequestError::Corrupt(e.to_string()))?;
    if let Some(state) = current.cancellation()? {
        let at = Utc::now().to_rfc3339();
        let lifecycle = encode(&state)?;
        tx.execute(
            "UPDATE merge_request_review_grants SET status='revoked', revoked_at=$3
             WHERE workspace_id=$1 AND merge_request_id=$2 AND status='issued'",
            &[&ws, &id, &at],
        )
        .await
        .map_err(unavailable)?;
        tx.execute(
            "UPDATE merge_requests SET lifecycle=$3, updated_at=$4 WHERE workspace_id=$1 AND merge_request_id=$2",
            &[&ws, &id, &lifecycle, &at],
        ).await.map_err(unavailable)?;
    }
    Ok(())
}

/// Fence the canonical first linked Ticket and then the MR. Use this before
/// reading mutable admission preimages for completion or publication validation.
/// If selecting more than one MR, follow the caller's canonical MR lock order.
pub(super) async fn lock_publication_mr(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
) -> Result<MergeRequest> {
    if ws.contains('\0') || id.contains('\0') {
        return Err(MergeRequestError::NotFound.into());
    }
    let ticket: Option<String> = tx
        .query_opt(
            "SELECT ticket_id FROM merge_request_ticket_relations
             WHERE workspace_id=$1 AND merge_request_id=$2 ORDER BY ticket_id LIMIT 1",
            &[&ws, &id],
        )
        .await
        .map_err(unavailable)?
        .map(|row| row.try_get(0))
        .transpose()
        .map_err(unavailable)?;
    if let Some(ticket) = ticket.as_deref() {
        mr_write::lock_open_ticket(tx, ws, ticket)
            .await
            .map_err(|error| match error {
                Error::Ticket(ticket::TicketError::NotFound(_)) => {
                    MergeRequestError::NotFound.into()
                }
                error => error,
            })?;
    }
    mr_write::lock_mr(tx, ws, id).await?;
    let mr = mr_read::get(tx, ws, id).await?;
    if mr.ticket_ids.first() != ticket.as_ref() {
        return Err(
            MergeRequestError::Conflict("linked Ticket changed during publication".into()).into(),
        );
    }
    Ok(mr)
}

/// Compare a fresh manual observation with the saved source under the MR
/// lock. The caller supplies the snapshot from `lock_publication_mr` after
/// recording its observation. Completed MRs replay from retained merge evidence.
pub(super) async fn require_manual_completion_source(
    tx: &Transaction<'_>,
    mr: &MergeRequest,
    expected_source: &str,
) -> Result<()> {
    if mr.state.is_completed() {
        return Ok(());
    }
    let saved: Option<String> = tx
        .query_opt(
            "SELECT subject_ref FROM merge_request_source_observations
             WHERE workspace_id=$1 AND merge_request_id=$2 ORDER BY sequence DESC LIMIT 1",
            &[&mr.workspace_id, &mr.merge_request_id],
        )
        .await
        .map_err(unavailable)?
        .map(|row| row.try_get(0))
        .transpose()
        .map_err(unavailable)?;
    if saved.as_deref() != Some(expected_source) {
        return Err(MergeRequestError::NotReady(
            "MR source evidence changed during completion verification".into(),
        )
        .into());
    }
    Ok(())
}

/// A historical receipt lookup only. A manual replay must still be admitted
/// by the caller and match the original request before this event is returned.
pub(super) fn recorded_completion<'a>(
    mr: &'a MergeRequest,
    operation_id: &str,
) -> Option<&'a MergeEvent> {
    mr.thread.iter().find_map(|event| match event {
        MergeRequestThreadEvent::Merge(event) if event.operation_id == operation_id => Some(event),
        _ => None,
    })
}

/// Atomic outcome shared by manual Complete and confirmed automatic publication.
/// The manual caller must use `lock_publication_mr` for its current authority
/// and retained owner checks in this same transaction, including replay, and
/// check `require_manual_completion_source` before writing. `b`
/// contains Backend-verified evidence, not the unverified HTTP request. Manual
/// evidence uses the observed target for both endpoints; it need not equal the
/// approved source. The automatic caller retains the originally verified binding.
pub(super) async fn record_verified_completion(
    tx: &Transaction<'_>,
    b: &ConfirmedMergeRequestPublication,
    ticket_content_digest: &str,
    now: DateTime<Utc>,
) -> Result<MergeEvent> {
    for (name, value) in [
        ("operation_id", b.operation_id.as_str()),
        ("source", b.source.as_str()),
        ("target_before", b.target_before.as_str()),
        ("target_after", b.target_after.as_str()),
    ] {
        nonempty(name, value)?;
    }
    let ws = b.workspace_id.as_str();
    let id = b.merge_request_id.as_str();
    let mr = lock_publication_mr(tx, ws, id).await?;
    if mr.repository_id != b.repository_id
        || normalized_target(&mr.selector_to) != normalized_target(&b.target)
    {
        return Err(
            MergeRequestError::Conflict("completion Repository or target mismatch".into()).into(),
        );
    }
    if let Some(event) = recorded_completion(&mr, &b.operation_id) {
        if event.owner_operation_id.as_deref() != Some(b.owner_operation_id.as_str())
            || event.approval_event_id != b.approval_event_id
            || event.approved_source_ref != b.source
            || event.target_ref_before != b.target_before
            || event.target_ref_after != b.target_after
            || event.merged_by != b.worker
        {
            return Err(
                MergeRequestError::Conflict("completion fingerprint mismatch".into()).into(),
            );
        }
        return Ok(event.clone());
    }
    let MergeRequestState::Integration { started_by } = &mr.state else {
        return Err(MergeRequestError::NotReady(
            "Git publication confirmed, but MR is no longer in integration".into(),
        )
        .into());
    };
    let ticket = mr.ticket_ids.first().ok_or(MergeRequestError::NotFound)?;
    if ticket_store::mr_ticket_digest(tx, ws, ticket).await? != ticket_content_digest
        || !exact_approval(&mr, &b.source, &b.approval_event_id)
            .is_some_and(|approval| approval.ticket_content_digest == ticket_content_digest)
    {
        return Err(MergeRequestError::NotReady(
            "Git publication confirmed, but requirements or approval changed".into(),
        )
        .into());
    }

    let at = now.to_rfc3339();
    tx.execute(
        "UPDATE merge_request_review_grants SET status='revoked', revoked_at=$3
         WHERE workspace_id=$1 AND merge_request_id=$2 AND status='issued'",
        &[&ws, &id, &at],
    )
    .await
    .map_err(unavailable)?;

    let event = MergeEvent {
        owner_operation_id: Some(b.owner_operation_id.clone()),
        event_id: Uuid::now_v7().to_string(),
        sequence: mr_write::next_sequence(tx, ws, id).await?,
        operation_id: b.operation_id.clone(),
        approval_event_id: b.approval_event_id.clone(),
        approved_source_ref: b.source.clone(),
        target_ref_before: b.target_before.clone(),
        target_ref_after: b.target_after.clone(),
        strategy: MergeStrategy::FastForward,
        resolution: ConflictResolution::None,
        merged_by: b.worker.clone(),
        created_at: now,
    };
    append_event(tx, ws, id, PublicationEvent::Merge(&event)).await?;
    let lifecycle = encode(&MergeRequestState::Completed {
        completion: MergeRequestCompletion::Published {
            started_by: started_by.clone(),
            merge_event_id: event.event_id.clone(),
        },
    })?;
    tx.execute(
        "UPDATE merge_requests SET lifecycle=$3, updated_at=$4 WHERE workspace_id=$1 AND merge_request_id=$2",
        &[&ws, &id, &lifecycle, &at],
    ).await.map_err(unavailable)?;
    append_ticket_integration(tx, &mr, ticket, &event, &b.owner_operation_id).await?;
    Ok(event)
}

/// Automatic-success wrapper, never a new attempt or a dispatch permit.
pub(super) async fn record_confirmed_publication(
    tx: &Transaction<'_>,
    binding: &PublicationBinding,
    ticket_content_digest: &str,
    now: DateTime<Utc>,
) -> Result<MergeEvent> {
    record_verified_completion(tx, &binding.into(), ticket_content_digest, now).await
}

/// The retained-state part of legacy validation immediately before dispatch.
/// The caller separately checks live authority and the retained owner, and
/// verifies provider facts. The digest is an expectation, not a reservation.
pub(super) async fn validate_publication(
    tx: &Transaction<'_>,
    binding: &PublicationBinding,
) -> Result<String> {
    nonempty("source", &binding.source)?;
    nonempty("target_before", &binding.target_before)?;
    if !binding.target.starts_with("refs/heads/") || binding.target == "refs/heads/" {
        return Err(MergeRequestError::Validation(
            "publication requires a canonical branch".into(),
        )
        .into());
    }
    let mr = lock_publication_mr(tx, &binding.workspace_id, &binding.merge_request_id).await?;
    if mr.repository_id != binding.repository_id {
        return Err(MergeRequestError::Unauthorized("repository scope mismatch".into()).into());
    }
    if !matches!(mr.state, MergeRequestState::Integration { .. })
        || mr.selector_from.is_none()
        || normalized_target(&mr.selector_to) != normalized_target(&binding.target)
    {
        return Err(MergeRequestError::NotReady(
            "MR lifecycle or target does not permit publication".into(),
        )
        .into());
    }
    let approval =
        exact_approval(&mr, &binding.source, &binding.approval_event_id).ok_or_else(|| {
            MergeRequestError::NotReady(
                "publication requires the effective exact-source approval".into(),
            )
        })?;
    let ticket = mr.ticket_ids.first().ok_or(MergeRequestError::NotFound)?;
    let digest = ticket_store::mr_ticket_digest(tx, &binding.workspace_id, ticket).await?;
    if digest != approval.ticket_content_digest {
        return Err(MergeRequestError::NotReady(
            "publication approval predates requirements".into(),
        )
        .into());
    }
    Ok(digest)
}

/// Backend-owned attention for an attempted automatic publication; does not
/// impersonate a Worker or mint a retry. The caller supplies a safe, closed
/// diagnostic reason, not a raw provider/storage error.
pub(super) async fn record_publication_problem(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    body: &str,
    now: DateTime<Utc>,
) -> Result<CommentEvent> {
    nonempty("publication comment", body)?;
    const MAX_BODY_BYTES: usize = 16 * 1024;
    if body.len() > MAX_BODY_BYTES {
        return Err(MergeRequestError::Validation(format!(
            "publication comment exceeds {MAX_BODY_BYTES} bytes"
        ))
        .into());
    }
    if ws.contains('\0') || id.contains('\0') {
        return Err(MergeRequestError::NotFound.into());
    }
    mr_write::lock_mr(tx, ws, id).await?;
    mr_read::get(tx, ws, id).await?;
    let event = CommentEvent {
        operation_id: None,
        owner_operation_id: None,
        event_id: Uuid::now_v7().to_string(),
        sequence: mr_write::next_sequence(tx, ws, id).await?,
        body: body.into(),
        author: None,
        created_at: now,
    };
    append_event(tx, ws, id, PublicationEvent::Problem(&event)).await?;
    mr_write::touch(tx, ws, id, now).await?;
    Ok(event)
}

/// Read legacy attempt evidence by workspace-wide key; never current authority.
pub(super) async fn publication(
    tx: &Transaction<'_>,
    ws: &str,
    operation_id: &str,
) -> Result<Option<Publication>> {
    if ws.contains('\0') || operation_id.contains('\0') {
        return Ok(None);
    }
    tx.query_opt(
        "SELECT payload_json FROM merge_request_publications WHERE workspace_id=$1 AND operation_id=$2",
        &[&ws, &operation_id],
    ).await.map_err(unavailable)?.as_ref().map(decode_publication).transpose()
}

/// Read the last 100 imported attempt receipts in original SQLite rowid order.
pub(super) async fn publications(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
) -> Result<Vec<Publication>> {
    if ws.contains('\0') || id.contains('\0') {
        return Ok(Vec::new());
    }
    tx.query(
        "SELECT payload_json FROM merge_request_publications
         WHERE workspace_id=$1 AND merge_request_id=$2 ORDER BY legacy_rowid DESC LIMIT 100",
        &[&ws, &id],
    )
    .await
    .map_err(unavailable)?
    .iter()
    .map(decode_publication)
    .collect()
}

fn decode_publication(row: &tokio_postgres::Row) -> Result<Publication> {
    serde_json::from_str(row.try_get(0).map_err(unavailable)?)
        .map_err(|error| MergeRequestError::Corrupt(error.to_string()).into())
}

fn exact_approval<'a>(
    mr: &'a MergeRequest,
    source: &str,
    event_id: &str,
) -> Option<&'a merge_request::ReviewEvent> {
    mr.effective_review(source)
        .filter(|r| r.event_id == event_id && r.decision == ReviewDecision::Approve)
}

fn normalized_target(selector: &str) -> &str {
    selector.strip_prefix("refs/heads/").unwrap_or(selector)
}

fn nonempty(name: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(MergeRequestError::Validation(format!("{name} must not be empty")).into());
    }
    Ok(())
}

fn encode(event: &impl Serialize) -> Result<String> {
    serde_json::to_string(event)
        .map_err(|error| MergeRequestError::Operation(error.to_string()).into())
}

enum PublicationEvent<'a> {
    Merge(&'a MergeEvent),
    Problem(&'a CommentEvent),
}

async fn append_event(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    event: PublicationEvent<'_>,
) -> Result<()> {
    let (kind, event_id, sequence, operation_id, at, payload, actor) = match event {
        PublicationEvent::Merge(e) => (
            "merge",
            &e.event_id,
            e.sequence,
            Some(e.operation_id.as_str()),
            e.created_at,
            encode(e)?,
            Some(&e.merged_by),
        ),
        PublicationEvent::Problem(e) => (
            "comment",
            &e.event_id,
            e.sequence,
            None,
            e.created_at,
            encode(e)?,
            e.author.as_ref(),
        ),
    };
    let sequence = i64::try_from(sequence).map_err(|_| Error::DbExecutorUnavailable)?;
    // A key already claimed by another MR or event kind is a write failure,
    // not a successful replay. Only the same-MR merge fingerprint replays.
    tx.execute(
        "INSERT INTO merge_request_thread_events
             (workspace_id,merge_request_id,event_id,sequence,kind,payload_json,operation_id,created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
        &[&ws, &id, event_id, &sequence, &kind, &payload, &operation_id, &at.to_rfc3339()],
    ).await.map_err(unavailable)?;
    mr_write::capture_event_notification(tx, ws, id, event_id, kind, actor).await
}

async fn append_ticket_integration(
    tx: &Transaction<'_>,
    mr: &MergeRequest,
    ticket: &str,
    event: &MergeEvent,
    owner_operation_id: &str,
) -> Result<()> {
    let ws = mr.workspace_id.as_str();
    let index: i64 = tx
        .query_one(
            "SELECT COALESCE(MAX(event_index), -1) + 1 FROM typed_ticket_events
         WHERE workspace_id=$1 AND ticket_id=$2",
            &[&ws, &ticket],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    let author = format!(
        "worker:{}:{}",
        event.merged_by.runtime_id, event.merged_by.worker_id
    );
    let body = format!(
        "Merge Request `{}` integrated approved source ref `{}`; Ticket remains in progress until guarded Ticket completion.",
        mr.merge_request_id, event.approved_source_ref,
    );
    tx.execute(
        "INSERT INTO typed_ticket_events
             (workspace_id,ticket_id,event_index,kind,author,at,heading,body,event_ref)
         VALUES ($1,$2,$3,'comment',$4,$5,'Merge Request integrated',$6,$7)",
        &[
            &ws,
            &ticket,
            &index,
            &author,
            &event.created_at.to_rfc3339(),
            &body,
            &format!("{ticket}:{index}"),
        ],
    )
    .await
    .map_err(unavailable)?;
    for (key, value) in [
        ("implementation_assignment_id", owner_operation_id),
        ("merge_request_id", mr.merge_request_id.as_str()),
        ("approval_event_id", event.approval_event_id.as_str()),
        ("approved_source_ref", event.approved_source_ref.as_str()),
        ("operation_id", event.operation_id.as_str()),
    ] {
        tx.execute(
            "INSERT INTO typed_ticket_event_attributes (workspace_id,ticket_id,event_index,key,value)
             VALUES ($1,$2,$3,$4,$5)",
            &[&ws, &ticket, &index, &key, &value],
        ).await.map_err(unavailable)?;
    }
    Ok(())
}
