//! Installed Tool → signed Runtime-owned client → real Backend validation → Tool result.
//! Only the downstream Runtime is the existing deterministic fixture; no create may reach it.
//! Both embedded and remote Worker callers use this generated HTTP Spawn transport. This
//! test covers that common path, not remote Runtime HTTP creation or an Engine/model stream.
use super::*;

fn reservation_counts(api: &WorkspaceApi) -> (i64, i64) {
    api.config_store.with_conn(|conn| {
        Ok((
            conn.query_row("SELECT COUNT(*) FROM worker_create_reservations WHERE workspace_id = ?1", [TEST_WORKSPACE_ID], |row| row.get(0))?,
            conn.query_row("SELECT COUNT(*) FROM worker_workdir_attachment_reservations WHERE workspace_id = ?1", [TEST_WORKSPACE_ID], |row| row.get(0))?,
        ))
    }).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_spawn_workdir_reaches_tool_as_pre_reservation_rejection() {
    let mut fixture = guarded_spawn_fixture().await;
    let identity =
        worker_runtime::auth::RuntimeIdentityMaterial::generate(&fixture.controller.runtime_id)
            .unwrap();
    configure_runtime_request_auth(&mut fixture.api, &identity, &fixture.controller.runtime_id);
    let before = reservation_counts(&fixture.api);
    let reservations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = reservations.clone();
    fixture.api.worker_launch_checkpoint = Some(Arc::new(move |checkpoint| {
        if matches!(checkpoint, WorkerLaunchCheckpoint::BeforeReservation) {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let _server = AuthorizationCallbackServer::start(listener, build_router(fixture.api.clone()));
    let client = Arc::new(
        worker_runtime::worker_source::RuntimeOwnedWorkspaceClient::new(
            TEST_WORKSPACE_ID,
            base_url,
            &fixture.controller.runtime_id,
            &fixture.controller.worker_id,
        )
        .with_runtime_request_source(&identity, "server-test"),
    );
    #[derive(Clone)]
    struct UnusedModel;
    #[async_trait::async_trait]
    impl agen::llm_client::LlmClient for UnusedModel {
        fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
            Box::new(self.clone())
        }
        async fn stream(
            &self,
            _: agen::llm_client::Request,
        ) -> std::result::Result<agen::llm_client::ResponseStream, agen::llm_client::ClientError>
        {
            panic!("Tool connection test must not call a model")
        }
    }
    let manifest = worker::WorkerManifest::from_toml("[worker]\nname='spawn-rejection-reader'\n[model]\nscheme='anthropic'\nmodel_id='unused'\n[engine]\n[scope]\nallow=[]\n[feature.subjektiv.profile]\nenabled=false").unwrap();
    let engine =
        agen::Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
            UnusedModel,
        );
    let mut host = worker::Worker::new(
        manifest,
        engine,
        session_store::FsStore::new(fixture._workspace.path().join("tool-consumer")).unwrap(),
        worker::WorkerWorkspaceContext::with_client(
            Some(worker::WorkspaceId::new(TEST_WORKSPACE_ID).unwrap()),
            client.clone(),
        ),
        worker::WorkerFilesystemAuthority::None,
        manifest::Scope::empty(),
    )
    .await
    .unwrap();
    let report = host.install_features(worker::feature::FeatureRegistryBuilder::new().with_module(
        worker::feature::builtin::manage_worker::manage_worker_feature(client, None, true),
    ));
    assert!(!report.has_errors());
    let tools = host.engine().tool_server_handle();
    tools.flush_pending();
    let (_, spawn) = tools.get_tool("WorkerSpawn").unwrap();
    let input = json!({
        "runtime_id": WorkdirlessFixtureRuntime::RUNTIME_ID,
        "profile": "builtin:coder", "operation_id": "missing-workdir-create",
        "authorization": fixture.child_authorization,
        "workdir_attachments": [{"alias":"main", "working_directory_id":"never-registered-workdir-canary"}]
    });
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        spawn.execute(
            &input.to_string(),
            agen::tool::ToolExecutionContext::direct(),
        ),
    )
    .await
    .expect("bounded Tool completion")
    .unwrap_err();
    let agen::tool::ToolError::ExecutionFailure(output) = error else {
        panic!("typed Tool failure required: {error:?}")
    };
    let result: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert_eq!(result["boundary"], "execution");
    assert_eq!(result["failure"]["domain"], "runtime_control");
    assert_eq!(result["failure"]["category"], "invalid_input");
    assert_eq!(result["failure"]["reason"], "spawn_workdir_missing");
    assert_eq!(result["result"]["status"], 400);
    assert!(
        output
            .summary
            .contains("before Worker/attachment reservation")
    );
    assert!(!format!("{output:?}").contains("never-registered-workdir-canary"));
    assert_eq!(reservations.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        reservation_counts(&fixture.api),
        before,
        "all states, not only pending reservations"
    );
    assert!(fixture.runtime.spawn_requests().is_empty());
    assert_guarded_spawn_rolled_back(&fixture);
}
