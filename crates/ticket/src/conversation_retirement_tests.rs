//! Store-level conversation contract. Explicit SQL
//! constructs historical state, not current authority. The dispatcher and SQLite
//! transaction are production; Host authentication/recipient access and Runtime
//! execution authorization are deliberately outside this component test.

use super::*;
use tempfile::tempdir;

#[test]
fn queue_retirement_preserves_original_queued_metadata_event() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("queued.db"), "ws").unwrap();
    let ticket = backend
        .create(NewTicket::new("Retained queue input"))
        .unwrap();
    let conn = backend.open_connection().unwrap();
    // Frozen queue source intentionally seeded through SQL, never by reviving
    // the retired writer. The Host owns delivery/ACKs, not this component.
    conn.execute("UPDATE typed_tickets SET queued_by='original-author',queued_at='original-time' WHERE workspace_id='ws' AND ticket_id=?1", [&ticket.id]).unwrap();
    conn.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,kind,author,at,body,event_ref,state_field,reason) VALUES('ws',?1,0,'state_changed','original-author','original-time','Original pending queue input','retained-queue','routing','queued')", [&ticket.id]).unwrap();
    let original = backend.show(ticket.id.clone().into()).unwrap();
    let reopened = SqliteTicketBackend::open_verified(backend.db_path(), "ws").unwrap();
    assert!(
        matches!(reopened.queue_ready(ticket.id.clone().into(), "new-author"),
        Err(TicketError::Conflict(message)) if message.contains("retired"))
    );
    let retained = reopened.show(ticket.id.into()).unwrap();
    assert_eq!(retained, original);
    assert_eq!(retained.meta.queued_at.as_deref(), Some("original-time"));
    let event = retained.events.last().unwrap();
    assert_eq!(event.kind, TicketEventKind::StateChanged);
    assert_eq!(event.body.as_str(), "Original pending queue input");
}

#[test]
fn multiple_subjects_exchange_requests_continuations_and_replies() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("conversation.db"), "ws").unwrap();
    let ticket = backend
        .create(NewTicket::new("Shared conversation"))
        .unwrap();
    let before = backend.show(ticket.id.clone().into()).unwrap();
    let subject = |id: &str| TicketConversationPrincipal::Subject {
        subject_id: id.into(),
    };
    let recipients = vec![subject("producer"), subject("reviewer")];
    let mut reply_to = None;
    for (key, author, body) in [
        (
            "request",
            TicketConversationPrincipal::User {
                account_id: "requester".into(),
            },
            "Please split this work",
        ),
        (
            "continuation",
            subject("producer"),
            "Continue reviewing this part",
        ),
        (
            "reply",
            subject("reviewer"),
            "Review result and next question",
        ),
    ] {
        let input = TicketConversationComment {
            operation_key: key.into(),
            body: body.into(),
            mentions: recipients.clone(),
            reply_to: reply_to.clone(),
            author: Some(author),
        };
        let operation = TicketBackendOperation::ConversationComment {
            id: ticket.id.clone().into(),
            comment: input.clone(),
        };
        let TicketBackendOperationResult::ConversationComment(receipt) =
            execute_ticket_backend_operation(&backend, operation).unwrap()
        else {
            panic!("conversation receipt required")
        };
        let replay = backend
            .conversation_comment(ticket.id.clone().into(), input)
            .unwrap();
        assert_eq!(receipt, replay);
        reply_to = Some(receipt.event_ref);
    }
    let reopened = SqliteTicketBackend::open_verified(backend.db_path(), "ws").unwrap();
    let after = reopened.show(ticket.id.clone().into()).unwrap();
    assert_eq!(
        after.events.len(),
        before.events.len() + 3,
        "replay never redelivers or appends"
    );
    assert_eq!(
        ticket_content_digest(&before),
        ticket_content_digest(&after)
    );
    assert_eq!(before.meta.workflow_state, after.meta.workflow_state);
    assert_eq!(
        ticket_conversation_members(&after),
        vec![
            TicketConversationPrincipal::User {
                account_id: "requester".into()
            },
            subject("producer"),
            subject("reviewer"),
        ]
    );
}

#[test]
fn extensible_event_kinds_cannot_write_retired_posts() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("events.db"), "ws").unwrap();
    let (reference, before) = backend
        .create_with_snapshot(NewTicket::new("Conversation"))
        .unwrap();
    for kind in ["assignment_answer", "decision"] {
        let event = NewTicketEvent::new(TicketEventKind::Other(kind.into()), "not a comment");
        assert!(matches!(
            backend.add_event(reference.id.clone().into(), event),
            Err(TicketError::Conflict(_))
        ));
    }
    assert_eq!(backend.show(reference.id.into()).unwrap(), before);
}
