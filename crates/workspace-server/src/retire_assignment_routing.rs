//! Run inside the Workspace migration transaction, before dropping Ticket assignments.
//! The ledger is shared: neither event kind nor delivery ID alone identifies an old route.

pub(crate) fn migrate(conn: &rusqlite::Connection) -> crate::Result<()> {
    conn.execute_batch(
        "DROP TRIGGER notification_ticket_event;
         DROP TRIGGER notification_assignment_history;
         DROP TRIGGER notification_assignment_change;
         DROP TRIGGER notification_assignment_release;
         DROP TRIGGER notification_content_input;
         DROP TRIGGER notification_unassigned_content;
         DROP TRIGGER notification_implementation_result;
         DROP TRIGGER notification_mr_event;
         DROP TRIGGER notification_mr_source;
         DROP TRIGGER ticket_assignment_title_input;
         DROP TRIGGER ticket_assignment_initial_post_input;
         DROP TABLE notification_assignment_targets;
         DROP TABLE ticket_implementation_delegations;
         DROP INDEX notification_sources_assignment;",
    )?;

    // Restore the exact guards (including Subject erasure exceptions). The caller rolls
    // the whole transaction back on any failure, including a missing guard.
    let mut guards = Vec::new();
    for name in [
        "notification_acknowledgements_no_delete",
        "notification_requests_no_delete",
        "notification_failures_no_delete",
        "notification_decisions_no_delete",
        "notification_source_preparation_failures_no_delete",
        "notification_sources_no_delete",
        "notification_sources_no_update",
        "implementation_results_no_update",
    ] {
        guards.push(conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE type='trigger' AND name=?1",
            [name],
            |row| row.get::<_, String>(0),
        )?);
        conn.execute_batch(&format!("DROP TRIGGER {name}"))?;
    }
    // Remove only delivery evidence owned by the retired source. Keep sequence IDs,
    // scheduling and pinned requests/ACKs for MR, Job, lifecycle and conversation rows.
    for table in [
        "notification_acknowledgements",
        "notification_requests",
        "notification_failures",
    ] {
        conn.execute_batch(&format!(
            "DELETE FROM {table} WHERE (workspace_id,delivery_id) IN (
                 SELECT d.workspace_id,d.delivery_id FROM notification_decisions d
                 JOIN notification_sources s ON s.sequence=d.source_sequence
                 WHERE s.role IN ('orchestrator','worker'))"
        ))?;
    }
    for table in [
        "notification_decisions",
        "notification_source_preparation_failures",
        "notification_source_offers",
    ] {
        conn.execute_batch(&format!(
            "DELETE FROM {table} WHERE source_sequence IN (
                 SELECT sequence FROM notification_sources WHERE role IN ('orchestrator','worker'))"
        ))?;
    }
    // The result itself and its operation/replay identity are independent facts. Keep
    // the existing source, but discard the recipient snapshot and never retarget it.
    conn.execute_batch(
        "UPDATE ticket_implementation_results
            SET request_json=json_remove(request_json,'$.assignment_id','$.orchestrator_assignment_id')
          WHERE json_type(request_json,'$.assignment_id') IS NOT NULL
             OR json_type(request_json,'$.orchestrator_assignment_id') IS NOT NULL;
         UPDATE notification_sources SET role='implementation_result', assignment_id='',
            facts_json=json_object('result_id',json_extract(facts_json,'$.result_id'),
                                   'merge_request_id',json_extract(facts_json,'$.merge_request_id'))
          WHERE role='orchestrator' AND kind='implementation_result';
         DELETE FROM notification_sources WHERE role IN ('orchestrator','worker');
         INSERT INTO notification_decisions(source_sequence,workspace_id,delivery_id,disposition,reason,purpose)
           SELECT sequence,workspace_id,input_event_id,'suppress','no_recipient','result'
           FROM notification_sources WHERE role='implementation_result';
         ALTER TABLE notification_sources RENAME COLUMN assignment_id TO mr_owner_operation_id;",
    )?;
    for sql in guards {
        conn.execute_batch(&sql)?;
    }
    conn.execute_batch(include_str!("implementation_result_reports.sql"))?;
    super::notification_routing::merge_requests::install(conn)
}
