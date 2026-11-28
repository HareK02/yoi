//! Synthetic retained databases only. No live Runtime or Feature store is opened.
use super::*;
use crate::store;
use rusqlite::{params, types::Value};
use std::path::Path;

fn rows(conn: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut statement = conn.prepare(sql).unwrap();
    let count = statement.column_count();
    statement
        .query_map([], |row| {
            (0..count)
                .map(|index| row.get(index))
                .collect::<rusqlite::Result<Vec<Value>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

fn advance(conn: &Connection, target: i64) {
    let current = store::current_schema_version(conn).unwrap();
    for migration in store::MIGRATIONS
        .iter()
        .filter(|m| m.version > current && m.version <= target)
    {
        (migration.apply)(conn).unwrap();
    }
    assert_eq!(store::current_schema_version(conn).unwrap(), target);
}

fn workspace(conn: &Connection) {
    conn.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('owner','user','owner','Owner','1','1');
        INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at) VALUES('w','owner','Workspace','active','1','1'),('other','owner','Other','active','1','1');").unwrap();
}

fn job(conn: &Connection, workspace: &str, id: &str, state: &str) {
    job_with_request(conn, workspace, id, state, |_| {});
}

fn job_with_request(
    conn: &Connection,
    workspace: &str,
    id: &str,
    state: &str,
    change: impl FnOnce(&mut serde_json::Value),
) {
    let legacy = store::column_exists(conn, "backend_jobs", "input_revision").unwrap();
    let input_column = if legacy {
        "input_revision"
    } else {
        "input_digest"
    };
    let mut request = serde_json::json!({
        "job_id":id,"purpose":"fixture","input_ref":"saved://input",
        "input":{"body":"retained input"},"instruction":"use saved input",
        "profile":"builtin:backend-job","limits":{
            "max_concurrent_jobs":1,"timeout_seconds":60,"max_result_bytes":4096,"max_attempts":3
        }
    });
    if legacy {
        request["input_revision"] = "old-token".into();
    }
    change(&mut request);
    conn.execute(&format!("INSERT INTO backend_jobs(workspace_id,job_id,purpose,{input_column},input_ref,request_json,intent_fingerprint,state,current_attempt,result_json,result_digest,created_at,updated_at,completed_at)
        VALUES(?1,?2,'fixture','input-digest','saved://input',?3,'intent',?4,1,?5,?6,'1','2',?7)"),
        params![workspace,id,request.to_string(),state,
            (state == "completed").then_some("{\"saved\":true}"),
            (state == "completed").then_some("result-digest"),
            (state != "pending").then_some("2")]).unwrap();
    let attempt_state = if state == "pending" {
        "reserved"
    } else {
        state
    };
    conn.execute(&format!("INSERT INTO backend_job_attempts(workspace_id,job_id,attempt_id,attempt,{input_column},state,deadline_at,result_json,result_digest,created_at,updated_at,completed_at)
        VALUES(?1,?2,?2,1,'input-digest',?3,'deadline',?4,?5,'1','2',?6)"),
        params![workspace,id,attempt_state,(state == "completed").then_some("{\"saved\":true}"),
            (state == "completed").then_some("result-digest"),(state != "pending").then_some("2")]).unwrap();
}

fn notification(conn: &Connection, workspace: &str, job: &str, routed: bool) {
    let id = format!("arbitrary-notification:{job}");
    let facts = serde_json::json!({"backend_job":{"job_id":job,"attempt_id":job,"delivery_id":id},"result_digest":"result-digest"});
    conn.execute("INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,facts_json) VALUES(?1,NULL,?2,'backend_job','','backend_job_result',?3)",params![workspace,id,facts.to_string()]).unwrap();
    let source = conn.last_insert_rowid();
    conn.execute("INSERT INTO notification_source_preparation_failures(source_sequence,code) VALUES(?1,'source_lookup_failed')",[source]).unwrap();
    conn.execute(
        "INSERT INTO notification_source_offers VALUES(?1,1)",
        [source],
    )
    .unwrap();
    if !routed {
        return;
    }
    conn.execute("INSERT INTO notification_decisions(source_sequence,workspace_id,delivery_id,disposition,reason,purpose) VALUES(?1,?2,?3,'deliver','result','backend_job')",params![source,workspace,id]).unwrap();
    conn.execute(
        "INSERT INTO notification_requests VALUES(?1,?2,'immutable notification','{}')",
        params![workspace, id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO notification_job_targets VALUES(?1,?2,'{}')",
        params![workspace, id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO notification_acknowledgements VALUES(?1,?2,'{}')",
        params![workspace, id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO notification_failures(workspace_id,delivery_id,code) VALUES(?1,?2,'unknown')",
        params![workspace, id],
    )
    .unwrap();
}

fn legacy_delivery(conn: &Connection, workspace: &str, job: &str) {
    let id = format!("arbitrary-notification:{job}");
    conn.execute("INSERT INTO backend_job_deliveries(workspace_id,delivery_id,job_id,attempt_id,target_runtime_id,target_worker_id,state,created_at,updated_at) VALUES(?1,?2,?3,?3,'runtime','worker','unknown','1','2')",params![workspace,id,job]).unwrap();
}

fn dump(conn: &Connection) -> Vec<(String, Vec<Vec<Value>>)> {
    let tables = rows(
        conn,
        "SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name",
    );
    tables
        .into_iter()
        .map(|entry| {
            let Value::Text(table) = &entry[0] else {
                panic!("table name")
            };
            let sql = format!(
                "SELECT * FROM \"{}\" ORDER BY rowid",
                table.replace('"', "\"\"")
            );
            // Some shared component tables are WITHOUT ROWID; sort debug rows instead.
            let sql = if conn.prepare(&sql).is_ok() {
                sql
            } else {
                format!("SELECT * FROM \"{}\"", table.replace('"', "\"\""))
            };
            (table.clone(), rows(conn, &sql))
        })
        .collect()
}

fn job_graph(conn: &Connection) -> Vec<(String, Vec<Vec<Value>>)> {
    dump(conn)
        .into_iter()
        .filter(|(table, _)| {
            (table.starts_with("backend_job")
                && !table.starts_with("backend_job_reference_migration_"))
                || table.starts_with("notification_")
                || table.starts_with("subject_deletion")
                || table == "workspace_memory_documents"
        })
        .collect()
}

fn schema(conn: &Connection) -> Vec<Vec<Value>> {
    rows(
        conn,
        "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY type,name",
    )
}

fn notification_guards(conn: &Connection) -> Vec<Vec<Value>> {
    rows(
        conn,
        "SELECT name,sql FROM sqlite_schema WHERE type='trigger' AND (name LIKE 'notification_%' OR name LIKE 'subject_deleted_notification_%') AND name NOT LIKE 'notification_job_legacy_%' ORDER BY name",
    )
}
