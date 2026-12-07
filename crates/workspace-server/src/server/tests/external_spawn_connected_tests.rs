//! Signed Worker create -> Backend reservation -> real Runtime/materializer/Controller
//! -> signed Workdir proxy -> external local session. Only model output and the
//! provider socket transport are substituted; roots, SQLite and authorization are real.
//! Run with the normal Server library `external_spawn_connected` filter.
use super::*;

struct ExternalShare {
    id: String,
    root: tempfile::TempDir,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ExternalShare {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ExternalShare {
    fn new(api: &WorkspaceApi, id: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("README.md"), "external clean\n").unwrap();
        let now = Utc::now().to_rfc3339();
        let grant = ExternalWorkdirGrantRecord {
            grant_id: format!("grant-{id}"),
            workspace_id: TEST_WORKSPACE_ID.into(),
            workdir_id: id.into(),
            provider_instance_id: format!("provider-{id}"),
            session_credential_digest: Some(crate::auth::token_hash(&"a".repeat(64))),
            reconnect_deadline_at: Some((Utc::now() + Duration::minutes(5)).to_rfc3339()),
            display_name: id.into(),
            permissions: "read_only".into(),
            created_by: test_browser_request_actor().account_id,
            created_at: now.clone(),
            expires_at: None,
            generation: 1,
            status: "pending".into(),
            updated_at: now.clone(),
        };
        api.store
            .create_external_workdir_grant(
                &grant,
                &WorkdirRegistryRecord {
                    workspace_id: TEST_WORKSPACE_ID.into(),
                    workdir_id: id.into(),
                    display_name: Some(id.into()),
                    source: WorkdirRegistrySource::ExternalGrant {
                        grant_id: grant.grant_id.clone(),
                    },
                    creation_selector: None,
                    creation_ref: None,
                    creation_tree: None,
                    current_selector: None,
                    current_ref: None,
                    current_tree: None,
                    observed_at_epoch_seconds: None,
                    materialization_status: "pending".into(),
                    cleanliness: "unknown".into(),
                    created_at: now.clone(),
                    updated_at: now.clone(),
                },
            )
            .unwrap();
        assert!(
            api.store
                .activate_external_workdir_grant(
                    TEST_WORKSPACE_ID,
                    &grant.grant_id,
                    &grant.provider_instance_id,
                    1,
                    &now
                )
                .unwrap()
        );
        let capabilities = workdir::WorkdirSessionCapabilities::READ_ONLY;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
        api.external_workdir_providers
            .lock()
            .unwrap()
            .connected(Arc::new(ExternalProviderConnection {
                grant_id: grant.grant_id,
                workdir_id: id.into(),
                provider_instance_id: grant.provider_instance_id,
                generation: 1,
                expires_at: None,
                capabilities,
                access_fenced: std::sync::atomic::AtomicBool::new(false),
                admission: Arc::new(tokio::sync::Semaphore::new(16)),
                shutdown_confirmed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                sender,
            }));
        let session: WorkdirSessionHandle = Arc::new(
            workdir::LocalWorkdirSession::external_with_capabilities_pinned(
                workdir::Workdir::new(id),
                workdir::ExternalWorkdirRoot::pin(root.path()).unwrap(),
                workdir::BoundedReadLimits::EXTERNAL_DEFAULT,
                capabilities,
            )
            .unwrap(),
        );
        let task = tokio::spawn(async move {
            while let Some(command) = receiver.recv().await {
                match command {
                    ExternalProviderCommand::Operation {
                        operation,
                        response,
                        ..
                    } => {
                        let result = execute_workdir_session_operation(&session, operation)
                            .await
                            .map_err(workdir_operation_transport_error);
                        let _ = response.send(result);
                    }
                    ExternalProviderCommand::Cancel { .. } => {}
                    ExternalProviderCommand::Revoke { .. } => break,
                }
            }
        });
        Self {
            id: id.into(),
            root,
            task,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn external_spawn_initial_turn_reads_provider_and_replay_keeps_one_worker() {
    tokio::time::timeout(
        std::time::Duration::from_secs(120),
        assert_external_spawn(false),
    )
    .await
    .expect("finite connected external startup and retirement test");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn mixed_external_and_repository_spawn_preserves_provider_capabilities() {
    assert_external_spawn(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn spawn_materialization_uses_prebound_identity_and_compensation_closes_sources() {
    let (completed, _completion) = tokio::sync::mpsc::channel(4);
    let callback_api = Arc::new(Mutex::new(None::<WorkspaceApi>));
    let callback_source = callback_api.clone();
    let before_create = Arc::new(Mutex::new(Vec::new()));
    let captured = before_create.clone();
    let harness = ConnectedWorkerHarness::start_prepared_layers(
        ConnectedAuthorizationModel { completed },
        None,
        |router| router,
        |_| {},
        move |router| {
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let api = callback_source.clone();
                    let captured = captured.clone();
                    async move {
                        if request.method() != "POST" || request.uri().path() != "/v1/workers" {
                            return next.run(request).await;
                        }
                        let (parts, body) = request.into_parts();
                        let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
                        let create: runtime_api::CreateWorkerRequest =
                            serde_json::from_slice(&bytes).unwrap();
                        let api = api.lock().unwrap().clone().unwrap();
                        let worker =
                            RuntimeWorkerRef::new(CONNECTED_RUNTIME, create.worker_id.to_string());
                        assert!(
                            api.store
                                .get_worker_registry(TEST_WORKSPACE_ID, &worker)
                                .unwrap()
                                .is_some()
                        );
                        let links = api
                            .store
                            .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
                            .unwrap();
                        assert_eq!(
                            links.len(),
                            1,
                            "binding must exist before Runtime materialization"
                        );
                        assert_eq!(
                            Some(&links[0].workdir_id),
                            create.workdir_attachment_requests[0]
                                .working_directory
                                .backend_workdir_id
                                .as_ref()
                        );
                        *captured.lock().unwrap() = links;
                        next.run(Request::from_parts(parts, Body::from(bytes)))
                            .await
                    }
                },
            ))
        },
    )
    .await;
    *callback_api.lock().unwrap() = Some(harness.api.clone());
    let (status, created) = harness
        .human(
            reqwest::Method::POST,
            &format!("/api/w/{TEST_WORKSPACE_ID}/runtimes/{CONNECTED_RUNTIME}/workers"),
            json!({
                "control_operation_id": "new-workdir-startup",
                "intent": {"kind": "workspace_coding"},
                "acceptance": {"kind": "run_accepted", "expected_segments": 0},
                "profile": {"kind": "builtin", "value": "coder"},
                "workdir_attachment_requests": [{
                    "alias": "workdir",
                    "working_directory": {"repository_key": "test-repository", "selector": "HEAD"}
                }],
                "authorization": {"kind": "assignment"}
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["state"], "accepted", "{created}");
    let worker = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        created["worker"]["worker_id"].as_str().unwrap(),
    );
    let links = harness
        .api
        .store
        .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
        .unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].alias, "workdir");
    assert!(!links[0].connection_id.is_empty());
    assert_eq!(
        links,
        *before_create.lock().unwrap(),
        "creation must not replace the startup connection"
    );
    let (status, opened) = connected_worker_request(
        &harness.backend_url,
        &harness.identity,
        &worker,
        "POST",
        &format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-session/open"),
        &json!({"target_workdir": "workdir", "expected_connection_id": links[0].connection_id}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    assert!(
        !harness
            .api
            .workdir_sessions
            .lock()
            .unwrap()
            .observe_worker(&worker)
            .is_empty(),
        "canonical provider open must retain a source for compensation"
    );
    let summary = harness.api.runtime.worker(&worker).unwrap();
    assert_eq!(
        harness
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .unwrap()
            .display_name,
        summary.label,
        "Runtime's default name must replace the provisional identity"
    );
    let cleanup_api = harness.api.clone();
    let workdir_id = links[0].workdir_id.clone();
    let (diagnostics, outcome) =
        run_host_workflow(harness.api.host_executors.host().unwrap(), async move {
            Ok::<_, Error>(compensate_failed_worker_spawn_observed(
                &cleanup_api,
                &summary,
                &WorkerSpawnCompensationContext {
                    spawned_workdir_ids: &[workdir_id],
                },
            ))
        })
        .await
        .unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(
        outcome,
        runtime_api::startup::CompensationOutcome::Completed
    );
    assert!(
        harness
            .api
            .workdir_sessions
            .lock()
            .unwrap()
            .observe_worker(&worker)
            .is_empty()
    );
    assert!(
        harness
            .api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .is_none()
    );
    assert!(
        harness
            .api
            .store
            .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .is_empty()
    );
}

async fn assert_external_spawn(mixed: bool) {
    use worker_runtime::working_directory::WorkingDirectoryMaterializer;
    let (completed, mut completion) = tokio::sync::mpsc::channel(4);
    let boundaries = Arc::new(Mutex::new(Vec::new()));
    let captured = boundaries.clone();
    let runtime_mutations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let captured_runtime = runtime_mutations.clone();
    let harness = ConnectedWorkerHarness::start_prepared_layers(
        ConnectedAuthorizationModel { completed },
        None,
        move |router| {
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let captured = captured.clone();
                    async move {
                        let boundary = if request.uri().path().ends_with("/workdir-attachments") {
                            Some("attachment_inventory")
                        } else if request.uri().path().ends_with("/workdir-session/open") {
                            Some("provider_open")
                        } else {
                            None
                        };
                        let response = next.run(request).await;
                        if let Some(boundary) = boundary {
                            let (parts, body) = response.into_parts();
                            let bytes = to_bytes(body, 2 * 1024 * 1024).await.unwrap();
                            let count = (boundary == "attachment_inventory")
                                .then(|| {
                                    serde_json::from_slice::<Value>(&bytes).unwrap()["items"]
                                        .as_array()
                                        .map(Vec::len)
                                })
                                .flatten();
                            captured
                                .lock()
                                .unwrap()
                                .push((boundary, parts.status.as_u16(), count));
                            return Response::from_parts(parts, Body::from(bytes));
                        }
                        response
                    }
                },
            ))
        },
        |_| {},
        move |router| {
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let captured = captured_runtime.clone();
                    async move {
                        if request.method() != "GET"
                            && request.uri().path().starts_with("/v1/workers")
                        {
                            captured.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                        next.run(request).await
                    }
                },
            ))
        },
    )
    .await;
    let share = ExternalShare::new(&harness.api, "shared-code");
    let reference = mixed.then(|| ExternalShare::new(&harness.api, "shared-reference"));
    assert!(
        harness
            .materializer
            .bind_working_directory(&share.id, None)
            .is_err()
    );
    let mut attachments = vec![json!({"alias":"workdir","working_directory_id":share.id})];
    if let Some(reference) = &reference {
        let (status, repository) = harness.human(reqwest::Method::POST,
            &format!("/api/w/{TEST_WORKSPACE_ID}/working-directories"),
            json!({"runtime_id":CONNECTED_RUNTIME,"repository_key":"test-repository","selector":"HEAD","operation_id":"mixed-checkout"})
        ).await;
        assert_eq!(status, StatusCode::CREATED, "{repository}");
        let checkout = repository["item"]["working_directory_id"].as_str().unwrap();
        attachments.push(json!({"alias":"reference","working_directory_id":reference.id}));
        attachments.push(json!({"alias":"checkout","working_directory_id":checkout}));
    }
    let request = json!({
        "runtime_id": CONNECTED_RUNTIME, "display_name": "External investigation", "profile": "builtin:coder",
        "control_operation_id": "external-create-once", "initial_submit": [{"kind":"text","content":"Read README.md, then attempt Write."}],
        "workdir_attachments": attachments, "feature_connections": [], "authorization":{"kind":"assignment"}
    });
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/workers");
    let reservations = || {
        harness
            .api
            .config_store
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT count(*) FROM worker_create_reservations WHERE workspace_id=?1",
                    [TEST_WORKSPACE_ID],
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .unwrap()
    };
    let before = reservations();
    let mut obsolete = request.clone();
    obsolete["feature_connections"] = json!({});
    let (status, _, bytes) = harness
        .human_raw(reqwest::Method::POST, &path, obsolete)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        String::from_utf8_lossy(&bytes)
            .contains("expected a bounded array of Feature initializations")
    );
    assert_eq!(reservations(), before);
    assert!(harness.runtime.list_workers().unwrap().is_empty());
    let (status, created) = harness
        .human(reqwest::Method::POST, &path, request.clone())
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{created}; runtime={:?}; boundaries={:?}; authorization_statuses={:?}",
        harness.runtime_errors.lock().unwrap(),
        boundaries.lock().unwrap(),
        harness
            .authorizations
            .lock()
            .unwrap()
            .iter()
            .map(|(input, status)| (input["operation"].clone(), *status))
            .collect::<Vec<_>>()
    );
    assert!(
        boundaries
            .lock()
            .unwrap()
            .iter()
            .any(
                |(boundary, status, count)| *boundary == "attachment_inventory"
                    && *status == 200
                    && count == &Some(attachments.len())
            ),
        "startup must resolve all reserved aliases before the create response"
    );
    assert!(
        boundaries
            .lock()
            .unwrap()
            .iter()
            .any(|(boundary, status, _)| *boundary == "provider_open" && *status == 200)
    );
    let worker = RuntimeWorkerRef::new(CONNECTED_RUNTIME, created["worker_id"].as_str().unwrap());
    let links = harness
        .api
        .store
        .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
        .unwrap();
    assert_eq!(links.len(), attachments.len());
    for link in &links {
        assert_eq!(
            link.capabilities,
            if link.alias == "checkout" {
                workdir::WorkdirSessionCapabilities::ALL
            } else {
                workdir::WorkdirSessionCapabilities::READ_ONLY
            }
        );
    }
    let results = tokio::time::timeout(std::time::Duration::from_secs(30), completion.recv())
        .await
        .unwrap()
        .unwrap();
    let read = results
        .iter()
        .find(|(id, _, _)| id == "connected-read")
        .unwrap();
    assert!(!read.1 && read.2.contains("external clean"), "{read:?}");
    let write = results
        .iter()
        .find(|(id, _, _)| id == "connected-write")
        .unwrap();
    assert!(write.1, "provider ceiling must deny Write: {write:?}");
    assert_eq!(
        fs::read_to_string(share.root.path().join("README.md")).unwrap(),
        "external clean\n"
    );
    let (status, replay) = harness
        .human(reqwest::Method::POST, &path, request.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["worker_id"], created["worker_id"]);
    assert_eq!(
        harness
            .api
            .store
            .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
            .unwrap(),
        links
    );
    assert!(
        completion.try_recv().is_err(),
        "replay must not dispatch another turn"
    );
    harness
        .api
        .runtime
        .stop_worker(
            &worker,
            WorkerLifecycleRequest {
                stop_intent: None,
                reason: None,
                ticket_assignment: None,
            },
        )
        .unwrap();

    // One representative startup proves that receipt history cannot become a
    // source again through either fresh create or signed dynamic Attach.
    if !mixed {
        let grant_id = format!("grant-{}", share.id);
        let grant_path = format!("/api/w/{TEST_WORKSPACE_ID}/external-workdir-grants/{grant_id}");
        let (status, retired) = harness
            .human(reqwest::Method::DELETE, &grant_path, Value::Null)
            .await;
        assert_eq!(status, StatusCode::OK, "cleanup: {retired}");
        assert_eq!(retired["status"], "revoked");
        assert_eq!(retired["cleanup_state"], "completed");
        let archived = harness.api.config_store.with_conn(|conn| {
            let live: i64 = conn.query_row(
                "SELECT count(*) FROM external_workdir_grants WHERE workspace_id=?1 AND grant_id=?2",
                rusqlite::params![TEST_WORKSPACE_ID, grant_id], |row| row.get(0),
            )?;
            assert_eq!(live, 0, "cleanup must physically retire the live grant");
            Ok(conn.query_row(
                "SELECT response_json FROM external_workdir_cleanup_receipts WHERE workspace_id=?1 AND grant_id=?2 AND workdir_id=?3",
                rusqlite::params![TEST_WORKSPACE_ID, grant_id, share.id], |row| row.get::<_, String>(0),
            )?)
        }).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&archived).unwrap(), retired);
        assert!(
            harness
                .api
                .store
                .get_workdir_registry(TEST_WORKSPACE_ID, &share.id)
                .unwrap()
                .is_none()
        );
        assert!(
            harness
                .api
                .store
                .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
                .unwrap()
                .is_empty()
        );
        assert!(
            harness
                .api
                .workdir_sessions
                .lock()
                .unwrap()
                .observe_worker(&worker)
                .is_empty()
        );
        assert!(
            harness
                .api
                .runtime
                .worker(&worker)
                .unwrap()
                .workdir_attachments
                .is_empty()
        );
        assert_eq!(
            fs::read_to_string(share.root.path().join("README.md")).unwrap(),
            "external clean\n"
        );

        let state = || {
            harness.api.config_store.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT
                    (SELECT count(*) FROM worker_registry WHERE workspace_id=?1),
                    (SELECT count(*) FROM worker_workdir_links WHERE workspace_id=?1),
                    (SELECT count(*) FROM worker_workdir_attachment_reservations WHERE workspace_id=?1)",
                [TEST_WORKSPACE_ID],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
            )?)
        }).unwrap()
        };
        let before_state = state();
        assert_eq!(
            before_state.2, 0,
            "cleanup must release attachment reservations"
        );
        let before_reservations = reservations();
        let before_runtime = runtime_mutations.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            before_runtime > 0,
            "observer must see the real startup/cleanup boundary"
        );
        let before_workers = harness.runtime.list_workers().unwrap().len();
        let mut fresh = request;
        fresh["control_operation_id"] = json!("external-create-retired-id");
        fresh["initial_submit"] = json!([]);
        let (status, denied) = harness.human(reqwest::Method::POST, &path, fresh).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "retired source cannot start a new Worker: {denied}"
        );
        assert_eq!(
            runtime_mutations.load(std::sync::atomic::Ordering::SeqCst),
            before_runtime,
            "fresh create must fail before Runtime execution"
        );
        assert_eq!(
            reservations(),
            before_reservations,
            "rejected create leaves no reservation"
        );
        assert_eq!(
            state(),
            before_state,
            "rejected create leaves no Worker or attachment"
        );
        assert_eq!(
            harness.runtime.list_workers().unwrap().len(),
            before_workers
        );

        let (status, denied) = connected_worker_request(
            &harness.backend_url,
            &harness.identity,
            &worker,
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-attachments"),
            &json!({"alias":"retired-source", "working_directory_id":share.id}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_GATEWAY,
            "retired source is absent from Attach registry: {denied}"
        );
        assert_eq!(
            runtime_mutations.load(std::sync::atomic::Ordering::SeqCst),
            before_runtime,
            "dynamic Attach must fail before Runtime execution"
        );
        assert_eq!(reservations(), before_reservations);
        assert_eq!(
            state(),
            before_state,
            "rejected Attach leaves no residual binding or reservation"
        );
        assert!(
            harness
                .api
                .workdir_sessions
                .lock()
                .unwrap()
                .observe_worker(&worker)
                .is_empty()
        );
        assert!(
            completion.try_recv().is_err(),
            "stale ID must not dispatch model input"
        );
        assert_eq!(
            fs::read_to_string(share.root.path().join("README.md")).unwrap(),
            "external clean\n"
        );
    }
}
