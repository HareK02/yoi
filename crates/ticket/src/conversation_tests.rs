//! SQLite component tests of the production operation dispatcher and durable event
//! transaction. Host authentication/recipient eligibility and Runtime delivery are
//! owned by the server suites, not replaced by claims made in these store tests.

use super::*;
use tempfile::tempdir;

fn user(id: &str) -> TicketConversationPrincipal {
    TicketConversationPrincipal::User {
        account_id: id.into(),
    }
}

fn subject(id: &str) -> TicketConversationPrincipal {
    TicketConversationPrincipal::Subject {
        subject_id: id.into(),
    }
}

fn comment(key: &str) -> TicketConversationComment {
    TicketConversationComment {
        operation_key: key.into(),
        body: "  Original\nbody 日本語\n".into(),
        mentions: vec![user("reader"), subject("producer"), subject("reviewer")],
        reply_to: None,
        author: Some(user("writer")),
    }
}

fn counts(backend: &SqliteTicketBackend, ticket: &str) -> (i64, i64) {
    let conn = backend.open_connection().unwrap();
    let count = |table: &str| {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE workspace_id=?1 AND ticket_id=?2"),
            params![backend.workspace_id, ticket],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    (
        count("typed_ticket_events"),
        count("typed_ticket_service_outbox"),
    )
}

#[test]
fn comment_dispatch_persists_stable_members_and_reply_without_assignment_or_work_state() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("comments.db"), "ws").unwrap();
    let ticket = backend.create(NewTicket::new("Conversation")).unwrap();
    let before = backend.show(ticket.id.clone().into()).unwrap();
    assert!(
        ticket_conversation_members(&before).is_empty(),
        "legacy authors are not identities"
    );
    let initial = &before
        .events
        .iter()
        .find(|post| post.is_initial)
        .unwrap()
        .event_ref;
    let mut input = comment("first-comment");
    input.reply_to = Some(initial.clone());
    let result = execute_ticket_backend_operation(
        &backend,
        TicketBackendOperation::ConversationComment {
            id: ticket.id.clone().into(),
            comment: input.clone(),
        },
    )
    .unwrap();
    let TicketBackendOperationResult::ConversationComment(receipt) = result else {
        panic!("comment receipt required")
    };
    let reopened = SqliteTicketBackend::open_verified(backend.db_path(), "ws").unwrap();
    let after = reopened.show(ticket.id.into()).unwrap();
    let post = after.events.last().unwrap();
    assert_eq!(post.kind, TicketEventKind::Comment);
    assert_eq!(post.event_ref, receipt.event_ref);
    assert_eq!(post.body, input.body);
    assert_eq!(receipt.body, input.body);
    assert_eq!(ticket_comment_author(post), input.author);
    assert_eq!(ticket_comment_mentions(post), input.mentions);
    assert_eq!(ticket_comment_reply_to(post), Some(initial.as_str()));
    assert_eq!(post.references.last().unwrap().kind, "reply_to");
    assert_eq!(post.author.as_deref(), Some("user:writer"));
    assert_eq!(
        ticket_conversation_members(&after),
        vec![
            user("reader"),
            user("writer"),
            subject("producer"),
            subject("reviewer")
        ]
    );
    assert_eq!(
        ticket_content_digest(&before),
        ticket_content_digest(&after)
    );
    assert_eq!(before.meta.workflow_state, after.meta.workflow_state);
    assert_eq!(before.meta.assignee, after.meta.assignee);
    assert_eq!(before.meta.targets, after.meta.targets);
    assert_eq!(before.case_history, after.case_history);
    let conn = reopened.open_connection().unwrap();
    let assignments: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM ticket_worker_assignments WHERE workspace_id='ws'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        assignments, 0,
        "conversation membership creates no assignment"
    );
}

