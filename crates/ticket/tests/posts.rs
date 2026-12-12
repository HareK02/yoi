//! Real SQLite component tests through TicketBackend, including durable edit facts.
//! Host capture is represented only by test triggers; Workspace routing is not tested here.

#[path = "posts/content_changes.rs"]
mod content_changes;
#[path = "posts/ownership.rs"]
mod ownership;

use rusqlite::{Connection, params};
use tempfile::TempDir;
use ticket::{
    MarkdownText, NewTicket, NewTicketEvent, SqliteTicketBackend, TicketBackend, TicketEventKind,
    TicketItemEdit, TicketPostEdit, migrate_sqlite_ticket_schema, ticket_content_digest,
    verify_sqlite_ticket_schema,
};

fn comment(body: &str, author: &str) -> NewTicketEvent {
    let mut event = NewTicketEvent::new(TicketEventKind::Comment, body);
    event.author = Some(author.into());
    event
}

#[test]
fn initial_and_discussion_comments_share_identity_authorship_and_cas_edits() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("posts.db");
    let backend = SqliteTicketBackend::open(&path, "workspace").unwrap();
    let mut input = NewTicket::new("Real first post");
    input.body = MarkdownText::new("First authored post");
    input.author = Some("creator".into());
    let (reference, created) = backend.create_with_snapshot(input).unwrap();
    assert_eq!(created.events.len(), 1);
    let initial = &created.events[0];
    assert_eq!(initial.kind, TicketEventKind::Comment);
    assert!(initial.is_initial);
    assert_eq!(initial.body, created.document.body);
    assert_eq!(initial.author.as_deref(), Some("creator"));
    assert_eq!(initial.at, created.meta.created_at);
    assert_eq!(created.meta.created_by.as_deref(), Some("creator"));
    assert!(initial.edited_at.is_none());
    backend
        .add_event(
            reference.id.clone().into(),
            comment("Discussion", "commenter"),
        )
        .unwrap();
    let before = backend.show(reference.id.clone().into()).unwrap();
    let ordinary = before.events[1].clone();
    assert!(!ordinary.is_initial);
    assert_eq!(ordinary.kind, initial.kind);
    let initial_time = initial.at.clone();
    for original in [ordinary, initial.clone()] {
        let edit = TicketPostEdit {
            event_ref: original.event_ref.clone(),
            expected_body: original.body.clone(),
            body: MarkdownText::new(format!("Edited {}", original.event_ref)),
            author: if original.is_initial {
                "editor".into()
            } else {
                original.author.clone().unwrap()
            },
        };
        let (previous, current) = backend
            .edit_post_with_snapshots(reference.id.clone().into(), edit.clone())
            .unwrap();
        let post = current
            .events
            .iter()
            .find(|p| p.event_ref == original.event_ref)
            .unwrap();
        assert_eq!(post.author, original.author);
        assert_eq!(post.at, original.at);
        assert_eq!(post.edited_by.as_deref(), Some(edit.author.as_str()));
        assert!(post.edited_at.is_some());
        assert_eq!(current.meta.created_by.as_deref(), Some("creator"));
        assert_eq!(current.meta.created_at, initial_time);
        assert_eq!(current.events.len(), 2);
        if original.is_initial {
            assert_eq!(current.document.body, edit.body);
            assert_ne!(
                ticket_content_digest(&previous),
                ticket_content_digest(&current)
            );
        } else {
            assert_eq!(
                ticket_content_digest(&previous),
                ticket_content_digest(&current)
            );
        }
        assert!(
            backend
                .edit_post(reference.id.clone().into(), edit)
                .is_err()
        );
        assert_eq!(backend.show(reference.id.clone().into()).unwrap(), current);
    }
    let previous = backend.show(reference.id.clone().into()).unwrap();
    let edited = backend
        .edit_item(
            reference.id.clone().into(),
            TicketItemEdit {
                title: Some("New title".into()),
                body: Some(MarkdownText::new("Item authoring edits initial post")),
                author: Some("item-editor".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(edited.events.len(), previous.events.len());
    assert_eq!(edited.events[0].author, previous.events[0].author);
    assert_eq!(edited.events[0].at, previous.events[0].at);
    assert_eq!(edited.events[0].edited_by.as_deref(), Some("item-editor"));
    assert_eq!(edited.document.body, edited.events[0].body);
    assert!(
        edited
            .events
            .iter()
            .all(|e| !matches!(e.kind.as_str(), "create" | "item_edit"))
    );
    let reopened = SqliteTicketBackend::open(&path, "workspace").unwrap();
    assert_eq!(reopened.show(reference.id.into()).unwrap(), edited);
    let conn = Connection::open(path).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM pragma_table_info('typed_tickets') WHERE name='body'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn editing_rejects_system_judgments_other_tickets_and_missing_identity() {
    let temp = TempDir::new().unwrap();
    let backend = SqliteTicketBackend::open(temp.path().join("posts.db"), "workspace").unwrap();
    let first = backend.create(NewTicket::new("first")).unwrap();
    let second = backend.create(NewTicket::new("second")).unwrap();
    let mut event = comment("System judgment", "system");
    event.kind = TicketEventKind::Plan;
    backend.add_event(first.id.clone().into(), event).unwrap();
    let ticket = backend.show(first.id.clone().into()).unwrap();
    let system = &ticket.events[1];
    let edit = TicketPostEdit {
        event_ref: system.event_ref.clone(),
        expected_body: system.body.clone(),
        body: MarkdownText::new("changed"),
        author: "editor".into(),
    };
    assert!(
        backend
            .edit_post(first.id.clone().into(), edit.clone())
            .is_err()
    );
    assert!(backend.edit_post(second.id.into(), edit).is_err());
    let initial = &ticket.events[0];
    assert!(
        backend
            .edit_post(
                first.id.clone().into(),
                TicketPostEdit {
                    event_ref: initial.event_ref.clone(),
                    expected_body: initial.body.clone(),
                    body: MarkdownText::new("changed"),
                    author: " ".into()
                }
            )
            .is_err()
    );
    assert_eq!(backend.show(first.id.into()).unwrap(), ticket);
}

#[test]
fn edit_post_dispatch_round_trips_atomic_ticket_snapshots() {
    use ticket::{
        TicketBackendOperation, TicketBackendOperationResult, execute_ticket_backend_operation,
    };
    let temp = TempDir::new().unwrap();
    let backend = SqliteTicketBackend::open(temp.path().join("dispatch.db"), "workspace").unwrap();
    let (reference, before) = backend
        .create_with_snapshot(NewTicket::new("Dispatch"))
        .unwrap();
    let request = TicketBackendOperation::EditPost {
        id: reference.id.clone().into(),
        edit: TicketPostEdit {
            event_ref: before.events[0].event_ref.clone(),
            expected_body: before.document.body.clone(),
            body: MarkdownText::new("Rescoped requirements"),
            author: "caller".into(),
        },
    };
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json["operation"], "edit_post");
    let decoded = serde_json::from_value(json).unwrap();
    let result = execute_ticket_backend_operation(&backend, decoded).unwrap();
    let wire = serde_json::to_value(&result).unwrap();
    assert_eq!(wire["result"], "ticket_snapshots");
    assert_eq!(
        wire["value"]["previous"]["document"]["body"],
        before.document.body.as_str()
    );
    assert_eq!(
        wire["value"]["current"]["document"]["body"],
        "Rescoped requirements"
    );
    let TicketBackendOperationResult::TicketSnapshots { previous, current } =
        serde_json::from_value(wire).unwrap()
    else {
        panic!("wrong result variant")
    };
    assert_eq!(previous, before);
    assert_eq!(backend.show(reference.id.into()).unwrap(), current);
    assert_ne!(
        ticket_content_digest(&previous),
        ticket_content_digest(&current)
    );
    assert!(execute_ticket_backend_operation(&backend, request).is_err());
}
