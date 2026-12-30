//! Preflight for the legacy lifecycle delivery ledger.
//!
//! A prepared request without an exact saved acknowledgement can be at any
//! point between preparation and Runtime acceptance. In particular the Runtime
//! can have accepted it and evicted the receipt from its bounded window. Never
//! turn that case into an unaccepted delivery that can be replayed.
use super::{Connection, Result, reject};

/// Keep the sealed archive interface conservative. The stopped-source
/// workflow instead preserves indeterminate requests without adding ACKs.
pub(super) fn reject_unproven_acceptances(conn: &Connection) -> Result<()> {
    let indeterminate = conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM main.notification_requests r
             JOIN main.notification_decisions d USING (workspace_id, delivery_id)
             JOIN main.notification_sources s ON s.sequence = d.source_sequence
             WHERE s.role = 'worker_lifecycle'
               AND NOT EXISTS (
                   SELECT 1 FROM main.notification_acknowledgements a
                   WHERE a.workspace_id = r.workspace_id AND a.delivery_id = r.delivery_id
                     AND a.target_json = r.target_json
               )
         )",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if indeterminate {
        return Err(reject(
            "indeterminate Worker lifecycle delivery acceptance: prepared request has no verified receipt; will not resend or acknowledge",
        ));
    }
    Ok(())
}

use super::{Cell, Kind, OptionalExtension, Rows, Source, Table, Transaction};
use crate::store::{
    TicketWorkerNotificationTarget, WorkerLifecycleNotification,
    worker_lifecycle_notifications::grant,
};
use worker_runtime::fs_store::FencedLifecycleReceiptSource;

const OFFERS: Table = table!(worker_lifecycle_scan_offers:
    workspace_id Text, grant_id Text, last_offered Int, run_cursor_json Text, stop_after Text);
const REQUESTS: Table = table!(worker_lifecycle_notification_requests, Source::Empty;
    workspace_id Text, delivery_id Text, content Text, target_json Text);
const ACKS: Table = table!(worker_lifecycle_notification_acknowledgements, Source::Empty;
    workspace_id Text, delivery_id Text, accepted_session_id Text, accepted_segment_id Text);

#[derive(Default)]
pub(super) struct Snapshot {
    offers: Rows,
    requests: Rows,
    acks: Rows,
}

fn unknown() -> crate::Error {
    reject("indeterminate Worker lifecycle delivery acceptance; will not resend or acknowledge")
}

