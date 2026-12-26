//! Component diagnostics use the real SQLite grant and event records. Provider
//! observations are explicit inputs here; Host wiring belongs to the connected suite.
use super::*;

fn snapshot() -> CurrentReviewSnapshot {
    CurrentReviewSnapshot {
        subject_ref: "one".into(),
        ticket_content_digest: content_digest("Title"),
        ticket_merge_request_subjects: vec![MergeRequestReviewSubject {
            merge_request_id: "MR".into(),
            subject_ref: "one".into(),
        }],
    }
}
fn status(
    store: &MergeRequestStore,
    token: &str,
    current: Option<&CurrentReviewSnapshot>,
) -> ReviewAttemptStatus {
    store
        .review_capability_status("W", "MR", token, current)
        .unwrap()
        .unwrap()
}
fn submit(token: &str, source: &str, decision: ReviewDecision) -> SubmitMergeRequestReview {
    SubmitMergeRequestReview {
        merge_request_id: "MR".into(),
        ticket_id: "T".into(),
        current_subject_ref: source.into(),
        capability_token: token.into(),
        decision,
        body: "independent verdict".into(),
        findings: vec![],
        now: at(4),
    }
}

#[test]
fn persisted_changes_and_same_snapshot_fresh_request_have_distinct_authority() {
    let (_dir, store) = fixture();
    open(&store);
    request(&store, "one", "changes");
    let current = snapshot();
    let before = status(&store, "changes", Some(&current));
    assert_eq!(before.verdict, ReviewVerdictState::NotSaved);
    assert_eq!(before.grant, ReviewGrantState::Issued);
    assert_eq!(
        before.next_action,
        ReviewNextAction::CorrectInputOrContinueReview
    );
    let changes = store
        .submit_review(submit("changes", "one", ReviewDecision::RequestChanges))
        .unwrap();
    let saved = status(&store, "changes", Some(&current));
    assert_eq!(
        saved.verdict,
        ReviewVerdictState::Saved {
            event_id: changes.event_id.clone(),
            decision: ReviewDecision::RequestChanges
        }
    );
    assert_eq!(saved.grant, ReviewGrantState::Consumed);
    assert_eq!(saved.next_action, ReviewNextAction::RequestFreshReview);
    let duplicate = store
        .submit_review(submit("changes", "one", ReviewDecision::Approve))
        .unwrap_err();
    assert!(
        matches!(duplicate, MergeRequestError::ReviewAttemptRejected(ref attempt) if attempt.request_event_id == saved.request_event_id && attempt.verdict == saved.verdict)
    );
    request(&store, "one", "fresh");
    assert_ne!(
        status(&store, "fresh", Some(&current)).request_event_id,
        saved.request_event_id
    );
    let approved = store
        .submit_review(submit("fresh", "one", ReviewDecision::Approve))
        .unwrap();
    assert_eq!(approved.subject_ref, changes.subject_ref);
    assert_eq!(
        approved.ticket_content_digest,
        changes.ticket_content_digest
    );
    assert_eq!(
        status(&store, "fresh", Some(&current)).next_action,
        ReviewNextAction::DoNotResubmit
    );
    assert_eq!(status(&store, "changes", None).verdict, saved.verdict);
}

