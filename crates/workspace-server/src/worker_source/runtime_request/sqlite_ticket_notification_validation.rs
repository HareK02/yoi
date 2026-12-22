//! Cross-check immutable Ticket conversation posts and personal notification evidence.

use std::collections::BTreeSet;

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
           s.kind,s.actor,s.facts_json,e.event_ref,e.author,e.archived,
           k.resource_key,i.value,d.delivery_id
    FROM main.notification_sources s
    LEFT JOIN main.typed_tickets t
      ON (t.workspace_id,t.ticket_id)=(s.workspace_id,s.ticket_id)
    LEFT JOIN main.typed_ticket_events e
      ON (e.workspace_id,e.ticket_id,e.event_index)=(t.workspace_id,t.ticket_id,s.event_index)
      AND e.kind='comment'
    LEFT JOIN main.workspace_resource_keys k
      ON (k.workspace_id,k.resource_id)=(t.workspace_id,t.ticket_id) AND k.resource_kind='ticket'
    LEFT JOIN main.typed_ticket_event_attributes i
      ON (i.workspace_id,i.ticket_id,i.event_index)=(e.workspace_id,e.ticket_id,e.event_index)
      AND i.key='conversation_comment_input'
    LEFT JOIN main.notification_decisions d ON d.source_sequence=s.sequence
    WHERE s.role='conversation_user'";

const CONVERSATION_POSTS: &str = "
    SELECT e.workspace_id,e.ticket_id,e.event_index,e.event_ref,e.kind,e.author,a.value,i.value,o.value,e.at,
           e.body,e.edited_at
    FROM main.typed_ticket_events e
    LEFT JOIN main.typed_ticket_event_attributes a
      ON (a.workspace_id,a.ticket_id,a.event_index)=(e.workspace_id,e.ticket_id,e.event_index)
      AND a.key='conversation_author'
    LEFT JOIN main.typed_ticket_event_attributes i
      ON (i.workspace_id,i.ticket_id,i.event_index)=(e.workspace_id,e.ticket_id,e.event_index)
      AND i.key='conversation_comment_input'
    LEFT JOIN main.typed_ticket_event_attributes o
      ON (o.workspace_id,o.ticket_id,o.event_index)=(e.workspace_id,e.ticket_id,e.event_index)
      AND o.key='operation_key'
    WHERE a.key IS NOT NULL OR i.key IS NOT NULL";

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

    validate_conversation_posts(conn)?;
    validate_personal_sources(conn)
}

fn validate_conversation_posts(conn: &Connection) -> Result<()> {
    // Only the conversation writer stamps either reserved attribute, and it
    // always saves both. Legacy AddEvent can carry arbitrary references or
    // provenance; neither a reference spelling nor a display author proves a receipt.
    let mut replay_keys = BTreeSet::new();
    let mut posts = conn.prepare(CONVERSATION_POSTS)?;
    let mut rows = posts.query([])?;
    let mut references = conn.prepare(
        "SELECT kind,target FROM main.typed_ticket_event_references
         WHERE (workspace_id,ticket_id,event_index)=(?1,?2,?3)
           AND kind IN ('mention_user','mention_subject','reply_to')",
    )?;
    let mut reply_exists = conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM main.typed_ticket_events
         WHERE (workspace_id,ticket_id,event_ref)=(?1,?2,?3)
           AND kind='comment' AND event_index<?4)",
    )?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let ticket: String = row.get(1)?;
        let index: i64 = row.get(2)?;
        let post_ref: String = row.get(3)?;
        let invalid = |reason: &str| {
            reject(format!(
                "SQLite Ticket conversation post {workspace}/{post_ref}: {reason}"
            ))
        };
        if row.get::<_, String>(4)? != "comment" || index < 0 {
            return Err(invalid(
                "conversation receipt is not on an ordinary comment",
            ));
        }
        // Both replay paths require the original acceptance time; a NULL in a
        // legacy event without a conversation receipt has no such implication.
        if row.get::<_, Option<String>>(9)?.is_none() {
            return Err(invalid("missing original comment time"));
        }
        let actor: Option<String> = row.get(5)?;
        let author = row.get::<_, Option<String>>(6)?;
        let author: TicketConversationPrincipal = serde_json::from_str(
            author
                .as_deref()
                .ok_or_else(|| invalid("missing conversation author"))?,
        )
        .map_err(|_| invalid("invalid conversation author"))?;
        let original = decode_original(row.get(7)?, &invalid)?;
        original
            .validate()
            .map_err(|_| invalid("invalid original comment input"))?;
        // An unedited post and its exact replay input were written together.
        // An edit leaves the receipt and original notification digest unchanged.
        if row.get::<_, Option<String>>(11)?.is_none()
            && row.get::<_, String>(10)? != original.body.as_str()
        {
            return Err(invalid("unedited comment body differs from original input"));
        }
        let operation_key: Option<String> = row.get(8)?;
        let author_label = match &author {
            TicketConversationPrincipal::User { account_id } => format!("user:{account_id}"),
            TicketConversationPrincipal::Subject { subject_id } => format!("subject:{subject_id}"),
        };
        if original.author.as_ref() != Some(&author)
            || operation_key.as_deref() != Some(&original.operation_key)
            || actor.as_deref() != Some(&author_label)
        {
            return Err(invalid(
                "saved author or operation key differs from original input",
            ));
        }

        // Unlike general metadata events (e.g. tag deletion fanout), a
        // conversation receipt has exactly one owning post per Workspace/key.
        if !replay_keys.insert((workspace.clone(), original.operation_key.clone())) {
            return Err(invalid("duplicate conversation replay key"));
        }

        let mut expected: Vec<_> = original
            .mentions
            .iter()
            .map(|principal| match principal {
                TicketConversationPrincipal::User { account_id } => {
                    ("mention_user".into(), account_id.clone())
                }
                TicketConversationPrincipal::Subject { subject_id } => {
                    ("mention_subject".into(), subject_id.clone())
                }
            })
            .collect();
        if let Some(reply) = original.reply_to {
            // Archive visibility can change after the reply was written. The
            // retained target must still be a prior comment on this Ticket.
            let exists: bool =
                reply_exists.query_row(params![workspace, ticket, reply, index], |r| r.get(0))?;
            if !exists {
                return Err(invalid(
                    "reply target is not an earlier same-Ticket comment",
                ));
            }
            expected.push(("reply_to".into(), reply));
        }
        let mut actual = references
            .query_map(params![workspace, ticket, index], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        expected.sort_unstable();
        actual.sort_unstable();
        if actual != expected {
            return Err(invalid(
                "stored conversation references differ from original input",
            ));
        }
    }
    Ok(())
}

