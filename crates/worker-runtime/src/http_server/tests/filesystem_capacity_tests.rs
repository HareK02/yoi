#![cfg(target_os = "linux")]

use super::*;

#[tokio::test]
async fn capacity_operation_requires_session_owner_and_preserves_read_only_and_close() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("nested")).unwrap();
    let session: WorkdirSessionHandle = Arc::new(LocalWorkdirSession::materialized_bound(
        Workdir::new("capacity-provider"),
        root.path().to_path_buf(),
        root.path().to_path_buf(),
        SharedScope::new(Scope::writable(root.path()).unwrap()),
        WorkdirSessionCapabilities::READ_ONLY,
    ));
    let state = RuntimeHttpState {
        runtime: Runtime::new_memory(),
        local_token: None,
        workspace_auth: None,
        closed_workdir_sessions: Default::default(),
        workdir_sessions: Arc::new(Mutex::new(HashMap::from([(
            "capacity-session".into(),
            RuntimeHttpWorkdirSession {
                owner: RuntimeWorkspaceScope::new("workspace-a", "server-a"),
                session,
                owner_worker_id: None,
                prepared_binding: None,
                source_policy: None,
                operations: Default::default(),
                close_attempt: None,
            },
        )]))),
        ssh_keyscan_program: Arc::new(PathBuf::from("ssh-keyscan")),
    };
    let app = Router::new()
        .route(
            "/operations/{session_id}",
            post(run_workdir_session_operation),
        )
        .route("/sessions/{session_id}", delete(close_workdir_session))
        .with_state(state);
    let request = |workspace: &str, server: &str| {
        let mut request = Request::builder()
            .method("POST")
            .uri("/operations/capacity-session")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&WorkdirSessionOperationRequest {
                    operation_ref: None,
                    operation: WorkdirSessionOperation::FilesystemCapacity(
                        workdir::FilesystemCapacityRequest {
                            path: WorkdirPath::new("nested").unwrap(),
                        },
                    ),
                })
                .unwrap(),
            ))
            .unwrap();
        request.extensions_mut().insert(RuntimeAuthContext {
            server_id: server.into(),
            workspace_id: workspace.into(),
            permissions: vec!["workdirs:operate".into()],
            token_id: "fixture".into(),
            expires_at: u64::MAX,
        });
        request
    };
    for (workspace, server) in [("workspace-b", "server-a"), ("workspace-a", "server-b")] {
        assert_eq!(
            app.clone()
                .oneshot(request(workspace, server))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let response = app
        .clone()
        .oneshot(request("workspace-a", "server-a"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result: WorkdirSessionOperationResult = read_json(response).await;
    let WorkdirSessionOperationResult::FilesystemCapacity(result) = result else {
        panic!("wrong capacity result")
    };
    assert_eq!(result.path.as_str(), "nested");
    let mut close = Request::builder()
        .method("DELETE")
        .uri("/sessions/capacity-session")
        .body(Body::empty())
        .unwrap();
    close.extensions_mut().insert(RuntimeAuthContext {
        server_id: "server-a".into(),
        workspace_id: "workspace-a".into(),
        permissions: vec!["workdirs:operate".into()],
        token_id: "fixture".into(),
        expires_at: u64::MAX,
    });
    assert_eq!(
        app.clone().oneshot(close).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        app.oneshot(request("workspace-a", "server-a"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}
