//! Validate retained SQLite rows before the aggregate importer copies them as
//! history. Validate against the stored plan, not live execution authority.

use super::{
    MAX_ERROR_BYTES, MAX_RESPONSE_BYTES, MAX_RESPONSE_HEADER_BYTES, SavedEffect, bounded_outcome,
    consumer_key, decode, valid_identity, validate_key,
};
use crate::{Error, Result, plugin_plan::decode_stored_plugin_plan};
use rusqlite::Connection;
use server_api::{PluginConsumer, PluginEffectObservation, PluginHostErrorCode};

fn invalid() -> Error {
    Error::Store("inconsistent archived Plugin invocation or HTTPS effect receipt".into())
}

pub(crate) fn validate(conn: &Connection) -> Result<()> {
    validate_invocations(conn)?;
    validate_effects(conn)
}

fn validate_invocations(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT i.workspace_id, i.invocation_id, i.plan_id, i.plan_fingerprint,
            i.installation_id, i.runtime_id, i.worker_id, i.execution_json, i.consumer_key,
            i.consumer_json, i.created_at_ms, i.expires_at_ms, i.cancelled, i.expired,
            p.fingerprint, p.plan_json, p.pin_state
        FROM main.plugin_invocations i LEFT JOIN main.plugin_execution_plans p
          ON (p.workspace_id,p.plan_id)=(i.workspace_id,i.plan_id)
        ORDER BY i.workspace_id,i.plan_id",
    )?;
    // The outer join rejects dangling invocations rather than omitting them.
    let mut rows = stmt.query([])?;
    let mut previous = None;
    while let Some(row) = rows.next()? {
        let ws: String = row.get(0)?;
        let plan_id: String = row.get(2)?;
        if previous
            .as_ref()
            .is_none_or(|(saved_ws, saved_id, _): &(String, String, _)| {
                saved_ws != &ws || saved_id != &plan_id
            })
        {
            let plan = decode_stored_plugin_plan(
                &ws,
                &plan_id,
                Some((row.get(14)?, row.get(15)?, row.get(16)?)),
            )?;
            previous = Some((ws.clone(), plan_id.clone(), plan));
        }
        let (_, _, plan) = previous.as_ref().ok_or_else(invalid)?;
        let installation: String = row.get(4)?;
        let execution: crate::plugin_plan::HostExecutionIdentity =
            decode(&row.get::<_, String>(7)?)?;
        let consumer: PluginConsumer = decode(&row.get::<_, String>(9)?)?;
        let created: i64 = row.get(10)?;
        let expires: i64 = row.get(11)?;
        if !valid_identity(&ws, 512)
            || !valid_identity(&row.get::<_, String>(1)?, 512)
            || !valid_identity(&plan_id, 512)
            || !valid_identity(&installation, 512)
            || row.get::<_, String>(3)? != plan.fingerprint
            || row.get::<_, String>(5)? != execution.runtime_id
            || row.get::<_, String>(6)? != execution.worker_id
            || &execution != plan.plan.execution()
            || !plan
                .plan
                .plugins()
                .iter()
                .any(|pin| pin.installation_id() == installation)
            || row.get::<_, String>(8)? != consumer_key(&consumer)?
            || created < 0
            || expires <= created
            || !matches!(row.get::<_, i64>(12)?, 0 | 1)
            || !matches!(row.get::<_, i64>(13)?, 0 | 1)
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn validate_effects(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT r.effect_key,r.fingerprint,r.admitted_at_ms,r.state,r.response_status,
            r.response_headers,r.response_body,r.error_json,i.expires_at_ms,i.expired
         FROM main.plugin_effect_receipts r LEFT JOIN main.plugin_invocations i
           ON (r.workspace_id,r.invocation_id)=(i.workspace_id,i.invocation_id)",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let admitted: i64 = row.get(2)?;
        let expires: i64 = row.get(8)?;
        let invocation_expired: bool = row.get(9)?;
        let saved = SavedEffect {
            fingerprint: row.get(1)?,
            state: row.get(3)?,
            status: row.get(4)?,
            headers: row.get(5)?,
            body: row.get(6)?,
            error: row.get(7)?,
        };
        validate_key(&row.get::<_, String>(0)?, &saved.fingerprint)?;
        if admitted < 0
            || admitted >= expires
            || invocation_expired != (saved.state == "expired")
            || saved
                .headers
                .as_ref()
                .is_some_and(|s| s.len() > MAX_RESPONSE_HEADER_BYTES)
            || saved
                .body
                .as_ref()
                .is_some_and(|b| b.len() > MAX_RESPONSE_BYTES)
            || saved
                .error
                .as_ref()
                .is_some_and(|s| s.len() > MAX_ERROR_BYTES)
        {
            return Err(invalid());
        }
        let has_response = (
            saved.status.is_some(),
            saved.headers.is_some(),
            saved.body.is_some(),
        );
        let no_response = (false, false, false);
        match (saved.state.as_str(), has_response, saved.error.is_some()) {
            ("expired", r, false) if r == no_response => continue,
            ("pending", r, true) if r == no_response => {
                let result = saved.result()?;
                if !matches!(&result, Err(e) if e.code == PluginHostErrorCode::Indeterminate
                    && e.effect == PluginEffectObservation::Indeterminate)
                {
                    return Err(invalid());
                }
                bounded_outcome(&result)?;
            }
            ("completed", (true, true, true), false) => {
                bounded_outcome(&saved.result()?)?;
            }
            ("completed", r, true) if r == no_response => {
                bounded_outcome(&saved.result()?)?;
            }
            _ => return Err(invalid()),
        }
    }
    Ok(())
}
