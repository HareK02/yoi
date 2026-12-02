//! Component coverage through the public MR store and real temporary SQLite.
//! Host authentication/grant decisions are fixture boundaries; this suite proves
//! their composition with persistence, MR ownership and independent review.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct OpenHost(Arc<AtomicBool>);
impl AssignmentSource for OpenHost {
    fn authorize_open(
        &self,
        workspace_id: &str,
        ticket_id: &str,
        repository_id: &str,
        worker: &WorkerIdentity,
    ) -> Result<bool, String> {
        Ok(self.0.load(Ordering::SeqCst)
            && workspace_id == "W"
            && ticket_id == "T"
            && matches!(
                (
                    repository_id,
                    worker.runtime_id.as_str(),
                    worker.worker_id.as_str()
                ),
                ("R", "runtime", "coder") | ("R2", "runtime-two", "coder-two")
            ))
    }

    fn current_assignment(&self, _: &str, _: &str) -> Result<Option<CurrentAssignment>, String> {
        panic!("OPEN and MR-owned review must not consult the Ticket Worker pointer")
    }
}

fn host_fixture() -> (tempfile::TempDir, MergeRequestStore, Arc<AtomicBool>) {
    let (dir, _original) = fixture();
    let enabled = Arc::new(AtomicBool::new(true));
    let store = MergeRequestStore::open(
        dir.path().join("db"),
        Arc::new(OpenHost(enabled.clone())),
        Arc::new(Repositories),
    )
    .unwrap();
    (dir, store, enabled)
}

fn input(merge_request_id: &str, auth: MergeRequestAuth) -> OpenMergeRequest {
    OpenMergeRequest {
        merge_request_id: merge_request_id.into(),
        ticket_id: "T".into(),
        repository_id: auth.repository_id.clone(),
        selector_from: format!("work/{merge_request_id}"),
        selector_to: "main".into(),
        summary: String::new(),
        auth,
        now: at(1),
    }
}

fn second_auth() -> MergeRequestAuth {
    MergeRequestAuth {
        repository_id: "R2".into(),
        runtime_id: "runtime-two".into(),
        worker_id: "coder-two".into(),
        assignment_id: String::new(),
        ..auth()
    }
}

fn assert_no_open_effects(dir: &tempfile::TempDir, store: &MergeRequestStore) {
    assert!(store.list_for_ticket("W", "T").unwrap().is_empty());
    let connection = Connection::open(dir.path().join("db")).unwrap();
    for table in [
        "merge_requests",
        "merge_request_ticket_relations",
        "merge_request_thread_events",
        "merge_request_review_grants",
    ] {
        assert_eq!(
            connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            0,
            "unexpected persisted effects in {table}"
        );
    }
}

#[test]
fn independently_admitted_workers_open_distinct_repositories_without_ticket_pointer() {
    let (dir, store, _enabled) = host_fixture();
    Connection::open(dir.path().join("db"))
        .unwrap()
        .execute_batch("DELETE FROM ticket_current_worker_assignments;")
        .unwrap();
    let first_auth = MergeRequestAuth {
        assignment_id: String::new(),
        ..auth()
    };
    let first = store
        .open_merge_request(input("MR", first_auth.clone()))
        .unwrap();
    let second = store
        .open_merge_request(input("MR-2", second_auth()))
        .unwrap();
    assert_eq!(store.list_for_ticket("W", "T").unwrap().len(), 2);
    let first_owner = first.current_worker().unwrap();
    let second_owner = second.current_worker().unwrap();
    assert_eq!(first_owner.worker.as_ref().unwrap().worker_id, "coder");
    assert_eq!(second_owner.worker.as_ref().unwrap().worker_id, "coder-two");
    assert_ne!(first_owner.operation_id, second_owner.operation_id);
    assert_eq!(first.phase(), MergeRequestPhase::Implementation);
    assert_eq!(second.phase(), MergeRequestPhase::Implementation);

    // Admission for another MR is not ownership of this one. Even knowing the
    // correct owner operation cannot replace the bound Worker identity.
    let wrong_owner = MergeRequestAuth {
        repository_id: "R".into(),
        assignment_id: first_owner.operation_id.clone(),
        ..second_auth()
    };
    let request_input = RequestMergeRequestReview {
        merge_request_id: "MR".into(),
        ticket_id: "T".into(),
        ticket_content_digest: content_digest("Title"),
        ticket_merge_request_subjects: vec![
            MergeRequestReviewSubject {
                merge_request_id: "MR".into(),
                subject_ref: "subject-one".into(),
            },
            MergeRequestReviewSubject {
                merge_request_id: "MR-2".into(),
                subject_ref: "subject-two".into(),
            },
        ],
        subject_ref: "subject-one".into(),
        child_session_id: "not-registered".into(),
        capability_token: "not-granted".into(),
        auth: wrong_owner,
        now: at(2),
    };
    assert!(matches!(
        store.request_review(request_input.clone()),
        Err(MergeRequestError::Unauthorized(_))
    ));
    // The actual MR owner also needs an independently registered Reviewer child.
    assert!(matches!(
        store.request_review(RequestMergeRequestReview {
            auth: MergeRequestAuth {
                assignment_id: first_owner.operation_id.clone(),
                ..first_auth
            },
            ..request_input
        }),
        Err(MergeRequestError::Unauthorized(_))
    ));
    let review = approve_for(&store, "MR", "R", "subject-one", "independent");
    assert_eq!(review.reviewer.worker_id, "child-independent");
    assert_ne!(review.reviewer, first_owner.worker.clone().unwrap());
    assert_eq!(
        store.current_worker("W", "MR").unwrap().as_ref(),
        Some(first_owner)
    );
    assert_eq!(
        store.current_worker("W", "MR-2").unwrap().as_ref(),
        Some(second_owner)
    );
    let connection = Connection::open(dir.path().join("db")).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT COUNT(*) FROM ticket_current_worker_assignments",
                [],
                |r| { r.get::<_, i64>(0) }
            )
            .unwrap(),
        0
    );
}

