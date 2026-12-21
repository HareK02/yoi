//! PostgreSQL persistence for authenticated human Ticket case judgments.

use std::collections::BTreeMap;

use server_api::RequestActor;
use ticket::{
    Ticket, TicketCaseAction, TicketCaseHistoryEntry, TicketCaseUpdate, TicketError, TicketEvent,
    TicketEventKind, ticket_content_digest,
};
use tokio_postgres::Transaction;

use super::{
    PostgresCatalog, TicketWritePreimage, lock_operation_key, lock_ticket, read::load_core,
    record_changed, require_workspace_access, unavailable,
};
use crate::{Error, Result, server::ticket_user_author};

impl PostgresCatalog {
    pub(crate) async fn update_ticket_case(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        mut request: TicketCaseUpdate,
    ) -> Result<Ticket> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let previous = lock_ticket(tx, workspace, reference, TicketWritePreimage::Scoped).await?.into_ticket();
                let id = &previous.meta.id;

                // The auth proof and transport are not replay identity. The
                // verified Account/User tuple is included in the v1 fingerprint.
                let author = ticket_user_author(actor)?;
                request.author = Some(author.clone());
                request.validate()?;
                lock_operation_key(tx, workspace, &request.operation_key).await?;
                let mut attributes = BTreeMap::from([
                    ("source_account_id".into(), actor.account_id.clone()),
                    ("source_user_id".into(), actor.user_id.clone()),
                ]);
                let fingerprint = request.fingerprint(id, &attributes)?;
                let receipt = tx
                    .query_opt(
                        "SELECT request_fingerprint FROM typed_ticket_case_history
                         WHERE ROW(workspace_id,ticket_id,operation_key)::ticket_case_receipt_key
                             = ROW($1::text,$2::text,$3::text)::ticket_case_receipt_key",
                        &[&workspace, id, &request.operation_key],
                    )
                    .await
                    .map_err(unavailable)?;
                let reused_key = || TicketError::OperationFingerprintMismatch {
                    operation_key: request.operation_key.clone(),
                };
                if let Some(receipt) = receipt {
                    let saved: &str = receipt.try_get(0).map_err(unavailable)?;
                    // A retry returns current authority, not the original state
                    // or a new judgment. Check receipts before the action CAS.
                    return if saved == fingerprint {
                        Ok(previous)
                    } else {
                        Err(reused_key().into())
                    };
                }
                if previous.events.iter().any(|event| {
                    event.attributes.get("operation_key") == Some(&request.operation_key)
                }) {
                    return Err(reused_key().into());
                }

                let state = request.validate_transition(&previous)?;
                let at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
                let action = serde_json::to_string(&request.action)
                    .map_err(|error| Error::Store(format!("cannot encode case action: {error}")))?;
                let (kind, heading) = match request.action {
                    TicketCaseAction::Close { .. } => (TicketEventKind::Close, "Closed"),
                    _ => (TicketEventKind::StateChanged, "State changed"),
                };
                let entry = TicketCaseHistoryEntry {
                    operation_key: request.operation_key,
                    previous_closure_operation_key: request.expected_closure_operation_key,
                    action: request.action,
                    explanation: request.explanation,
                    references: request.references,
                    author,
                    at,
                };
                append_judgment(tx, workspace, id, &entry, &fingerprint).await?;
                let state = state.as_str();
                tx.execute(
                    "UPDATE typed_tickets SET workflow_state=$3,workflow_state_explicit=TRUE,status=$3,
                        updated_at=$4,resolution=CASE WHEN $3='closed' THEN $5::text ELSE NULL END
                     WHERE workspace_id=$1 AND ticket_id=$2",
                    &[&workspace, id, &state, &entry.at, &entry.explanation],
                )
                .await
                .map_err(unavailable)?;

                attributes.extend([
                    ("operation_key".into(), entry.operation_key.clone()),
                    ("fingerprint_version".into(), "case-update-v1".into()),
                    ("request_fingerprint".into(), fingerprint),
                    ("case_action".into(), action),
                    ("expected_content_digest".into(), request.expected_content_digest),
                ]);
                let event = TicketEvent {
                    event_ref: String::new(),
                    is_initial: false,
                    edited_at: None,
                    edited_by: None,
                    kind,
                    author: Some(entry.author),
                    at: Some(entry.at.clone()),
                    status: Some(state.into()),
                    from: Some(previous.meta.workflow_state.to_string()),
                    to: Some(state.into()),
                    reason: Some(entry.explanation.clone()),
                    state_field: Some("case".into()),
                    heading: Some(heading.into()),
                    body: entry.explanation.into(),
                    references: entry.references,
                    attributes,
                };
                let event_ref = append_event(tx, workspace, id, &event).await?;
                let updated = load_core(tx, workspace, reference).await?.into_ticket();
                if updated.meta.id != *id {
                    return Err(TicketError::Conflict(
                        "Ticket reference changed during update".into(),
                    )
                    .into());
                }
                let audited = updated.events.last().is_some_and(|saved| {
                    saved.event_ref == event_ref
                        && saved.attributes.get("operation_key")
                            == event.attributes.get("operation_key")
                        && saved.attributes.get("request_fingerprint")
                            == event.attributes.get("request_fingerprint")
                });
                if !audited {
                    return Err(TicketError::Conflict(
                        "Ticket case audit context overwrote its immutable operation receipt".into(),
                    )
                    .into());
                }

