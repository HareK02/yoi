//! Personal delivery storage. Source domains decide recipients and stable event
//! identity inside their transaction. This store neither scans domain events nor
//! turns a saved recipient into current read authority.
pub(crate) mod projection;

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

/// Process-local invalidations only. The committed HTTP feed is the source of
/// truth for reconnect/lag recovery. Only an active recipient has a lane;
/// unrelated Workspaces/accounts cannot receive a hint or exhaust its queue.
#[derive(Clone, Default)]
pub(crate) struct Changes(std::sync::Arc<std::sync::Mutex<Lanes>>);

type Recipient = (String, String);
type Lanes = std::collections::HashMap<Recipient, tokio::sync::broadcast::Sender<()>>;

pub(crate) struct ChangeSubscription {
    changes: Changes,
    recipient: Recipient,
    receiver: Option<tokio::sync::broadcast::Receiver<()>>,
}

impl ChangeSubscription {
    pub(crate) async fn recv(
        &mut self,
    ) -> std::result::Result<(), tokio::sync::broadcast::error::RecvError> {
        self.receiver
            .as_mut()
            .expect("active notification receiver")
            .recv()
            .await
    }
}

impl Drop for ChangeSubscription {
    fn drop(&mut self) {
        let mut lanes = self.changes.0.lock().expect("notification lane lock");
        drop(self.receiver.take());
        if lanes
            .get(&self.recipient)
            .is_some_and(|sender| sender.receiver_count() == 0)
        {
            lanes.remove(&self.recipient);
        }
    }
}

impl Changes {
    pub(crate) fn publish(&self, workspace: &str, account: &str) {
        let recipient = (workspace.into(), account.into());
        if let Some(sender) = self
            .0
            .lock()
            .expect("notification lane lock")
            .get(&recipient)
        {
            let _ = sender.send(());
        }
    }

    pub(crate) fn publish_user_mentions(
        &self,
        workspace: &str,
        mentions: &[ticket::TicketConversationPrincipal],
    ) {
        for principal in mentions {
            if let ticket::TicketConversationPrincipal::User { account_id } = principal {
                self.publish(workspace, account_id);
            }
        }
    }

    pub(crate) fn subscribe(&self, workspace: &str, account: &str) -> ChangeSubscription {
        let recipient = (workspace.into(), account.into());
        let receiver = self
            .0
            .lock()
            .expect("notification lane lock")
            .entry(recipient.clone())
            .or_insert_with(|| tokio::sync::broadcast::channel(128).0)
            .subscribe();
        ChangeSubscription {
            changes: self.clone(),
            recipient,
            receiver: Some(receiver),
        }
    }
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
                    crate::store::LATEST_SCHEMA_VERSION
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
    #[test]
    fn retained_user_mention_imports_once_through_ticket_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.db");
        crate::store::prepare_retained_test_schema(&path, 155);
        Connection::open(&path).unwrap().execute_batch(r#"
            INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
            VALUES('owner','user','owner','Owner','1','1');
            INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
            VALUES('w','owner','Workspace','active','1','1');
            INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit,updated_at)
            VALUES('w','t','t','Ticket','open','task','normal','open',1,'1');
            INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,heading,body,author,at)
            VALUES('w','t',0,'ref','comment','Comment','Mention','author','1');
            INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,assignment_id,kind,event_index,facts_json)
            VALUES('w','t','event','conversation_user','','comment',0,
                '{"principal_id":"owner","principal_kind":"user","conversation":{"post_ref":"ref"}}');
        "#).unwrap();
        for _ in 0..2 {
            let store = crate::SqliteWorkspaceStore::open_for_test(&path).unwrap();
            store
                .with_conn(|c| {
                    let versions: i64 = c.query_row(
                        "SELECT count(*) FROM __yoi_schema_migrations WHERE version IN (156,157)",
                        [],
                        |r| r.get(0),
                    )?;
                    assert_eq!(versions, 2);
                    let changes: i64 =
                        c.query_row("SELECT count(*) FROM user_notification_changes", [], |r| {
                            r.get(0)
                        })?;
                    assert_eq!(changes, 1);
                    let target: String = c.query_row(
                        "SELECT target_json FROM user_notifications
                     WHERE workspace_id='w' AND account_id='owner' AND source_event_id='event'",
                        [],
                        |r| r.get(0),
                    )?;
                    assert_eq!(
                        serde_json::from_str::<Target>(&target).unwrap(),
                        Target::TicketPost {
                            ticket_id: "t".into(),
                            event_ref: "ref".into()
                        }
                    );
                    Ok(())
                })
                .unwrap();
        }
    }
}
