//! Deterministic source-branch faults: hold/poison the actual checkout lock,
//! without changing lock admission or depending on a scheduling race.
use super::*;
use crate::http::{WorkdirTransportError, WorkdirTransportErrorCode};

#[tokio::test]
async fn held_provider_lock_is_busy_not_poisoned_or_a_claim_about_other_operations() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("sample.txt"), "content\n").unwrap();
    let local = LocalWorkdirSession::new(Scope::writable(root.path()).unwrap(), root.path().into());
    let guard = local.inner.checkout_lock.lock().unwrap();
    let failure = local
        .read(ReadRequest {
            path: WorkdirPath::new("sample.txt").unwrap(),
            offset: 0,
            limit: 1,
            max_bytes: 128,
        })
        .await
        .unwrap_err();
    let diagnostic = WorkdirTransportError::from_workdir_error(&failure);
    assert_eq!(diagnostic.code, WorkdirTransportErrorCode::Unavailable);
    assert_eq!(
        diagnostic.failure_reason,
        Some(crate::WorkdirFailureReason::ProviderBusy)
    );
    assert_eq!(
        diagnostic.failure_reason.unwrap().stage(),
        crate::WorkdirFailureStage::ProviderLock
    );
    // Stat does not acquire this lock; diagnostic enrichment must not expand it.
    local
        .stat(StatRequest {
            path: WorkdirPath::new("sample.txt").unwrap(),
        })
        .await
        .unwrap();
    drop(guard);
    local
        .read(ReadRequest {
            path: WorkdirPath::new("sample.txt").unwrap(),
            offset: 0,
            limit: 1,
            max_bytes: 128,
        })
        .await
        .unwrap();
    local.close().await.unwrap();
}

#[test]
fn filesystem_io_observation_is_preserved_without_disclosing_source_text() {
    for (kind, reason) in [
        (
            std::io::ErrorKind::TimedOut,
            crate::WorkdirFailureReason::ProviderIoTimeout,
        ),
        (
            std::io::ErrorKind::Other,
            crate::WorkdirFailureReason::ProviderIoFailed,
        ),
    ] {
        let error = sanitize_error(
            WorkdirError::Io {
                path: "/private/provider-path".into(),
                source: std::io::Error::new(kind, "token=private-source"),
            },
            &WorkdirPath::new("sample.txt").unwrap(),
        );
        let diagnostic = WorkdirTransportError::from_workdir_error(&error);
        assert_eq!(diagnostic.code, WorkdirTransportErrorCode::Unavailable);
        assert_eq!(diagnostic.failure_reason, Some(reason));
        let wire = serde_json::to_string(&diagnostic).unwrap();
        assert!(!wire.contains("private"));
        assert!(!error.to_string().contains("token="));
    }
}

#[tokio::test]
async fn poisoned_provider_lock_and_closed_session_have_distinct_known_origins() {
    let root = tempfile::tempdir().unwrap();
    let local = LocalWorkdirSession::new(Scope::writable(root.path()).unwrap(), root.path().into());
    let inner = local.inner.clone();
    assert!(
        std::thread::spawn(move || {
            let _guard = inner.checkout_lock.lock().unwrap();
            panic!("isolated lock poisoning");
        })
        .join()
        .is_err()
    );
    let error = local
        .read(ReadRequest {
            path: WorkdirPath::new("sample.txt").unwrap(),
            offset: 0,
            limit: 1,
            max_bytes: 128,
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.failure_reason(),
        Some(crate::WorkdirFailureReason::ProviderLockPoisoned)
    );
    // Closing remains terminal and is not disguised as busy on lock-free paths.
    local.close().await.unwrap();
    let closed = local
        .stat(StatRequest {
            path: WorkdirPath::new("sample.txt").unwrap(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        closed.failure_reason(),
        Some(crate::WorkdirFailureReason::SessionClosed)
    );
}
