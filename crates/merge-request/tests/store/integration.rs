//! Component coverage uses the real MR store and a temporary SQLite database.
//! Assignment/provider boundaries use the shared fixture; no Git side effects run.
use super::*;

fn submit(token: &str, source: &str, decision: ReviewDecision) -> SubmitMergeRequestReview {
    SubmitMergeRequestReview {
        merge_request_id: "MR".into(),
        ticket_id: "T".into(),
        current_subject_ref: source.into(),
        capability_token: token.into(),
        decision,
        body: "review".into(),
        findings: vec![],
        now: at(4),
    }
}
fn ready(store: &MergeRequestStore, source: &str) -> bool {
    store
        .readiness(ReadinessCheck {
            merge_request_id: "MR".into(),
            ticket_id: "T".into(),
            current_subject_ref: Some(source.into()),
            auth: auth(),
        })
        .unwrap()
        .ready
}
pub(super) fn completion(review: &ReviewEvent) -> CompleteMergeRequest {
    CompleteMergeRequest {
        merge_request_id: "MR".into(),
        ticket_id: "T".into(),
        operation_id: "finish".into(),
        approval_event_id: review.event_id.clone(),
        current_subject_ref: review.subject_ref.clone(),
        target_ref_before: "before".into(),
        target_ref_after: review.subject_ref.clone(),
        strategy: MergeStrategy::FastForward,
        resolution: ConflictResolution::None,
        auth: auth(),
        now: at(8),
    }
}

#[test]
fn phase_tracks_first_valid_approval_not_current_readiness() {
    let (_dir, store) = fixture();
    open(&store);
    assert_eq!(
        store.get("W", "T").unwrap().phase(),
        MergeRequestPhase::Implementation
    );
    request(&store, "one", "changes");
    store
        .submit_review(submit("changes", "one", ReviewDecision::RequestChanges))
        .unwrap();
    assert_eq!(
        store.get("W", "T").unwrap().phase(),
        MergeRequestPhase::Implementation
    );
    let first = approve(&store, "one", "first");
    assert_eq!(
        store.get("W", "T").unwrap().phase(),
        MergeRequestPhase::Integration
    );
    assert!(ready(&store, "one"));
    assert!(!ready(&store, "two"));
    store
        .revoke_review(RevokeMergeRequestReview {
            merge_request_id: "MR".into(),
            ticket_id: "T".into(),
            review_event_id: first.event_id.clone(),
            reason: "recheck".into(),
            auth: mr_auth(&store, "MR", "R"),
            now: at(5),
        })
        .unwrap();
    assert!(!ready(&store, "one"));
    request(&store, "two", "second-changes");
    store
        .submit_review(submit(
            "second-changes",
            "two",
            ReviewDecision::RequestChanges,
        ))
        .unwrap();
    let saved = store.get("W", "T").unwrap();
    assert_eq!(saved.phase(), MergeRequestPhase::Integration);
    assert_eq!(saved.state.started_by(), Some(first.event_id.as_str()));
    let final_review = approve(&store, "three", "final");
    let merged = store.complete(completion(&final_review)).unwrap();
    let saved = store.get("W", "T").unwrap();
    assert_eq!(saved.phase(), MergeRequestPhase::Completed);
    assert_eq!(
        saved.state.started_by().map(str::to_owned),
        Some(first.event_id)
    );
    approve(&store, "three", "post-merge");
    assert_eq!(
        store.get("W", "T").unwrap().merged_result().unwrap(),
        &merged
    );
    assert_eq!(
        store.get("W", "T").unwrap().phase(),
        MergeRequestPhase::Completed
    );
}

