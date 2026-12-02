//! Append-only Worker participation evidence, independent of responsibility, Runtime,
//! registry existence, execution, attachments and grants. Repeated relations are distinct.
//! Host authentication and Ticket authorization must precede reads and writes, including
//! replay. The trusted source passed here must be a stable authenticated identity, not
//! mutable assignment/liveness context or a field accepted from a public request.
//!
//! A single immutable row is both relation and exact-replay receipt. No pending claim
//! or external side effect exists. Legacy assignment identities/roles retain their own
//! provenance and original actor/time; assignment operations are never read as success.
//! While legacy assignment writers remain, an owning AFTER INSERT trigger captures
//! each new Worker-principal identity in the same transaction. Migration backfills
//! pre-existing identities only; neither path infers current responsibility or liveness.

use super::*;

#[cfg(test)]
#[path = "related_workers_tests.rs"]
mod tests;

pub(crate) const SCHEMA_SQL: &str = include_str!("related_workers.sql");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketRelatedWorkerAddRequest {
    pub runtime_id: String,
    pub worker_id: String,
    pub operation_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TicketRelatedWorkerProvenance {
    Added {
        operation_key: String,
    },
    /// Historical role is evidence only, never a current responsibility/review grant.
    LegacyAssignment {
        assignment_id: String,
        role: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TicketRelatedWorkerRecord {
    pub workspace_id: String,
    pub ticket_id: String,
    pub record_id: String,
    pub runtime_id: String,
    pub worker_id: String,
    pub actor: String,
    pub at: String,
    pub provenance: TicketRelatedWorkerProvenance,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketRelatedWorkersQuery {
    pub cursor: Option<String>,
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
}

/// Live ascending record-ID keyset page, not an insertion-order or liveness snapshot.
/// Concurrent additions with IDs before the cursor are visible only on a fresh query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TicketRelatedWorkersPage {
    pub workspace_id: String,
    pub ticket_id: String,
    pub items: Vec<TicketRelatedWorkerRecord>,
    pub next_cursor: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    workspace_id: String,
    ticket_id: String,
    after_record_id: String,
}

impl SqliteTicketBackend {
    /// Trusted callers supply the authenticated actor/source after Host authorization.
    /// This does not require or create a live Worker or current Ticket assignment.
    pub fn add_related_worker(
        &self,
        id: TicketIdOrSlug,
        request: TicketRelatedWorkerAddRequest,
        source_context: &serde_json::Value,
        actor: &str,
    ) -> Result<TicketRelatedWorkerRecord> {
        self.with_write(|conn| {
            let ticket_id = self.resolve_ticket_id(conn, id)?;
            sqlite_ticket_add_related_worker_in_transaction(
                conn,
                &self.workspace_id,
                &ticket_id,
                &request,
                source_context,
                actor,
            )
        })
    }

    pub fn related_workers(
        &self,
        id: TicketIdOrSlug,
        query: TicketRelatedWorkersQuery,
    ) -> Result<TicketRelatedWorkersPage> {
        let conn = self.open_connection()?;
        conn.execute_batch("BEGIN").map_err(sqlite_err)?;
        let result = (|| {
            let ticket_id = self.resolve_ticket_id(&conn, id)?;
            sqlite_ticket_related_workers(&conn, &self.workspace_id, &ticket_id, query)
        })();
        finish_sqlite_transaction(&conn, result)
    }
}

fn require_ticket(conn: &Connection, workspace: &str, ticket: &str) -> Result<()> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM typed_tickets WHERE workspace_id=?1 AND ticket_id=?2)",
            params![workspace, ticket],
            |row| row.get(0),
        )
        .map_err(sqlite_err)?;
    if exists {
        Ok(())
    } else {
        Err(TicketError::NotFound(ticket.into()))
    }
}

fn read_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<TicketRelatedWorkerRecord> {
    let provenance: String = row.get(7)?;
    Ok(TicketRelatedWorkerRecord {
        workspace_id: row.get(0)?,
        ticket_id: row.get(1)?,
        record_id: row.get(2)?,
        runtime_id: row.get(3)?,
        worker_id: row.get(4)?,
        actor: row.get(5)?,
        at: row.get(6)?,
        provenance: serde_json::from_str(&provenance).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
    })
}

