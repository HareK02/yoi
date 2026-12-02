//! Grant-owned resource locators survive Worker/link deletion. They locate the
//! resource owner; only that owner can confirm resource absence.
use super::*;
use crate::grant_cleanup_operation::CleanupResourceTarget;

pub(super) const MIGRATION_NAME: &str =
    "External Workdir resource ownership and atomic revocation fence";
pub(super) const NEVER_ATTACHED: &str = r#"{"state":"never_attached"}"#;
pub(super) const SCHEMA: &str = r#"
ALTER TABLE external_workdir_grants ADD COLUMN resource_owner TEXT;
CREATE TRIGGER external_workdir_attach_fence_insert
BEFORE INSERT ON worker_workdir_links
WHEN NEW.unlinked_at IS NULL AND EXISTS (
    SELECT 1 FROM external_workdir_grants WHERE workspace_id=NEW.workspace_id
    AND workdir_id=NEW.workdir_id AND status IN ('revoked','expired'))
BEGIN SELECT RAISE(ABORT, 'External Workdir grant is terminal'); END;
CREATE TRIGGER external_workdir_attach_fence_update
BEFORE UPDATE OF workdir_id, workspace_id, runtime_id, worker_id, alias, connection_id, unlinked_at ON worker_workdir_links
WHEN NEW.unlinked_at IS NULL AND EXISTS (
    SELECT 1 FROM external_workdir_grants WHERE workspace_id=NEW.workspace_id
    AND workdir_id=NEW.workdir_id AND status IN ('revoked','expired'))
BEGIN SELECT RAISE(ABORT, 'External Workdir grant is terminal'); END;
CREATE TRIGGER external_workdir_owner_insert
AFTER INSERT ON worker_workdir_links WHEN NEW.unlinked_at IS NULL
BEGIN
    UPDATE external_workdir_grants SET resource_owner=json_object(
        'state','attached','target',json_object('worker',json_object(
        'runtime_id',NEW.runtime_id,'worker_id',NEW.worker_id),
        'alias',NEW.alias,'connection_id',NEW.connection_id))
    WHERE workspace_id=NEW.workspace_id AND workdir_id=NEW.workdir_id;
END;
CREATE TRIGGER external_workdir_owner_update
AFTER UPDATE OF workdir_id, workspace_id, runtime_id, worker_id, alias, connection_id, unlinked_at ON worker_workdir_links
WHEN NEW.unlinked_at IS NULL
BEGIN
    UPDATE external_workdir_grants SET resource_owner=json_object(
        'state','attached','target',json_object('worker',json_object(
        'runtime_id',NEW.runtime_id,'worker_id',NEW.worker_id),
        'alias',NEW.alias,'connection_id',NEW.connection_id))
    WHERE workspace_id=NEW.workspace_id AND workdir_id=NEW.workdir_id;
END;
"#;

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum ResourceOwner {
    NeverAttached,
    Attached { target: CleanupResourceTarget },
}

/// None is unknown legacy ownership; Some(None) is proven never attached.
pub(crate) fn read(
    conn: &Connection,
    workspace: &str,
    grant: &str,
) -> Result<Option<Option<CleanupResourceTarget>>> {
    let raw: Option<String> = conn.query_row(
        "SELECT resource_owner FROM external_workdir_grants WHERE workspace_id=?1 AND grant_id=?2",
        params![workspace, grant],
        |row| row.get(0),
    )?;
    raw.map(|raw| {
        match serde_json::from_str(&raw).map_err(|_| {
            Error::RegistryInconsistency("External Workdir resource owner cannot be read".into())
        })? {
            ResourceOwner::NeverAttached => Ok(None),
            ResourceOwner::Attached { target } => Ok(Some(target)),
        }
    })
    .transpose()
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 148 {
        return Err(Error::Store(
            "External Workdir ownership migration requires schema 148".into(),
        ));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 148)?;
    tx.execute_batch(SCHEMA)?;
    // Missing legacy history is not evidence that a grant was never attached.
    tx.execute_batch(
        r#"
        UPDATE external_workdir_grants SET resource_owner=(
            SELECT json_object('state','attached','target',json_object(
                'worker',json_object('runtime_id',runtime_id,'worker_id',worker_id),
                'alias',alias,'connection_id',connection_id))
            FROM worker_workdir_links
            WHERE workspace_id=external_workdir_grants.workspace_id
              AND workdir_id=external_workdir_grants.workdir_id
            ORDER BY linked_at DESC, rowid DESC LIMIT 1);
    "#,
    )?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(149,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 149)?;
    tx.commit()?;
    Ok(())
}
