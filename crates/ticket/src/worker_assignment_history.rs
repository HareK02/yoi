//! Retained Worker participation from assignment evidence, not execution authority.
//! This reader deliberately does not join current assignments, operational releases,
//! the Worker registry, or Runtime. Repeated assignments remain distinct evidence;
//! they retain their original identities/roles when migrated as legacy provenance in
//! the related-worker store, never as new additions or live execution claims.
//! The Host authorizes the addressed Ticket before exposing this history.

use super::*;

#[cfg(test)]
#[path = "worker_assignment_history_tests.rs"]
mod tests;

/// An immutable assignment observation, including legacy non-implementation roles.
/// `role` is the stored historical role, not a current responsibility or review grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TicketWorkerAssignmentRecord {
    pub assignment_id: String,
    pub role: String,
    pub runtime_id: String,
    pub worker_id: String,
    pub assigned_by: String,
    pub assigned_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketWorkerAssignmentHistoryQuery {
    pub cursor: Option<String>,
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
}

/// Ascending assignment identity pages, not a snapshot of Worker availability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TicketWorkerAssignmentHistoryPage {
    pub ticket_id: String,
    pub items: Vec<TicketWorkerAssignmentRecord>,
    pub next_cursor: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    workspace_id: String,
    ticket_id: String,
    after_assignment_id: String,
}

impl SqliteTicketBackend {
    /// Reads retained evidence without checking whether its Workers still exist.
    /// Authentication and Ticket read authorization remain the caller's responsibility.
    pub fn worker_assignment_history(
        &self,
        id: TicketIdOrSlug,
        query: TicketWorkerAssignmentHistoryQuery,
    ) -> Result<TicketWorkerAssignmentHistoryPage> {
        let conn = self.open_connection()?;
        conn.execute_batch("BEGIN").map_err(sqlite_err)?;
        let result = (|| {
            let ticket_id = self.resolve_ticket_id(&conn, id)?;
            sqlite_ticket_worker_assignment_history(&conn, &self.workspace_id, &ticket_id, query)
        })();
        finish_sqlite_transaction(&conn, result)
    }
}

/// Reads only historical Worker principals in the addressed Workspace and Ticket.
/// Callers using this inside a migration retain each assignment identity and role;
/// this function neither converts evidence nor mutates the current assignment.
pub fn sqlite_ticket_worker_assignment_history(
    conn: &Connection,
    workspace_id: &str,
    ticket_id: &str,
    query: TicketWorkerAssignmentHistoryQuery,
) -> Result<TicketWorkerAssignmentHistoryPage> {
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(TicketError::Conflict(
            "Worker assignment history limit must be 1..=100".into(),
        ));
    }
    let after = query
        .cursor
        .map(|cursor| {
            let cursor: Cursor = serde_json::from_str(&cursor).map_err(|_| {
                TicketError::Conflict("invalid Worker assignment history cursor".into())
            })?;
            if cursor.workspace_id != workspace_id || cursor.ticket_id != ticket_id {
                return Err(TicketError::Conflict(
                    "Worker assignment history cursor scope mismatch".into(),
                ));
            }
            Ok(cursor.after_assignment_id)
        })
        .transpose()?;
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM typed_tickets WHERE workspace_id=?1 AND ticket_id=?2)",
            params![workspace_id, ticket_id],
            |row| row.get(0),
        )
        .map_err(sqlite_err)?;
    if !exists {
        return Err(TicketError::NotFound(ticket_id.into()));
    }
    let mut statement = conn
        .prepare(
            "SELECT assignment_id,role,runtime_id,worker_id,assigned_by,assigned_at
         FROM ticket_worker_assignments
         WHERE workspace_id=?1 AND ticket_id=?2 AND principal_kind='worker'
           AND (?3 IS NULL OR assignment_id>?3)
         ORDER BY assignment_id LIMIT ?4",
        )
        .map_err(sqlite_err)?;
    let mut items = statement
        .query_map(
            params![workspace_id, ticket_id, after, (limit + 1) as i64],
            |row| {
                Ok(TicketWorkerAssignmentRecord {
                    assignment_id: row.get(0)?,
                    role: row.get(1)?,
                    runtime_id: row.get(2)?,
                    worker_id: row.get(3)?,
                    assigned_by: row.get(4)?,
                    assigned_at: row.get(5)?,
                })
            },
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
                after_assignment_id: items
                    .last()
                    .expect("nonzero page limit")
                    .assignment_id
                    .clone(),
            })
            .map_err(sqlite_err)?,
        )
    } else {
        None
    };
    Ok(TicketWorkerAssignmentHistoryPage {
        ticket_id: ticket_id.into(),
        items,
        next_cursor,
    })
}
