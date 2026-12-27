//! Retain the grant owner, exact cleanup checkpoint and connection evidence.
//! Copying these rows does not register a provider or dispatch deferred cleanup.

use rusqlite::params;
use serde::Deserialize;
use server_api::{ExternalWorkdirConnectionClosedReason, ExternalWorkdirGrantResponse};

use super::{Connection, Kind, Result, Source, Table, reject};
use crate::grant_cleanup_operation::{
    CleanupRequest, LoadedCleanupOperation, decode_intent, decode_resource_owner,
    legacy_observation_only,
};

pub(super) const GRANTS: &str = "external_workdir_grants";
pub(super) const OBSERVATIONS: &str = "external_workdir_connection_observations";
pub(super) const OBSERVATION_SEQUENCE: &str =
    "yoi_catalog.external_workdir_connection_observations_observation_id_seq";

pub(super) const TABLES: &[Table] = &[
    table!(external_workdir_grants: grant_id Text, workspace_id Text, workdir_id Text, provider_instance_id Text, display_name Text, permissions Text, created_by Text, created_at Text, expires_at Text, generation Int, status Text, updated_at Text, cleanup_state Text, cleanup_error Text, cleanup_updated_at Text, session_credential_digest Text, reconnect_deadline_at Text, resource_owner Text),
    table!(external_workdir_connection_observations: observation_id Int, workspace_id Text, grant_id Text, provider_instance_id Text, grant_generation Int, connection_generation Int, closed_reason Text, failures_json Text, observed_at Text),
    table!(external_workdir_cleanup_receipts: workspace_id Text, grant_id Text, workdir_id Text, created_by Text, cleanup_document Text, response_json Text, connection_history_json Text, retired_at Text),
];

/// SQLite uses an ordinary ROWID, not AUTOINCREMENT. No surviving row can be
/// overwritten by the first native observation after conversion.
pub(super) fn next_observation(conn: &Connection) -> Result<i64> {
    let last: i64 = conn.query_row(
        "SELECT COALESCE(MAX(observation_id),0) FROM main.external_workdir_connection_observations",
        [],
        |r| r.get(0),
    )?;
    last.checked_add(1)
        .ok_or_else(|| reject("External Workdir observation ID space exhausted"))
}

fn invalid_identity() -> crate::Error {
    reject("External Workdir grant and registration identities disagree")
}

fn invalid_cleanup() -> crate::Error {
    reject("External Workdir cleanup checkpoint does not match its grant or receipt")
}

fn invalid_observation() -> crate::Error {
    reject("External Workdir connection observation does not match its grant history")
}

fn terminal(status: &str) -> bool {
    matches!(status, "expired" | "revoked")
}

fn binding_matches(
    req: &CleanupRequest,
    workspace: &str,
    grant: &str,
    workdir: &str,
    provider: &str,
    generation: u64,
) -> bool {
    req.workspace_id == workspace
        && req.grant_id == grant
        && req.working_directory_id == workdir
        && req.provider_instance_id == provider
        && req.grant_generation == generation
}

pub(super) fn validate(conn: &Connection) -> Result<()> {
    for (sql, error) in [
        (
            "SELECT EXISTS(SELECT 1 FROM main.external_workdir_grants g WHERE NOT EXISTS(
                SELECT 1 FROM main.workdir_registry w WHERE w.source_kind='external_grant'
                AND (w.workspace_id,w.workdir_id,w.external_grant_id)=(g.workspace_id,g.workdir_id,g.grant_id)))
             OR EXISTS(SELECT 1 FROM main.workdir_registry w WHERE w.source_kind='external_grant' AND NOT EXISTS(
                SELECT 1 FROM main.external_workdir_grants g
                WHERE (w.workspace_id,w.workdir_id,w.external_grant_id)=(g.workspace_id,g.workdir_id,g.grant_id)))",
            invalid_identity(),
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.external_workdir_cleanup_receipts r WHERE
                EXISTS (SELECT 1 FROM main.workdir_registry w WHERE (w.workspace_id,w.workdir_id)=(r.workspace_id,r.workdir_id))
                OR EXISTS (SELECT 1 FROM main.external_workdir_grants g WHERE g.workspace_id=r.workspace_id
                    AND (g.grant_id=r.grant_id OR g.workdir_id=r.workdir_id)))",
            reject("retired External Workdir identity overlaps a live registration"),
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.external_workdir_connection_observations o
              JOIN main.external_workdir_grants g USING (workspace_id,grant_id)
              WHERE o.observation_id<=0 OR o.grant_generation>g.generation
                 OR (o.grant_generation=g.generation AND o.provider_instance_id<>g.provider_instance_id))",
            invalid_observation(),
        ),
    ] {
        if conn.query_row(sql, [], |r| r.get::<_, bool>(0))? {
            return Err(error);
        }
    }
    validate_grants(conn)?;
    validate_receipts(conn)
}