#[test]
fn denied_host_admission_has_no_mr_relation_owner_or_evidence_effects() {
    let (dir, store, enabled) = host_fixture();
    enabled.store(false, Ordering::SeqCst);
    // A matching old assignment is deliberately present in the fixture. Neither
    // that record nor a supplied assignment ID can override current Host denial.
    assert!(matches!(
        store.open_merge_request_with_evidence(input("MR", auth()), |_| {
            panic!("denied OPEN must not retain evidence")
        }),
        Err(MergeRequestError::Unauthorized(_))
    ));
    assert_no_open_effects(&dir, &store);
}

#[test]
fn admission_is_scoped_to_actual_worker_ticket_and_repository_and_rechecked_at_creation() {
    let (dir, store, enabled) = host_fixture();
    for denied in [
        input(
            "wrong-worker",
            MergeRequestAuth {
                worker_id: "stranger".into(),
                ..auth()
            },
        ),
        input(
            "wrong-runtime",
            MergeRequestAuth {
                runtime_id: "stranger".into(),
                ..auth()
            },
        ),
        input(
            "wrong-repository",
            MergeRequestAuth {
                repository_id: "R2".into(),
                ..auth()
            },
        ),
        OpenMergeRequest {
            ticket_id: "other-ticket".into(),
            ..input("wrong-ticket", auth())
        },
        OpenMergeRequest {
            repository_id: "R2".into(),
            ..input("repo-scope", auth())
        },
    ] {
        assert!(matches!(
            store.open_merge_request(denied),
            Err(MergeRequestError::Unauthorized(_))
        ));
    }
    store.authorize_open(&auth(), "T", "R").unwrap();
    enabled.store(false, Ordering::SeqCst);
    assert!(matches!(
        store.open_merge_request(input("revoked-after-preflight", auth())),
        Err(MergeRequestError::Unauthorized(_))
    ));
    assert_no_open_effects(&dir, &store);
}

#[test]
fn legacy_assignment_without_explicit_host_open_admission_fails_closed() {
    struct LegacyOnly;
    impl AssignmentSource for LegacyOnly {
        fn current_assignment(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<CurrentAssignment>, String> {
            Ok(Some(CurrentAssignment {
                assignment_id: "A".into(),
                ticket_id: "T".into(),
                runtime_id: "runtime".into(),
                worker_id: "coder".into(),
            }))
        }
    }
    let (dir, _original) = fixture();
    let store = MergeRequestStore::open(
        dir.path().join("db"),
        Arc::new(LegacyOnly),
        Arc::new(Repositories),
    )
    .unwrap();
    assert!(matches!(
        store.open_merge_request(input("MR", auth())),
        Err(MergeRequestError::Unauthorized(_))
    ));
    assert_no_open_effects(&dir, &store);
}

#[test]
fn open_without_ticket_assignment_id_does_not_bypass_legacy_completion_fence() {
    let (_dir, store) = fixture();
    let open_auth = MergeRequestAuth {
        assignment_id: String::new(),
        ..auth()
    };
    store
        .open_merge_request(input("MR", open_auth.clone()))
        .unwrap();
    let approval = approve(&store, "subject", "independent");
    let before = store.get_by_id("W", "MR").unwrap();
    assert!(matches!(
        store.complete(CompleteMergeRequest {
            merge_request_id: "MR".into(),
            ticket_id: "T".into(),
            operation_id: "legacy-complete".into(),
            approval_event_id: approval.event_id,
            current_subject_ref: "subject".into(),
            target_ref_before: "before".into(),
            target_ref_after: "after".into(),
            strategy: MergeStrategy::FastForward,
            resolution: ConflictResolution::None,
            auth: open_auth,
            now: at(9),
        }),
        Err(MergeRequestError::Unauthorized(_))
    ));
    assert_eq!(store.get_by_id("W", "MR").unwrap(), before);
}
