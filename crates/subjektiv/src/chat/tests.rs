//! Real SQLite component tests through FeatureStorage and the chat APIs. Host authentication,
//! operation authorization and Backend singleton ownership are outside this suite; policy IDs
//! supplied here model the Host's observed existing policy, not a new authority source.
use super::*;
use crate::tests::{open_store, role};
use std::sync::{Arc, Barrier};

fn create(
    store: &SubjektivStore,
    account: &str,
    subject: &str,
    operation: &str,
) -> ChatConversation {
    store
        .chat_create_conversation(
            account,
            &ChatCreateConversationRequest {
                operation_id: operation.into(),
                subject_id: subject.into(),
            },
        )
        .unwrap()
}
fn user(operation: &str, text: &str) -> ChatUserMessageRequest {
    ChatUserMessageRequest {
        operation_id: operation.into(),
        text: text.into(),
        reply_to: None,
        work_ref: None,
    }
}
fn send(
    conversation: &ChatConversation,
    operation: &str,
    last_user_message_id: Option<&str>,
) -> ChatSendMessageRequest {
    ChatSendMessageRequest {
        conversation_id: conversation.id.clone(),
        operation_id: operation.into(),
        text: "public answer".into(),
        reply_to: None,
        work_ref: None,
        expected_last_user_message_id: last_user_message_id.map(str::to_owned),
    }
}
fn page(store: &SubjektivStore, conversation: &ChatConversation) -> ChatMessagePage {
    store
        .chat_messages_for_account(
            &conversation.participant_account_id,
            &conversation.id,
            &ChatMessagePageQuery::default(),
        )
        .unwrap()
}
fn sql(store: &SubjektivStore, sql: &str) {
    store
        .database
        .with_connection(|c| {
            c.execute_batch(sql)?;
            Ok(())
        })
        .unwrap();
}

#[test]
fn history_seed_checks_membership_and_rolls_back_conflicting_operations() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let history = [user("one", "first"), user("two", "second")];
    assert!(matches!(
        store.seed_chat_history_for_test("bob", &c.id, &history),
        Err(ChatError::ConversationNotFound)
    ));
    let conflict = [user("one", "first"), user("one", "conflict")];
    assert!(matches!(
        store.seed_chat_history_for_test("alice", &c.id, &conflict),
        Err(ChatError::OperationConflict(_))
    ));
    assert!(page(&store, &c).messages.is_empty());
    let saved = store
        .seed_chat_history_for_test("alice", &c.id, &history)
        .unwrap();
    assert_eq!(saved.len(), 2);
    for (request, expected) in history.iter().zip(&saved) {
        let replay = store
            .chat_append_user_message("alice", &c.id, request)
            .unwrap();
        assert_eq!(&replay, expected);
    }
    assert_eq!(page(&store, &c).messages, saved);
}

#[test]
fn membership_and_workspace_isolation_cover_reads_writes_and_replay() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let a = store.create_subject(role()).unwrap().id;
    let b = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &a, "create");
    let input = user("message", "private user message");
    store
        .chat_append_user_message("alice", &c.id, &input)
        .unwrap();
    for result in [
        store.chat_conversation_for_account("bob", &c.id),
        store.chat_conversation_for_subject(&b, &c.id),
    ] {
        assert!(matches!(result, Err(ChatError::ConversationNotFound)));
    }
    assert!(matches!(
        store.chat_messages_for_account("bob", &c.id, &ChatMessagePageQuery::default()),
        Err(ChatError::ConversationNotFound)
    ));
    assert!(matches!(
        store.chat_messages_for_subject(&b, &c.id, &ChatMessagePageQuery::default()),
        Err(ChatError::ConversationNotFound)
    ));
    assert!(matches!(
        store.chat_append_user_message("bob", &c.id, &input),
        Err(ChatError::ConversationNotFound)
    ));
    assert!(matches!(
        store.chat_send_message(&b, &send(&c, "message", None)),
        Err(ChatError::ConversationNotFound)
    ));
    let (_other_manager, _other_scope, other) = open_store(temp.path(), "workspace-b");
    assert!(matches!(
        other.chat_conversation_for_account("alice", &c.id),
        Err(ChatError::ConversationNotFound)
    ));
    assert!(matches!(
        other.chat_append_user_message("alice", &c.id, &input),
        Err(ChatError::ConversationNotFound)
    ));
    assert!(
        other
            .chat_create_conversation(
                "alice",
                &ChatCreateConversationRequest {
                    operation_id: "create".into(),
                    subject_id: a
                }
            )
            .is_err()
    );
    assert_eq!(page(&store, &c).messages.len(), 1);
}

