//! Conversion of retained MR state for a fresh v15 catalog. Nothing here
//! invokes an MR command, observes a provider, issues a grant, or routes a
//! notification. Publication receipts from SQLite MR v17 are history only.

use chrono::DateTime;
use merge_request::{MergeRequestThreadEvent, Publication, PublicationOutcome};
use rusqlite::Connection;
use tokio_postgres::Transaction;

use super::{Rows, Table, reject, unavailable};
use crate::Result;

pub(super) const THREAD_EVENTS: &str = "merge_request_thread_events";
pub(super) const PUBLICATIONS: &str = "merge_request_publications";
pub(super) const SOURCE_OBSERVATIONS: &str = "merge_request_source_observations";
pub(super) const SOURCE_SEQUENCE: &str =
    "yoi_catalog.merge_request_source_observations_sequence_seq";

// The lifecycle insert guard reads its supporting thread rows. Defer only the
// back-reference to the MR being loaded, not the lifecycle/evidence guard or
// the other FK checks. Restore the product constraint before comparison.
pub(super) async fn defer_thread_fk(tx: &Transaction<'_>) -> Result<()> {
    tx.batch_execute(
        "ALTER TABLE yoi_catalog.merge_request_thread_events ALTER CONSTRAINT
            merge_request_thread_events_workspace_id_merge_request_id_fkey DEFERRABLE;
         SET CONSTRAINTS yoi_catalog.merge_request_thread_events_workspace_id_merge_request_id_fkey DEFERRED",
    )
    .await
    .map_err(unavailable)
}

pub(super) async fn restore_thread_fk(tx: &Transaction<'_>) -> Result<()> {
    tx.batch_execute(
        "SET CONSTRAINTS yoi_catalog.merge_request_thread_events_workspace_id_merge_request_id_fkey IMMEDIATE;
         ALTER TABLE yoi_catalog.merge_request_thread_events ALTER CONSTRAINT
            merge_request_thread_events_workspace_id_merge_request_id_fkey NOT DEFERRABLE",
    )
    .await
    .map_err(unavailable)
}

pub(super) async fn insert_table(tx: &Transaction<'_>, table: &Table, rows: &Rows) -> Result<()> {
    let guard = match table.name {
        PUBLICATIONS => "merge_request_publication_history_read_only",
        // Import the exact source ledger separately. Re-capturing from a
        // historical observation would incorrectly use today's MR owner.
        SOURCE_OBSERVATIONS => "notification_mr_source",
        _ => return table.insert(tx, rows).await,
    };
    if rows.is_empty() {
        return Ok(());
    }
    // Both changes are local to the fresh, uncommitted catalog. An insert
    // failure rolls back initialization, data, and trigger configuration.
    tx.batch_execute(&format!(
        "ALTER TABLE yoi_catalog.{} DISABLE TRIGGER {guard}",
        table.name
    ))
    .await
    .map_err(unavailable)?;
    table.insert(tx, rows).await?;
    tx.batch_execute(&format!(
        "ALTER TABLE yoi_catalog.{} ENABLE TRIGGER {guard}",
        table.name
    ))
    .await
    .map_err(unavailable)
}

pub(super) fn validate(conn: &Connection) -> Result<()> {
    // The common SQLite preflight already validates the stored states and the
    // lifecycle's retained result references. Check the product timestamp codec.
    let mut body = conn.prepare("SELECT created_at,updated_at FROM main.merge_requests")?;
    let mut bodies = body.query([])?;
    while let Some(row) = bodies.next()? {
        for col in [0, 1] {
            DateTime::parse_from_rfc3339(&row.get::<_, String>(col)?)
                .map_err(|_| reject("invalid SQLite merge_requests timestamp"))?;
        }
    }
    let mut thread = conn.prepare(
        "SELECT kind, payload_json, event_id, sequence, operation_id, created_at
         FROM main.merge_request_thread_events",
    )?;
    let mut events = thread.query([])?;
    while let Some(row) = events.next()? {
        use MergeRequestThreadEvent::*;
        let event = MergeRequestThreadEvent::decode_stored(
            &row.get::<_, String>(0)?,
            &row.get::<_, String>(1)?,
        )
        .map_err(|_| reject("invalid SQLite merge_request_thread_events payload"))?;
        let (id, op, at) = match &event {
            ReviewRequested(e) => (&e.event_id, None, e.created_at),
            Review(e) => (&e.event_id, None, e.created_at),
            ReviewRevoked(e) => (&e.event_id, None, e.created_at),
            ReviewCancelled(e) => (&e.event_id, None, e.created_at),
            Comment(e) => (&e.event_id, e.operation_id.as_deref(), e.created_at),
            Merge(e) => (&e.event_id, Some(e.operation_id.as_str()), e.created_at),
            WorkerAssigned(e) => (&e.event_id, Some(e.operation_id.as_str()), e.created_at),
        };
        let seq: i64 = row.get(3)?;
        if !(1..i64::MAX).contains(&seq)
            || seq as u64 != event.sequence()
            || *id != row.get::<_, String>(2)?
            || op != row.get::<_, Option<String>>(4)?.as_deref()
            || DateTime::parse_from_rfc3339(&row.get::<_, String>(5)?).ok() != Some(at.into())
        {
            return Err(reject(
                "SQLite merge_request_thread_events row and payload disagree",
            ));
        }
    }
    let mut history = conn.prepare(
        "SELECT workspace_id,operation_id,merge_request_id,repository_id,target,
                approval_event_id,confirmed,payload_json FROM main.merge_request_publications",
    )?;
    let mut receipts = history.query([])?;
    while let Some(row) = receipts.next()? {
        let receipt: Publication = serde_json::from_str(&row.get::<_, String>(7)?)
            .map_err(|_| reject("invalid SQLite merge_request_publications payload"))?;
        let binding = &receipt.binding;
        let confirmed = !matches!(receipt.outcome, PublicationOutcome::Unconfirmed {});
        for (col, expected) in [
            &binding.workspace_id,
            &binding.operation_id,
            &binding.merge_request_id,
            &binding.repository_id,
            &binding.target,
            &binding.approval_event_id,
        ]
        .into_iter()
        .enumerate()
        {
            if *expected != row.get::<_, String>(col)? {
                return Err(reject(
                    "SQLite merge_request_publications binding disagrees with its row",
                ));
            }
        }
        if i64::from(confirmed) != row.get::<_, i64>(6)? {
            return Err(reject(
                "SQLite merge_request_publications outcome disagrees with its row",
            ));
        }
    }
    // v15 has capture, not the legacy Worker delivery/acceptance protocol.
    // A source with no terminal suppression is not completed by conversion.
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.notification_sources s
           LEFT JOIN main.notification_decisions d ON d.source_sequence=s.sequence
           WHERE s.role='mr_worker' AND d.disposition IS NOT 'suppress')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(reject(
            "unsupported unsettled SQLite MR Worker notification; no delivery is resumed",
        ));
    }
    Ok(())
}
