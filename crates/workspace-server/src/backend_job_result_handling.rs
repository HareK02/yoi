//! Delivery responsibility is independent of immutable execution outcomes and
//! administrative removal. Rows reference the original attempt, never a new run.
use super::*;

pub(super) const MIGRATION_NAME: &str =
    "Backend Job result delivery independent of execution completion";
pub(super) const SCHEMA: &str = r#"
CREATE TABLE backend_job_result_handling (
    workspace_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('pending','failed','completed')),
    detail TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY(workspace_id,job_id,attempt_id),
    FOREIGN KEY(workspace_id,job_id,attempt_id) REFERENCES backend_job_attempts(workspace_id,job_id,attempt_id) ON DELETE CASCADE
);
CREATE TRIGGER backend_job_result_handling_completed
BEFORE UPDATE ON backend_job_result_handling WHEN OLD.state='completed'
BEGIN SELECT RAISE(ABORT,'result handling receipt is complete'); END;
"#;

pub(super) const CONVERGENCE_NAME: &str =
    "Ticket comment inputs and Job result delivery schema convergence";

pub(super) fn results_first_history(conn: &Connection, current: i64) -> Result<bool> {
    let history = workspace_schema_migration_history(conn)?;
    if let Some((_, name)) = history.iter().find(|(version, _)| *version == 153) {
        if name == MIGRATION_NAME {
            return Ok(true);
        }
        if current == 153 && name == SCHEMA_BASELINE_NAME {
            return table_exists(conn, "backend_job_result_handling");
        }
    }
    Ok(false)
}

pub(super) fn converge(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 153 {
        return Err(Error::Store(
            "Job result convergence requires schema 153".into(),
        ));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 153)?;
    if results_first_history(&tx, 153)? {
        ticket::migrate_historical_sqlite_ticket_schema_in_transaction(
            &tx,
            ticket::HistoricalTicketSchemaTarget::Comments19,
        )
        .map_err(|error| Error::Store(format!("Ticket comment input migration failed: {error}")))?;
    } else {
        install(&tx)?;
    }
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(154,?1)",
        [CONVERGENCE_NAME],
    )?;
    storage_formats::verify_history(&tx, 154)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn install(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA)?;
    install_notification_guard(conn)?;
    conn.execute("INSERT INTO backend_job_result_handling SELECT a.workspace_id,a.job_id,a.attempt_id,'pending',NULL,a.updated_at FROM backend_job_attempts a JOIN backend_jobs j USING(workspace_id,job_id) WHERE j.state IN ('completed','failed') AND a.attempt=j.current_attempt AND a.state IN ('completed','failed')", [])?;
    Ok(())
}

#[cfg(test)]
pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 152 {
        return Err(Error::Store(
            "Job result delivery requires schema 152".into(),
        ));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
    storage_formats::verify_history(&tx, 152)?;
    tx.execute_batch(SCHEMA)?;
    install_notification_guard(&tx)?;
    // This one-time adoption does not restart executions. The original attempts
    // remain the outcome authority, including failed/timeout results.
    tx.execute("INSERT INTO backend_job_result_handling SELECT a.workspace_id,a.job_id,a.attempt_id,'pending',NULL,a.updated_at FROM backend_job_attempts a JOIN backend_jobs j USING(workspace_id,job_id) WHERE j.state IN ('completed','failed') AND a.attempt=j.current_attempt AND a.state IN ('completed','failed')", [])?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(153,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 153)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn capture(
    conn: &Connection,
    workspace: &str,
    job: &str,
    attempt: &str,
    now: &str,
) -> Result<()> {
    conn.execute("INSERT OR IGNORE INTO backend_job_result_handling(workspace_id,job_id,attempt_id,state,updated_at) VALUES(?1,?2,?3,'pending',?4)", params![workspace,job,attempt,now])?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackendJobResultHandling {
    pub job_id: String,
    pub attempt_id: String,
    pub state: String,
    pub detail: Option<String>,
    pub updated_at: String,
}

impl SqliteWorkspaceStore {
    pub(crate) fn pending_job_results(
        &self,
        workspace: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<BackendJobResultHandling>> {
        self.with_conn(|conn| {
            let (job,attempt) = after.unwrap_or(("",""));
            let mut statement = conn.prepare("SELECT job_id,attempt_id,state,detail,updated_at FROM backend_job_result_handling WHERE workspace_id=?1 AND state!='completed' AND (job_id,attempt_id)>(?2,?3) ORDER BY job_id,attempt_id LIMIT ?4")?;
            Ok(statement.query_map(params![workspace,job,attempt,limit.clamp(1,100) as i64], |r| Ok(BackendJobResultHandling {job_id:r.get(0)?,attempt_id:r.get(1)?,state:r.get(2)?,detail:r.get(3)?,updated_at:r.get(4)?}))?.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub(crate) fn job_result_handling(
        &self,
        workspace: &str,
        job: &str,
        attempt: &str,
    ) -> Result<Option<BackendJobResultHandling>> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT job_id,attempt_id,state,detail,updated_at FROM backend_job_result_handling WHERE workspace_id=?1 AND job_id=?2 AND attempt_id=?3", params![workspace,job,attempt], |r| Ok(BackendJobResultHandling {job_id:r.get(0)?,attempt_id:r.get(1)?,state:r.get(2)?,detail:r.get(3)?,updated_at:r.get(4)?})).optional()?))
    }

    pub(crate) fn finish_job_result_handling(
        &self,
        workspace: &str,
        job: &str,
        attempt: &str,
        failure: Option<&str>,
        now: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE backend_job_result_handling SET state=?4,detail=?5,updated_at=?6 WHERE workspace_id=?1 AND job_id=?2 AND attempt_id=?3 AND state!='completed'", params![workspace,job,attempt,if failure.is_some(){"failed"}else{"completed"},failure,now])?;
            Ok(())
        })
    }
}

// Replace only the result-source gate. Existing delivery IDs, decisions and
// receipts are preserved; failed outcomes use the same bounded notification path.
pub(super) fn install_notification_guard(conn: &Connection) -> Result<()> {
    conn.execute_batch("DROP TRIGGER notification_job_source_guard;
    CREATE TRIGGER notification_job_source_guard BEFORE INSERT ON notification_sources WHEN NEW.role='backend_job' BEGIN
        SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM backend_job_attempts a
        WHERE a.workspace_id=NEW.workspace_id AND a.job_id=json_extract(NEW.facts_json,'$.backend_job.job_id') AND a.attempt_id=json_extract(NEW.facts_json,'$.backend_job.attempt_id')
        AND a.state IN ('completed','failed') AND a.result_digest IS json_extract(NEW.facts_json,'$.result_digest')
        AND EXISTS(SELECT 1 FROM backend_job_result_handling h WHERE h.workspace_id=a.workspace_id AND h.job_id=a.job_id AND h.attempt_id=a.attempt_id))
        THEN RAISE(ABORT,'Job notification requires a committed execution outcome') END;
    END;")?;
    Ok(())
}