#[test]
fn ack_loss_reopens_and_replays_original_results_after_new_input() {
    let temp = tempfile::tempdir().unwrap();
    let (c, first, answer, request) = {
        let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
        let subject = store.create_subject(role()).unwrap().id;
        let c = create(&store, "alice", &subject, "create");
        let first = store
            .chat_append_user_message("alice", &c.id, &user("same", "first"))
            .unwrap();
        let mut request = send(&c, "same", Some(&first.id)); // Sender namespaces are independent.
        request.reply_to = Some(first.id.clone());
        request.work_ref = Some("T-766".into());
        let answer = store.chat_send_message(&subject, &request).unwrap();
        assert!(first.created_at.is_some());
        assert!(answer.created_at.is_some());
        assert_eq!(
            page(&store, &c).messages,
            vec![first.clone(), answer.clone()]
        );
        store
            .chat_append_user_message("alice", &c.id, &user("next", "later input"))
            .unwrap();
        (c, first, answer, request)
    }; // Drop every connection: simulate committed storage with a lost acknowledgement.
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    assert_eq!(create(&store, "alice", &c.subject_id, "create"), c);
    assert_eq!(
        store
            .chat_append_user_message("alice", &c.id, &user("same", "first"))
            .unwrap(),
        first
    );
    assert_eq!(
        store.chat_send_message(&c.subject_id, &request).unwrap(),
        answer
    );
    let p = page(&store, &c);
    assert_eq!(p.messages[..2], [first.clone(), answer.clone()]);
    // Both history readers retain the append result, including time, across a cursor boundary.
    let query = ChatMessagePageQuery {
        after_sequence: Some(first.sequence),
        before_sequence: None,
        limit: Some(1),
    };
    for paged in [
        store.chat_messages_for_account("alice", &c.id, &query),
        store.chat_messages_for_subject(&c.subject_id, &c.id, &query),
    ] {
        let paged = paged.unwrap();
        assert_eq!(paged.messages, vec![answer.clone()]);
        assert!(paged.has_more);
    }
    let last = &p.messages[2];
    assert_eq!(
        p.conversation.last_user_message_id.as_deref(),
        Some(last.id.as_str())
    );
    assert_eq!(
        first.last_user_message_id.as_deref(),
        Some(first.id.as_str())
    );
    assert_eq!(
        answer.last_user_message_id.as_deref(),
        Some(first.id.as_str())
    );
    assert_eq!(last.last_user_message_id.as_deref(), Some(last.id.as_str()));
    assert_eq!(
        p.messages.iter().map(|m| m.sequence).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert!(!p.has_more);
    assert_eq!(
        store
            .chat_messages_for_subject(&c.subject_id, &c.id, &ChatMessagePageQuery::default())
            .unwrap(),
        p
    );
}

#[test]
fn saved_message_identity_projects_only_representable_uuid_v7_time() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let cases = [
        (
            "01890f3e-8a7b-7abc-8def-0123456789ab",
            Some("2023-07-01T02:18:24.251Z"),
        ),
        (
            "00000000-0000-7000-8000-000000000000",
            Some("1970-01-01T00:00:00.000Z"),
        ),
        (
            "e677d21f-dbff-7000-8000-000000000000",
            Some("9999-12-31T23:59:59.999Z"),
        ),
        ("e677d21f-dc00-7000-8000-000000000000", None),
        ("ffffffff-ffff-7fff-bfff-ffffffffffff", None),
        ("01890f3e-8a7b-7abc-0def-0123456789ab", None), // Not the RFC UUID variant.
        ("01890f3e-8a7b-4abc-8def-0123456789ab", None),
        ("1ee7f2ab-e83a-1234-8def-0123456789ab", None), // v1 has time, but not v7 time.
        ("1ee7f2ab-e83a-6234-8def-0123456789ab", None), // Likewise v6.
        ("00000000-0000-0000-0000-000000000000", None),
        ("legacy-message", None),
    ];
    // Existing rows need no migration. Seed identities append cannot issue, retaining real
    // membership/immutability constraints; production page/replay paths perform the projection.
    store
        .database
        .transaction(|tx| {
            for (index, (id, _)) in cases.iter().enumerate() {
                tx.execute(
                    "INSERT INTO chat_messages
                     (id,conversation_id,sequence,sender_kind,sender_id,text,operation_id)
                     VALUES (?1,?2,?3,'subject',?4,'public answer',?5)",
                    params![id, c.id, index + 1, subject, format!("saved-{index}")],
                )?;
            }
            Ok(())
        })
        .unwrap();
    let history = page(&store, &c);
    assert_eq!(history.messages.len(), cases.len());
    for (index, (message, (id, expected))) in history.messages.iter().zip(cases).enumerate() {
        assert_eq!(&message.id, id);
        assert_eq!(message.created_at.as_deref(), expected, "identity {id}");
        assert_eq!(
            store
                .chat_send_message(&subject, &send(&c, &format!("saved-{index}"), None))
                .unwrap(),
            *message
        );
    }
    assert_eq!(
        store
            .chat_messages_for_subject(&subject, &c.id, &ChatMessagePageQuery::default())
            .unwrap(),
        history
    );
}