fn validate_grants(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT workspace_id,grant_id,workdir_id,provider_instance_id,generation,status,
                cleanup_state,cleanup_error,resource_owner,expires_at,reconnect_deadline_at
         FROM main.external_workdir_grants",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (workspace, grant, workdir, provider): (String, String, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
        let generation: u64 = row.get(4)?;
        let status: String = row.get(5)?;
        let state: String = row.get(6)?;
        let raw: Option<String> = row.get(7)?;
        let owner: Option<String> = row.get(8)?;
        for index in [9, 10] {
            if let Some(raw) = row.get::<_, Option<String>>(index)? {
                chrono::DateTime::parse_from_rfc3339(&raw)
                    .map_err(|_| reject("External Workdir grant has an invalid deadline"))?;
            }
        }
        let invalid_owner = || reject("External Workdir resource owner disagrees with saved links");
        let owner = decode_resource_owner(owner.as_deref()).map_err(|_| invalid_owner())?;
        let target = owner.as_ref().and_then(|owner| owner.target.as_ref());
        let mut links = conn.prepare(
            "SELECT runtime_id,worker_id,alias,connection_id,unlinked_at
             FROM main.worker_workdir_links WHERE workspace_id=?1 AND workdir_id=?2",
        )?;
        let mut links = links.query(params![workspace, workdir])?;
        let mut has_live_link = false;
        while let Some(link) = links.next()? {
            // Even a detached link disproves 'never attached'. A historical
            // locator can outlive a missing Worker, but a live link must match.
            if owner.as_ref().is_some_and(|owner| owner.target.is_none()) {
                return Err(invalid_owner());
            }
            if link.get::<_, Option<String>>(4)?.is_none() {
                has_live_link = true;
                let Some(target) = target else {
                    return Err(invalid_owner());
                };
                if target.worker.runtime_id != link.get::<_, String>(0)?
                    || target.worker.worker_id != link.get::<_, String>(1)?
                    || target.alias != link.get::<_, String>(2)?
                    || target.connection_id != link.get::<_, String>(3)?
                {
                    return Err(invalid_owner());
                }
            }
        }
        if !terminal(&status) {
            if state != "not_required" || raw.is_some() {
                return Err(invalid_cleanup());
            }
        } else if legacy_observation_only(raw.as_deref()) {
            // NULL/category-only legacy evidence is retained verbatim; neither
            // its state label nor an absent locator implies confirmed release.
        } else if let Some(intent) = decode_intent(raw.clone()).map_err(|_| invalid_cleanup())? {
            if state != "pending"
                || !intent.matches_binding(&workspace, &grant, &provider, generation, &workdir)
                || (owner.is_some()
                    && intent.resource_snapshot_known()
                    && intent.resource_target() != target)
            {
                return Err(invalid_cleanup());
            }
        } else {
            let saved = LoadedCleanupOperation::decode(raw.ok_or_else(invalid_cleanup)?)
                .map_err(|_| invalid_cleanup())?;
            let op = saved.operation();
            // Release confirmation requires the active link to be gone. The
            // terminal grant fence prohibits creating another one afterward.
            if op.release_confirmed && has_live_link {
                return Err(reject(
                    "External Workdir cleanup confirms release while a live link remains",
                ));
            }
            if !binding_matches(
                &op.request,
                &workspace,
                &grant,
                &workdir,
                &provider,
                generation,
            ) || state != if op.settled { "completed" } else { "pending" }
            {
                return Err(invalid_cleanup());
            }
            if let Some(owner) = &owner {
                let matches = match (&owner.target, &op.request.target) {
                    (None, None) => true,
                    (Some(a), Some(b)) => {
                        a.worker == b.worker
                            && a.alias == b.alias
                            && a.connection_id == b.connection_id
                    }
                    _ => false,
                };
                if !matches {
                    return Err(invalid_cleanup());
                }
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct SavedObservation {
    grant_generation: u64,
    connection_generation: u64,
    closed_reason: ExternalWorkdirConnectionClosedReason,
    failures_json: Option<String>,
    #[serde(rename = "observed_at")]
    _observed_at: String,
}

fn validate_receipts(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT workspace_id,grant_id,workdir_id,cleanup_document,response_json,connection_history_json
         FROM main.external_workdir_cleanup_receipts",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (workspace, grant, workdir): (String, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?);
        let saved = LoadedCleanupOperation::decode(row.get(3)?).map_err(|_| invalid_cleanup())?;
        let response: ExternalWorkdirGrantResponse =
            serde_json::from_str(&row.get::<_, String>(4)?).map_err(|_| invalid_cleanup())?;
        let op = saved.operation();
        if response.workspace_id != workspace
            || response.grant_id != grant
            || response.working_directory_id != workdir
            || !terminal(&response.status)
            || response.cleanup_state != "completed"
            || !op.settled
            || !op.release_confirmed
            || !binding_matches(
                &op.request,
                &workspace,
                &grant,
                &workdir,
                &response.provider_instance_id,
                response.generation,
            )
        {
            return Err(invalid_cleanup());
        }
        let history: Vec<SavedObservation> =
            serde_json::from_str(&row.get::<_, String>(5)?).map_err(|_| invalid_observation())?;
        for sample in history {
            if sample.grant_generation == 0
                || sample.grant_generation > response.generation
                || i64::try_from(sample.connection_generation).is_err()
                || (sample.connection_generation != sample.grant_generation
                    && !(matches!(
                        sample.closed_reason,
                        ExternalWorkdirConnectionClosedReason::ActivationFailed
                    ) && sample.grant_generation.checked_add(1)
                        == Some(sample.connection_generation)))
                || sample
                    .failures_json
                    .as_ref()
                    .is_some_and(|raw| raw.len() > 262_144)
            {
                return Err(invalid_observation());
            }
        }
    }
    Ok(())
}
