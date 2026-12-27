//! Copy durable enrollment state, not the result of running enrollment maintenance.

use server_api::{RuntimeEnrollmentIntent, runtime_enrollment_id};

use super::*;
use crate::store::runtime_enrollment_store::{
    RECEIPT_RETENTION, intent_deadline, intent_deadline_within_future_window, validate_new_intent,
};

pub(super) const TABLES: &[Table] = &[
    table!(runtime_enrollment_clock: workspace_id Text, observed_at_unix Int),
    table!(runtime_enrollments: workspace_id Text, enrollment_id Text, expires_at_unix Int, intent_json Text, state Text, binding_id Text),
];

pub(super) fn validate(conn: &Connection) -> Result<()> {
    let mut query = conn.prepare(
        "SELECT e.workspace_id,e.enrollment_id,e.expires_at_unix,e.intent_json,e.state,e.binding_id,c.observed_at_unix
         FROM main.runtime_enrollments e LEFT JOIN main.runtime_enrollment_clock c USING (workspace_id)",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let id: String = row.get(1)?;
        let expires: i64 = row.get(2)?;
        let raw: String = row.get(3)?;
        let state: String = row.get(4)?;
        let binding: Option<String> = row.get(5)?;
        let clock: i64 = row
            .get::<_, Option<i64>>(6)?
            .ok_or_else(|| reject("Runtime enrollment is missing its Workspace clock"))?;
        let intent: RuntimeEnrollmentIntent = serde_json::from_str(&raw)
            .map_err(|_| reject("invalid SQLite Runtime enrollment intent"))?;
        if intent.workspace_id != workspace || runtime_enrollment_id(&intent) != id {
            return Err(reject("SQLite Runtime enrollment identity mismatch"));
        }
        if intent_deadline(&intent).ok() != Some(expires) {
            return Err(reject("SQLite Runtime enrollment deadline mismatch"));
        }
        if !intent_deadline_within_future_window(expires, clock)
            || expires <= clock.saturating_sub(RECEIPT_RETENTION)
        {
            return Err(reject(
                "SQLite Runtime enrollment falls outside its saved clock window",
            ));
        }
        // Compare against the saved watermark, not the importing machine's
        // clock. A pending row may be due to expire on the next product read.
        let valid_state = match state.as_str() {
            "pending" => binding.is_none() && validate_new_intent(&intent, clock).is_ok(),
            "expired" => binding.is_none() && expires <= clock,
            "rejected" => binding.is_none(),
            // A receipt can outlive the exact binding. The catalog's current
            // binding and legacy reauthorization fence remain authoritative.
            "approved" => binding.as_ref().is_some_and(|id| !id.is_empty()),
            _ => false,
        };
        if !valid_state {
            return Err(reject(
                "SQLite Runtime enrollment state, clock or binding mismatch",
            ));
        }
    }
    Ok(())
}
