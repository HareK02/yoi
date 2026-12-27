//! Physical-removal I/O faults and reopened durable fences for the additional purge.
//! Uses the same production stores/router fixture as the copy-erasure suite.
use super::*;

#[test]
fn subject_job_removal_purge_partial_physical_failure_keeps_fence_and_retry_erases_after_reopen() {
    let f = Fixture::new();
    let mut request = f.removal_purge_request(SessionDisposition::Archive);
    request.removal.diagnostics_disposition = runtime_api::DiagnosticsDisposition::Retain;
    f.complete_removal(&request);
    let receipt_path = f.receipt_path();
    assert!(!receipt_path.exists());
    let session_root = f
        .temp
        .path()
        .join("archives/workers/canonical-archive/session");
    // Keep the canonical identity/layout valid through the entire preflight.
    // Fail only the actual physical Session removal, after diagnostics cleanup
    // and the durable Session fence, on this Runtime instance only.
    let original = tree(&session_root);
    assert!(
        !original.is_empty(),
        "the fault must target real original material"
    );
    f.runtime.fail_next_physical_removal_for_test(&session_root);
    let error = f
        .runtime
        .purge_subject_job_removal_scoped(&f.scope, request.clone())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected physical directory removal failure"),
        "{error}"
    );
    assert!(
        session_root.is_dir(),
        "physical failure must leave payload for retry"
    );
    assert_eq!(tree(&session_root), original);
    assert!(matches!(
        runtime_session_retention(f.temp.path()).ensure_live(f.session),
        Err(session_store::StoreError::SessionErased(id)) if id == f.session
    ));
    assert!(
        !f.temp
            .path()
            .join("archives/diagnostics/remove-source")
            .exists()
    );
    assert!(!receipt_path.exists());
    let Fixture {
        temp,
        runtime,
        scope,
        store,
        session,
        ..
    } = f;
    drop(store);
    drop(runtime);
    let runtime = Runtime::with_fs_store_and_execution_backend(
        crate::FsRuntimeStoreOptions::new(temp.path()).with_runtime_id("runtime-test"),
        Arc::new(AcceptingBackend),
    )
    .unwrap();
    runtime.bind_runtime_identity("runtime-test").unwrap();
    runtime
        .purge_subject_job_removal_scoped(&scope, request.clone())
        .unwrap();
    runtime
        .purge_subject_job_removal_scoped(&scope, request)
        .unwrap();
    assert!(!session_root.exists());
    assert!(matches!(
        runtime_session_retention(temp.path()).lock_live(session),
        Err(session_store::StoreError::SessionErased(id)) if id == session
    ));
    assert!(!receipt_path.exists());
}

#[test]
fn subject_job_removal_purge_invalid_layout_is_rejected_before_session_fence() {
    let f = Fixture::new();
    let mut request = f.removal_purge_request(SessionDisposition::Archive);
    request.removal.diagnostics_disposition = runtime_api::DiagnosticsDisposition::Retain;
    f.complete_removal(&request);
    assert!(!f.receipt_path().exists());
    let session_root = f
        .temp
        .path()
        .join("archives/workers/canonical-archive/session");
    let parked = f.temp.path().join("invalid-layout-original");
    let original = tree(&session_root);
    std::fs::rename(&session_root, &parked).unwrap();
    std::fs::write(&session_root, b"invalid preflight layout").unwrap();
    let error = f
        .runtime
        .purge_subject_job_removal_scoped(&f.scope, request)
        .unwrap_err();
    assert!(
        matches!(
            &error,
            crate::error::RuntimeError::StoreCorrupt { operation, path, message }
                if *operation == "inventory external Feature Sessions"
                    && path == &session_root
                    && message == "external source is not a real directory"
        ),
        "{error}"
    );
    runtime_session_retention(f.temp.path())
        .ensure_live(f.session)
        .expect("invalid layout must not admit a permanent Session fence");
    assert!(!f.receipt_path().exists());
    assert_eq!(tree(&parked), original);
    assert_eq!(
        std::fs::read(&session_root).unwrap(),
        b"invalid preflight layout"
    );
    assert!(
        f.temp
            .path()
            .join("archives/diagnostics/remove-source")
            .is_dir()
    );
}

#[test]
fn subject_delete_confirmed_fence_observes_absence_after_source_removal_and_reopen() {
    let f = Fixture::new();
    let request = f.removal_purge_request(SessionDisposition::Archive);
    let completed = f.complete_removal(&request);
    let receipt_path = f.receipt_path();
    assert!(!receipt_path.exists());
    let Fixture {
        temp,
        runtime,
        scope,
        store,
        session,
        ..
    } = f;
    drop(store);
    drop(runtime);
    let options = crate::FsRuntimeStoreOptions::new(temp.path()).with_runtime_id("runtime-test");
    for _ in 0..2 {
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(AcceptingBackend),
        )
        .unwrap();
        runtime.bind_runtime_identity("runtime-test").unwrap();
        let observed = runtime
            .subject_delete_worker_scoped(&scope, request.deletion.clone())
            .unwrap();
        assert!(observed.originals_absent);
        assert_eq!(observed.completed_removal.as_ref(), Some(&request.removal));
        assert!(observed.pending_removal.is_none());
        assert!(!receipt_path.exists());
        runtime_session_retention(temp.path())
            .ensure_live(session)
            .unwrap();
    }
    let runtime =
        Runtime::with_fs_store_and_execution_backend(options, Arc::new(AcceptingBackend)).unwrap();
    runtime.bind_runtime_identity("runtime-test").unwrap();
    let removal = serde_json::from_value(serde_json::to_value(&request.removal).unwrap()).unwrap();
    assert_eq!(
        runtime.execute_worker_retention(&removal).unwrap(),
        completed
    );
    let observed = runtime
        .subject_delete_worker_scoped(&scope, request.deletion.clone())
        .unwrap();
    assert!(observed.originals_absent);
    assert_eq!(observed.completed_removal.as_ref(), Some(&request.removal));
    assert!(observed.pending_removal.is_none());
    runtime
        .purge_subject_job_removal_scoped(&scope, request)
        .unwrap();
    assert!(
        matches!(runtime_session_retention(temp.path()).ensure_live(session), Err(session_store::StoreError::SessionErased(id)) if id == session)
    );
}