#[test]
fn operation_reuse_checks_each_payload_field_and_pinned_observed_user_identity() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let other_subject = store.create_subject(role()).unwrap().id;
    assert!(matches!(
        store.chat_create_conversation(
            "alice",
            &ChatCreateConversationRequest {
                operation_id: "create".into(),
                subject_id: other_subject
            }
        ),
        Err(ChatError::OperationConflict(_))
    ));
    // Same creation operation in another account namespace is a different operation.
    assert_ne!(create(&store, "bob", &subject, "create").id, c.id);
    let input = user("input", "first");
    let first = store
        .chat_append_user_message("alice", &c.id, &input)
        .unwrap();
    let mut variants = vec![input.clone(); 3];
    variants[0].text = "changed".into();
    variants[1].reply_to = Some(first.id.clone());
    variants[2].work_ref = Some("work".into());
    for variant in variants {
        assert!(matches!(
            store.chat_append_user_message("alice", &c.id, &variant),
            Err(ChatError::OperationConflict(_))
        ));
    }
    let request = send(&c, "answer", Some(&first.id));
    store.chat_send_message(&subject, &request).unwrap();
    let mut variants = vec![request.clone(); 4];
    variants[0].text = "changed".into();
    variants[1].reply_to = Some(first.id.clone());
    variants[2].work_ref = Some("work".into());
    variants[3].expected_last_user_message_id = None;
    for variant in variants {
        assert!(matches!(
            store.chat_send_message(&subject, &variant),
            Err(ChatError::OperationConflict(_))
        ));
    }
    assert_eq!(page(&store, &c).messages.len(), 2);
    assert_eq!(
        page(&store, &c)
            .conversation
            .last_user_message_id
            .as_deref(),
        Some(first.id.as_str())
    );
}

#[test]
fn reply_edges_cannot_cross_conversations_and_operations_are_conversation_scoped() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create-a");
    let d = create(&store, "alice", &subject, "create-b");
    let first = store
        .chat_append_user_message("alice", &c.id, &user("same", "a"))
        .unwrap();
    let mut bad = user("bad", "not a valid reply");
    bad.reply_to = Some(first.id.clone());
    assert!(matches!(
        store.chat_append_user_message("alice", &d.id, &bad),
        Err(ChatError::InvalidInput(_))
    ));
    let mut bad_send = send(&d, "bad", None);
    bad_send.reply_to = Some(first.id.clone());
    assert!(matches!(
        store.chat_send_message(&subject, &bad_send),
        Err(ChatError::InvalidInput(_))
    ));
    bad.reply_to = Some("missing".into());
    assert!(
        store
            .chat_append_user_message("alice", &c.id, &bad)
            .is_err()
    );
    assert!(page(&store, &d).messages.is_empty());
    assert_eq!(page(&store, &d).conversation.last_user_message_id, None);
    let other_input = store
        .chat_append_user_message("alice", &d.id, &user("same", "b"))
        .unwrap();
    // The composite FK rejects bypassing the repository too, not merely the ID lookup.
    let result = store.database.transaction(|tx| {
        tx.execute("INSERT INTO chat_messages (id,conversation_id,sequence,sender_kind,sender_id,text,reply_to,operation_id,last_user_message_id) VALUES ('bad',?1,2,'subject',?2,'bad',?3,'direct',?4)",params![d.id,subject,first.id,other_input.id])?;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(page(&store, &d).messages.len(), 1);
}

#[test]
fn page_and_utf8_text_bounds_are_enforced_without_silent_clamping() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let exactly = "é".repeat(CHAT_MAX_TEXT_BYTES / 2);
    let first = store
        .chat_append_user_message("alice", &c.id, &user("limit", &exactly))
        .unwrap();
    for text in [String::new(), " \n".into(), format!("{exactly}x")] {
        assert!(matches!(
            store.chat_append_user_message("alice", &c.id, &user("bad", &text)),
            Err(ChatError::InvalidInput(_))
        ));
        let mut request = send(&c, "bad", Some(&first.id));
        request.text = text;
        assert!(matches!(
            store.chat_send_message(&subject, &request),
            Err(ChatError::InvalidInput(_))
        ));
    }
    for n in 2..=102 {
        store
            .chat_send_message(&subject, &send(&c, &format!("answer-{n}"), Some(&first.id)))
            .unwrap();
    }
    let query = |after, limit| ChatMessagePageQuery {
        after_sequence: after,
        before_sequence: None,
        limit,
    };
    for limit in [0, 101, u32::MAX] {
        assert!(matches!(
            store.chat_messages_for_account("alice", &c.id, &query(None, Some(limit))),
            Err(ChatError::InvalidInput(_))
        ));
    }
    let first = store
        .chat_messages_for_account("alice", &c.id, &query(None, Some(100)))
        .unwrap();
    assert_eq!(first.messages.len(), 100);
    assert!(first.has_more);
    let tail = store
        .chat_messages_for_account("alice", &c.id, &query(Some(100), Some(100)))
        .unwrap();
    assert_eq!(
        tail.messages.iter().map(|m| m.sequence).collect::<Vec<_>>(),
        vec![101, 102]
    );
    assert!(!tail.has_more);
    assert_eq!(
        page(&store, &c).messages.len(),
        CHAT_DEFAULT_PAGE_LIMIT as usize
    );
    assert!(matches!(
        store.chat_messages_for_account("alice", &c.id, &query(Some(u64::MAX), None)),
        Err(ChatError::InvalidInput(_))
    ));
}

