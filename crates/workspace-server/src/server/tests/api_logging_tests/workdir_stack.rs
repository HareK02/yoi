//! Signed Workdir HTTP through catalog admission, audit/diagnostic scopes and a
//! real local provider. A 1 MiB budget leaves headroom below the default 2 MiB
//! worker stack, which is also exercised. Only Runtime session lookup is replaced.
//! The bounded child contains a stack-overflow abort, including in dev builds.
use super::*;

#[tokio::test]
async fn signed_workdir_read_has_worker_stack_headroom() {
    use std::process::Stdio;
    use std::time::Duration;

    let scratch = tempfile::tempdir().unwrap();
    let log_path = scratch.path().join("workdir-stack.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let module = module_path!().split_once("::").unwrap().1;
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::signed_workdir_read_stack_budget_child"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        // The parent owns fixture files even if the child aborts.
        .env("TMPDIR", scratch.path())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let status = match tokio::time::timeout(Duration::from_secs(90), child.wait()).await {
        Ok(status) => status.unwrap(),
        Err(_) => {
            child.kill().await.unwrap();
            panic!(
                "Workdir stack child timed out:\n{}",
                std::fs::read_to_string(&log_path).unwrap()
            );
        }
    };
    let output = std::fs::read_to_string(&log_path).unwrap();
    assert!(status.success(), "Workdir stack child {status}:\n{output}");
    assert!(
        output.contains("1 passed; 0 failed"),
        "the exact child must execute, not match zero tests:\n{output}"
    );
}

#[test]
#[ignore = "exact subprocess case run by the bounded Workdir stack parent"]
fn signed_workdir_read_stack_budget_child() {
    for stack_size in [1024 * 1024, 2 * 1024 * 1024] {
        signed_workdir_read_with_stack_budget(stack_size);
    }
}

fn signed_workdir_read_with_stack_budget(stack_size: usize) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(stack_size)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(Box::pin(async {
        let mut fixture = manual_worker_assignment_fixture().await;
        let Json(assignment) = scoped_set_ticket_assignment(
            State(fixture.api.clone()),
            AxumPath((
                TEST_WORKSPACE_ID.into(),
                fixture.ticket_id.clone(),
                "worker".into(),
            )),
            Json(manual_worker_assignment_request(&fixture, "stack-budget")),
        )
        .await
        .unwrap();
        assert!(assignment.assignment.is_some());
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("proof.txt"), "within worker stack").unwrap();
        let provider_root = root.path().to_path_buf();
        let scope = manifest::Scope::writable(&provider_root).unwrap();
        fixture.runtime.workdir_session_factory = Some(Arc::new(move |id| {
            Ok(Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                workdir::Workdir::new(id),
                provider_root.clone(),
                provider_root.clone(),
                manifest::SharedScope::new(scope.clone()),
                workdir::WorkdirSessionCapabilities::ALL,
            )) as WorkdirSessionHandle)
        }));
        fixture
            .api
            .runtime
            .register_or_replace(fixture.runtime.clone());
        let identity = RuntimeIdentityMaterial::generate(&fixture.worker.runtime_id).unwrap();
        configure_runtime_request_auth(&mut fixture.api, &identity, &fixture.worker.runtime_id);
        let server =
            WorkspaceServerApi::new_for_test(fixture.api.config.clone(), fixture.api.store.clone());
        server
            .apis
            .lock()
            .await
            .insert(TEST_WORKSPACE_ID.into(), fixture.api.clone());
        server.routers.lock().await.insert(
            TEST_WORKSPACE_ID.into(),
            build_inner_router(fixture.api.clone()),
        );
        let app = workspace_server_router(server);
        let path = format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-session/operations");
        let request = runtime_source_request(
            &identity,
            Some(&fixture.worker.worker_id),
            "POST",
            &path,
            serde_json::to_vec(&json!({
                "target_workdir": "checkout",
                "expected_connection_id": connection_id(&fixture.api, &fixture.worker, "checkout"),
                "operation": {"operation": "read", "request": {
                    "path": "proof.txt", "offset": 0, "limit": 10, "max_bytes": 1024
                }}
            }))
            .unwrap(),
        );
        // block_on polls on the caller; spawn is required to exercise the worker stack.
        eprintln!("dispatch signed provider read with {stack_size} bytes of worker stack");
        let response = tokio::spawn(async move { app.oneshot(request).await.unwrap() })
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 16384).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let WorkdirSessionOperationResult::Read(read) = serde_json::from_slice(&body).unwrap()
        else {
            panic!("expected provider file content");
        };
        assert_eq!(read.bytes, b"within worker stack");
    }));
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
}
