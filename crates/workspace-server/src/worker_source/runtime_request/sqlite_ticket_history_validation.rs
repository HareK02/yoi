//! Cross-table checks for edit history in a sealed SQLite Ticket snapshot.

use rusqlite::Connection;

use super::reject;

const INVALID_EDIT_POST: &str = "SELECT EXISTS (
    SELECT 1 FROM main.typed_ticket_content_changes c
    WHERE c.body_changed = 1 AND NOT EXISTS (
        SELECT 1 FROM main.typed_ticket_events e
        WHERE e.workspace_id = c.workspace_id AND e.ticket_id = c.ticket_id
          AND e.event_ref = c.source_event_ref AND e.kind = 'comment' AND e.edited_at IS NOT NULL
          AND ((c.kind = 'content_edit' AND e.event_index = -1)
            OR (c.kind = 'comment_edit' AND e.event_index >= 0 AND c.actor IS NOT NULL
                AND c.actor = e.author AND c.actor = e.edited_by))
    )
)";

const INVALID_CHANGED_OUTBOX: &str = "SELECT EXISTS (
    SELECT 1 FROM main.typed_ticket_service_outbox o
    LEFT JOIN main.typed_ticket_content_changes c ON c.change_id = o.domain_event_ref
    LEFT JOIN main.typed_ticket_events e
      ON (e.workspace_id,e.ticket_id,e.event_ref)=(o.workspace_id,o.ticket_id,o.domain_event_ref)
    WHERE o.event_type = 'changed' AND (
        o.causation_id <> o.domain_event_ref OR o.correlation_id <> o.event_id
        OR (c.change_id IS NOT NULL AND (
            c.workspace_id <> o.workspace_id OR c.ticket_id <> o.ticket_id
            OR c.at <> o.occurred_at
        ))
        OR (c.change_id IS NULL AND (
            (e.event_ref IS NULL AND EXISTS (
                SELECT 1 FROM main.typed_tickets t
                WHERE (t.workspace_id,t.ticket_id)=(o.workspace_id,o.ticket_id)
            ))
            OR (e.at IS NOT NULL AND e.at <> o.occurred_at)
        ))
    )
)";

const DUPLICATE_CHANGED_OUTBOX: &str = "SELECT EXISTS (
    SELECT 1 FROM main.typed_ticket_service_outbox o
    JOIN main.typed_tickets t ON (t.workspace_id,t.ticket_id)=(o.workspace_id,o.ticket_id)
    WHERE o.event_type = 'changed'
    GROUP BY o.workspace_id,o.ticket_id,o.domain_event_ref HAVING count(*) > 1
)";

const REVERSED_POST_EDIT_OUTBOX: &str = "SELECT EXISTS (
    SELECT 1 FROM main.typed_ticket_content_changes c
    JOIN main.typed_ticket_service_outbox edit
      ON (edit.workspace_id,edit.ticket_id,edit.domain_event_ref)=(c.workspace_id,c.ticket_id,c.change_id)
    JOIN main.typed_ticket_service_outbox post
      ON (post.workspace_id,post.ticket_id,post.domain_event_ref)=(c.workspace_id,c.ticket_id,c.source_event_ref)
    WHERE c.body_changed = 1 AND edit.event_type = 'changed' AND post.event_type = 'changed'
      AND edit.sequence <= post.sequence
)";