impl Snapshot {
    pub(super) fn read(
        conn: &Connection,
        sources: Option<&[FencedLifecycleReceiptSource]>,
    ) -> Result<Self> {
        let offers = OFFERS.read(conn)?;
        for offer in &offers {
            let [
                Cell::Text(Some(workspace)),
                Cell::Text(Some(id)),
                Cell::Int(Some(tick)),
                ..,
            ] = &offer[..]
            else {
                return Err(unknown());
            };
            if *tick < 0 || grant(conn, workspace, id).is_err() {
                return Err(unknown());
            }
        }
        let mut this = Self {
            offers,
            ..Self::default()
        };
        let mut stmt = conn.prepare(
            "SELECT s.workspace_id,s.input_event_id,s.kind,s.mr_owner_operation_id,s.facts_json,
                    d.workspace_id,d.delivery_id,d.disposition,d.purpose,r.content,r.target_json,a.target_json,
                    s.actor,s.event_index
             FROM main.notification_sources s
             LEFT JOIN main.notification_decisions d ON s.sequence=d.source_sequence
             LEFT JOIN main.notification_requests r ON (r.workspace_id,r.delivery_id)=(d.workspace_id,d.delivery_id)
             LEFT JOIN main.notification_acknowledgements a ON (a.workspace_id,a.delivery_id)=(r.workspace_id,r.delivery_id)
             WHERE s.role='worker_lifecycle'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let workspace: String = row.get(0)?;
            let id: String = row.get(1)?;
            let kind: String = row.get(2)?;
            let owner: String = row.get(3)?;
            let facts: String = row.get(4)?;
            let decision_workspace: Option<String> = row.get(5)?;
            let decision_delivery: Option<String> = row.get(6)?;
            let disposition: Option<String> = row.get(7)?;
            let purpose: Option<String> = row.get(8)?;
            let content: Option<String> = row.get(9)?;
            let target: Option<String> = row.get(10)?;
            let ack: Option<String> = row.get(11)?;
            let actor: Option<String> = row.get(12)?;
            let event_index: Option<i64> = row.get(13)?;
            let source: WorkerLifecycleNotification =
                serde_json::from_str(&facts).map_err(|_| unknown())?;
            let saved_grant = grant(conn, &workspace, &source.grant_id).map_err(|_| unknown())?;
            // Validate the spawn-time origin independently of any delivery target.
            let original = WorkerLifecycleNotification::from_event(&saved_grant, &source.event)
                .map_err(|_| unknown())?;
            if kind != "worker_lifecycle"
                || !owner.is_empty()
                || actor.is_some()
                || event_index.is_some()
                || decision_workspace.as_deref() != Some(&workspace)
                || decision_delivery.as_deref() != Some(&id)
                || purpose.as_deref() != Some("attention")
                || original.delivery_id != id
                || serde_json::to_string(&original).map_err(|_| unknown())? != facts
            {
                return Err(unknown());
            }
            match (disposition.as_deref(), content, target, ack) {
                // An unprepared decision has no fixed recipient or acceptance.
                (Some("suppress" | "deliver"), None, None, None) => (),
                (Some("deliver"), Some(content), Some(target_json), ack) => {
                    if content.is_empty() || content.len() > 8192 || content.contains('\0') {
                        return Err(unknown());
                    }
                    let target: TicketWorkerNotificationTarget =
                        serde_json::from_str(&target_json).map_err(|_| unknown())?;
                    if target.worker.runtime_id.is_empty()
                        || target.worker.worker_id.is_empty()
                        || target.authentication_binding_id.is_empty()
                    {
                        return Err(unknown());
                    }
                    // Preparation can fix a new delivery to an authorized Subject
                    // successor. Preserve an exact saved ack as historical evidence;
                    // otherwise verify only against the saved target and binding,
                    // never the spawn parent or a newly resolved recipient.
                    let acceptance = match (ack.as_deref(), sources) {
                        (Some(saved), _) if saved == target_json => Some((None, None)),
                        (Some(_), _) => return Err(unknown()),
                        // Without receipt authority, this immutable request is
                        // indeterminate, not evidence of non-acceptance. The
                        // product does not dispatch from this ledger.
                        (None, None) => None,
                        (None, Some(sources)) => {
                            let public_key: String = conn
                                .query_row(
                                    "SELECT public_key FROM main.workspace_runtime_bindings
                                 WHERE workspace_id=?1 AND runtime_id=?2 AND binding_id=?3
                                   AND authentication_mode='workspace_identity'",
                                    (
                                        &workspace,
                                        &target.worker.runtime_id,
                                        &target.authentication_binding_id,
                                    ),
                                    |row| row.get(0),
                                )
                                .optional()?
                                .ok_or_else(unknown)?;
                            let worker_id =
                                target.worker.worker_id.parse().map_err(|_| unknown())?;
                            let mut candidates = sources.iter().filter(|source| {
                                source.matches_identity(&target.worker.runtime_id, &public_key)
                            });
                            let original = candidates.next().ok_or_else(unknown)?;
                            if candidates.next().is_some() {
                                return Err(unknown());
                            }
                            let receipt = original
                                .verify_acceptance(
                                    &workspace,
                                    &target.worker.runtime_id,
                                    &public_key,
                                    worker_id,
                                    &id,
                                    &content,
                                )
                                .map_err(|_| unknown())?;
                            Some((
                                Some(receipt.session_id.to_string()),
                                Some(receipt.segment_id.to_string()),
                            ))
                        }
                    };
                    if let Some((session, segment)) = acceptance {
                        this.acks.push(vec![
                            Cell::Text(Some(workspace.clone())),
                            Cell::Text(Some(id.clone())),
                            Cell::Text(session),
                            Cell::Text(segment),
                        ]);
                    }
                    this.requests.push(vec![
                        Cell::Text(Some(workspace)),
                        Cell::Text(Some(id)),
                        Cell::Text(Some(content)),
                        Cell::Text(Some(target_json)),
                    ]);
                }
                // Missing decisions and contradictory request/ACK evidence
                // are not states produced by the SQLite writer.
                _ => return Err(unknown()),
            }
        }
        this.requests.sort_unstable();
        this.acks.sort_unstable();
        Ok(this)
    }

    pub(super) async fn insert(&self, tx: &Transaction<'_>) -> Result<()> {
        OFFERS.insert(tx, &self.offers).await?;
        REQUESTS.insert(tx, &self.requests).await?;
        ACKS.insert(tx, &self.acks).await
    }

    pub(super) async fn reconcile(&self, tx: &Transaction<'_>) -> Result<()> {
        OFFERS.reconcile(tx, &self.offers).await?;
        REQUESTS.reconcile(tx, &self.requests).await?;
        ACKS.reconcile(tx, &self.acks).await
    }
}
