//! Registration removal is a single SQLite effect, never a provider deletion.
//! Current and retained FK references deliberately prevent physical removal: we
//! do not erase evidence or rebind it to a later registration under the same key.
//! Unreferenced registrations can be removed; receipts retain their identity and
//! suppress automatic bootstrap import, but do not prevent explicit re-registration.
use super::*;
use server_api::{
    RepositoryUnregisterBlocker as Blocker, RepositoryUnregisterOutcome as Outcome,
    UnregisterWorkspaceRepositoryRequest, UnregisterWorkspaceRepositoryResponse,
};

#[cfg(test)]
#[path = "repository_unregistration_tests.rs"]
mod tests;

pub(super) const MIGRATION_NAME: &str = "Repository registration removal and immutable receipts";
pub(super) const SCHEMA: &str = include_str!("repository_unregistration.sql");

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 153 {
        return Err(Error::Store(
            "Repository unregistration requires schema 153".into(),
        ));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 153)?;
    tx.execute_batch(SCHEMA)?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(154,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 154)?;
    tx.commit()?;
    Ok(())
}

impl SqliteWorkspaceStore {
    pub(crate) fn repository_was_unregistered_impl(
        &self,
        workspace: &str,
        key: &str,
    ) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM repository_unregistration_receipts WHERE workspace_id=?1 AND repository_key=?2)",
            params![workspace,key], |row| row.get(0))?))
    }

    pub(crate) fn unregister_repository_impl(
        &self,
        workspace: &str,
        key: &str,
        actor_account_id: &str,
        request: &UnregisterWorkspaceRepositoryRequest,
        now: &str,
    ) -> Result<UnregisterWorkspaceRepositoryResponse> {
        server_api::validate_repository_key(key)
            .map_err(|error| Error::InvalidInput(error.to_string()))?;
        for (name, value) in [
            (
                "expected_registration_id",
                &request.expected_registration_id,
            ),
            ("operation_key", &request.operation_key),
        ] {
            if value.is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
                return Err(Error::InvalidInput(format!(
                    "{name} must contain 1..=128 non-control bytes"
                )));
            }
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let authorized: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM workspaces WHERE workspace_id=?1 AND owner_account_id=?2)", params![workspace,actor_account_id], |row| row.get(0))?;
            if !authorized {
                return Err(Error::WorkspacePermissionDenied("ManageRepositories requires the current Workspace owner account".into()));
            }
            let response = |outcome, blockers| UnregisterWorkspaceRepositoryResponse {
                workspace_id: workspace.into(), repository_key: key.into(),
                registration_id: request.expected_registration_id.clone(),
                operation_key: request.operation_key.clone(), outcome, blockers,
            };
            let saved: Option<(String,String)> = tx.query_row(
                "SELECT repository_key,registration_id FROM repository_unregistration_receipts WHERE workspace_id=?1 AND operation_key=?2",
                params![workspace,request.operation_key], |row| Ok((row.get(0)?,row.get(1)?))).optional()?;
            if let Some((saved_key, saved_id)) = saved {
                return Ok(response(if saved_key == key && saved_id == request.expected_registration_id { Outcome::Unregistered } else { Outcome::Conflict }, vec![]));
            }
            let Some(record) = read_repository_by_key(&tx, workspace, key)? else {
                return Ok(response(Outcome::Conflict, vec![]));
            };
            if record.repository_id != request.expected_registration_id {
                return Ok(response(Outcome::Conflict, vec![]));
            }
            let mut blockers = Vec::new();
            for (blocker, sql, identity) in [
                (Blocker::TicketTarget, "SELECT EXISTS(SELECT 1 FROM typed_ticket_targets WHERE workspace_id=?1 AND repository_key=?2)", key),
                (Blocker::MergeRequest, "SELECT EXISTS(SELECT 1 FROM merge_requests WHERE workspace_id=?1 AND repository_id=?2)", record.repository_id.as_str()),
                (Blocker::Artifact, "SELECT EXISTS(SELECT 1 FROM artifacts WHERE workspace_id=?1 AND repository_id=?2)", record.repository_id.as_str()),
                (Blocker::Workdir, "SELECT EXISTS(SELECT 1 FROM workdir_registry WHERE workspace_id=?1 AND repository_id=?2)", record.repository_id.as_str()),
                (Blocker::InProgressOperation, "SELECT EXISTS(SELECT 1 FROM workdir_create_operations WHERE workspace_id=?1 AND repository_id=?2 AND state='pending' UNION ALL SELECT 1 FROM workdir_removal_operations WHERE workspace_id=?1 AND repository_id=?2 AND state='pending')", record.repository_id.as_str()),
            ] {
                if tx.query_row(sql, params![workspace, identity], |row| row.get::<_, bool>(0))? {
                    blockers.push(blocker);
                }
            }
            if let Some(state) = crate::config_source::load_state(&tx, workspace)? {
                let evaluation = config_source::SnapshotEnvironment::new(state.snapshot)
                    .evaluate_contract(&state.contract)
                    .map_err(|_| Error::InvalidInput("Repair the current Workspace configuration before unregistering a Repository".into()))?;
                if evaluation.projections.iter().any(|projection| projection.data_json
                    .get("repository_access").and_then(serde_json::Value::as_object)
                    .is_some_and(|bindings| bindings.contains_key(key))) {
                    blockers.push(Blocker::ConfigurationBinding);
                }
            }
            if !blockers.is_empty() { return Ok(response(Outcome::Blocked, blockers)); }
            let record_json = serde_json::to_string(&record).map_err(|error| Error::Store(error.to_string()))?;
            tx.execute("INSERT INTO repository_unregistration_receipts(workspace_id,operation_key,repository_key,registration_id,registration_json,unregistered_by_account_id,unregistered_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![workspace,request.operation_key,key,record.repository_id,record_json,actor_account_id,now])?;
            tx.execute("DELETE FROM repositories WHERE workspace_id=?1 AND repository_id=?2", params![workspace,record.repository_id])?;
            tx.commit()?;
            Ok(response(Outcome::Unregistered, vec![]))
        })
    }
}
