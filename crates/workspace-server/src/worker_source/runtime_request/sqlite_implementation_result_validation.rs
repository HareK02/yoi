//! Validate the settled receipt/source pair without deriving a new source or
//! accepting historical evidence as authority to send or re-execute anything.

use rusqlite::{Connection, params};

use super::reject;
use crate::{Result, store::implementation_result::decode_result_request};

pub(super) const RESULTS: &str = "ticket_implementation_results";

pub(super) fn validate(conn: &Connection) -> Result<()> {
    let mut receipts = conn.prepare(
        "SELECT workspace_id,ticket_id,operation_key,request_json FROM main.ticket_implementation_results",
    )?;
    let mut evidence = conn.prepare(
        "SELECT EXISTS (
            SELECT 1 FROM main.merge_request_ticket_relations r
            WHERE r.workspace_id=?1 AND r.ticket_id=?2 AND r.merge_request_id=?3
              AND (EXISTS (SELECT 1 FROM main.merge_request_source_observations o
                  WHERE (o.workspace_id,o.merge_request_id)=(r.workspace_id,r.merge_request_id)
                    AND o.subject_ref=?4)
                OR EXISTS (SELECT 1 FROM main.merge_request_thread_events e
                  WHERE (e.workspace_id,e.merge_request_id)=(r.workspace_id,r.merge_request_id)
                    AND (json_extract(e.payload_json,'$.subject_ref')=?4
                      OR json_extract(e.payload_json,'$.approved_source_ref')=?4))))",
    )?;
    let mut rows = receipts.query([])?;
    while let Some(row) = rows.next()? {
        let request = decode_result_request(&row.get::<_, String>(3)?)
            .map_err(|_| reject("invalid SQLite Ticket implementation result receipt"))?;
        if request.operation_key != row.get::<_, String>(2)? {
            return Err(reject(
                "SQLite Ticket implementation result operation key mismatch",
            ));
        }
        if let Some(mr) = request.merge_request
            && !evidence.query_row(
                params![
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    mr.merge_request_id,
                    mr.subject_ref
                ],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(reject(
                "missing SQLite Ticket implementation result MR evidence",
            ));
        }
    }
    if conn.query_row(
        "WITH result_sources AS (
            SELECT s.* FROM main.notification_sources s
            WHERE s.role='implementation_result' OR s.kind='implementation_result'
              OR substr(s.input_event_id,1,22)='implementation-result:'
         ), pairs AS (
            SELECT r.workspace_id,r.result_id,s.sequence
            FROM main.ticket_implementation_results r
            JOIN result_sources s ON s.workspace_id=r.workspace_id AND s.ticket_id=r.ticket_id
              AND s.input_event_id='implementation-result:' || r.result_id
            JOIN main.notification_decisions d ON d.source_sequence=s.sequence AND d.workspace_id=s.workspace_id
            WHERE s.role='implementation_result' AND s.kind='implementation_result'
              AND s.mr_owner_operation_id='' AND s.event_index IS NULL
              AND s.actor='worker:' || r.runtime_id || '/' || r.worker_id
              AND json_type(s.facts_json)='object'
              AND (SELECT count(*) FROM json_each(s.facts_json))=2
              AND json_extract(s.facts_json,'$.result_id')=r.result_id
              AND json_type(s.facts_json,'$.merge_request_id') IS NOT NULL
              AND json_extract(s.facts_json,'$.merge_request_id') IS json_extract(r.request_json,'$.merge_request.merge_request_id')
              AND d.delivery_id=s.input_event_id AND d.disposition='suppress'
              AND d.reason='no_recipient' AND d.purpose='result'
         )
         SELECT EXISTS (SELECT 1 FROM main.ticket_implementation_results r
            WHERE (SELECT count(*) FROM pairs p WHERE (p.workspace_id,p.result_id)=(r.workspace_id,r.result_id))<>1)
         OR EXISTS (SELECT 1 FROM result_sources s WHERE NOT EXISTS(SELECT 1 FROM pairs p WHERE p.sequence=s.sequence))",
        [], |r| r.get::<_, bool>(0),
    )? {
        return Err(reject("missing, inconsistent or unsettled SQLite Ticket implementation result notification evidence"));
    }
    Ok(())
}
