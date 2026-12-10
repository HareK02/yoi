//! Immutable assignment-context sent payloads are separate from editable comments.
//! These rows preserve what legacy Answer sent, not another request or handling ledger.
//! Migration changes only the two retired user-post kinds; receipts, event identities,
//! attributes and notification/delivery evidence retain their original meaning.

use rusqlite::Connection;

use crate::{Result, sqlite_err};

pub(crate) const SCHEMA_SQL: &str = include_str!("comment_inputs.sql");

/// The schema composer owns the transaction/savepoint and applies this once.
/// An immutable receipt is preferred over mutable presentation text where available;
/// old Answers without a matching receipt were uneditable, so their body is the input.
pub(crate) fn migrate(connection: &Connection) -> Result<()> {
    connection.execute_batch(SCHEMA_SQL).map_err(sqlite_err)?;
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

#[cfg(test)]
#[path = "comment_inputs_tests.rs"]
mod tests;
