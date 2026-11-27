//! Objective retirement is one IMMEDIATE transaction, including its v146 receipt.
//!
//! Operations: stop old writers, take a consistent SQLite backup (including WAL via
//! the backup API), run the normal read-only migration preflight, then open/apply
//! with the new server. Preflight runs this same migration on an isolated copy.
//! Never edit receipts or delete source rows to work around a failure. A failed
//! transaction leaves v145 intact; repair the reported consistency problem on a
//! backed-up copy and retry normal open. After success, rollback means restoring
//! the complete backup with the old binary, not reverse-DDL on the migrated DB.
//!
//! Origins preserve old IDs, O-* keys, state and timestamps without a mutable
//! Objective authority. Title/initial body and resource bytes are copied exactly.
//! No historical author existed: initial posts/events retain NULL authors. Case
//! history explicitly identifies the import, rather than a new human judgment.
//! A single distinct membership without a parent becomes a parent link; all
//! ambiguous memberships become related links. Every original kind/time and the
//! observed old parent/key survive in immutable link evidence. Artifacts keep
//! their original ticket association AND a separate mapped Ticket association.
//! No assignment, target, MR, dependency or permission is inherited.
//!
//! Schema contract: `ticket_objective_origins` has workspace_id, objective_id,
//! ticket_id, resource_key (original O-*), state, created_at and updated_at. Its
//! workspace/source-ID primary key and workspace-local Ticket/key uniqueness make
//! aliases permanent and one-to-one. `typed_ticket_resources` owns resource_path,
//! body, nullable media_type and original timestamps under the ordinary Ticket.
//! `ticket_objective_link_origins` retains every membership kind/time, decision,
//! previous_parent_ticket_id and previous_parent_operation_key. A retained null
//! parent is eligible for a parent link; its old unlink key is still evidence.
//! Artifact `ticket_id` is unchanged; `objective_id` now references immutable
//! origin evidence and `objective_ticket_id` separately references the mapped
//! normal Ticket. Restrictive origin FKs prevent silent provenance/cascade loss.
//!
//! Content-free diagnostics after success: count origins grouped by workspace
//! and state, and link origins grouped by workspace and decision. Each original
//! membership is counted, even when several kinds collapse to one parent/relation.
//! Failure diagnostics identify the invariant, never dump title/body/resource data.
use super::*;

pub(super) const MIGRATION_NAME: &str =
    "Retire Objectives into ordinary Tickets with immutable origins";
pub(super) const SCHEMA: &str = include_str!("objective_retirement_schema.sql");
const OLD_TABLES: &[&str] = &[
    "objectives",
    "objective_events",
    "objective_resources",
    "objective_ticket_links",
];

fn invalid(message: &str) -> Error {
    Error::Store(format!("Objective retirement: {message}"))
}

fn require_zero(conn: &Connection, sql: &str, message: &str) -> Result<()> {
    let count: i64 = conn.query_row(sql, [], |r| r.get(0))?;
    if count != 0 {
        return Err(invalid(message));
    }
    Ok(())
}

fn check_graph(conn: &Connection) -> Result<()> {
    require_zero(conn, "WITH RECURSIVE walk(workspace_id,start,node) AS (
        SELECT workspace_id,ticket_id,parent_ticket_id FROM typed_ticket_parent_links WHERE parent_ticket_id IS NOT NULL
        UNION SELECT w.workspace_id,w.start,p.parent_ticket_id FROM walk w
        JOIN typed_ticket_parent_links p ON p.workspace_id=w.workspace_id AND p.ticket_id=w.node
        WHERE p.parent_ticket_id IS NOT NULL)
        SELECT count(*) FROM walk WHERE start=node", "parent cycle; source database is unchanged")
}

