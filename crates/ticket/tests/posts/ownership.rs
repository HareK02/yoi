use super::*;
use ticket::{TicketConversationComment, TicketConversationPrincipal, TicketError};

#[test]
fn discussion_edit_requires_original_author_even_for_noops_and_stale_input() {
    let temp = TempDir::new().unwrap();
    let backend = SqliteTicketBackend::open(temp.path().join("ownership.db"), "workspace").unwrap();
    let reference = backend.create(NewTicket::new("Post ownership")).unwrap();
    backend
        .add_event(
            reference.id.clone().into(),
            comment("Worker comment", "worker:r/w"),
        )
        .unwrap();
    let before = backend.show(reference.id.clone().into()).unwrap();
    let post = before.events.last().unwrap();
    for (expected, replacement) in [
        (post.body.clone(), "Unauthorized edit".into()),
        (post.body.clone(), post.body.clone()),
        ("Stale input".into(), "Unauthorized edit".into()),
    ] {
        let error = backend
            .edit_post(
                reference.id.clone().into(),
                TicketPostEdit {
                    event_ref: post.event_ref.clone(),
                    expected_body: expected,
                    body: replacement,
                    author: "workspace-user:[\"owner\",\"user\"]".into(),
                },
            )
            .unwrap_err();
        assert!(matches!(error, TicketError::AuthorizationDenied(_)));
        assert_eq!(backend.show(reference.id.clone().into()).unwrap(), before);
    }
    let conn = Connection::open(backend.db_path()).unwrap();
    let facts: i64 = conn
        .query_row(
            "SELECT count(*) FROM typed_ticket_content_changes",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(facts, 0, "denials must not emit committed edit facts");
    backend
        .edit_post(
            reference.id.clone().into(),
            TicketPostEdit {
                event_ref: post.event_ref.clone(),
                expected_body: post.body.clone(),
                body: "Owner edit".into(),
                author: post.author.clone().unwrap(),
            },
        )
        .unwrap();
    let reopened = SqliteTicketBackend::open_verified(backend.db_path(), "workspace").unwrap();
    let current = reopened.show(reference.id.into()).unwrap();
    let edited = current.events.last().unwrap();
    assert_eq!(edited.author, post.author);
    assert_eq!(edited.at, post.at);
    assert_eq!(edited.event_ref, post.event_ref);
    assert_eq!(edited.edited_by, post.author);
    assert_eq!(edited.body.as_str(), "Owner edit");
}

#[test]
fn missing_legacy_author_does_not_grant_a_new_editor_ownership() {
    let temp = TempDir::new().unwrap();
    let backend = SqliteTicketBackend::open(temp.path().join("unknown.db"), "workspace").unwrap();
    let reference = backend.create(NewTicket::new("Unknown author")).unwrap();
    backend
        .add_event(
            reference.id.clone().into(),
            comment("Retained legacy comment", "legacy"),
        )
        .unwrap();
    let ticket = backend.show(reference.id.clone().into()).unwrap();
    let post = ticket.events.last().unwrap();
    // Model a retained comment whose original identity was never recorded.
    Connection::open(backend.db_path())
        .unwrap()
        .execute(
            "UPDATE typed_ticket_events SET author=NULL WHERE event_ref=?1",
            [&post.event_ref],
        )
        .unwrap();
    let unknown = backend.show(reference.id.clone().into()).unwrap();
    assert!(unknown.events.last().unwrap().author.is_none());
    assert!(matches!(
        backend.edit_post(
            reference.id.clone().into(),
            TicketPostEdit {
                event_ref: post.event_ref.clone(),
                expected_body: post.body.clone(),
                body: "Claimed by new editor".into(),
                author: "worker:r/w".into(),
            }
        ),
        Err(TicketError::AuthorizationDenied(_))
    ));
    assert_eq!(backend.show(reference.id.into()).unwrap(), unknown);
}

#[test]
fn typed_conversation_edit_preserves_original_receipt_and_rejects_other_principals() {
    let temp = TempDir::new().unwrap();
    let backend =
        SqliteTicketBackend::open(temp.path().join("conversation.db"), "workspace").unwrap();
    let reference = backend
        .create(NewTicket::new("Stable Subject post"))
        .unwrap();
    let input = TicketConversationComment {
        operation_key: "subject-post".into(),
        body: "Original immutable send input".into(),
        author: Some(TicketConversationPrincipal::Subject {
            subject_id: "writer".into(),
        }),
        mentions: vec![],
        reply_to: None,
    };
    let receipt = backend
        .conversation_comment(reference.id.clone().into(), input.clone())
        .unwrap();
    let before = backend.show(reference.id.clone().into()).unwrap();
    let post = before.events.last().unwrap();
    for editor in [
        "user:writer",
        "subject:another",
        "worker:r/current-body",
        "writer",
    ] {
        assert!(matches!(
            backend.edit_post(
                reference.id.clone().into(),
                TicketPostEdit {
                    event_ref: post.event_ref.clone(),
                    expected_body: post.body.clone(),
                    body: "Other edit".into(),
                    author: editor.into(),
                }
            ),
            Err(TicketError::AuthorizationDenied(_))
        ));
        assert_eq!(backend.show(reference.id.clone().into()).unwrap(), before);
    }
    backend
        .edit_post(
            reference.id.clone().into(),
            TicketPostEdit {
                event_ref: post.event_ref.clone(),
                expected_body: post.body.clone(),
                body: "Subject current text".into(),
                author: "subject:writer".into(),
            },
        )
        .unwrap();
    assert_eq!(
        backend
            .conversation_comment(reference.id.clone().into(), input)
            .unwrap(),
        receipt
    );
    let after = backend.show(reference.id.into()).unwrap();
    let edited = after.events.last().unwrap();
    assert_eq!(edited.author, post.author);
    assert_eq!(edited.at, post.at);
    assert_eq!(edited.attributes, post.attributes);
    assert_eq!(edited.references, post.references);
    assert_eq!(edited.sent_input, post.sent_input);
    assert_eq!(
        ticket_content_digest(&after),
        ticket_content_digest(&before)
    );
}