#[test]
fn older_history_handles_empty_small_and_exact_limit_pages_in_display_order() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let query = |before, limit| ChatMessagePageQuery {
        after_sequence: None,
        before_sequence: Some(before),
        limit: Some(limit),
    };
    let empty = store
        .chat_messages_for_account("alice", &c.id, &query(CHAT_MAX_COUNTER, 100))
        .unwrap();
    assert!(empty.messages.is_empty());
    assert!(!empty.has_more);

    let mut saved = Vec::new();
    for n in 1..=3 {
        saved.push(
            store
                .chat_append_user_message("alice", &c.id, &user(&format!("input-{n}"), "input"))
                .unwrap(),
        );
        for paged in [
            store.chat_messages_for_account("alice", &c.id, &query(CHAT_MAX_COUNTER, 3)),
            store.chat_messages_for_subject(&subject, &c.id, &query(CHAT_MAX_COUNTER, 3)),
        ] {
            let paged = paged.unwrap();
            assert_eq!(paged.messages, saved);
            assert!(!paged.has_more);
        }
    }
    // The lookahead belongs before the returned page, never in place of its newest row.
    let tail = store
        .chat_messages_for_account("alice", &c.id, &query(CHAT_MAX_COUNTER, 2))
        .unwrap();
    assert_eq!(tail.messages, saved[1..]);
    assert!(tail.has_more);
    let head = store
        .chat_messages_for_account("alice", &c.id, &query(tail.messages[0].sequence, 2))
        .unwrap();
    assert_eq!(head.messages, saved[..1]);
    assert!(!head.has_more);
    for before in [0, 1] {
        let page = store
            .chat_messages_for_account("alice", &c.id, &query(before, 100))
            .unwrap();
        assert!(page.messages.is_empty());
        assert!(!page.has_more);
    }
    assert!(matches!(
        store.chat_messages_for_account("bob", &c.id, &query(CHAT_MAX_COUNTER, 100)),
        Err(ChatError::ConversationNotFound)
    ));
    let other_subject = store.create_subject(role()).unwrap().id;
    assert!(matches!(
        store.chat_messages_for_subject(&other_subject, &c.id, &query(CHAT_MAX_COUNTER, 100)),
        Err(ChatError::ConversationNotFound)
    ));
}

#[test]
fn older_history_pages_and_forward_catchup_keep_saved_identity_across_new_append() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let other = create(&store, "alice", &subject, "other-conversation");
    let mut saved = Vec::new();
    for n in 1..=205 {
        saved.push(
            store
                .chat_append_user_message("alice", &c.id, &user(&format!("input-{n}"), "input"))
                .unwrap(),
        );
    }
    store
        .chat_append_user_message("alice", &other.id, &user("other", "not this conversation"))
        .unwrap();
    let older = |before| ChatMessagePageQuery {
        after_sequence: None,
        before_sequence: Some(before),
        limit: Some(100),
    };
    let latest = store
        .chat_messages_for_account("alice", &c.id, &older(CHAT_MAX_COUNTER))
        .unwrap();
    assert_eq!(latest.messages, saved[105..]);
    assert!(latest.has_more);
    let newest = latest.messages.last().unwrap().sequence;

    // A second real-store connection commits after initial History, before forward Subscribe
    // catchup and older History. The older boundary must stay pinned to the observed oldest row.
    let (_second_manager, _second_scope, second) = open_store(temp.path(), "workspace-a");
    let appended = second
        .chat_append_user_message("alice", &c.id, &user("new-append", "new input"))
        .unwrap();
    let catchup = store
        .chat_messages_for_account(
            "alice",
            &c.id,
            &ChatMessagePageQuery {
                after_sequence: Some(newest),
                before_sequence: None,
                limit: Some(100),
            },
        )
        .unwrap();
    assert_eq!(catchup.messages, vec![appended.clone()]);
    assert!(!catchup.has_more);
    let middle = store
        .chat_messages_for_account("alice", &c.id, &older(latest.messages[0].sequence))
        .unwrap();
    assert_eq!(middle.messages, saved[5..105]);
    assert!(middle.has_more);
    let first = store
        .chat_messages_for_account("alice", &c.id, &older(middle.messages[0].sequence))
        .unwrap();
    assert_eq!(first.messages, saved[..5]);
    assert!(!first.has_more);
    let mut displayed = first.messages;
    displayed.extend(middle.messages);
    displayed.extend(latest.messages);
    displayed.extend(catchup.messages);
    saved.push(appended);
    // Full equality checks IDs, saved timestamps, conversation, input identity and order.
    assert_eq!(displayed, saved);
    let refreshed = second
        .chat_messages_for_account("alice", &c.id, &older(CHAT_MAX_COUNTER))
        .unwrap();
    assert_eq!(refreshed.messages, saved[106..]);
    // Existing callers with neither cursor still start at the beginning.
    assert_eq!(
        page(&store, &c).messages,
        saved[..CHAT_DEFAULT_PAGE_LIMIT as usize]
    );
}

#[test]
fn history_rejects_ambiguous_and_out_of_safe_range_older_cursors() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    for (after, before, limit) in [
        (Some(0), CHAT_MAX_COUNTER, 100),
        (Some(2), 1, 100),
        (None, CHAT_MAX_COUNTER + 1, 100),
        (None, u64::MAX, 100),
        (None, CHAT_MAX_COUNTER, 0),
        (None, CHAT_MAX_COUNTER, 101),
    ] {
        let query = ChatMessagePageQuery {
            after_sequence: after,
            before_sequence: Some(before),
            limit: Some(limit),
        };
        assert!(matches!(
            store.chat_messages_for_account("alice", &c.id, &query),
            Err(ChatError::InvalidInput(_))
        ));
        assert!(matches!(
            store.chat_messages_for_subject(&subject, &c.id, &query),
            Err(ChatError::InvalidInput(_))
        ));
    }
    assert!(page(&store, &c).messages.is_empty());
}