                // Requirement content is unchanged; the case event is a changed
                // fact. Publish it atomically, and never duplicate it on replay.
                let digest = ticket_content_digest(&previous);
                record_changed(tx, workspace, id, &entry.at, &event_ref, &digest).await?;
                Ok(updated)
            })
            .await
    }
}

async fn append_judgment(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
    entry: &TicketCaseHistoryEntry,
    fingerprint: &str,
) -> Result<()> {
    let judgment = serde_json::to_string(entry)
        .map_err(|error| Error::Store(format!("cannot encode case judgment: {error}")))?;
    tx.execute(
        "INSERT INTO typed_ticket_case_history
             (workspace_id,ticket_id,ordinal,operation_key,request_fingerprint,judgment_json)
         SELECT $1,$2,COALESCE(MAX(ordinal),-1)+1,$3,$4,$5
         FROM typed_ticket_case_history WHERE workspace_id=$1 AND ticket_id=$2",
        &[
            &workspace,
            &id,
            &entry.operation_key,
            &fingerprint,
            &judgment,
        ],
    )
    .await
    .map_err(unavailable)?;
    // A reopen clears the resolution and current judgment, but not this ABA key.
    if !matches!(entry.action, TicketCaseAction::Reopen) {
        tx.execute(
            "INSERT INTO typed_ticket_case_metadata (workspace_id,ticket_id,closure_operation_key)
             VALUES ($1,$2,$3) ON CONFLICT (workspace_id,ticket_id) DO UPDATE
                SET closure_operation_key=EXCLUDED.closure_operation_key",
            &[&workspace, &id, &entry.operation_key],
        )
        .await
        .map_err(unavailable)?;
    }
    Ok(())
}

async fn append_event(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
    event: &TicketEvent,
) -> Result<String> {
    // Allocate under the parent Ticket lock, including any archived indexes.
    let row = tx
        .query_one(
            "WITH next AS (
                 SELECT COALESCE(MAX(event_index),-1)+1 AS idx FROM typed_ticket_events
                 WHERE workspace_id=$1 AND ticket_id=$2
             )
             INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,
                   author,at,status,from_state,to_state,reason,state_field,heading,body)
             SELECT $1,$2,idx,$2||':'||idx::text,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12 FROM next
             RETURNING event_index,event_ref",
            &[
                &workspace,
                &id,
                &event.kind.as_str(),
                &event.author,
                &event.at,
                &event.status,
                &event.from,
                &event.to,
                &event.reason,
                &event.state_field,
                &event.heading,
                &event.body.as_str(),
            ],
        )
        .await
        .map_err(unavailable)?;
    let index: i64 = row.try_get(0).map_err(unavailable)?;
    let event_ref = row.try_get(1).map_err(unavailable)?;
    let (keys, values): (Vec<_>, Vec<_>) = event
        .attributes
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .unzip();
    tx.execute(
        "INSERT INTO typed_ticket_event_attributes (workspace_id,ticket_id,event_index,key,value)
         SELECT $1,$2,$3,key,value FROM unnest($4::text[],$5::text[]) AS a(key,value)",
        &[&workspace, &id, &index, &keys, &values],
    )
    .await
    .map_err(unavailable)?;
    if !event.references.is_empty() {
        let (kinds, targets): (Vec<_>, Vec<_>) = event
            .references
            .iter()
            .map(|r| (r.kind.as_str(), r.target.as_str()))
            .unzip();
        tx.execute(
            "INSERT INTO typed_ticket_event_references (workspace_id,ticket_id,event_index,ordinal,kind,target)
             SELECT $1,$2,$3,n-1,kind,target
             FROM unnest($4::text[],$5::text[]) WITH ORDINALITY AS r(kind,target,n)",
            &[&workspace, &id, &index, &kinds, &targets],
        ).await.map_err(unavailable)?;
    }
    Ok(event_ref)
}
