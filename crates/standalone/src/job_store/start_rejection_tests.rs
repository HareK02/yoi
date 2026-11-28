//! Admission evidence tests use the production store/initializer and real SQLite.
use super::*;

fn request(id: &str) -> JobRequest {
    JobRequest {
        job_id: id.into(),
        purpose: "rejection fixture".into(),
        input_ref: "fixture:input".into(),
        input: serde_json::json!({"body":"retained"}),
        instruction: "Return result".into(),
        profile: "builtin:job".into(),
        serialization_key: None,
        limits: job::JobLimits::default(),
    }
}

#[test]
fn start_rejection_is_atomic_and_failed_or_missing_execution_never_implies_it() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("jobs.sqlite3");
    let mut store = JobStore::open(&path).unwrap();
    let saved = store.reserve(request("reject")).unwrap();
    let attempt = &saved.attempt.attempt_id;
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER refuse_failure BEFORE UPDATE OF state ON job_attempts
        WHEN NEW.state='failed' BEGIN SELECT RAISE(ABORT,'injected terminal write failure'); END;",
        )
        .unwrap();
    assert!(
        store
            .fail_reserved_result("reject", attempt, "configuration unavailable")
            .is_err()
    );
    assert_eq!(store.get("reject").unwrap(), saved);
    assert_eq!(
        store
            .conn
            .query_row("SELECT COUNT(*) FROM job_start_rejections", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
    store
        .conn
        .execute_batch("DROP TRIGGER refuse_failure")
        .unwrap();
    store
        .fail_reserved_result("reject", attempt, "configuration unavailable")
        .unwrap();
    let rejected = store.get("reject").unwrap();
    assert_eq!(
        rejected.attempt.failure.as_deref(),
        Some("configuration unavailable")
    );
    assert_eq!(
        rejected.start_rejected_by.as_deref(),
        Some(store.owner_id.as_str())
    );
    assert!(rejected.executions.is_empty());
    assert!(rejected.executions_released());
    assert!(store.execution_obligations().unwrap().is_empty());
    for sql in [
        "DELETE FROM job_start_rejections",
        "UPDATE job_start_rejections SET owner_id='other'",
    ] {
        assert!(store.conn.execute_batch(sql).is_err());
    }
    let bare = store.reserve(request("bare-failed")).unwrap();
    store
        .finish(
            "bare-failed",
            &bare.attempt.attempt_id,
            JobAttemptState::Failed,
            Some("not admission evidence"),
        )
        .unwrap();
    assert!(!store.get("bare-failed").unwrap().executions_released());
    assert!(
        store
            .conn
            .execute(
                "INSERT INTO job_start_rejections VALUES('bare-failed',?1,'forged')",
                [&bare.attempt.attempt_id]
            )
            .is_err()
    );
    assert!(store.execution_obligations().is_err());
    let running = store.reserve(request("running")).unwrap();
    store
        .dispatch("running", &running.attempt.attempt_id, 8)
        .unwrap();
    assert!(
        store
            .fail_reserved_result("running", &running.attempt.attempt_id, "late failure")
            .is_err()
    );
    let running = store.get("running").unwrap();
    assert!(running.start_rejected_by.is_none());
    assert!(!running.executions_released());
    drop(store);
    let reopened = JobStore::open(&path).unwrap();
    assert_eq!(reopened.get("reject").unwrap(), rejected);
    assert_eq!(reopened.get("running").unwrap(), running);
    assert!(reopened.execution_obligations().is_err());
}