#[test]
fn observed_user_identity_fence_and_append_share_one_sqlite_transaction_across_connections() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let (_second_manager, _second_scope, second) = open_store(temp.path(), "workspace-a");
    let barrier = Arc::new(Barrier::new(2));
    let (input, output) = std::thread::scope(|s| {
        let barrier = &barrier;
        let c = &c;
        let subject = &subject;
        let first = s.spawn(move || {
            barrier.wait();
            store.chat_append_user_message("alice", &c.id, &user("input", "new input"))
        });
        let other = s.spawn(move || {
            barrier.wait();
            second.chat_send_message(subject, &send(c, "answer", None))
        });
        (first.join().unwrap().unwrap(), other.join().unwrap())
    });
    // A subject send that won the SQLite write lock must precede user input. If input won,
    // no stale subject message can commit. Both connections must observe the same ordering.
    match output {
        Ok(answer) => {
            assert_eq!(answer.sequence, 1);
            assert_eq!(answer.last_user_message_id, None);
            assert_eq!(input.sequence, 2);
        }
        Err(ChatError::UserInputChanged {
            expected: None,
            actual,
        }) => {
            assert_eq!(actual.as_deref(), Some(input.id.as_str()));
            assert_eq!(input.sequence, 1);
        }
        other => panic!("unexpected race outcome: {other:?}"),
    }
    let (_manager, _scope, reopened) = open_store(temp.path(), "workspace-a");
    assert!(matches!(
        reopened.chat_send_message(&subject, &send(&c, "stale", None)),
        Err(ChatError::UserInputChanged {
            expected: None,
            actual: Some(ref actual)
        }) if actual == &input.id
    ));
    assert_eq!(
        page(&reopened, &c)
            .conversation
            .last_user_message_id
            .as_deref(),
        Some(input.id.as_str())
    );
    reopened
        .chat_send_message(&subject, &send(&c, "fresh", Some(&input.id)))
        .unwrap();
}

#[test]
fn concurrent_exact_user_retries_publish_one_identity() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let (_second_manager, _second_scope, second) = open_store(temp.path(), "workspace-a");
    let barrier = Barrier::new(2);
    let (a, b) = std::thread::scope(|s| {
        let a = s.spawn(|| {
            barrier.wait();
            store.chat_append_user_message("alice", &c.id, &user("same", "hello"))
        });
        let b = s.spawn(|| {
            barrier.wait();
            second.chat_append_user_message("alice", &c.id, &user("same", "hello"))
        });
        (a.join().unwrap().unwrap(), b.join().unwrap().unwrap())
    });
    assert_eq!(a, b);
    assert_eq!(page(&store, &c).messages.len(), 1);
    assert_eq!(
        page(&store, &c)
            .conversation
            .last_user_message_id
            .as_deref(),
        Some(a.id.as_str())
    );
}

#[test]
fn insert_and_commit_failures_rollback_message_baseline_and_operation_identity() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    sql(
        &store,
        "CREATE TRIGGER fail_chat_save BEFORE INSERT ON chat_messages BEGIN SELECT RAISE(ABORT,'injected save failure'); END;",
    );
    assert!(matches!(
        store.chat_append_user_message("alice", &c.id, &user("retry", "hello")),
        Err(ChatError::Storage(_))
    ));
    assert_eq!(page(&store, &c).conversation.last_user_message_id, None);
    assert!(page(&store, &c).messages.is_empty());
    sql(&store,"DROP TRIGGER fail_chat_save;
        CREATE TABLE chat_commit_failure (subject_id TEXT REFERENCES subjects(subject_id) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER fail_chat_commit AFTER INSERT ON chat_messages BEGIN INSERT INTO chat_commit_failure VALUES ('missing'); END;");
    assert!(matches!(
        store.chat_append_user_message("alice", &c.id, &user("retry", "hello")),
        Err(ChatError::Storage(_))
    ));
    assert_eq!(page(&store, &c).conversation.last_user_message_id, None);
    assert!(page(&store, &c).messages.is_empty());
    assert!(matches!(
        store.chat_send_message(&subject, &send(&c, "retry", None)),
        Err(ChatError::Storage(_))
    ));
    sql(
        &store,
        "DROP TRIGGER fail_chat_commit; DROP TABLE chat_commit_failure;",
    );
    let first = store
        .chat_append_user_message("alice", &c.id, &user("retry", "hello"))
        .unwrap();
    assert_eq!(first.sequence, 1);
    assert_eq!(
        first.last_user_message_id.as_deref(),
        Some(first.id.as_str())
    );
    let answer = store
        .chat_send_message(&subject, &send(&c, "retry", Some(&first.id)))
        .unwrap();
    assert_eq!(answer.sequence, 2);
    assert_eq!(
        answer.last_user_message_id.as_deref(),
        Some(first.id.as_str())
    );
}

#[test]
fn subject_erasure_fences_replay_then_purges_chat_without_touching_other_subject() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let other = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let d = create(&store, "alice", &other, "other");
    let first = store
        .chat_append_user_message("alice", &c.id, &user("input", "erase me"))
        .unwrap();
    let mut request = send(&c, "reply", Some(&first.id));
    request.reply_to = Some(first.id);
    store.chat_send_message(&subject, &request).unwrap();
    let retained = store
        .chat_append_user_message("alice", &d.id, &user("input", "keep me"))
        .unwrap();
    store.begin_subject_deletion(&subject, "erase").unwrap();
    assert!(store.chat_conversation_for_account("alice", &c.id).is_err());
    assert!(
        store
            .chat_append_user_message("alice", &c.id, &user("input", "erase me"))
            .is_err()
    );
    assert!(store.chat_send_message(&subject, &request).is_err());
    assert!(
        store
            .chat_create_conversation(
                "alice",
                &ChatCreateConversationRequest {
                    operation_id: "create".into(),
                    subject_id: subject.clone()
                }
            )
            .is_err()
    );
    store.finish_subject_deletion(&subject, "erase").unwrap();
    store
        .database
        .with_connection(|db| {
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM chat_conversations", [], |r| r
                    .get::<_, u64>(0))?,
                1
            );
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM chat_messages", [], |r| r
                    .get::<_, u64>(0))?,
                1
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(page(&store, &d).messages, vec![retained]);
}

