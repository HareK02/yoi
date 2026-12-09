//! Completed cleanup evidence is history, not a live sharing grant. Retirement
//! removes only Backend registrations; it never asks a provider to delete data.
use super::*;

pub(super) const MIGRATION_NAME: &str =
    "External Workdir completed cleanup receipts and registration retirement";
pub(super) const SCHEMA: &str = r#"
CREATE TABLE external_workdir_cleanup_receipts (
    workspace_id TEXT NOT NULL,
    grant_id TEXT NOT NULL,
    workdir_id TEXT NOT NULL,
    created_by TEXT NOT NULL,
    cleanup_document TEXT NOT NULL,
    response_json TEXT NOT NULL,
    connection_history_json TEXT NOT NULL,
    retired_at TEXT NOT NULL,
    PRIMARY KEY(workspace_id, grant_id),
    UNIQUE(workspace_id, workdir_id),
    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);
CREATE TRIGGER external_workdir_retired_grant_identity
BEFORE INSERT ON external_workdir_grants WHEN EXISTS (
    SELECT 1 FROM external_workdir_cleanup_receipts WHERE workspace_id=NEW.workspace_id
      AND (grant_id=NEW.grant_id OR workdir_id=NEW.workdir_id))
BEGIN SELECT RAISE(ABORT, 'External Workdir identity was retired'); END;
CREATE TRIGGER external_workdir_retired_registry_identity
BEFORE INSERT ON workdir_registry WHEN EXISTS (
    SELECT 1 FROM external_workdir_cleanup_receipts WHERE workspace_id=NEW.workspace_id AND workdir_id=NEW.workdir_id)
BEGIN SELECT RAISE(ABORT, 'External Workdir identity was retired'); END;
"#;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 151 {
        return Err(Error::Store(
            "External Workdir retirement requires schema 151".into(),
        ));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 151)?;
    tx.execute_batch(SCHEMA)?;
    // A legacy completed flag alone is not release evidence. The existing
    // cleanup driver first reconciles legacy completed rows by current owner,
    // session and Runtime observations, without dispatching a historical request.
    // Pending/unknown and legacy rows without a recoverable owner stay intact.
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(152,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 152)?;
    tx.commit()?;
    Ok(())
}

impl SqliteWorkspaceStore {
    pub(crate) fn completed_external_workdir_receipt_impl(
        &self,
        workspace: &str,
        grant: &str,
    ) -> Result<Option<(String, server_api::ExternalWorkdirGrantResponse)>> {
        self.with_conn(|conn| {
            let row: Option<(String, String)> = conn.query_row(
                "SELECT created_by,response_json FROM external_workdir_cleanup_receipts WHERE workspace_id=?1 AND grant_id=?2",
                params![workspace,grant], |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?;
            row.map(|(creator, raw)| Ok((creator, serde_json::from_str(&raw).map_err(|_| Error::RegistryInconsistency("External cleanup receipt cannot be read".into()))?))).transpose()
        })
    }

    pub(crate) fn retire_external_workdir_registration_impl(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        response: &server_api::ExternalWorkdirGrantResponse,
        now: &str,
    ) -> Result<bool> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let operation = expected.operation();
            let request = &operation.request;
            let current = crate::grant_cleanup_operation::read(&tx, &request.workspace_id, &request.grant_id)?;
            if !operation.settled || !operation.release_confirmed || current.as_ref() != Some(expected)
                || response.workspace_id != request.workspace_id || response.grant_id != request.grant_id
                || response.working_directory_id != request.working_directory_id
                || response.provider_instance_id != request.provider_instance_id || response.generation != request.grant_generation
                || !matches!(response.status.as_str(), "revoked" | "expired") || response.cleanup_state != "completed"
            {
                return Err(Error::WorkdirAttachmentConflict("External cleanup retirement preimage changed".into()));
            }
            managed_workdirs::require_managed_workdir_admission_on(&tx, &request.workspace_id,
                request.target.as_ref().map(|target| &target.worker), &[request.working_directory_id.as_str()], None)?;
            let occupied: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_workdir_links WHERE workspace_id=?1 AND workdir_id=?2 AND unlinked_at IS NULL)
                 OR EXISTS(SELECT 1 FROM worker_workdir_attachment_reservations WHERE workspace_id=?1 AND workdir_id=?2)",
                params![request.workspace_id,request.working_directory_id], |row| row.get(0))?;
            if occupied { return Ok(false); }
            let raw = serde_json::to_string(response).map_err(|_| Error::Store("External cleanup receipt encoding failed".into()))?;
            tx.execute(
                "INSERT INTO external_workdir_cleanup_receipts(workspace_id,grant_id,workdir_id,created_by,cleanup_document,response_json,connection_history_json,retired_at)
                 SELECT workspace_id,grant_id,workdir_id,created_by,cleanup_error,?3,
                   (SELECT json_group_array(json_object('grant_generation',grant_generation,'connection_generation',connection_generation,
                     'closed_reason',closed_reason,'failures_json',failures_json,'observed_at',observed_at))
                    FROM external_workdir_connection_observations o WHERE o.workspace_id=g.workspace_id AND o.grant_id=g.grant_id),?4
                 FROM external_workdir_grants g WHERE workspace_id=?1 AND grant_id=?2 AND cleanup_state='completed'",
                params![request.workspace_id,request.grant_id,raw,now])?;
            let removed = tx.execute(
                "DELETE FROM workdir_registry WHERE workspace_id=?1 AND workdir_id=?2 AND source_kind='external_grant' AND external_grant_id=?3",
                params![request.workspace_id,request.working_directory_id,request.grant_id])?;
            if removed != 1 { return Err(Error::RegistryInconsistency("External cleanup registry binding changed".into())); }
            tx.commit()?;
            Ok(true)
        })
    }
}
