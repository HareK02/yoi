//! Store-level conversation contract with retained assignment history. Explicit SQL
//! constructs historical state, not current authority. The dispatcher and SQLite
//! transaction are production; Host authentication/recipient access and Runtime
//! execution authorization are deliberately outside this component test.

use super::*;
use tempfile::tempdir;

#[test]
fn queue_retirement_preserves_original_queued_metadata_event_and_assignment_delivery_context() {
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
    conn.execute("INSERT INTO typed_ticket_event_attributes(workspace_id,ticket_id,event_index,key,value) VALUES('ws',?1,0,'orchestrator_assignment_id','original-assignment')", [&ticket.id]).unwrap();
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
    assert_eq!(
        event.attributes["orchestrator_assignment_id"],
        "original-assignment"
    );
}

#[test]
fn multiple_subjects_exchange_requests_continuations_and_replies_without_owning_legacy_assignment()
{
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("conversation.db"), "ws").unwrap();
    let ticket = backend
        .create(NewTicket::new("Shared conversation"))
        .unwrap();
    let conn = backend.open_connection().unwrap();
    // The retired sole-assignee constraint stays intact for retained work. It
    // must not limit ordinary conversation to that Subject or create assignments
    // for newly mentioned Subjects.
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.execute("INSERT INTO ticket_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,assigned_by,assigned_at) VALUES('ws',?1,'legacy','orchestrator','subject','legacy-owner','historical-author','original-time')", [&ticket.id]).unwrap();
    conn.execute("INSERT INTO ticket_current_worker_assignments(workspace_id,ticket_id,assignment_id,role,principal_kind,principal_id,updated_at) VALUES('ws',?1,'legacy','orchestrator','subject','legacy-owner','original-time')", [&ticket.id]).unwrap();
    conn.execute("INSERT INTO ticket_worker_assignment_events(workspace_id,ticket_id,role,event_id,action,assignment_id,actor,created_at,operation_id) VALUES('ws',?1,'orchestrator','legacy-event','assigned','legacy','historical-author','original-time','legacy-key')", [&ticket.id]).unwrap();
    conn.execute_batch("COMMIT").unwrap();
    let tracking_before =
        sqlite_current_ticket_assignment_tracking(&conn, "ws", &ticket.id).unwrap();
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
    let conn = reopened.open_connection().unwrap();
    assert_eq!(
        sqlite_current_ticket_assignment_tracking(&conn, "ws", &ticket.id).unwrap(),
        tracking_before
    );
    for (table, expected) in [
        ("ticket_worker_assignments", 1),
        ("ticket_current_worker_assignments", 1),
        ("ticket_worker_assignment_events", 1),
        ("typed_ticket_assignment_tracking_history", 1),
        ("typed_ticket_assignment_tracking_operations", 0),
        ("typed_ticket_assignment_comment_inputs", 0),
    ] {
        let count: i64 = conn
            .query_row(
                &format!("SELECT count(*) FROM {table} WHERE workspace_id='ws'"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            count, expected,
            "conversation must leave retained {table} untouched"
        );
    }
}