#[test]
fn stale_requirements_and_source_cannot_start_integration() {
    for moved_source in [false, true] {
        let (dir, store) = fixture();
        open(&store);
        request(&store, "one", "review");
        if !moved_source {
            Connection::open(dir.path().join("db"))
                .unwrap()
                .execute("UPDATE typed_tickets SET title='Changed'", [])
                .unwrap();
        }
        let result = store.submit_review(submit(
            "review",
            if moved_source { "two" } else { "one" },
            ReviewDecision::Approve,
        ));
        if moved_source {
            assert!(result.is_err());
        } else {
            result.unwrap();
        }
        let saved = store.get("W", "T").unwrap();
        assert_eq!(saved.phase(), MergeRequestPhase::Implementation);
        assert!(saved.state.started_by().is_none());
        assert!(!ready(&store, "one"));
    }
}

#[test]
fn approval_and_phase_roll_back_together_and_duplicate_does_not_reenter() {
    let (dir, store) = fixture();
    open(&store);
    request(&store, "one", "review");
    let c = Connection::open(dir.path().join("db")).unwrap();
    c.execute_batch("CREATE TRIGGER fail_phase BEFORE UPDATE OF state ON merge_requests BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
    assert!(
        store
            .submit_review(submit("review", "one", ReviewDecision::Approve))
            .is_err()
    );
    assert_eq!(
        store.get("W", "T").unwrap().phase(),
        MergeRequestPhase::Implementation
    );
    assert_eq!(
        c.query_row(
            "SELECT COUNT(*) FROM merge_request_thread_events WHERE kind='review'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        c.query_row(
            "SELECT status FROM merge_request_review_grants WHERE capability_token='review'",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "issued"
    );
    c.execute_batch("DROP TRIGGER fail_phase").unwrap();
    let review = store
        .submit_review(submit("review", "one", ReviewDecision::Approve))
        .unwrap();
    assert!(
        store
            .submit_review(submit("review", "one", ReviewDecision::Approve))
            .is_err()
    );
    assert_eq!(
        c.query_row(
            "SELECT COUNT(*) FROM merge_request_thread_events WHERE kind='review'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(
        store
            .get("W", "T")
            .unwrap()
            .state
            .started_by()
            .map(str::to_owned),
        Some(review.event_id)
    );
}

#[test]
fn canceled_phase_is_not_success_and_cannot_be_reviewed() {
    let (dir, store) = fixture();
    open(&store);
    approve(&store, "one", "first");
    let c = Connection::open(dir.path().join("db")).unwrap();
    c.execute("UPDATE merge_requests SET state=json_object('kind','canceled','from',json_object('kind','integration','started_by',json_extract(state,'$.started_by')))", [])
        .unwrap();
    let saved = store.get("W", "T").unwrap();
    assert_eq!(saved.phase(), MergeRequestPhase::Canceled);
    assert!(saved.merged_result().is_err());
    assert!(!ready(&store, "one"));
}

#[test]
fn concurrent_approvals_keep_one_entry_and_both_review_events() {
    let (dir, store) = fixture();
    open(&store);
    request(&store, "source", "first");
    request(&store, "source", "second");
    let mut threads = vec![];
    for token in ["first", "second"] {
        let second = MergeRequestStore::open(
            dir.path().join("db"),
            Arc::new(Assignments(Arc::new(Mutex::new(CurrentAssignment {
                assignment_id: "A".into(),
                ticket_id: "T".into(),
                runtime_id: "runtime".into(),
                worker_id: "coder".into(),
            })))),
            Arc::new(Repositories),
        )
        .unwrap();
        threads.push(std::thread::spawn(move || {
            second
                .submit_review(submit(token, "source", ReviewDecision::Approve))
                .unwrap()
        }));
    }
    let reviews: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let first = reviews.iter().min_by_key(|r| r.sequence).unwrap();
    let saved = store.get("W", "T").unwrap();
    assert_eq!(saved.state.started_by(), Some(first.event_id.as_str()));
    assert_eq!(
        saved
            .thread
            .iter()
            .filter(|e| matches!(e, MergeRequestThreadEvent::Review(_)))
            .count(),
        2
    );
}