fn policy(
    store: &SubjektivStore,
    subject: &str,
    operation: &str,
    expected: Option<&str>,
) -> String {
    // Initial test replacement observes the source installed by normal Subject creation.
    // Keep explicit expectations unchanged so replacement races still use their pinned CAS.
    let expected = expected.map(str::to_owned).unwrap_or_else(|| {
        store
            .current_subject_policy(subject)
            .unwrap()
            .unwrap()
            .change_id
    });
    store
        .set_subject_permissions(
            subject,
            &server_api::authorization::SubjectPermissionsUpdate {
                operation_id: operation.into(),
                expected_change_id: Some(expected),
                execution: Vec::new(),
                delegation: Vec::new(),
            },
        )
        .unwrap()
        .change_id
}

#[test]
fn missing_or_replaced_policy_refuses_read_append_and_saved_replay() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let request = send(&c, "answer", None);
    let query = ChatMessagePageQuery::default();
    assert!(matches!(
        store.chat_messages_for_subject_authorized(&subject, &c.id, &query, "missing"),
        Err(ChatError::AuthorizationChanged)
    ));
    assert!(matches!(
        store.chat_send_message_authorized(&subject, &request, "missing"),
        Err(ChatError::AuthorizationChanged)
    ));
    let observed = policy(&store, &subject, "initial", None);
    let answer = store
        .chat_send_message_authorized(&subject, &request, &observed)
        .unwrap();
    assert_eq!(
        store
            .chat_messages_for_subject_authorized(&subject, &c.id, &query, &observed)
            .unwrap()
            .messages,
        vec![answer.clone()]
    );
    let (_other_manager, _other_scope, other) = open_store(temp.path(), "workspace-a");
    // An identical replacement still invalidates the Host's earlier observation.
    let current = policy(&other, &subject, "replace", Some(&observed));
    assert_ne!(current, observed);
    assert!(matches!(
        store.chat_messages_for_subject_authorized(&subject, &c.id, &query, &observed),
        Err(ChatError::AuthorizationChanged)
    ));
    assert!(matches!(
        store.chat_send_message_authorized(&subject, &request, &observed),
        Err(ChatError::AuthorizationChanged)
    ));
    assert!(matches!(
        store.chat_send_message_authorized(&subject, &send(&c, "new", None), &observed),
        Err(ChatError::AuthorizationChanged)
    ));
    assert_eq!(page(&store, &c).messages, vec![answer.clone()]);
    assert_eq!(
        store
            .chat_send_message_authorized(&subject, &request, &current)
            .unwrap(),
        answer
    );
}

#[test]
fn policy_replacement_and_send_serialize_across_sqlite_connections() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let observed = policy(&store, &subject, "initial", None);
    let (_other_manager, _other_scope, other) = open_store(temp.path(), "workspace-a");
    let barrier = Barrier::new(2);
    let (result, current) = std::thread::scope(|s| {
        let send = s.spawn(|| {
            barrier.wait();
            store.chat_send_message_authorized(&subject, &send(&c, "answer", None), &observed)
        });
        let replace = s.spawn(|| {
            barrier.wait();
            policy(&other, &subject, "replace", Some(&observed))
        });
        (send.join().unwrap(), replace.join().unwrap())
    });
    let saved = page(&store, &c).messages;
    match result {
        Ok(answer) => assert_eq!(saved, vec![answer]),
        Err(ChatError::AuthorizationChanged) => assert!(saved.is_empty()),
        other => panic!("unexpected policy race outcome: {other:?}"),
    }
    assert!(matches!(
        store.chat_send_message_authorized(&subject, &send(&c, "answer", None), &observed),
        Err(ChatError::AuthorizationChanged)
    ));
    assert!(matches!(
        store.chat_messages_for_subject_authorized(
            &subject,
            &c.id,
            &ChatMessagePageQuery::default(),
            &observed
        ),
        Err(ChatError::AuthorizationChanged)
    ));
    assert_eq!(
        store
            .chat_messages_for_subject_authorized(
                &subject,
                &c.id,
                &ChatMessagePageQuery::default(),
                &current
            )
            .unwrap()
            .messages,
        saved
    );
}