#[test]
fn subject_job_removal_purge_reconciles_fence_without_inventing_shutdown() {
    let f = Fixture::new();
    let request = f.removal_purge_request(SessionDisposition::Archive);
    let original_result = f.complete_removal(&request);
    let copies = f.copies();
    let receipt_path = f.receipt_path();
    let Fixture {
        temp,
        runtime,
        scope,
        store,
        session,
        ..
    } = f;
    drop(store);
    drop(runtime);
    // Lose the Subject response while its ownership fence survives.
    let snapshot_path = temp.path().join("runtime.json");
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot_path).unwrap()).unwrap();
    let fence =
        &mut snapshot["subject_delete_worker_fences"][request.deletion.worker_id.to_string()];
    assert!(fence["response"].is_object());
    assert_eq!(
        fence["canonical_removal"]["request"],
        serde_json::to_value(&request.removal).unwrap()
    );
    fence["response"] = serde_json::Value::Null;
    let unconfirmed_fence = fence.clone();
    std::fs::write(&snapshot_path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let runtime = Runtime::with_fs_store_and_execution_backend(
        crate::FsRuntimeStoreOptions::new(temp.path()).with_runtime_id("runtime-test"),
        Arc::new(AcceptingBackend),
    )
    .unwrap();
    runtime.bind_runtime_identity("runtime-test").unwrap();
    assert!(
        runtime
            .purge_subject_job_removal_scoped(&scope, request.clone())
            .is_err()
    );
    assert_eq!(tree(&temp.path().join("archives")), copies);
    assert!(!receipt_path.exists());
    let response = runtime
        .subject_delete_worker_scoped(&scope, request.deletion.clone())
        .unwrap();
    assert!(response.originals_absent);
    assert_eq!(response.operation_id, request.deletion.operation_id);
    assert_eq!(
        response.create_fingerprint,
        request.deletion.create_fingerprint
    );
    assert_eq!(tree(&temp.path().join("archives")), copies);
    runtime_session_retention(temp.path())
        .ensure_live(session)
        .unwrap();
    let snapshot: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot_path).unwrap()).unwrap();
    let confirmed_fence =
        &snapshot["subject_delete_worker_fences"][request.deletion.worker_id.to_string()];
    assert_eq!(confirmed_fence["request"], unconfirmed_fence["request"]);
    assert_eq!(
        confirmed_fence["response"],
        serde_json::to_value(&response).unwrap()
    );
    assert_eq!(
        confirmed_fence["canonical_removal"]["request"],
        serde_json::to_value(&request.removal).unwrap()
    );
    assert!(
        confirmed_fence["canonical_removal"]
            .get("shutdown")
            .is_none()
    );
    for _ in 0..2 {
        assert_eq!(
            runtime
                .subject_delete_worker_scoped(&scope, request.deletion.clone())
                .unwrap(),
            response
        );
        let removal =
            serde_json::from_value(serde_json::to_value(&request.removal).unwrap()).unwrap();
        assert_eq!(
            runtime.execute_worker_retention(&removal).unwrap(),
            original_result
        );
        runtime
            .purge_subject_job_removal_scoped(&scope, request.clone())
            .unwrap();
        assert!(!receipt_path.exists());
    }
    assert!(
        !temp
            .path()
            .join("archives/workers/canonical-archive/session")
            .exists()
    );
    assert!(matches!(
        runtime_session_retention(temp.path()).ensure_live(session),
        Err(session_store::StoreError::SessionErased(_))
    ));
    assert!(
        runtime
            .worker_detail(&WorkerRef::new(request.deletion.worker_id))
            .is_err()
    );
    assert!(
        !temp
            .path()
            .join("workers")
            .join(request.deletion.worker_id.to_string())
            .exists()
    );
}

#[test]
fn subject_job_removal_purge_rechecks_originals_before_erasing_copies() {
    let f = Fixture::new();
    let request = f.removal_purge_request(SessionDisposition::Archive);
    f.complete_removal(&request);
    let copies = f.copies();
    let worker = f
        .temp
        .path()
        .join("workers")
        .join(request.deletion.worker_id.to_string());
    std::fs::create_dir_all(&worker).unwrap();
    std::fs::write(worker.join("residual"), b"original").unwrap();
    assert!(
        f.runtime
            .subject_delete_worker_scoped(&f.scope, request.deletion.clone())
            .is_err()
    );
    assert!(
        f.runtime
            .purge_subject_job_removal_scoped(&f.scope, request)
            .is_err()
    );
    assert_eq!(f.copies(), copies);
    runtime_session_retention(f.temp.path())
        .ensure_live(f.session)
        .unwrap();
}