// Allocation also fences historical IDs/slugs which are not resource-key rows.
// Keep existing keys intact; only advance this workspace's allocation counter.
fn key(
    conn: &Connection,
    workspace: &str,
    kind: WorkspaceResourceKind,
    id: &str,
    at: &str,
) -> Result<String> {
    if let Some(key) = conn.query_row("SELECT resource_key FROM workspace_resource_keys WHERE workspace_id=?1 AND resource_kind=?2 AND resource_id=?3", params![workspace,kind.as_str(),id], |r|r.get(0)).optional()? {
        return Ok(key);
    }
    let max: i64 = conn.query_row("SELECT COALESCE(MAX(sequence),0) FROM workspace_resource_keys WHERE workspace_id=?1 AND resource_kind=?2", params![workspace,kind.as_str()], |r|r.get(0))?;
    let next = max
        .checked_add(1)
        .ok_or_else(|| invalid("resource-key allocation overflow"))?;
    conn.execute("INSERT INTO workspace_resource_key_counters(workspace_id,resource_kind,next_sequence) VALUES(?1,?2,?3) ON CONFLICT(workspace_id,resource_kind) DO UPDATE SET next_sequence=MAX(next_sequence,excluded.next_sequence)", params![workspace,kind.as_str(),next])?;
    loop {
        let sequence: i64 = conn.query_row("SELECT next_sequence FROM workspace_resource_key_counters WHERE workspace_id=?1 AND resource_kind=?2", params![workspace,kind.as_str()], |r|r.get(0))?;
        let next = sequence
            .checked_add(1)
            .ok_or_else(|| invalid("resource-key allocation overflow"))?;
        let candidate = format!("{}-{sequence}", kind.prefix());
        let collision: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM typed_tickets WHERE workspace_id=?1 AND (ticket_id=?2 OR slug=?2)) OR EXISTS(SELECT 1 FROM workspace_resource_keys WHERE workspace_id=?1 AND resource_key=?2) OR EXISTS(SELECT 1 FROM objectives WHERE workspace_id=?1 AND objective_id=?2)", params![workspace,candidate], |r|r.get(0))?;
        if !collision {
            return allocate_resource_key(conn, workspace, kind, id, at);
        }
        conn.execute("UPDATE workspace_resource_key_counters SET next_sequence=?3 WHERE workspace_id=?1 AND resource_kind=?2", params![workspace,kind.as_str(),next])?;
    }
}