#[test]
fn null_baseline_replay_survives_user_input_and_reply_target_is_independent() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let opening = send(&c, "opening", None);
    let published = store.chat_send_message(&subject, &opening).unwrap();
    let first = store
        .chat_append_user_message("alice", &c.id, &user("first", "first"))
        .unwrap();
    let latest = store
        .chat_append_user_message("alice", &c.id, &user("latest", "new input"))
        .unwrap();
    assert_eq!(
        store.chat_send_message(&subject, &opening).unwrap(),
        published
    );
    let mut changed = opening.clone();
    changed.expected_last_user_message_id = Some(latest.id.clone());
    assert!(matches!(
        store.chat_send_message(&subject, &changed),
        Err(ChatError::OperationConflict(_))
    ));
    let mut request = send(&c, "reply", Some(&latest.id));
    request.reply_to = Some(first.id.clone());
    let answer = store.chat_send_message(&subject, &request).unwrap();
    assert_eq!(answer.reply_to, Some(first.id));
    assert_eq!(answer.last_user_message_id, Some(latest.id));
    // A subject-authored ID is never a user-input baseline.
    let bad = send(&c, "wrong", Some(&answer.id));
    assert!(
        matches!(store.chat_send_message(&subject, &bad), Err(ChatError::UserInputChanged { expected, actual }) if expected == Some(answer.id.clone()) && actual == answer.last_user_message_id)
    );
    assert_eq!(page(&store, &c).messages.len(), 4);
}

#[test]
fn schema_rejects_dangling_cross_conversation_or_subject_authored_user_identity() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let other = create(&store, "alice", &subject, "other");
    let input = store
        .chat_append_user_message("alice", &other.id, &user("input", "other conversation"))
        .unwrap();
    let answer = store
        .chat_send_message(&subject, &send(&c, "answer", None))
        .unwrap();
    for target in [&input.id, &answer.id, "missing"] {
        let result = store.database.transaction(|tx| {
            tx.execute(
                "UPDATE chat_conversations SET last_user_message_id=?1 WHERE id=?2",
                params![target, c.id],
            )?;
            Ok(())
        });
        assert!(result.is_err(), "must reject user identity {target}");
    }
    let result = store.database.transaction(|tx| {
        tx.execute("UPDATE chat_conversations SET last_user_message_id='fresh-subject-message' WHERE id=?1", [&c.id])?;
        tx.execute("INSERT INTO chat_messages (id,conversation_id,sequence,sender_kind,sender_id,text,operation_id,last_user_message_id) VALUES ('fresh-subject-message',?1,2,'subject',?2,'bad','direct','fresh-subject-message')", params![c.id, subject])?;
        Ok(())
    });
    assert!(result.is_err());
    let result = store.database.transaction(|tx| {
        tx.execute("INSERT INTO chat_messages (id,conversation_id,sequence,sender_kind,sender_id,text,operation_id,last_user_message_id) VALUES ('bad-user',?1,2,'user','alice','bad','direct',NULL)", [&c.id])?;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(page(&store, &c).conversation.last_user_message_id, None);
    assert_eq!(page(&store, &c).messages, vec![answer]);
}

#[test]
fn policy_replacement_and_read_serialize_across_sqlite_connections() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let input = store
        .chat_append_user_message("alice", &c.id, &user("input", "private input"))
        .unwrap();
    let observed = policy(&store, &subject, "initial", None);
    let (_other_manager, _other_scope, other) = open_store(temp.path(), "workspace-a");
    let barrier = Barrier::new(2);
    let (result, current) = std::thread::scope(|s| {
        let read = s.spawn(|| {
            barrier.wait();
            store.chat_messages_for_subject_authorized(
                &subject,
                &c.id,
                &ChatMessagePageQuery::default(),
                &observed,
            )
        });
        let replace = s.spawn(|| {
            barrier.wait();
            policy(&other, &subject, "replace", Some(&observed))
        });
        (read.join().unwrap(), replace.join().unwrap())
    });
    match result {
        Ok(page) => assert_eq!(page.messages, vec![input.clone()]),
        Err(ChatError::AuthorizationChanged) => {}
        other => panic!("unexpected policy race outcome: {other:?}"),
    }
    assert!(matches!(
        store.chat_messages_for_subject_authorized(
            &subject,
            &c.id,
            &ChatMessagePageQuery::default(),
            &observed
        ),
        Err(ChatError::AuthorizationChanged)
    ));
    assert_eq!(
        store
            .chat_messages_for_subject_authorized(
                &subject,
                &c.id,
                &ChatMessagePageQuery::default(),
                &current
            )
            .unwrap()
            .messages,
        vec![input]
    );
}

