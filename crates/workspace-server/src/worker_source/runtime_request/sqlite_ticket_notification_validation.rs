//! Additional source-snapshot checks for personal Ticket notifications.

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ticket::{TicketConversationComment, TicketConversationPrincipal};

use super::reject;
use crate::{Result, user_notifications::Target};

// Decode only the source facts that capture binds to the post. In particular,
// the saved case state is not a claim about the Ticket's current state.
#[derive(Deserialize)]
struct SourceFacts {
    principal_kind: String,
    principal_id: String,
    conversation: ConversationFacts,
}

#[derive(Deserialize)]
struct ConversationFacts {
    post_ref: String,
    original_digest: String,
}

const PERSONAL_SOURCES: &str = "
    SELECT s.sequence,s.workspace_id,s.ticket_id,s.input_event_id,s.mr_owner_operation_id,
           s.kind,s.actor,s.event_index,s.facts_json,e.event_ref,e.author,e.archived,
           k.resource_key,a.value,i.value,o.value
    FROM main.notification_sources s
    LEFT JOIN main.typed_tickets t
      ON (t.workspace_id,t.ticket_id)=(s.workspace_id,s.ticket_id)
    LEFT JOIN main.typed_ticket_events e
      ON (e.workspace_id,e.ticket_id,e.event_index)=(t.workspace_id,t.ticket_id,s.event_index)
      AND e.kind='comment'
    LEFT JOIN main.workspace_resource_keys k
      ON (k.workspace_id,k.resource_id)=(t.workspace_id,t.ticket_id) AND k.resource_kind='ticket'
    LEFT JOIN main.typed_ticket_event_attributes a
      ON (a.workspace_id,a.ticket_id,a.event_index)=(e.workspace_id,e.ticket_id,e.event_index)
      AND a.key='conversation_author'
    LEFT JOIN main.typed_ticket_event_attributes i
      ON (i.workspace_id,i.ticket_id,i.event_index)=(e.workspace_id,e.ticket_id,e.event_index)
      AND i.key='conversation_comment_input'
    LEFT JOIN main.typed_ticket_event_attributes o
      ON (o.workspace_id,o.ticket_id,o.event_index)=(e.workspace_id,e.ticket_id,e.event_index)
      AND o.key='operation_key'
    WHERE s.role='conversation_user'";