pub(super) fn validate(conn: &Connection) -> crate::Result<()> {
    // The source schema checks the flags and requires NULL for title/targets-only
    // edits. Body edits point to a post, not a snapshot of its text or metadata;
    // hiding that post from the current view does not erase its earlier edits.
    // Discussion edits belong to the original author; initial requirements
    // have separate authority. Do not require an old edit's time to match the
    // latest edit, or infer write order from wall time.
    // The composite FK already checks the edit's Ticket and cascades its deletion.
    if conn.query_row(INVALID_EDIT_POST, [], |row| row.get::<_, bool>(0))? {
        return Err(reject("SQLite Ticket edit history post mismatch"));
    }

    // The two `changed` writers pass either an edit ID or the inserted event
    // ref to the same outbox writer (one record per write, with fixed
    // correlation and cause). A reference must resolve within the live
    // Ticket's history, regardless of
    // the spelling of that reference. Deleted Tickets need no surviving event
    // or edit fact; `deleted` rows use a separate deletion-operation identity.
    // Do not require the reverse: edit facts predate the outbox (no backfill),
    // and outbox retention can remove a row without removing the edit fact.
    if conn.query_row(INVALID_CHANGED_OUTBOX, [], |row| row.get::<_, bool>(0))? {
        return Err(reject("SQLite Ticket edit history outbox mismatch"));
    }
    if conn.query_row(DUPLICATE_CHANGED_OUTBOX, [], |row| row.get::<_, bool>(0))? {
        return Err(reject("duplicate SQLite Ticket changed outbox entry"));
    }
    if conn.query_row(REVERSED_POST_EDIT_OUTBOX, [], |row| row.get::<_, bool>(0))? {
        return Err(reject("SQLite Ticket post/edit outbox order mismatch"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, params};

    use super::validate;

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn.execute_batch(include_str!("../../../../ticket/src/current_schema.sql"))
            .unwrap();
        conn.execute_batch(include_str!("../../../../ticket/src/content_changes.sql"))
            .unwrap();
        conn.execute_batch(include_str!("../../../../ticket/src/service_outbox.sql"))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO typed_tickets (workspace_id,ticket_id,slug,title,status,kind,priority,
                                       workflow_state,workflow_state_explicit) VALUES
                 ('w','t','ticket','current title','open','task','P2','open',1),
                 ('other-w','t','ticket','another workspace','open','task','P2','open',1),
                 ('w','other-t','other-ticket','another ticket','open','task','P2','open',1);
             INSERT INTO typed_ticket_events
                 (workspace_id,ticket_id,event_index,event_ref,kind,body,archived) VALUES
                 ('w','t',-1,'t:-1','comment','current initial body',0),
                 ('w','t',0,'t:0','comment','current discussion body',0),
                 ('w','t',1,'t:1','commit','not a post',0),
                 ('w','t',2,'t:2','comment','archived post',1),
                 ('other-w','t',3,'t:3','comment','another workspace',0),
                 ('w','other-t',0,'other-t:0','comment','another ticket',0);
             UPDATE typed_ticket_events SET edited_at='later'
             WHERE workspace_id='w' AND ticket_id='t' AND event_index IN (-1,0,2);
             UPDATE typed_ticket_events SET author='original-author',edited_by='original-author'
             WHERE workspace_id='w' AND ticket_id='t' AND event_index IN (0,2);",
        )
        .unwrap();
        conn
    }

    fn edit(conn: &Connection, id: &str, kind: &str, at: &str, post: Option<&str>) {
        conn.execute(
            "INSERT INTO typed_ticket_content_changes VALUES (?1,'w','t',?2,?3,?4,?5,?6,0,?7)",
            params![
                id,
                kind,
                if kind == "comment_edit" {
                    "original-author"
                } else {
                    "item-editor"
                },
                at,
                post.is_none(),
                post.is_some(),
                post
            ],
        )
        .unwrap();
    }

    fn outbox(conn: &Connection, scope: (&str, &str), kind: &str, at: &str, reference: &str) {
        let id: String = conn
            .query_row("SELECT lower(hex(randomblob(16)))", [], |row| row.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO typed_ticket_service_outbox
                (event_id, workspace_id, ticket_id, event_type, occurred_at, domain_event_ref,
                 content_digest, correlation_id, causation_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?1, ?6)",
            params![id, scope.0, scope.1, kind, at, reference, "a".repeat(64)],
        )
        .unwrap();
    }

    #[test]
    fn validates_retained_pairs_without_requiring_outbox_for_all_older_edits() {
        let conn = fixture();
        edit(&conn, "title-edit", "content_edit", "after", None);
        edit(&conn, "initial-edit", "content_edit", "after", Some("t:-1"));
        edit(
            &conn,
            "pre-outbox-edit",
            "comment_edit",
            "earliest",
            Some("t:0"),
        );
        edit(&conn, "older-edit", "comment_edit", "before", Some("t:0"));
        edit(
            &conn,
            "archived-edit",
            "comment_edit",
            "before",
            Some("t:2"),
        );
        edit(&conn, "latest-edit", "comment_edit", "after", Some("t:0"));
        outbox(&conn, ("w", "t"), "changed", "created", "t:0");
        outbox(&conn, ("w", "t"), "changed", "before", "older-edit");
        for reference in ["title-edit", "initial-edit", "latest-edit"] {
            outbox(&conn, ("w", "t"), "changed", "after", reference);
        }
        validate(&conn).unwrap();
    }

    #[test]
    fn body_edits_require_a_post_of_the_correct_kind_and_scope() {
        for (kind, post) in [
            ("comment_edit", "t:4"),
            ("comment_edit", "t:3"),
            ("comment_edit", "other-t:0"),
            ("comment_edit", "t:1"),
            ("comment_edit", "t:-1"),
            ("content_edit", "t:0"),
        ] {
            let conn = fixture();
            edit(&conn, "edit", kind, "after", Some(post));
            assert!(
                validate(&conn)
                    .unwrap_err()
                    .to_string()
                    .contains("post mismatch"),
                "{kind} {post}"
            );
        }
    }

    #[test]
    fn retained_edit_outbox_rejects_a_missing_or_mismatched_fact() {
        for (scope, at, reference) in [
            (("w", "t"), "after", "missing-edit"),
            (("w", "t"), "after", "t:98765"),
            (("w", "t"), "after", "other-t:0"),
            (("w", "t"), "after", "t:3"),
            (("other-w", "t"), "after", "edit"),
            (("w", "other-t"), "after", "edit"),
            (("w", "t"), "before", "edit"),
        ] {
            let conn = fixture();
            edit(&conn, "edit", "comment_edit", "after", Some("t:0"));
            outbox(&conn, scope, "changed", at, reference);
            assert!(
                validate(&conn)
                    .unwrap_err()
                    .to_string()
                    .contains("outbox mismatch")
            );
        }
    }

    #[test]
    fn changed_outbox_requires_its_original_causation_reference() {
        let conn = fixture();
        outbox(&conn, ("w", "t"), "changed", "after", "t:0");
        conn.execute(
            "UPDATE typed_ticket_service_outbox SET causation_id='t:1'",
            [],
        )
        .unwrap();
        assert!(
            validate(&conn)
                .unwrap_err()
                .to_string()
                .contains("outbox mismatch")
        );
    }

    #[test]
    fn rejects_duplicate_retained_outbox_for_an_edit_or_event() {
        for reference in ["edit", "t:0"] {
            let conn = fixture();
            edit(&conn, "edit", "comment_edit", "after", Some("t:0"));
            for _ in 0..2 {
                outbox(&conn, ("w", "t"), "changed", "after", reference);
            }
            assert!(
                validate(&conn)
                    .unwrap_err()
                    .to_string()
                    .contains("duplicate")
            );
        }
    }

    #[test]
    fn accepts_outbox_records_after_ticket_deletion_cascades_edit_facts() {
        let conn = fixture();
        edit(&conn, "edit", "comment_edit", "after", Some("t:0"));
        outbox(&conn, ("w", "t"), "changed", "after", "edit");
        outbox(&conn, ("w", "t"), "deleted", "later", "delete-operation");
        conn.execute(
            "DELETE FROM typed_tickets WHERE workspace_id='w' AND ticket_id='t'",
            [],
        )
        .unwrap();
        let counts: (i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM typed_ticket_content_changes),
                        (SELECT count(*) FROM typed_ticket_service_outbox)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (0, 2));
        validate(&conn).unwrap();
    }
}