#[test]
fn conversation_references_preserve_authorization_replay_and_input_fences() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let foreign = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create");
    let reference = store.chat_conversation_reference(&subject, &c.id).unwrap();
    assert_eq!(reference, "C-1");
    let first = store
        .chat_append_user_message("alice", &reference, &user("input", "hello"))
        .unwrap();
    assert_eq!(first.conversation_id, c.id);
    let query = ChatMessagePageQuery::default();
    assert_eq!(
        store
            .chat_messages_for_subject(&subject, &reference, &query)
            .unwrap(),
        page(&store, &c)
    );
    assert!(matches!(
        store.chat_messages_for_subject(&foreign, &reference, &query),
        Err(ChatError::ConversationNotFound)
    ));
    assert!(matches!(
        store.chat_messages_for_account("bob", &reference, &query),
        Err(ChatError::ConversationNotFound)
    ));
    for invalid in ["C-0", "C-01", "C--1", "C-2", "C-999999999999999999999999"] {
        assert!(matches!(
            store.chat_messages_for_subject(&subject, invalid, &query),
            Err(ChatError::ConversationNotFound)
        ));
    }
    let mut request = send(&c, "reply", Some(&first.id));
    request.conversation_id = reference.clone();
    request.reply_to = Some(first.id.clone());
    let answer = store.chat_send_message(&subject, &request).unwrap();
    store
        .chat_append_user_message("alice", &c.id, &user("next", "new input"))
        .unwrap();
    request.conversation_id = c.id.clone();
    assert_eq!(store.chat_send_message(&subject, &request).unwrap(), answer);
    request.conversation_id = reference.clone();
    request.operation_id = "stale-new-send".into();
    assert!(matches!(
        store.chat_send_message(&subject, &request),
        Err(ChatError::UserInputChanged { .. })
    ));
    let (_reopen_manager, _reopen_scope, reopened) = open_store(temp.path(), "workspace-a");
    assert_eq!(
        reopened
            .chat_conversation_reference(&subject, &c.id)
            .unwrap(),
        reference
    );
    reopened.begin_subject_deletion(&subject, "erase").unwrap();
    reopened.finish_subject_deletion(&subject, "erase").unwrap();
    assert!(matches!(
        reopened.chat_messages_for_subject(&subject, &reference, &query),
        Err(ChatError::ConversationNotFound)
    ));
    let next = create(&reopened, "alice", &foreign, "new");
    assert_ne!(
        reopened
            .chat_conversation_reference(&foreign, &next.id)
            .unwrap(),
        reference
    );
    assert!(matches!(
        reopened.chat_messages_for_subject(&foreign, &reference, &query),
        Err(ChatError::ConversationNotFound)
    ));
}

#[test]
fn chat_native_transaction_uses_shared_default_and_commits_before_host_fence_returns() {
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create-native");
    let input = store
        .chat_append_user_message("alice", &c.id, &user("native-user", "hello"))
        .unwrap();
    let request = send(&c, "native-answer", Some(&input.id));
    let answer = store
        .with_chat_transaction(&subject, |chat| {
            let ChatPolicySource::Local(Some(
                server_api::authorization::SubjectPolicySource::Feature(policy),
            )) = chat.policy_source()
            else {
                panic!("new Subject must have a real local Feature assignment");
            };
            assert_eq!(
                policy.execution,
                server_api::authorization::subject_default_permission_assignment()
            );
            assert!(policy.legacy_constraints.is_none());
            let answer = chat.send(&request)?;
            assert_eq!(chat.messages(&c.id, &Default::default())?.messages.len(), 2);
            chat.commit()?;
            assert!(matches!(
                chat.send(&request),
                Err(ChatError::AuthorizationChanged)
            ));
            Ok(answer)
        })
        .unwrap();
    let (_manager2, _scope2, reopened) = open_store(temp.path(), "workspace-a");
    assert_eq!(page(&reopened, &c).messages, vec![input, answer.clone()]);
    let replay = reopened
        .with_chat_transaction(&subject, |chat| {
            let replay = chat.send(&request)?;
            chat.commit()?;
            Ok(replay)
        })
        .unwrap();
    assert_eq!(replay, answer);
    assert_eq!(page(&reopened, &c).messages.len(), 2);
}

#[test]
fn chat_native_transaction_drops_uncommitted_effect_and_never_calls_canonical_provider() {
    struct NoReentry;
    impl crate::CanonicalPermissionSource for NoReentry {
        fn subject_permissions(
            &self,
            _: &str,
            _: &str,
        ) -> crate::Result<Option<server_api::authorization::SubjectPermissions>> {
            panic!("chat guard must not recursively invoke canonical provider");
        }
        fn current_subject_policy(
            &self,
            _: &str,
            _: &str,
        ) -> crate::Result<Option<server_api::authorization::CurrentSubjectPolicy>> {
            panic!("chat guard must use Host's fenced Server policy snapshot");
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
    let subject = store.create_subject(role()).unwrap().id;
    let c = create(&store, "alice", &subject, "create-guarded");
    store
        .with_chat_transaction(&subject, |chat| {
            chat.send(&send(&c, "rolled-back", None))?;
            Ok(()) // Host error/forgotten commit cannot publish.
        })
        .unwrap();
    assert!(page(&store, &c).messages.is_empty());
    let store = store.with_canonical_permission_source(Arc::new(NoReentry));
    store
        .with_chat_transaction(&subject, |chat| {
            assert!(matches!(chat.policy_source(), ChatPolicySource::Canonical));
            // Component fixture models a Host which has already authorized in Server SQL.
            chat.send(&send(&c, "canonical-answer", None))?;
            chat.commit()
        })
        .unwrap();
    assert_eq!(page(&store, &c).messages.len(), 1);
    assert!(matches!(
        store.chat_send_message_authorized(
            &subject,
            &send(&c, "canonical-answer", None),
            "configuration:new"
        ),
        Err(ChatError::AuthorizationChanged)
    ));
}