#[test]
fn exact_replay_after_edit_returns_original_input_and_never_repeats_event_or_outbox() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("comments.db"), "ws").unwrap();
    let ticket = backend.create(NewTicket::new("Replay")).unwrap();
    let input = comment("replay-key");
    let receipt = backend
        .conversation_comment(ticket.id.clone().into(), input.clone())
        .unwrap();
    backend
        .edit_post(
            ticket.id.clone().into(),
            TicketPostEdit {
                event_ref: receipt.event_ref.clone(),
                expected_body: input.body.clone(),
                body: "Edited current body".into(),
                author: "user:writer".into(),
            },
        )
        .unwrap();
    let counts_after_edit = counts(&backend, &ticket.id);
    let resumed = SqliteTicketBackend::open_verified(backend.db_path(), "ws")
        .unwrap()
        .with_event_attributes(BTreeMap::from([(
            "source_worker_id".into(),
            "replacement-body-worker".into(),
        )]));
    assert_eq!(
        resumed
            .conversation_comment(ticket.id.clone().into(), input.clone())
            .unwrap(),
        receipt
    );
    assert_eq!(counts(&resumed, &ticket.id), counts_after_edit);
    let current = resumed.show(ticket.id.clone().into()).unwrap();
    assert_eq!(
        current.events.last().unwrap().body.as_str(),
        "Edited current body"
    );
    assert_eq!(
        ticket_comment_mentions(current.events.last().unwrap()),
        input.mentions
    );
    let other = backend.create(NewTicket::new("Other ticket")).unwrap();
    assert!(matches!(
        resumed.conversation_comment(other.id.into(), input.clone()),
        Err(TicketError::OperationFingerprintMismatch { .. })
    ));
    let changes: [fn(&mut TicketConversationComment); 5] = [
        |c| c.body = "Changed body".into(),
        |c| c.mentions.reverse(),
        |c| c.mentions.pop().map(|_| ()).unwrap(),
        |c| c.reply_to = Some("different:0".into()),
        |c| c.author = Some(subject("writer")),
    ];
    for change in changes {
        let mut changed = input.clone();
        change(&mut changed);
        assert!(matches!(
            resumed.conversation_comment(ticket.id.clone().into(), changed),
            Err(TicketError::OperationFingerprintMismatch { .. })
        ));
    }
    assert_eq!(counts(&resumed, &ticket.id), counts_after_edit);
}

#[test]
fn reply_to_rejects_other_ticket_missing_system_event_and_display_ordinal() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("comments.db"), "ws").unwrap();
    let one = backend.create(NewTicket::new("One")).unwrap();
    let two = backend.create(NewTicket::new("Two")).unwrap();
    backend
        .add_event(
            one.id.clone().into(),
            NewTicketEvent::new(TicketEventKind::Decision, "A system decision"),
        )
        .unwrap();
    let system_ref = backend
        .show(one.id.clone().into())
        .unwrap()
        .events
        .last()
        .unwrap()
        .event_ref
        .clone();
    let other_ref = backend.show(two.id.into()).unwrap().events[0]
        .event_ref
        .clone();
    let before = counts(&backend, &one.id);
    for reply in [other_ref, system_ref, "nonexistent:0".into(), "0".into()] {
        let mut input = comment("invalid-reply");
        input.reply_to = Some(reply);
        assert!(matches!(
            backend.conversation_comment(one.id.clone().into(), input),
            Err(TicketError::Conflict(_))
        ));
        assert_eq!(counts(&backend, &one.id), before);
    }
    let initial = backend.show(one.id.clone().into()).unwrap().events[0]
        .event_ref
        .clone();
    let mut input = comment("invalid-reply");
    input.reply_to = Some(initial);
    let first = backend
        .conversation_comment(one.id.clone().into(), input)
        .unwrap();
    let mut response = comment("response");
    response.author = Some(subject("producer"));
    response.reply_to = Some(first.event_ref);
    assert!(
        backend
            .conversation_comment(one.id.into(), response)
            .is_ok()
    );
}