#[test]
fn snapshot_unknown_or_changed_never_authorizes_input_correction() {
    let (_dir, store) = fixture();
    open(&store);
    request(&store, "one", "attempt");
    let unknown = status(&store, "attempt", None);
    assert_eq!(unknown.snapshot, ReviewSnapshotState::Unknown);
    assert_eq!(unknown.next_action, ReviewNextAction::StopAndDiagnose);
    let mut changed_source = snapshot();
    changed_source.subject_ref = "two".into();
    let mut changed_digest = snapshot();
    changed_digest.ticket_content_digest = "new requirements".into();
    let mut changed_linked = snapshot();
    changed_linked.ticket_merge_request_subjects[0].subject_ref = "two".into();
    for current in [changed_source, changed_digest, changed_linked] {
        let changed = status(&store, "attempt", Some(&current));
        assert_eq!(changed.verdict, ReviewVerdictState::NotSaved);
        assert_eq!(changed.grant, ReviewGrantState::Issued);
        assert_eq!(changed.snapshot, ReviewSnapshotState::Changed);
        assert_eq!(changed.next_action, ReviewNextAction::RequestFreshReview);
    }
    assert!(
        store
            .review_capability_status("W", "other-mr", "attempt", None)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .review_capability_status("other-workspace", "MR", "attempt", None)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .review_capability_status("W", "MR", "unknown", None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn cancelled_and_missing_grant_records_are_not_misdiagnosed_as_consumed() {
    let (dir, store) = fixture();
    open(&store);
    request(&store, "one", "moved");
    assert!(
        store
            .submit_review(submit("moved", "two", ReviewDecision::Approve))
            .is_err()
    );
    let cancelled = status(&store, "moved", None);
    assert_eq!(cancelled.grant, ReviewGrantState::Revoked);
    assert_eq!(cancelled.verdict, ReviewVerdictState::NotSaved);
    assert_eq!(cancelled.next_action, ReviewNextAction::RequestFreshReview);
    let conn = Connection::open(dir.path().join("db")).unwrap();
    conn.execute(
        "DELETE FROM merge_request_review_grants WHERE capability_token=?1",
        ["moved"],
    )
    .unwrap();
    let unknown = store
        .review_attempt_status("W", "MR", Some(&cancelled.request_event_id), None)
        .unwrap()
        .unwrap();
    assert_eq!(unknown.grant, ReviewGrantState::Unknown);
    assert_eq!(unknown.verdict, ReviewVerdictState::Unknown);
    assert_eq!(unknown.next_action, ReviewNextAction::StopAndDiagnose);
}

#[test]
fn request_decisions_preserve_exact_subjects_and_ordered_link_checks() {
    let mut request = RequestMergeRequestReview {
        merge_request_id: "MR".into(),
        ticket_id: "T".into(),
        ticket_content_digest: "saved-digest".into(),
        ticket_merge_request_subjects: vec![
            MergeRequestReviewSubject {
                merge_request_id: "other".into(),
                subject_ref: "two".into(),
            },
            MergeRequestReviewSubject {
                merge_request_id: "MR".into(),
                subject_ref: " one ".into(),
            },
        ],
        subject_ref: " one ".into(),
        child_session_id: "reviewer".into(),
        capability_token: "unused".into(),
        auth: auth(),
        now: at(3),
    };
    request.validate().unwrap();
    assert_eq!(
        request.ticket_merge_request_subjects[0].subject_ref,
        " one "
    );
    request
        .validate_linked_ids(&["MR".into(), "other".into()])
        .unwrap();
    assert!(matches!(
        request.validate_linked_ids(&["other".into(), "MR".into()]),
        Err(MergeRequestError::Conflict(_))
    ));
    assert!(matches!(
        request.validate_ticket_digest(None),
        Err(MergeRequestError::NotFound)
    ));
    assert!(matches!(
        request.validate_ticket_digest(Some("changed-digest")),
        Err(MergeRequestError::Conflict(_))
    ));
}

#[test]
fn submission_uses_grant_identity_and_request_snapshot_for_distinct_decisions() {
    let requester = WorkerIdentity {
        runtime_id: "runtime".into(),
        worker_id: "coder".into(),
    };
    let reviewer = WorkerIdentity {
        runtime_id: "runtime".into(),
        worker_id: "granted-reviewer".into(),
    };
    let request = ReviewRequestedEvent {
        event_id: "request".into(),
        sequence: 2,
        subject_ref: "request-subject".into(),
        ticket_content_digest: "saved-digest".into(),
        ticket_merge_request_subjects: vec![MergeRequestReviewSubject {
            merge_request_id: "MR".into(),
            subject_ref: "request-subject".into(),
        }],
        requested_by: requester.clone(),
        reviewer: requester,
        created_at: at(3),
    };
    let approval = submit("unused", "grant-subject", ReviewDecision::Approve);
    let ReviewSubmissionEvent::Review(mut review) = approval.event(
        "review".into(),
        3,
        &request,
        "grant-subject".into(),
        reviewer.clone(),
    ) else {
        panic!("expected a verdict for the matching grant subject");
    };
    assert_eq!(review.reviewer, reviewer);
    assert_eq!(review.subject_ref, "grant-subject");
    assert_eq!(
        review.ticket_merge_request_subjects,
        request.ticket_merge_request_subjects
    );
    assert!(review.allows_integration_for_digest(Some("saved-digest")));
    assert!(!review.allows_integration_for_digest(Some("changed-digest")));
    review.ticket_content_digest.clear();
    assert!(!review.allows_integration_for_digest(Some("")));

    let moved = submit("unused", "request-subject", ReviewDecision::Approve);
    let ReviewSubmissionEvent::Cancelled(cancelled) = moved.event(
        "cancelled".into(),
        3,
        &request,
        "grant-subject".into(),
        reviewer,
    ) else {
        panic!("expected cancellation when the current source differs from the grant");
    };
    assert_eq!(cancelled.request_event_id, request.event_id);
    assert_eq!(cancelled.subject_ref, "grant-subject");
}