pub(super) fn validate(conn: &Connection) -> Result<()> {
    // Do not filter before decoding: list/read decode every stored target, even
    // for an unavailable post. The parent's settled-delivery check binds the
    // decoded TicketPost coordinates and time to the corresponding source/event.
    let mut targets = conn.prepare("SELECT id,target_json FROM main.user_notifications")?;
    let mut rows = targets.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let _: Target = serde_json::from_str(&row.get::<_, String>(1)?).map_err(|_| {
            reject(format!(
                "invalid SQLite User notification target for ID {id}"
            ))
        })?;
    }

    // A retained source also feeds the personal mention projection independently
    // of an Inbox row. Do not require a receipt for a suppressed source here.
    let mut sources = conn.prepare(PERSONAL_SOURCES)?;
    let mut rows = sources.query([])?;
    let mut mentions = conn.prepare(
        "SELECT target FROM main.typed_ticket_event_references
         WHERE (workspace_id,ticket_id,event_index)=(?1,?2,?3) AND kind='mention_user'",
    )?;
    while let Some(row) = rows.next()? {
        let sequence: i64 = row.get(0)?;
        let invalid = |reason: &str| {
            reject(format!(
                "SQLite personal Ticket source {sequence}: {reason}"
            ))
        };
        let workspace: String = row.get(1)?;
        let ticket: String = row.get(2)?;
        let source_id: String = row.get(3)?;
        let owner_operation: String = row.get(4)?;
        let kind: String = row.get(5)?;
        let source_actor: Option<String> = row.get(6)?;
        let event_index: Option<i64> = row.get(7)?;
        let facts: SourceFacts = serde_json::from_str(&row.get::<_, String>(8)?)
            .map_err(|_| invalid("invalid saved source facts"))?;
        let post_ref: Option<String> = row.get(9)?;
        let post_actor: Option<String> = row.get(10)?;
        let archived: Option<bool> = row.get(11)?;
        let ticket_key: Option<String> = row.get(12)?;
        let author: Option<String> = row.get(13)?;
        let original: Option<String> = row.get(14)?;
        let operation_key: Option<String> = row.get(15)?;

        let (Some(event_index), Some(post_ref), Some(archived)) = (event_index, post_ref, archived)
        else {
            return Err(invalid("missing same-Workspace Ticket comment"));
        };
        // An archived post still has an event and fixed evidence; it is not
        // projected. A missing event is not archival. A live event without its
        // Workspace-local key would silently disappear from both product reads.
        if !archived && ticket_key.is_none() {
            return Err(invalid("missing same-Workspace Ticket resource key"));
        }
        if kind != "comment"
            || !owner_operation.is_empty()
            || facts.principal_kind != "user"
            || facts.conversation.post_ref != post_ref
        {
            return Err(invalid("source does not identify this User mention post"));
        }
        let author: TicketConversationPrincipal = serde_json::from_str(
            author
                .as_deref()
                .ok_or_else(|| invalid("missing conversation author"))?,
        )
        .map_err(|_| invalid("invalid conversation author"))?;
        let original: TicketConversationComment = serde_json::from_str(
            original
                .as_deref()
                .ok_or_else(|| invalid("missing original comment input"))?,
        )
        .map_err(|_| invalid("invalid original comment input"))?;
        original
            .validate()
            .map_err(|_| invalid("invalid original comment input"))?;
        let actor = match &author {
            TicketConversationPrincipal::User { account_id } => format!("user:{account_id}"),
            TicketConversationPrincipal::Subject { subject_id } => format!("subject:{subject_id}"),
        };
        if original.author.as_ref() != Some(&author)
            || operation_key.as_deref() != Some(&original.operation_key)
            || source_actor.as_deref() != Some(&actor)
            || post_actor.as_deref() != Some(&actor)
        {
            return Err(invalid(
                "saved author or operation key differs from original input",
            ));
        }

        let recipient = TicketConversationPrincipal::User {
            account_id: facts.principal_id,
        };
        if !original.mentions.contains(&recipient) {
            return Err(invalid("source recipient not in original mentions"));
        }
        // Use capture's canonical, typed JSON encodings, never the currently
        // editable body or the caller's membership/account/Subject state.
        if capture_digest(&original)? != facts.conversation.original_digest
            || source_id
                != format!(
                    "conversation-user-post:{}",
                    capture_digest(&(&workspace, &ticket, &post_ref, &recipient))?
                )
        {
            return Err(invalid(
                "source identity or digest differs from original input",
            ));
        }

        let mut expected: Vec<_> = original
            .mentions
            .into_iter()
            .filter_map(|principal| match principal {
                TicketConversationPrincipal::User { account_id } => Some(account_id),
                TicketConversationPrincipal::Subject { .. } => None,
            })
            .collect();
        let mut actual = mentions
            .query_map(params![workspace, ticket, event_index], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        expected.sort_unstable();
        actual.sort_unstable();
        if actual != expected {
            return Err(invalid(
                "stored User mention references differ from original input",
            ));
        }
    }
    Ok(())
}