#[test]
fn failed_delivery_hook_rolls_back_post_members_receipt_and_outbox_together() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("comments.db"), "ws").unwrap();
    let ticket = backend.create(NewTicket::new("Hook rollback")).unwrap();
    let before = counts(&backend, &ticket.id);
    let failing = backend.clone().with_mutation_hook(Arc::new(|conn, event| {
        let input: String = conn.query_row(
            "SELECT value FROM typed_ticket_event_attributes WHERE workspace_id=?1 AND ticket_id=?2 AND event_index=?3 AND key='conversation_comment_input'",
            params![event.workspace_id,event.ticket_id,event.event_index], |row| row.get(0),
        ).map_err(sqlite_err)?;
        let input: TicketConversationComment = serde_json::from_str(&input).map_err(sqlite_err)?;
        assert_eq!(input.body.as_str(), "  Original\nbody 日本語\n");
        let mentions: i64 = conn.query_row(
            "SELECT COUNT(*) FROM typed_ticket_event_references WHERE workspace_id=?1 AND ticket_id=?2 AND event_index=?3 AND kind IN ('mention_user','mention_subject')",
            params![event.workspace_id,event.ticket_id,event.event_index], |row| row.get(0),
        ).map_err(sqlite_err)?;
        assert_eq!(mentions, 3, "delivery sees saved recipients in the same transaction");
        Err(TicketError::Conflict("injected delivery source failure".into()))
    }));
    assert!(
        failing
            .conversation_comment(ticket.id.clone().into(), comment("hook-key"))
            .is_err()
    );
    assert_eq!(counts(&backend, &ticket.id), before);
    assert!(
        ticket_conversation_members(&backend.show(ticket.id.clone().into()).unwrap()).is_empty()
    );
    let first = backend
        .conversation_comment(ticket.id.clone().into(), comment("hook-key"))
        .unwrap();
    assert_eq!(
        backend
            .conversation_comment(ticket.id.clone().into(), comment("hook-key"))
            .unwrap(),
        first
    );
    assert_eq!(counts(&backend, &ticket.id), (before.0 + 1, before.1 + 1));
}

#[test]
fn public_input_rejects_worker_recipients_unknown_fields_and_invalid_ids_without_writes() {
    for principal in [
        r#"{"kind":"worker","worker_id":"worker"}"#,
        r#"{"kind":"subject","subject_id":"subject","worker_id":"worker"}"#,
        r#"{"kind":"user","user_id":"name"}"#,
    ] {
        assert!(serde_json::from_str::<TicketConversationPrincipal>(principal).is_err());
    }
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("comments.db"), "ws").unwrap();
    let ticket = backend.create(NewTicket::new("Input validation")).unwrap();
    let before = counts(&backend, &ticket.id);
    let changes: [fn(&mut TicketConversationComment); 8] = [
        |c| c.author = None,
        |c| c.mentions = vec![subject("same"), subject("same")],
        |c| c.mentions = vec![user(" ")],
        |c| c.mentions = vec![subject("worker\nclaim")],
        |c| c.body = "\0".into(),
        |c| c.body = " ".into(),
        |c| c.body = "x".repeat(MAX_BODY_BYTES + 1).into(),
        |c| c.operation_key = "new\nkey".into(),
    ];
    for change in changes {
        let mut input = comment("invalid");
        change(&mut input);
        assert!(
            backend
                .conversation_comment(ticket.id.clone().into(), input)
                .is_err()
        );
        assert_eq!(counts(&backend, &ticket.id), before);
    }
    let mut input = comment("distinct-kinds");
    input.mentions = vec![user("same-id"), subject("same-id")];
    assert!(
        backend
            .conversation_comment(ticket.id.into(), input)
            .is_ok()
    );
}

#[test]
fn trusted_identity_context_never_infers_subject_from_worker_or_overwrites_receipt() {
    let dir = tempdir().unwrap();
    let backend = SqliteTicketBackend::open(dir.path().join("comments.db"), "ws").unwrap();
    let ticket = backend.create(NewTicket::new("Stable identity")).unwrap();
    let mut input = comment("identity-key");
    input.author = None;
    let worker = backend.clone().with_event_attributes(BTreeMap::from([(
        "source_worker_id".into(),
        "producer".into(),
    )]));
    assert!(
        worker
            .conversation_comment(ticket.id.clone().into(), input.clone())
            .is_err()
    );
    let bound = backend.clone().with_event_attributes(BTreeMap::from([(
        "source_subject_id".into(),
        "producer".into(),
    )]));
    let receipt = bound
        .conversation_comment(ticket.id.clone().into(), input.clone())
        .unwrap();
    assert_eq!(receipt.author, subject("producer"));
    let changed_context = backend.clone().with_event_attributes(BTreeMap::from([(
        "source_subject_id".into(),
        "different-subject".into(),
    )]));
    assert!(matches!(
        changed_context.conversation_comment(ticket.id.clone().into(), input),
        Err(TicketError::OperationFingerprintMismatch { .. })
    ));
    let before = counts(&backend, &ticket.id);
    let corrupting = backend.clone().with_event_attributes(BTreeMap::from([(
        INPUT_ATTRIBUTE.into(),
        "forged receipt".into(),
    )]));
    assert!(
        corrupting
            .conversation_comment(ticket.id.clone().into(), comment("corrupt-key"))
            .is_err()
    );
    assert_eq!(counts(&backend, &ticket.id), before);
}