fn decode_original(
    original: Option<String>,
    invalid: &impl Fn(&str) -> crate::Error,
) -> Result<TicketConversationComment> {
    serde_json::from_str(
        original
            .as_deref()
            .ok_or_else(|| invalid("missing original comment input"))?,
    )
    .map_err(|_| invalid("invalid original comment input"))
}

fn validate_personal_sources(conn: &Connection) -> Result<()> {
    // A retained source also feeds the personal mention projection independently
    // of an Inbox row. Do not require an Inbox row for a suppressed source here.
    let mut sources = conn.prepare(PERSONAL_SOURCES)?;
    let mut rows = sources.query([])?;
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
        let facts: SourceFacts = serde_json::from_str(&row.get::<_, String>(7)?)
            .map_err(|_| invalid("invalid saved source facts"))?;
        let post_ref: Option<String> = row.get(8)?;
        let post_actor: Option<String> = row.get(9)?;
        let archived: Option<bool> = row.get(10)?;
        let ticket_key: Option<String> = row.get(11)?;
        let original: Option<String> = row.get(12)?;
        let delivery_id: Option<String> = row.get(13)?;

        let (Some(post_ref), Some(archived)) = (post_ref, archived) else {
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
        // The post pass already binds the structured author and operation key to
        // the retained input. Here bind the source actor to that same post.
        let original = decode_original(original, &invalid)?;
        if source_actor != post_actor {
            return Err(invalid("source actor differs from saved post author"));
        }

        let recipient = TicketConversationPrincipal::User {
            account_id: facts.principal_id,
        };
        if !original.mentions.contains(&recipient) {
            return Err(invalid("source recipient not in original mentions"));
        }
        // Use capture's canonical, typed JSON encodings, never the currently
        // editable body or the caller's membership/account/Subject state.
        let identity = capture_digest(&(&workspace, &ticket, &post_ref, &recipient))?;
        if capture_digest(&original)? != facts.conversation.original_digest
            || source_id != format!("conversation-user-post:{identity}")
        {
            return Err(invalid(
                "source identity or digest differs from original input",
            ));
        }
        let expected_delivery = format!("conversation-user-notification:{identity}");
        if delivery_id.as_deref() != Some(expected_delivery.as_str()) {
            return Err(invalid(
                "decision delivery ID does not match canonical User source",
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
        // account, membership or Subject rows.
        conn.execute_batch(r#"
            CREATE TABLE user_notifications(id INTEGER, target_json TEXT);
            CREATE TABLE typed_tickets(workspace_id TEXT, ticket_id TEXT);
            CREATE TABLE workspace_resource_keys(workspace_id TEXT, resource_kind TEXT, resource_id TEXT, resource_key TEXT);
            CREATE TABLE typed_ticket_events(workspace_id TEXT, ticket_id TEXT, event_index INTEGER, event_ref TEXT,
                kind TEXT, author TEXT, archived INTEGER, body TEXT, at TEXT, edited_at TEXT);
            CREATE TABLE typed_ticket_event_attributes(workspace_id TEXT, ticket_id TEXT, event_index INTEGER, key TEXT, value TEXT);
            CREATE TABLE typed_ticket_event_references(workspace_id TEXT, ticket_id TEXT, event_index INTEGER, kind TEXT, target TEXT);
            CREATE TABLE notification_sources(sequence INTEGER, workspace_id TEXT, ticket_id TEXT, input_event_id TEXT,
                mr_owner_operation_id TEXT, kind TEXT, actor TEXT, event_index INTEGER, facts_json TEXT, role TEXT);
            CREATE TABLE notification_decisions(source_sequence INTEGER PRIMARY KEY, delivery_id TEXT, disposition TEXT);
            INSERT INTO typed_tickets VALUES ('w','t');
            INSERT INTO workspace_resource_keys VALUES ('w','ticket','t','T-1');
            INSERT INTO typed_ticket_events VALUES ('w','t',3,'t:3','comment','subject:former-author',0,'edited','t0','t1');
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
            INSERT INTO notification_decisions VALUES (1,
                'conversation-user-notification:f4759b58e1de065ae10806698f553263d5d6211a9ad51a3fa88d946145f1f977',
                'deliver');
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

    fn source_free_post() -> Connection {
        let conn = fixture();
        conn.execute_batch("DELETE FROM user_notifications;
             DELETE FROM notification_decisions;
             DELETE FROM notification_sources;
             INSERT INTO typed_ticket_events VALUES ('w','t',0,'t:0','comment','legacy-author',1,'old post',NULL,NULL);")
            .unwrap();
        conn
    }

    #[test]
    fn rejects_unexpected_reply_on_source_free_post() {
        let conn = source_free_post();
        validate(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO typed_ticket_event_references VALUES ('w','t',3,'reply_to','t:0');",
        )
        .unwrap();
        assert!(
            validate(&conn)
                .unwrap_err()
                .to_string()
                .contains("stored conversation references differ")
        );
    }

    #[test]
    fn validates_source_free_conversation_against_all_retained_post_evidence() {
        for (fault, reason) in [
            (
                "UPDATE typed_ticket_events SET at=NULL WHERE event_index=3",
                "missing original comment time",
            ),
            (
                "DELETE FROM typed_ticket_event_references WHERE kind='reply_to'",
                "stored conversation references differ",
            ),
            (
                "DELETE FROM typed_ticket_event_references WHERE kind='mention_subject'",
                "stored conversation references differ",
            ),
            (
                "DELETE FROM typed_ticket_event_references WHERE kind='mention_user'",
                "stored conversation references differ",
            ),
            (
                "UPDATE typed_ticket_event_references SET target='reader' WHERE kind='mention_subject'",
                "stored conversation references differ",
            ),
            (
                "INSERT INTO typed_ticket_event_references VALUES ('w','t',3,'reply_to','t:0')",
                "stored conversation references differ",
            ),
            (
                "UPDATE typed_ticket_events SET kind='other' WHERE event_index=0",
                "reply target is not an earlier same-Ticket comment",
            ),
            (
                "UPDATE typed_ticket_events SET workspace_id='foreign' WHERE event_index=0",
                "reply target is not an earlier same-Ticket comment",
            ),
            (
                "DELETE FROM typed_ticket_event_attributes WHERE key='conversation_comment_input'",
                "missing original comment input",
            ),
            (
                "DELETE FROM typed_ticket_event_attributes WHERE key='operation_key'",
                "saved author or operation key differs",
            ),
        ] {
            let conn = source_free_post();
            conn.execute_batch(r#"
                UPDATE typed_ticket_event_attributes
                  SET value=json_set(value,'$.reply_to','t:0','$.mentions[1]',json('{"kind":"subject","subject_id":"departed-recipient"}'))
                  WHERE key='conversation_comment_input';
                INSERT INTO typed_ticket_event_references VALUES
                    ('w','t',3,'reply_to','t:0'), ('w','t',3,'mention_subject','departed-recipient');
            "#).unwrap();
            validate(&conn).unwrap();
            conn.execute_batch(fault).unwrap();
            let error = validate(&conn).unwrap_err();
            assert!(error.to_string().contains(reason), "{fault}: {error}");
        }
    }

    #[test]
    fn does_not_retrofit_legacy_add_event_references_or_provenance() {
        let conn = source_free_post();
        conn.execute_batch("DELETE FROM typed_ticket_event_attributes WHERE key<>'operation_key';
            INSERT INTO typed_ticket_event_references VALUES ('w','t',3,'reply_to','legacy-external-ref');")
            .unwrap();
        validate(&conn).unwrap();
    }

    #[test]
    fn validates_canonical_suppression_without_an_inbox_row() {
        let conn = fixture();
        conn.execute_batch(
            "UPDATE notification_decisions SET disposition='suppress';
            DELETE FROM user_notifications;",
        )
        .unwrap();
        validate(&conn).unwrap();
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
                "source actor differs from saved post author",
            ),
            (
                "UPDATE notification_decisions SET delivery_id='unrelated'",
                "decision delivery ID does not match canonical User source",
            ),
            (
                "DELETE FROM notification_decisions",
                "decision delivery ID does not match canonical User source",
            ),
            (
                "DELETE FROM typed_ticket_event_references",
                "stored conversation references differ",
            ),
            (
                "UPDATE typed_ticket_event_references SET workspace_id='foreign'",
                "stored conversation references differ",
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