fn capture_digest(value: &impl Serialize) -> Result<String> {
    let json = serde_json::to_vec(value)
        .map_err(|_| reject("cannot encode SQLite personal Ticket source evidence"))?;
    Ok(Sha256::digest(json)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        // Only the relations read by the supplemental validator. No current
        // account, membership or Subject rows, and no notification decisions.
        conn.execute_batch(r#"
            CREATE TABLE user_notifications(id INTEGER, target_json TEXT);
            CREATE TABLE typed_tickets(workspace_id TEXT, ticket_id TEXT);
            CREATE TABLE workspace_resource_keys(workspace_id TEXT, resource_kind TEXT, resource_id TEXT, resource_key TEXT);
            CREATE TABLE typed_ticket_events(workspace_id TEXT, ticket_id TEXT, event_index INTEGER, event_ref TEXT,
                kind TEXT, author TEXT, archived INTEGER, body TEXT);
            CREATE TABLE typed_ticket_event_attributes(workspace_id TEXT, ticket_id TEXT, event_index INTEGER, key TEXT, value TEXT);
            CREATE TABLE typed_ticket_event_references(workspace_id TEXT, ticket_id TEXT, event_index INTEGER, kind TEXT, target TEXT);
            CREATE TABLE notification_sources(sequence INTEGER, workspace_id TEXT, ticket_id TEXT, input_event_id TEXT,
                mr_owner_operation_id TEXT, kind TEXT, actor TEXT, event_index INTEGER, facts_json TEXT, role TEXT);
            INSERT INTO typed_tickets VALUES ('w','t');
            INSERT INTO workspace_resource_keys VALUES ('w','ticket','t','T-1');
            INSERT INTO typed_ticket_events VALUES ('w','t',3,'t:3','comment','subject:former-author',0,'edited');
            INSERT INTO typed_ticket_event_attributes VALUES
                ('w','t',3,'operation_key','post-1'),
                ('w','t',3,'conversation_author','{"kind":"subject","subject_id":"former-author"}'),
                ('w','t',3,'conversation_comment_input',
                    '{"operation_key":"post-1","body":"original","mentions":[{"kind":"user","account_id":"reader"}],"reply_to":null,"author":{"kind":"subject","subject_id":"former-author"}}');
            INSERT INTO typed_ticket_event_references VALUES ('w','t',3,'mention_user','reader');
            INSERT INTO notification_sources VALUES (1,'w','t',
                'conversation-user-post:f4759b58e1de065ae10806698f553263d5d6211a9ad51a3fa88d946145f1f977',
                '','comment','subject:former-author',3,
                '{"principal_kind":"user","principal_id":"reader","conversation":{"post_ref":"t:3","original_digest":"0a16953ce953ef9d11b9bb0d4fc6938c04fc0b89139d0c650b37ed419f9caadf"}}',
                'conversation_user');
            INSERT INTO user_notifications VALUES (2,'{"kind":"ticket_post","ticket_id":"t","event_ref":"t:3"}');
        "#).unwrap();
        conn
    }

    #[test]
    fn validates_edited_or_archived_post_from_retained_evidence() {
        let conn = fixture();
        validate(&conn).unwrap();
        conn.execute_batch("UPDATE typed_ticket_events SET archived=1")
            .unwrap();
        validate(&conn).unwrap();
        conn.execute_batch("DELETE FROM typed_ticket_events")
            .unwrap();
        assert!(
            validate(&conn)
                .unwrap_err()
                .to_string()
                .contains("missing same-Workspace Ticket comment")
        );
    }

    #[test]
    fn rejects_personal_target_and_immutable_evidence_corruption() {
        for (fault, reason) in [
            (
                "UPDATE user_notifications SET target_json=json_set(target_json,'$.extra',1)",
                "invalid SQLite User notification target",
            ),
            (
                "DELETE FROM typed_ticket_event_attributes WHERE key='conversation_author'",
                "missing conversation author",
            ),
            (
                "DELETE FROM typed_ticket_event_attributes WHERE key='conversation_comment_input'",
                "missing original comment input",
            ),
            (
                "UPDATE typed_ticket_event_attributes SET value=json_set(value,'$.body','substituted') WHERE key='conversation_comment_input'",
                "digest differs",
            ),
            (
                "UPDATE notification_sources SET actor='subject:other'",
                "saved author or operation key differs",
            ),
            (
                "DELETE FROM typed_ticket_event_references",
                "stored User mention references differ",
            ),
            (
                "UPDATE typed_ticket_event_references SET workspace_id='foreign'",
                "stored User mention references differ",
            ),
            (
                "DELETE FROM workspace_resource_keys",
                "missing same-Workspace Ticket resource key",
            ),
            (
                "UPDATE workspace_resource_keys SET workspace_id='foreign'",
                "missing same-Workspace Ticket resource key",
            ),
        ] {
            let conn = fixture();
            conn.execute_batch(fault).unwrap();
            let error = validate(&conn).unwrap_err();
            assert!(error.to_string().contains(reason), "{fault}: {error}");
        }
    }
}