fn new_ticket_id(conn: &Connection) -> Result<String> {
    let base = project_record::unix_epoch_millis_now()
        .map_err(|_| invalid("Ticket ID clock is unavailable"))?;
    for offset in 0..project_record::MAX_COLLISION_PROBES {
        let id = project_record::encode_unix_epoch_millis(
            base.checked_add(offset)
                .ok_or_else(|| invalid("Ticket ID allocation overflow"))?,
        );
        let collision: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM typed_tickets WHERE ticket_id=?1 OR slug=?1) OR EXISTS(SELECT 1 FROM workspace_resource_keys WHERE resource_id=?1 OR resource_key=?1) OR EXISTS(SELECT 1 FROM objectives WHERE objective_id=?1) OR EXISTS(SELECT 1 FROM ticket_assignment_ticket_tombstones WHERE ticket_id=?1)", [&id], |r|r.get(0))?;
        if !collision {
            return Ok(id);
        }
    }
    Err(invalid("Ticket ID collision budget exhausted"))
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() || current_schema_version(conn)? != 145 {
        return Err(invalid("requires schema 145 and its own transaction"));
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    storage_formats::verify_history(&tx, 145)?;
    validate_workspace_resource_references(&tx)?;
    require_zero(
        &tx,
        "SELECT count(*) FROM pragma_foreign_key_check",
        "foreign-key preflight failed",
    )?;
    check_graph(&tx)?;
    tx.execute_batch(SCHEMA)?;
    let objectives = {
        let mut stmt = tx.prepare("SELECT workspace_id,objective_id,title,state,body_md,created_at,updated_at FROM objectives ORDER BY workspace_id,objective_id")?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (workspace, objective, title, state, body, created, updated) in objectives {
        let id = new_ticket_id(&tx)?;
        let old_key = key(
            &tx,
            &workspace,
            WorkspaceResourceKind::Objective,
            &objective,
            &created,
        )?;
        let closed = matches!(state.as_str(), "done" | "archived");
        let case = if closed { "closed" } else { "open" };
        tx.execute("INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,created_by,created_at,updated_at,workflow_state,workflow_state_explicit) VALUES(?1,?2,?2,?3,?4,'task','P2',NULL,?5,?6,?4,1)",params![workspace,id,title,case,created,updated])?;
        key(
            &tx,
            &workspace,
            WorkspaceResourceKind::Ticket,
            &id,
            &created,
        )?;
        tx.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,author,at,body) VALUES(?1,?2,-1,?2 || ':-1','comment',NULL,?3,?4)",params![workspace,id,created,body])?;
        tx.execute("INSERT INTO ticket_objective_origins(workspace_id,objective_id,ticket_id,resource_key,state,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![workspace,objective,id,old_key,state,created,updated])?;
        if closed {
            let operation = format!("objective-retirement-v146:{id}");
            let judgment = ticket::TicketCaseHistoryEntry {
                operation_key: operation.clone(),
                previous_closure_operation_key: None,
                action: ticket::TicketCaseAction::Close {
                    reason: if state == "done" {
                        ticket::TicketClosureReason::Completed
                    } else {
                        ticket::TicketClosureReason::Unknown
                    },
                },
                explanation: format!(
                    "Schema 146 imports the original Objective {state} state, last recorded at {updated}; historical judgment author was not recorded. This is migration provenance, not a new fulfillment judgment."
                ),
                references: vec![ticket::TicketReference {
                    kind: "objective_origin".into(),
                    target: objective.clone(),
                }],
                author: "objective-retirement-migration-v146".into(),
                at: chrono::Utc::now().to_rfc3339(),
            };
            let json = serde_json::to_string(&judgment).map_err(|e| Error::Store(e.to_string()))?;
            tx.execute("INSERT INTO typed_ticket_case_history(workspace_id,ticket_id,ordinal,operation_key,request_fingerprint,judgment_json) VALUES(?1,?2,0,?3,'objective-retirement-v146',?4)",params![workspace,id,operation,json])?;
            tx.execute("INSERT INTO typed_ticket_case_metadata(workspace_id,ticket_id,closure_operation_key) VALUES(?1,?2,?3)",params![workspace,id,operation])?;
        }
    }
    copy_events(&tx)?;
    tx.execute_batch("INSERT INTO typed_ticket_resources(workspace_id,ticket_id,resource_path,body,media_type,created_at,updated_at)
        SELECT r.workspace_id,o.ticket_id,r.resource_path,r.body,r.media_type,r.created_at,r.updated_at
        FROM objective_resources r JOIN ticket_objective_origins o USING(workspace_id,objective_id);
        INSERT INTO ticket_objective_link_origins(workspace_id,objective_id,ticket_id,kind,created_at,decision,previous_parent_ticket_id,previous_parent_operation_key)
        SELECT l.workspace_id,l.objective_id,l.ticket_id,l.kind,l.created_at,
            CASE WHEN p.parent_ticket_id IS NOT NULL THEN 'related_existing_parent'
                 WHEN (SELECT count(DISTINCT other.objective_id) FROM objective_ticket_links other WHERE other.workspace_id=l.workspace_id AND other.ticket_id=l.ticket_id)>1 THEN 'related_multiple'
                 ELSE 'parent' END,p.parent_ticket_id,p.last_operation_key
        FROM objective_ticket_links l LEFT JOIN typed_ticket_parent_links p ON p.workspace_id=l.workspace_id AND p.ticket_id=l.ticket_id;")?;
    copy_links(&tx)?;
    validate_copy(&tx)?;
    publish_import_evidence(&tx)?;
    rebuild_artifacts(&tx)?;
    // No source table is dropped before all copies and byte comparisons succeed.
    tx.execute_batch("DROP TABLE objective_events; DROP TABLE objective_resources; DROP TABLE objective_ticket_links; DROP TABLE objectives;")?;
    check_graph(&tx)?;
    require_zero(
        &tx,
        "SELECT count(*) FROM pragma_foreign_key_check",
        "post-copy foreign-key check failed",
    )?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(146,?1)",
        [MIGRATION_NAME],
    )?;
    storage_formats::verify_history(&tx, 146)?;
    verify_workspace_resource_constraints(&tx)?;
    tx.commit()?;
    Ok(())
}

fn copy_events(conn: &Connection) -> Result<()> {
    let events = {
        let mut stmt = conn.prepare("SELECT e.workspace_id,o.ticket_id,e.objective_id,e.event_id,e.kind,e.body_md,e.created_at FROM objective_events e JOIN ticket_objective_origins o USING(workspace_id,objective_id) ORDER BY e.workspace_id,o.ticket_id,e.created_at,e.event_id")?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut indices = HashMap::<(String, String), i64>::new();
    for (workspace, ticket, objective, event, kind, body, at) in events {
        let index = indices
            .entry((workspace.clone(), ticket.clone()))
            .or_default();
        conn.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,author,at,body) VALUES(?1,?2,?3,?2 || ':' || ?3,?4,NULL,?5,?6)",params![workspace,ticket,*index,kind,at,body.as_deref().unwrap_or("")])?;
        // JSON preserves NULL vs empty, while ordinary Ticket events require text.
        let metadata = serde_json::json!({"workspace_id":workspace,"objective_id":objective,"event_id":event,"kind":kind,"body_md":body,"created_at":at});
        conn.execute("INSERT INTO typed_ticket_event_attributes(workspace_id,ticket_id,event_index,key,value) VALUES(?1,?2,?3,'objective_origin',?4)",params![workspace,ticket,*index,metadata.to_string()])?;
        *index += 1;
    }
    Ok(())
}

fn copy_links(conn: &Connection) -> Result<()> {
    let links = {
        let mut stmt = conn.prepare("SELECT e.workspace_id,e.ticket_id,o.ticket_id,e.decision,MIN(e.created_at) FROM ticket_objective_link_origins e JOIN ticket_objective_origins o USING(workspace_id,objective_id) GROUP BY e.workspace_id,e.ticket_id,o.ticket_id,e.decision ORDER BY e.workspace_id,e.ticket_id,o.ticket_id")?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let imported_at = chrono::Utc::now().to_rfc3339();
    for (workspace, child, parent, decision, _original_at) in links {
        if decision == "parent" {
            let operation = format!("objective-retirement-v146:{}", Uuid::now_v7());
            conn.execute("INSERT INTO typed_ticket_parent_links(workspace_id,ticket_id,parent_ticket_id,last_operation_key) VALUES(?1,?2,?3,?4) ON CONFLICT(workspace_id,ticket_id) DO UPDATE SET parent_ticket_id=excluded.parent_ticket_id,last_operation_key=excluded.last_operation_key WHERE typed_ticket_parent_links.parent_ticket_id IS NULL",params![workspace,child,parent,operation])?;
        } else {
            conn.execute("INSERT INTO typed_ticket_relations(workspace_id,ticket_id,kind,target,note,author,at) VALUES(?1,?2,'related',?3,'Objective membership imported; original kind/time and decision retained in ticket_objective_link_origins','objective-retirement-migration-v146',?4)",params![workspace,parent,child,imported_at])?;
        }
    }
    Ok(())
}

fn validate_copy(conn: &Connection) -> Result<()> {
    for (sql, message) in [
        (
            "SELECT abs((SELECT count(*) FROM objectives)-(SELECT count(*) FROM ticket_objective_origins))",
            "origin count mismatch",
        ),
        (
            "SELECT count(*) FROM objectives s LEFT JOIN ticket_objective_origins o USING(workspace_id,objective_id) LEFT JOIN typed_tickets t ON t.workspace_id=o.workspace_id AND t.ticket_id=o.ticket_id LEFT JOIN typed_ticket_events e ON e.workspace_id=t.workspace_id AND e.ticket_id=t.ticket_id AND e.event_index=-1 WHERE t.ticket_id IS NULL OR CAST(t.title AS BLOB)<>CAST(s.title AS BLOB) OR CAST(e.body AS BLOB)<>CAST(s.body_md AS BLOB) OR e.body IS NULL OR t.created_at<>s.created_at OR t.updated_at<>s.updated_at OR t.created_by IS NOT NULL OR e.author IS NOT NULL OR t.workflow_state<>CASE WHEN s.state IN ('done','archived') THEN 'closed' ELSE 'open' END",
            "title/body/timestamp/state mismatch",
        ),
        (
            "SELECT abs((SELECT count(*) FROM objective_events)-(SELECT count(*) FROM typed_ticket_event_attributes a JOIN ticket_objective_origins o USING(workspace_id,ticket_id) WHERE a.key='objective_origin'))",
            "event count mismatch",
        ),
        (
            "SELECT count(*) FROM objective_events s JOIN ticket_objective_origins o USING(workspace_id,objective_id) WHERE NOT EXISTS(SELECT 1 FROM typed_ticket_event_attributes a JOIN typed_ticket_events e USING(workspace_id,ticket_id,event_index) WHERE a.workspace_id=s.workspace_id AND a.ticket_id=o.ticket_id AND a.key='objective_origin' AND json_extract(a.value,'$.event_id')=s.event_id AND json_extract(a.value,'$.body_md') IS s.body_md AND json_extract(a.value,'$.kind')=s.kind AND json_extract(a.value,'$.created_at')=s.created_at AND e.kind=s.kind AND CAST(e.body AS BLOB)=CAST(COALESCE(s.body_md,'') AS BLOB) AND e.at=s.created_at AND e.author IS NULL)",
            "event metadata/body mismatch",
        ),
        (
            "SELECT abs((SELECT count(*) FROM objective_resources)-(SELECT count(*) FROM typed_ticket_resources))",
            "resource count mismatch",
        ),
        (
            "SELECT count(*) FROM (SELECT r.workspace_id,o.ticket_id,r.resource_path,CAST(r.body AS BLOB),r.media_type,r.created_at,r.updated_at FROM objective_resources r JOIN ticket_objective_origins o USING(workspace_id,objective_id) EXCEPT SELECT workspace_id,ticket_id,resource_path,CAST(body AS BLOB),media_type,created_at,updated_at FROM typed_ticket_resources)",
            "resource bytes/metadata mismatch",
        ),
        (
            "SELECT abs((SELECT count(*) FROM objective_ticket_links)-(SELECT count(*) FROM ticket_objective_link_origins))",
            "link count mismatch",
        ),
        (
            "SELECT count(*) FROM ticket_objective_link_origins e JOIN ticket_objective_origins o USING(workspace_id,objective_id) WHERE (e.decision='parent' AND NOT EXISTS(SELECT 1 FROM typed_ticket_parent_links p WHERE p.workspace_id=e.workspace_id AND p.ticket_id=e.ticket_id AND p.parent_ticket_id=o.ticket_id)) OR (e.decision<>'parent' AND NOT EXISTS(SELECT 1 FROM typed_ticket_relations r WHERE r.workspace_id=e.workspace_id AND r.ticket_id=o.ticket_id AND r.kind='related' AND r.target=e.ticket_id))",
            "link decision mismatch",
        ),
    ] {
        require_zero(conn, sql, message)?;
    }
    Ok(())
}

// Publish imported resource bytes and association evidence through the existing
// bounded Ticket history/full-post contract. These non-comment events cannot be
// edited as current requirements. The tables retain exact source rows, while
// these posts make their contents reachable without an Objective reader or a
// second resource API. Historical authors remain absent, never the importer.
fn publish_import_evidence(conn: &Connection) -> Result<()> {
    let records = {
        let mut stmt = conn.prepare("SELECT r.workspace_id,r.ticket_id,'migration_resource',r.body,
            json_object('resource_path',r.resource_path,'media_type',r.media_type,'created_at',r.created_at,'updated_at',r.updated_at),r.created_at
            FROM typed_ticket_resources r
            UNION ALL SELECT e.workspace_id,o.ticket_id,'migration_membership',
            json_object('objective_id',e.objective_id,'ticket_id',e.ticket_id,'kind',e.kind,'created_at',e.created_at,'decision',e.decision,'previous_parent_ticket_id',e.previous_parent_ticket_id,'previous_parent_operation_key',e.previous_parent_operation_key),
            json_object('source_kind','objective_membership'),e.created_at
            FROM ticket_objective_link_origins e JOIN ticket_objective_origins o USING(workspace_id,objective_id)
            UNION ALL SELECT a.workspace_id,o.ticket_id,'migration_artifact',
            json_object('artifact_id',a.artifact_id,'kind',a.kind,'uri',a.uri,'media_type',a.media_type,'sha256',a.sha256,'size_bytes',a.size_bytes,'summary',a.summary,'created_at',a.created_at,'created_by_kind',a.created_by_kind,'created_by_key',a.created_by_key,'created_by_display',a.created_by_display,'created_by_source_kind',a.created_by_source_kind,'created_by_source_key',a.created_by_source_key,'ticket_id',a.ticket_id,'objective_id',a.objective_id,'event_id',a.event_id,'worker_ref_kind',a.worker_ref_kind,'worker_ref_key',a.worker_ref_key,'worker_display',a.worker_display,'repository_id',a.repository_id,'source_kind',a.source_kind,'source_reference',a.source_reference),
            json_object('source_kind','objective_artifact'),a.created_at
            FROM artifacts a JOIN ticket_objective_origins o ON o.workspace_id=a.workspace_id AND o.objective_id=a.objective_id
            ORDER BY 1,2,3,5")?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (workspace, ticket, kind, body, metadata, at) in records {
        let index: i64 = conn.query_row("SELECT COALESCE(MAX(event_index),-1)+1 FROM typed_ticket_events WHERE workspace_id=?1 AND ticket_id=?2",params![workspace,ticket],|r|r.get(0))?;
        conn.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,author,at,body) VALUES(?1,?2,?3,?2 || ':' || ?3,?4,NULL,?5,?6)",params![workspace,ticket,index,kind,at,body])?;
        conn.execute("INSERT INTO typed_ticket_event_attributes(workspace_id,ticket_id,event_index,key,value) VALUES(?1,?2,?3,'migration_source',?4)",params![workspace,ticket,index,metadata])?;
    }
    Ok(())
}

fn table_ddl<'a>(schema: &'a str, name: &str) -> Result<&'a str> {
    let marker = format!("CREATE TABLE \"{name}\" (");
    let start = schema
        .find(&marker)
        .ok_or_else(|| invalid("reference table DDL missing"))?;
    let end = schema[start..]
        .find("\n);")
        .ok_or_else(|| invalid("reference table DDL incomplete"))?;
    Ok(&schema[start..start + end + 3])
}

