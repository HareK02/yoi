//! MR facts share the existing notification ledger. Capture snapshots responsibility;
//! recovery never reassigns an old fact to today's owner or interprets comment prose.
use super::*;

pub(in crate::store) const MIGRATION_NAME: &str =
    "MR comments publication and owner notification capture";

pub(in crate::store) fn install(conn: &Connection) -> Result<()> {
    let capture = |input: &str, kind: &str, actor: &str| {
        format!("INSERT OR IGNORE INTO notification_sources(workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,actor,facts_json)
 SELECT NEW.workspace_id,r.ticket_id,{input},'mr_worker',
 CASE WHEN json_extract(owner.payload_json,'$.worker.worker_id') IS NOT NULL THEN owner.operation_id ELSE '' END,
 {kind},{actor},json_object('principal_kind','worker','runtime_id',json_extract(owner.payload_json,'$.worker.runtime_id'),
 'worker_id',json_extract(owner.payload_json,'$.worker.worker_id'),'merge_request_id',NEW.merge_request_id)
 FROM merge_request_ticket_relations r
 LEFT JOIN merge_request_thread_events owner ON owner.workspace_id=r.workspace_id AND owner.merge_request_id=r.merge_request_id
 AND owner.sequence=(SELECT MAX(e.sequence) FROM merge_request_thread_events e WHERE e.workspace_id=r.workspace_id AND e.merge_request_id=r.merge_request_id AND e.kind='worker_assigned')
 WHERE r.workspace_id=NEW.workspace_id AND r.merge_request_id=NEW.merge_request_id;")
    };
    let actor_path = "CASE NEW.kind WHEN 'review_requested' THEN '$.requested_by' WHEN 'review' THEN '$.reviewer' WHEN 'review_revoked' THEN '$.revoked_by' WHEN 'merge' THEN '$.merged_by' WHEN 'comment' THEN '$.author' WHEN 'worker_assigned' THEN '$.assigned_by' END";
    let actor = format!(
        "'worker:' || json_extract(NEW.payload_json,({actor_path}) || '.runtime_id') || '/' || json_extract(NEW.payload_json,({actor_path}) || '.worker_id')"
    );
    let event = capture(
        "'mr-event:' || NEW.merge_request_id || ':' || NEW.event_id",
        "'mr_' || NEW.kind",
        &actor,
    );
    let source = capture(
        "'mr-source:' || NEW.merge_request_id || ':' || NEW.sequence",
        "'mr_source_changed'",
        "NULL",
    );
    conn.execute_batch(&format!(" CREATE TRIGGER notification_mr_event AFTER INSERT ON merge_request_thread_events BEGIN {event} END;
 CREATE TRIGGER notification_mr_source AFTER INSERT ON merge_request_source_observations WHEN NEW.previous_subject_ref IS NOT NULL BEGIN {source} END;"))?;
    Ok(())
}
