//! Offline transfer of Service delivery state, not invocation or effect authority.

use super::{Kind, Rows, Source, Table, reject, unavailable};
use crate::Result;
use rusqlite::Connection;
use server_api::PluginTicketEventType;
use tokio_postgres::Transaction;

pub(super) const RELEASED_PROOFS: &str = "plugin_service_released_proofs";
const RELEASE_SEQUENCE: &str = "yoi_catalog.plugin_service_released_proofs_release_sequence_seq";

// Retain the source JSON bytes verbatim, including unknown diagnostic versions.
// The release ordinal is the intrinsic SQLite rowid, not released_at_ms.
pub(super) const TABLES: &[Table] = &[
    table!(plugin_service_consumers: workspace_id Text, consumer_id Text, runtime_id Text, worker_id Text,
        installation_id Text, plan_id Text, service_name Text, subscriptions_json Text,
        cursor Int, drain_through Int, lease_token Text, lease_until_ms Int, pause_reason Text,
        current_sequence Int, current_event_id Text, invocation_id Text, attempt Int32,
        next_attempt_ms Int, last_ack_event_id Text, last_outcome_json Text),
    table!(plugin_service_retention: workspace_id Text, removed_through Int),
    table!(plugin_service_released_proofs, Source::TableWithRowid(RELEASED_PROOFS, "release_sequence");
        workspace_id Text, consumer_id Text, lease_token Text, released_at_ms Int, release_sequence Int),
    table!(plugin_service_recovery_audit: workspace_id Text, operation_key Text, consumer_id Text,
        fingerprint Text, actor Text, reason Text, action_json Text, at_ms Int),
];

pub(super) struct ServiceState {
    tables: Vec<Rows>,
    release_next: i64,
    outbox_high_water: i64,
}

impl ServiceState {
    pub(super) fn read(conn: &Connection) -> Result<Self> {
        let tables = TABLES.iter().map(|t| t.read(conn)).collect::<Result<_>>()?;
        let mut consumers =
            conn.prepare("SELECT subscriptions_json FROM main.plugin_service_consumers")?;
        let mut rows = consumers.query([])?;
        while let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            let kinds = serde_json::from_str::<Vec<PluginTicketEventType>>(&raw)
                .map_err(|_| reject("unsupported SQLite Plugin Service subscriptions"))?;
            if !matches!(kinds.as_slice(), [_] | [_, _])
                || (kinds.len() == 2 && kinds[0] == kinds[1])
            {
                return Err(reject("unsupported SQLite Plugin Service subscriptions"));
            }
        }
        // A token cannot both represent the current lifetime and reconcile a
        // successful release of that same lifetime. Do not pick one preimage.
        let contradictory_proof: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM main.plugin_service_consumers c
               JOIN main.plugin_service_released_proofs p USING(workspace_id,consumer_id)
               WHERE c.lease_token=p.lease_token)",
            [],
            |row| row.get(0),
        )?;
        if contradictory_proof {
            return Err(reject(
                "SQLite Plugin Service lease is both current and released",
            ));
        }
        let released: i64 = conn.query_row(
            "SELECT coalesce(max(_rowid_),0) FROM main.plugin_service_released_proofs",
            [],
            |row| row.get(0),
        )?;
        let release_next = released
            .max(0)
            .checked_add(1)
            .ok_or_else(|| reject("SQLite Plugin Service release ordinal exhausted"))?;
        let outbox_high_water = conn.query_row(
            "SELECT max(
               coalesce((SELECT max(removed_through) FROM main.plugin_service_retention), 0),
               coalesce((SELECT max(cursor) FROM main.plugin_service_consumers), 0),
               coalesce((SELECT max(drain_through) FROM main.plugin_service_consumers), 0),
               coalesce((SELECT max(current_sequence) FROM main.plugin_service_consumers), 0))",
            [],
            |row| row.get(0),
        )?;
        Ok(Self {
            tables,
            release_next,
            outbox_high_water,
        })
    }

    pub(super) fn outbox_next(&self, source_watermark: Option<i64>) -> Result<i64> {
        // Preserve SQLite's AUTOINCREMENT state, even when every outbox row is
        // gone. No new event may reuse a position observed by a durable consumer.
        source_watermark
            .unwrap_or(0)
            .max(self.outbox_high_water)
            .checked_add(1)
            .ok_or_else(|| {
                reject("SQLite Ticket outbox allocator exhausted by retained Service state")
            })
    }

    pub(super) fn allocator(&self) -> (&'static str, i64, &'static str) {
        (
            RELEASE_SEQUENCE,
            self.release_next,
            "Plugin Service release",
        )
    }

    pub(super) async fn insert(&self, tx: &Transaction<'_>) -> Result<()> {
        for (table, rows) in TABLES.iter().zip(&self.tables) {
            table.insert(tx, rows).await?;
        }
        Ok(())
    }

    pub(super) async fn reconcile(&self, tx: &Transaction<'_>) -> Result<()> {
        if tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM yoi_catalog.plugin_service_delivery_attempts)",
                &[],
            )
            .await
            .map_err(unavailable)?
            .try_get::<_, bool>(0)
            .map_err(unavailable)?
        {
            return Err(reject(
                "PostgreSQL comparison mismatch in native Plugin Service delivery attempts",
            ));
        }
        for (table, rows) in TABLES.iter().zip(&self.tables) {
            table.reconcile(tx, rows).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "sqlite_plugin_service_import_tests.rs"]
mod tests;
