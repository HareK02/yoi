//! Personal delivery storage. Source domains decide recipients and stable event
//! identity inside their transaction. This store neither scans domain events nor
//! turns a saved recipient into current read authority.
use crate::{Error, Result};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

pub(crate) const SCHEMA: &str = include_str!("user_notifications.sql");
pub(crate) const MIGRATION_NAME: &str =
    "Generic personal User notifications and exact read receipts";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Target {
    TicketPost {
        ticket_id: String,
        event_ref: String,
    },
}

pub(crate) fn capture(
    conn: &Connection,
    workspace: &str,
    account: &str,
    source_domain: &str,
    source_event_id: &str,
    target: &Target,
    at: &str,
) -> Result<()> {
    if conn.is_autocommit() {
        return Err(Error::Store(
            "User notification capture requires source transaction".into(),
        ));
    }
    let target = serde_json::to_string(target).map_err(|e| Error::Store(e.to_string()))?;
    conn.execute(
        "INSERT INTO user_notifications(workspace_id,account_id,source_domain,source_event_id,target_json,at)
         VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(workspace_id,account_id,source_domain,source_event_id) DO NOTHING",
        params![workspace, account, source_domain, source_event_id, target, at],
    )?;
    let saved: (String, String) = conn.query_row(
        "SELECT target_json,at FROM user_notifications WHERE workspace_id=?1 AND account_id=?2 AND source_domain=?3 AND source_event_id=?4",
        params![workspace, account, source_domain, source_event_id], |r| Ok((r.get(0)?,r.get(1)?)),
    )?;
    if saved != (target, at.into()) {
        return Err(Error::Store(
            "User notification source identity has different target/time".into(),
        ));
    }
    Ok(())
}

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(SCHEMA)?;
    // Retained Ticket sources are imported once in source order, with no WS or
    // Subject delivery. No title/body snapshot is copied into the generic store.
    tx.execute_batch(
        "INSERT INTO user_notifications(workspace_id,account_id,source_domain,source_event_id,target_json,at)
         SELECT s.workspace_id,json_extract(s.facts_json,'$.principal_id'),'ticket_user_mention',s.input_event_id,
           json_object('kind','ticket_post','ticket_id',s.ticket_id,'event_ref',e.event_ref),e.at
         FROM notification_sources s JOIN typed_ticket_events e
           ON e.workspace_id=s.workspace_id AND e.ticket_id=s.ticket_id AND e.event_index=s.event_index
         WHERE s.role='conversation_user' AND s.kind='comment'
           AND json_extract(s.facts_json,'$.principal_kind')='user'
           AND e.event_ref=json_extract(s.facts_json,'$.conversation.post_ref')
         ORDER BY s.sequence;"
    )?;
    tx.execute(
        "INSERT INTO __yoi_schema_migrations(version,name) VALUES(156,?1)",
        [MIGRATION_NAME],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_transaction_rollback_replay_and_read_receipt_are_atomic() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE workspaces(workspace_id TEXT PRIMARY KEY); INSERT INTO workspaces VALUES('w');").unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        let target = Target::TicketPost {
            ticket_id: "t".into(),
            event_ref: "p".into(),
        };
        assert!(capture(&conn, "w", "a", "source", "e", &target, "at").is_err());
        {
            let tx = conn.unchecked_transaction().unwrap();
            capture(&tx, "w", "a", "source", "e", &target, "at").unwrap();
        }
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM user_notification_changes", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
        let tx = conn.unchecked_transaction().unwrap();
        capture(&tx, "w", "a", "source", "e", &target, "at").unwrap();
        capture(&tx, "w", "a", "source", "e", &target, "at").unwrap();
        assert!(capture(&tx, "w", "a", "source", "e", &target, "different").is_err());
        tx.commit().unwrap();
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM user_notification_changes", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap(),
            1
        );
        conn.execute(
            "UPDATE user_notifications SET read_at='first' WHERE read_at IS NULL",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE user_notifications SET read_at='second' WHERE read_at IS NULL",
            [],
        )
        .unwrap();
        assert!(
            conn.execute("UPDATE user_notifications SET read_at=NULL", [])
                .is_err()
        );
        assert_eq!(
            conn.query_row("SELECT read_at FROM user_notifications", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "first"
        );
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM user_notification_changes", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap(),
            2
        );
    }

    #[test]
    fn oldest_retained_schema_upgrades_and_reopens_with_current_constraints() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.db");
        crate::store::prepare_retained_test_schema(&path, 146);
        let store = crate::SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store
            .with_conn(|c| {
                assert_eq!(
                    c.query_row(
                        "SELECT max(version) FROM __yoi_schema_migrations",
                        [],
                        |r| r.get::<_, i64>(0)
                    )?,
                    156
                );
                assert_eq!(
                    c.query_row("SELECT COUNT(*) FROM user_notifications", [], |r| r
                        .get::<_, i64>(0))?,
                    0
                );
                Ok(())
            })
            .unwrap();
        drop(store);
        drop(crate::SqliteWorkspaceStore::open_for_test(&path).unwrap());
    }
}