/// Host owns the write transaction (normally IMMEDIATE), schema composition and
/// current authorization, also on replay. The single INSERT is atomic even if a
/// Host catches an error and commits other work. This helper never commits Host work.
pub fn sqlite_ticket_add_related_worker_in_transaction(
    conn: &Connection,
    workspace_id: &str,
    ticket_id: &str,
    request: &TicketRelatedWorkerAddRequest,
    source_context: &serde_json::Value,
    actor: &str,
) -> Result<TicketRelatedWorkerRecord> {
    if conn.is_autocommit() {
        return Err(TicketError::Conflict(
            "related Worker addition requires a Host transaction".into(),
        ));
    }
    for value in [
        workspace_id,
        ticket_id,
        &request.runtime_id,
        &request.worker_id,
        &request.operation_key,
        actor,
    ] {
        if value.trim().is_empty() || value.len() > 1024 || value.chars().any(char::is_control) {
            return Err(TicketError::Conflict("related Worker identities must be nonempty, without controls and at most 1024 bytes".into()));
        }
    }
    if !source_context.is_object()
        || source_context
            .as_object()
            .is_some_and(|source| source.is_empty())
    {
        return Err(TicketError::Conflict(
            "related Worker addition requires authenticated source context".into(),
        ));
    }
    let input = serde_json::to_string(request).map_err(sqlite_err)?;
    let source = serde_json::to_string(source_context).map_err(sqlite_err)?;
    let saved: Option<(TicketRelatedWorkerRecord,String,String)> = conn.query_row(
        "SELECT workspace_id,ticket_id,record_id,runtime_id,worker_id,actor,at,provenance_json,input_json,source_context_json
         FROM typed_ticket_related_workers WHERE workspace_id=?1 AND operation_key=?2",
        params![workspace_id,request.operation_key],
        |row| Ok((read_record(row)?,row.get(8)?,row.get(9)?)),
    ).optional().map_err(sqlite_err)?;
    if let Some((record, original_input, original_source)) = saved {
        if record.ticket_id != ticket_id
            || record.actor != actor
            || original_input != input
            || original_source != source
        {
            return Err(TicketError::OperationFingerprintMismatch {
                operation_key: request.operation_key.clone(),
            });
        }
        return Ok(record);
    }
    require_ticket(conn, workspace_id, ticket_id)?;
    let millis = unix_epoch_millis_now().map_err(sqlite_err)?;
    let id = allocate_record_id(millis, |candidate| {
        conn.query_row("SELECT EXISTS(SELECT 1 FROM typed_ticket_related_workers WHERE workspace_id=?1 AND record_id=?2)",
            params![workspace_id,format!("related:{candidate}")], |row| row.get::<_,bool>(0)).unwrap_or(true)
    }).map_err(sqlite_err)?;
    let record = TicketRelatedWorkerRecord {
        workspace_id: workspace_id.into(),
        ticket_id: ticket_id.into(),
        record_id: format!("related:{id}"),
        runtime_id: request.runtime_id.clone(),
        worker_id: request.worker_id.clone(),
        actor: actor.into(),
        at: now_utc(),
        provenance: TicketRelatedWorkerProvenance::Added {
            operation_key: request.operation_key.clone(),
        },
    };
    conn.execute(
        "INSERT INTO typed_ticket_related_workers(workspace_id,record_id,ticket_id,runtime_id,worker_id,actor,at,provenance_json,operation_key,input_json,source_context_json)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![workspace_id,record.record_id,ticket_id,record.runtime_id,record.worker_id,actor,record.at,
            serde_json::to_string(&record.provenance).map_err(sqlite_err)?,request.operation_key,input,source],
    ).map_err(sqlite_err)?;
    Ok(record)
}

/// Host authorizes the addressed Ticket before calling. No current-assignment or
/// live-registry join is performed. Limits outside 1..=100 and foreign cursors fail.
pub fn sqlite_ticket_related_workers(
    conn: &Connection,
    workspace_id: &str,
    ticket_id: &str,
    query: TicketRelatedWorkersQuery,
) -> Result<TicketRelatedWorkersPage> {
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(TicketError::Conflict(
            "related Workers limit must be 1..=100".into(),
        ));
    }
    let after = query
        .cursor
        .map(|cursor| {
            if cursor.len() > 16384 {
                return Err(TicketError::Conflict(
                    "invalid related Workers cursor".into(),
                ));
            }
            let cursor: Cursor = serde_json::from_str(&cursor)
                .map_err(|_| TicketError::Conflict("invalid related Workers cursor".into()))?;
            if cursor.workspace_id != workspace_id || cursor.ticket_id != ticket_id {
                return Err(TicketError::Conflict(
                    "related Workers cursor scope mismatch".into(),
                ));
            }
            Ok(cursor.after_record_id)
        })
        .transpose()?;
    require_ticket(conn, workspace_id, ticket_id)?;
    let mut statement = conn
        .prepare(
            "SELECT workspace_id,ticket_id,record_id,runtime_id,worker_id,actor,at,provenance_json
         FROM typed_ticket_related_workers WHERE workspace_id=?1 AND ticket_id=?2
         AND (?3 IS NULL OR record_id>?3) ORDER BY record_id LIMIT ?4",
        )
        .map_err(sqlite_err)?;
    let mut items = statement
        .query_map(
            params![workspace_id, ticket_id, after, (limit + 1) as i64],
            read_record,
        )
        .map_err(sqlite_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sqlite_err)?;
    let next_cursor = if items.len() > limit {
        items.truncate(limit);
        Some(
            serde_json::to_string(&Cursor {
                workspace_id: workspace_id.into(),
                ticket_id: ticket_id.into(),
                after_record_id: items.last().expect("nonzero page limit").record_id.clone(),
            })
            .map_err(sqlite_err)?,
        )
    } else {
        None
    };
    Ok(TicketRelatedWorkersPage {
        workspace_id: workspace_id.into(),
        ticket_id: ticket_id.into(),
        items,
        next_cursor,
    })
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA_SQL).map_err(sqlite_err)?;
    // Immutable identities only: no current assignment, release or operation claim is
    // used to infer success. Orphaned historical Tickets fail the FK and roll back.
    conn.execute_batch(
        "INSERT INTO typed_ticket_related_workers(workspace_id,record_id,ticket_id,runtime_id,worker_id,actor,at,provenance_json)
         SELECT workspace_id,'legacy-assignment:' || assignment_id,ticket_id,runtime_id,worker_id,assigned_by,assigned_at,
           json_object('kind','legacy_assignment','assignment_id',assignment_id,'role',role)
         FROM ticket_worker_assignments WHERE principal_kind='worker';"
    ).map_err(sqlite_err)
}