fn artifact_schema() -> Result<&'static str> {
    Ok(include_str!("objective_retirement_artifacts.sql"))
}

fn shape_sql(retired: bool) -> Result<String> {
    let artifact_index =
        "CREATE INDEX idx_artifacts_workspace_created ON artifacts(workspace_id,created_at DESC);";
    if retired {
        return Ok(format!(
            "{SCHEMA}\n{}\n{artifact_index}",
            artifact_schema()?
        ));
    }
    let frozen = include_str!("../frozen_schema_v113.sql");
    let mut sql = table_ddl(frozen, "artifacts")?.to_owned();
    sql.push_str(artifact_index);
    for name in OLD_TABLES {
        sql.push_str(table_ddl(frozen, name)?);
    }
    sql.push_str("CREATE INDEX idx_objective_events_workspace_created ON objective_events(workspace_id,created_at DESC);
        CREATE INDEX idx_objective_resources_workspace_objective ON objective_resources(workspace_id,objective_id);
        CREATE INDEX idx_objective_ticket_links_workspace_objective ON objective_ticket_links(workspace_id,objective_id);
        CREATE INDEX idx_objective_ticket_links_workspace_ticket ON objective_ticket_links(workspace_id,ticket_id);
        CREATE INDEX idx_objectives_workspace_updated ON objectives(workspace_id,updated_at DESC);");
    Ok(sql)
}

fn rebuild_artifacts(conn: &Connection) -> Result<()> {
    let columns = "workspace_id,artifact_id,kind,uri,media_type,sha256,size_bytes,summary,created_at,created_by_kind,created_by_key,created_by_display,created_by_source_kind,created_by_source_key,ticket_id,objective_id,event_id,worker_ref_kind,worker_ref_key,worker_display,repository_id,source_kind,source_reference";
    conn.execute_batch(&artifact_schema()?.replacen(
        "CREATE TABLE \"artifacts\"",
        "CREATE TABLE artifacts_retirement",
        1,
    ))?;
    conn.execute_batch(&format!("INSERT INTO artifacts_retirement({columns},objective_ticket_id) SELECT {},o.ticket_id FROM artifacts a LEFT JOIN ticket_objective_origins o ON o.workspace_id=a.workspace_id AND o.objective_id=a.objective_id;",columns.split(',').map(|c|format!("a.{c}")).collect::<Vec<_>>().join(",")))?;
    require_zero(
        conn,
        &format!(
            "SELECT count(*) FROM (SELECT {columns} FROM artifacts EXCEPT SELECT {columns} FROM artifacts_retirement)"
        ),
        "artifact metadata mismatch",
    )?;
    require_zero(
        conn,
        "SELECT abs((SELECT count(*) FROM artifacts)-(SELECT count(*) FROM artifacts_retirement))",
        "artifact count mismatch",
    )?;
    conn.execute_batch("DROP TABLE artifacts; ALTER TABLE artifacts_retirement RENAME TO artifacts; CREATE INDEX idx_artifacts_workspace_created ON artifacts(workspace_id,created_at DESC);")?;
    Ok(())
}

pub(super) fn verify_shape(conn: &Connection, current: i64) -> Result<()> {
    let retired = current >= 146;
    for table in OLD_TABLES {
        if table_exists(conn, table)? == retired {
            return Err(invalid("legacy Objective table/receipt mismatch"));
        }
    }
    if !retired {
        for table in [
            "ticket_objective_origins",
            "ticket_objective_link_origins",
            "typed_ticket_resources",
        ] {
            if table_exists(conn, table)? {
                return Err(invalid("retirement table precedes receipt"));
            }
        }
    }
    storage_formats::verify_objective_programs(conn, &shape_sql(retired)?)?;
    if column_exists(conn, "artifacts", "objective_ticket_id")? != retired {
        return Err(invalid("artifact retirement shape mismatch"));
    }
    if retired {
        require_zero(
            conn,
            "SELECT count(*) FROM pragma_foreign_key_check('ticket_objective_origins')",
            "origin foreign-key inconsistency",
        )?;
        let fk: i64 = conn.query_row("SELECT count(*) FROM pragma_foreign_key_list('artifacts') WHERE \"table\"='ticket_objective_origins' AND \"from\"='objective_id'",[],|r|r.get(0))?;
        if fk != 1 {
            return Err(invalid("artifact origin foreign key missing"));
        }
        require_zero(
            conn,
            "SELECT count(*) FROM artifacts a WHERE a.objective_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM ticket_objective_origins o WHERE o.workspace_id=a.workspace_id AND o.objective_id=a.objective_id AND o.ticket_id=a.objective_ticket_id)",
            "artifact origin association mismatch",
        )?;
    }
    Ok(())
}
