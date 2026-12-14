//! Startup-only composition of frozen pre-20 Host boundaries.
//! No operation, replay, or read API is available for these preimages.
use super::*;
use crate::TICKET_ASSIGNMENT_SCHEMA_SQL;

pub(super) const RELATED_WORKERS_SQL: &str = include_str!("retained_related_workers.sql");
pub(super) const COMMENT_INPUTS_SQL: &str = include_str!("retained_comment_inputs.sql");

pub(super) fn install(conn: &Connection) -> Result<()> {
    // Standalone Ticket stores do not own Workspace records. The Workspace host
    // composes the unmodified SQL and adds its principal/resource constraints.
    let sql = if conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='workspaces')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(sqlite_err)?
    {
        TICKET_ASSIGNMENT_SCHEMA_SQL.to_owned()
    } else {
        TICKET_ASSIGNMENT_SCHEMA_SQL.replace("FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE,", "").replace(",\n            FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE\n", "\n")
    };
    conn.execute_batch(&sql).map_err(sqlite_err)
}

pub(super) fn migrate_related_workers(conn: &Connection) -> Result<()> {
    conn.execute_batch(RELATED_WORKERS_SQL)
        .map_err(sqlite_err)?;
    // Immutable identities only: no current assignment, release or operation claim is
    // used to infer success. Orphaned historical Tickets fail the FK and roll back.
    conn.execute_batch(
        "INSERT INTO typed_ticket_related_workers(workspace_id,record_id,ticket_id,runtime_id,worker_id,actor,at,provenance_json)
         SELECT workspace_id,'legacy-assignment:' || assignment_id,ticket_id,runtime_id,worker_id,assigned_by,assigned_at,
           json_object('kind','legacy_assignment','assignment_id',assignment_id,'role',role)
         FROM ticket_worker_assignments WHERE principal_kind='worker';"
    ).map_err(sqlite_err)
}
pub(super) fn migrate_comments(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(COMMENT_INPUTS_SQL)
        .map_err(sqlite_err)?;
    connection
        .execute_batch(
            "INSERT INTO typed_ticket_assignment_comment_inputs
                (workspace_id,ticket_id,event_index,assignment_id,body)
             SELECT e.workspace_id,e.ticket_id,e.event_index,a.value,
                COALESCE(CASE WHEN json_valid(r.input_json) THEN
                    CASE WHEN json_type(r.input_json,'$.answer.body')='text'
                         THEN json_extract(r.input_json,'$.answer.body') END
                    END,e.body)
             FROM typed_ticket_events e
             JOIN typed_ticket_event_attributes a
               ON a.workspace_id=e.workspace_id AND a.ticket_id=e.ticket_id
              AND a.event_index=e.event_index AND a.key='orchestrator_assignment_id'
             LEFT JOIN typed_ticket_event_attributes k
               ON k.workspace_id=e.workspace_id AND k.ticket_id=e.ticket_id
              AND k.event_index=e.event_index AND k.key='operation_key'
             LEFT JOIN typed_ticket_assignment_tracking_operations r
               ON r.workspace_id=e.workspace_id AND r.ticket_id=e.ticket_id
              AND r.operation_key=k.value
             WHERE e.kind='assignment_answer';
             UPDATE typed_ticket_events SET kind='comment',heading='Comment'
             WHERE kind IN ('decision','assignment_answer');",
        )
        .map_err(sqlite_err)
}

pub(super) const ASSIGNMENT_TABLES: &[&str] = &[
    "typed_ticket_assignment_tracking_history",
    "typed_ticket_assignment_tracking_operations",
    "ticket_current_worker_assignments",
    "ticket_worker_assignment_events",
    "ticket_assignment_operations",
    "ticket_worker_assignments",
];

/// Component 20. The Host must retire any additional references before this
/// step. Leave case history, conversation inputs and post identities untouched.
pub(super) fn retire_assignments(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "DROP TRIGGER typed_ticket_related_workers_capture_assignment;
         DROP TRIGGER typed_ticket_related_workers_no_replace;
         DROP TRIGGER typed_ticket_related_workers_no_update;
         DROP TRIGGER typed_ticket_related_workers_no_delete;
         DROP INDEX typed_ticket_related_workers_page;
         ALTER TABLE typed_ticket_related_workers RENAME TO ticket_related_workers_v19;",
    )
    .map_err(sqlite_err)?;
    conn.execute_batch(crate::related_workers::SCHEMA_SQL)
        .map_err(sqlite_err)?;
    // Old synthesized record IDs themselves included the retired assignment ID.
    // Retain each participation independently, without the role or that ID. Explicit
    // additions keep their original record IDs and authenticated replay receipts.
    conn.execute_batch(
        "INSERT INTO typed_ticket_related_workers
            (workspace_id,record_id,ticket_id,runtime_id,worker_id,actor,at,
             provenance_json,operation_key,input_json,source_context_json)
         SELECT workspace_id,
                CASE WHEN operation_key IS NULL THEN 'historical:' || rowid ELSE record_id END,
                ticket_id,runtime_id,worker_id,actor,at,
                CASE WHEN operation_key IS NULL THEN json_object('kind','historical') ELSE provenance_json END,
                operation_key,input_json,source_context_json
         FROM ticket_related_workers_v19;
         DROP TABLE ticket_related_workers_v19;
         DELETE FROM typed_ticket_event_attributes AS a
          WHERE key IN ('orchestrator_assignment_id','source_assignment_id','assignment_id',
                        'assignment_role','queue_orchestrator_assignments')
             OR (key='operation_key' AND EXISTS (
                 SELECT 1 FROM typed_ticket_assignment_comment_inputs i
                  WHERE i.workspace_id=a.workspace_id AND i.ticket_id=a.ticket_id
                    AND i.event_index=a.event_index));
         DELETE FROM typed_ticket_raw_frontmatter WHERE key='assignee';
         DROP TABLE typed_ticket_assignment_comment_inputs;
         ALTER TABLE typed_tickets DROP COLUMN assignee;",
    ).map_err(sqlite_err)?;
    // Role context in these two audits is not part of the replay identity. Keep
    // original principals, inputs and results; remove only obsolete linkage.
    for table in ["workspace_tag_operations", "typed_ticket_parent_operations"] {
        conn.execute_batch(&format!(
            "UPDATE {table} SET source_context_json=json_remove(source_context_json,'$.source_assignment_id')
             WHERE CASE WHEN json_valid(source_context_json)
                        THEN json_type(source_context_json,'$.source_assignment_id') IS NOT NULL
                        ELSE 0 END;"
        )).map_err(sqlite_err)?;
    }
    for table in ASSIGNMENT_TABLES {
        conn.execute_batch(&format!("DROP TABLE {table}"))
            .map_err(sqlite_err)?;
    }
    Ok(())
}
