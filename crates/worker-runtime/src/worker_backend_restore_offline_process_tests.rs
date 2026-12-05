// Included inside restore_candidate. Ordinary isolated integration, not product
// E2E: real persisted Session/Profile/Runtime restore and routed local-provider
// read; the loopback Workspace substitutes transport, not domain authorization.
// Covers stopped/refused TCP, dropped transport, HTTP 401/403 and recovery, not a blackholed network.
// Requires the same isolated Yoi path/allocation preflight as Fixture::no_model;
// the parent test must retain its worker_allocation serial guard across the child.
#[cfg(all(feature = "fs-store", feature = "ws-server"))]
mod offline_process {
    use super::*;
    use crate::fs_store::{
        FsRuntimeStoreOptions, PersistedWorkerExecution, PersistedWorkerExecutionState,
        PersistedWorkerRecord,
    };
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::AtomicU16;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    const DEADLINE: Duration = Duration::from_secs(45);
    const PAYLOAD_ENV: &str = "YOI_OFFLINE_PROCESS_PAYLOAD";
    const MARKER: &[u8] = b"cold consumer read producer bytes\n";
    const CONNECTION: &str = "recovered-exact-connection";
    const PREFIX: &str = "OFFLINE_PROCESS ";
    const WORKSPACE: &str = "workspace-saved-subjektiv";

    #[derive(serde::Serialize, serde::Deserialize)]
    struct Payload {
        root: PathBuf,
        catalog: PathBuf,
        worker_ref: WorkerRef,
        session_id: String,
        segment_id: String,
        unavailable: u16,
    }

    // Also cancels a listener which is dropping TCP connections on assertion unwind.
    struct ServerTask(tokio::task::JoinHandle<()>);
    impl Drop for ServerTask {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    // libtest writes its own output. Scan a bounded stream for our framed lines;
    // --nocapture plus an explicit flush makes each acknowledgement observable.
    async fn expect_frame<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R, frame: &str) {
        let expected = format!("{PREFIX}{frame}");
        let mut seen = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(
                reader.read_line(&mut line).await.unwrap(),
                0,
                "child ended before {expected}; stdout={seen}"
            );
            if line.trim_end() == expected {
                return;
            }
            seen.push_str(&line);
        }
    }

    fn frame(value: &str) {
        println!("\n{PREFIX}{value}");
        std::io::stdout().flush().unwrap();
    }

    // stdio input is handled on one bounded reader thread, not a Tokio blocking
    // stdin task which could keep runtime shutdown alive. Every receive expires;
    // process exit releases the thread if the parent disappears.
    fn commands() -> std::sync::mpsc::Receiver<[u8; 3]> {
        let (send, recv) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin().lock();
            for _ in 0..3 {
                let mut command = [0; 3];
                if stdin.read_exact(&mut command).is_err() || send.send(command).is_err() {
                    return;
                }
            }
        });
        recv
    }

    // Only the parent invokes this helper. No Fixture or producer factory is
    // created here: a fresh process reconstructs everything from the shared disk.
    #[test]
    #[ignore = "subprocess helper; invoked by cold_consumer_recovers_on_first_use"]
    fn cold_consumer_helper() {
        require_restore_test_environment();
        let payload_path = std::env::var_os(PAYLOAD_ENV).expect("parent payload path");
        let mut bytes = Vec::new();
        fs::File::open(payload_path)
            .unwrap()
            .take(16 * 1024 + 1)
            .read_to_end(&mut bytes)
            .unwrap();
        assert!(bytes.len() <= 16 * 1024);
        let payload: Payload = serde_json::from_slice(&bytes).unwrap();
        let model = MockClient::new(Vec::new());
        let injected = model.clone();
        let factory = ProfileRuntimeWorkerFactory::new(&payload.root)
            .with_runtime_store_dir(&payload.root)
            .with_runtime_id("candidate-runtime")
            .with_spawn_model_client_factory(move || Box::new(injected.clone()));
        let backend = Arc::new(WorkerRuntimeExecutionBackend::new(factory).unwrap());
        let consumer = EmbeddedRuntime::with_fs_store_and_execution_backend(
            FsRuntimeStoreOptions {
                root: payload.catalog,
                runtime_id: "candidate-runtime".into(),
                display_name: None,
            },
            backend.clone(),
        )
        .unwrap();
        let handle = backend
            .workers
            .lock()
            .unwrap()
            .get(&payload.worker_ref)
            .map(|execution| execution.handle.clone());
        let handle = handle.unwrap_or_else(|| {
            panic!(
                "cold startup did not restore Worker: {:?}",
                consumer.diagnostics()
            )
        });
        // Prove that this is the producer's durable Session, not a fresh Worker.
        let name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&payload.worker_ref);
        let aggregate = payload
            .root
            .join("workers")
            .join(payload.worker_ref.worker_id.to_string());
        let saved = WorkerAggregateStore::new(&aggregate, &name)
            .unwrap()
            .read_by_name(&name)
            .unwrap()
            .unwrap()
            .active
            .unwrap();
        assert_eq!(saved.session_id.to_string(), payload.session_id);
        assert_eq!(saved.segment_id.unwrap().to_string(), payload.segment_id);
        assert_eq!(
            handle.shared_state.segment_id.to_string(),
            payload.segment_id
        );
        let session = handle.shared_state.fs_view().unwrap().session().clone();
        assert_eq!(session.workdir().id().as_str(), "offline-process-workdir");
        let _ = session.environment();
        let commands = commands();
        frame("RESTORED"); // No actual filesystem operation before this fence.
        assert_eq!(commands.recv_timeout(DEADLINE).unwrap(), *b"NO\n");
        let failed_session = session.clone();
        let unavailable = payload.unavailable;
        backend
            .run_on_adapter_runtime(async move {
                let error = failed_session
                    .read(read_request())
                    .await
                    .expect_err("unavailable transport must not use archived authority");
                if unavailable == 401 || unavailable == 403 {
                    assert!(
                        matches!(
                            error.classification_source(),
                            workdir::WorkdirError::Denied(_)
                        ),
                        "HTTP denial must retain its classification: {error:?}"
                    );
                }
                Ok(())
            })
            .unwrap();
        frame("FAILED");
        assert_eq!(commands.recv_timeout(DEADLINE).unwrap(), *b"GO\n");
        let recovered_session = session.clone();
        backend
            .run_on_adapter_runtime(async move {
                let read = recovered_session.read(read_request()).await.unwrap();
                assert_eq!(read.bytes, MARKER);
                assert_eq!(read.path.as_str(), "README.md");
                Ok(())
            })
            .unwrap();
        frame("READ");
        assert_eq!(commands.recv_timeout(DEADLINE).unwrap(), *b"ID\n");
        backend
            .run_on_adapter_runtime(async move {
                let error = session
                    .read(read_request())
                    .await
                    .expect_err("same session must not silently bind a replacement connection");
                assert!(
                    matches!(
                        error.classification_source(),
                        workdir::WorkdirError::Conflict(_)
                    ),
                    "replacement must be refused as stale: {error:?}"
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(model.call_count.load(Ordering::SeqCst), 0);
        assert!(model.captured.lock().unwrap().is_empty());
        consumer
            .stop_worker_scoped(
                &crate::runtime::RuntimeWorkspaceScope::new(WORKSPACE, "server-main"),
                &payload.worker_ref,
                None,
            )
            .unwrap();
        frame("DONE");
    }

    fn read_request() -> workdir::ReadRequest {
        workdir::ReadRequest {
            path: workdir::WorkdirPath::new("README.md").unwrap(),
            offset: 0,
            limit: 10,
            max_bytes: 1024,
        }
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    fn cold_consumer_recovers_on_first_use() {
        // 1 has no listening Server, 0 drops accepted TCP before HTTP, and
        // 401/403 deny inventory. No unroutable Internet address or sleeps.
        for unavailable in [1u16, 0, 401, 403] {
            let mut fixture = Fixture::no_model();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                tokio::time::timeout(DEADLINE, async {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let address = listener.local_addr().unwrap();
                    fixture
                        .request
                        .request
                        .workspace_api
                        .as_mut()
                        .unwrap()
                        .base_url = format!("http://{address}");
                    let options = FsRuntimeStoreOptions {
                        root: fixture._root.path().join("offline-process-catalog"),
                        runtime_id: "candidate-runtime".into(),
                        display_name: None,
                    };
                    let producer = EmbeddedRuntime::with_fs_store(options.clone()).unwrap();
                    let create = fixture.request.request.clone();
                    let worker_ref = fixture.request.worker_ref.clone();
                    producer
                        .test_runtime_store()
                        .write_worker_record(&PersistedWorkerRecord {
                            cancel_results: Default::default(),
                            workdir_attachments_guard: Default::default(),
                            restore_guard: Default::default(),
                            worker_ref: worker_ref.clone(),
                            worker_id: worker_ref.worker_id,
                            profile: create.profile.clone(),
                            display_name: None,
                            profile_source: create.profile_source.reference(),
                            config_bundle: create.config_bundle.clone(),
                            created_at_ms: None,
                            status: crate::catalog::WorkerStatus::Idle,
                            last_finished_submission_request_id: None,
                            execution_state: PersistedWorkerExecutionState::Runnable(
                                PersistedWorkerExecution {
                                    request: create,
                                    binding: Some(
                                        crate::fs_store::PersistedWorkerExecutionBinding {},
                                    ),
                                },
                            ),
                            workspace_id: Some(WORKSPACE.into()),
                            workdir_attachments: Vec::new(),
                            logical_workdir_attachments: vec![LogicalWorkdirAttachment {
                                alias: WorkdirAttachmentAlias::new("checkout").unwrap(),
                                working_directory_id: "offline-process-workdir".into(),
                                capabilities: WorkdirSessionCapabilities::READ_ONLY,
                            }],
                        })
                        .unwrap();
                    drop(producer);
                    let producer = EmbeddedRuntime::with_fs_store(options.clone()).unwrap();
                    // Mandatory persisted owner registration; without this startup
                    // rejects before the Profile/attachment restoration under test.
                    producer
                        .list_workers_scoped(fixture.request.workspace_scope.as_ref().unwrap())
                        .unwrap();
                    drop(producer);
                    let payload_path = fixture._root.path().join("consumer.json");
                    fs::write(
                        &payload_path,
                        serde_json::to_vec(&Payload {
                            root: fixture._root.path().into(),
                            catalog: options.root,
                            worker_ref,
                            session_id: fixture.session_id.to_string(),
                            segment_id: fixture.segment_id.to_string(),
                            unavailable,
                        })
                        .unwrap(),
                    )
                    .unwrap();
                    let source_root = fixture._root.path().join("producer-payload");
                    fs::create_dir(&source_root).unwrap();
                    fs::write(source_root.join("README.md"), MARKER).unwrap();
                    let source: WorkdirSessionHandle =
                        Arc::new(LocalWorkdirSession::materialized_bound(
                            Workdir::new("offline-process-workdir"),
                            source_root.clone(),
                            source_root.clone(),
                            manifest::SharedScope::new(
                                manifest::Scope::writable(&source_root).unwrap(),
                            ),
                            WorkdirSessionCapabilities::READ_ONLY,
                        ));
                    let mode = Arc::new(AtomicU16::new(unavailable));
                    let requests = Arc::new(AtomicUsize::new(0));
                    let accepts = Arc::new(AtomicUsize::new(0));
                    let inventory = Arc::new(AtomicUsize::new(0));
                    let opened = Arc::new(AtomicUsize::new(0));
                    let operations = Arc::new(AtomicUsize::new(0));
                    let app = endpoint(
                        source,
                        mode.clone(),
                        requests.clone(),
                        inventory.clone(),
                        opened.clone(),
                        operations.clone(),
                    );
                    // A forwarding listener lets the same endpoint change from
                    // dropped TCP to HTTP without a close/rebind port race.
                    let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let http_address = http.local_addr().unwrap();
                    let _http = ServerTask(tokio::spawn(async move {
                        axum::serve(http, app).await.unwrap();
                    }));
                    let mut proxy = if unavailable == 1 {
                        drop(listener);
                        None
                    } else {
                        Some(start_proxy(
                            listener,
                            mode.clone(),
                            accepts.clone(),
                            http_address,
                        ))
                    };
                    let helper = format!("{}::cold_consumer_helper", module_path!())
                        .strip_prefix("worker_runtime::")
                        .unwrap()
                        .to_string();
                    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--ignored",
                            "--exact",
                            &helper,
                            "--nocapture",
                            "--test-threads=1",
                        ])
                        // Child-only environment: never mutate the parent process.
                        .env(PAYLOAD_ENV, &payload_path)
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::inherit())
                        .kill_on_drop(true)
                        .spawn()
                        .unwrap();
                    let mut input = child.stdin.take().unwrap();
                    let mut output =
                        tokio::io::BufReader::new(child.stdout.take().unwrap().take(16 * 1024));
                    expect_frame(&mut output, "RESTORED").await;
                    assert_eq!(
                        accepts.load(Ordering::SeqCst),
                        0,
                        "startup contacted Workspace"
                    );
                    assert_eq!(requests.load(Ordering::SeqCst), 0);
                    input.write_all(b"NO\n").await.unwrap();
                    expect_frame(&mut output, "FAILED").await;
                    if unavailable == 1 {
                        assert_eq!(accepts.load(Ordering::SeqCst), 0);
                        let listener = tokio::net::TcpListener::bind(address)
                            .await
                            .expect("recover the isolated stopped endpoint");
                        proxy = Some(start_proxy(
                            listener,
                            mode.clone(),
                            accepts.clone(),
                            http_address,
                        ));
                    } else {
                        assert!(accepts.load(Ordering::SeqCst) > 0);
                    }
                    if unavailable >= 400 {
                        assert!(requests.load(Ordering::SeqCst) > 0);
                    }
                    assert_eq!(opened.load(Ordering::SeqCst), 0);
                    assert_eq!(operations.load(Ordering::SeqCst), 0);
                    mode.store(200, Ordering::SeqCst);
                    input.write_all(b"GO\n").await.unwrap();
                    expect_frame(&mut output, "READ").await;
                    assert_eq!(inventory.load(Ordering::SeqCst), 1);
                    assert_eq!(opened.load(Ordering::SeqCst), 1);
                    assert_eq!(operations.load(Ordering::SeqCst), 1);
                    mode.store(409, Ordering::SeqCst); // simulate detach/reuse
                    input.write_all(b"ID\n").await.unwrap();
                    expect_frame(&mut output, "DONE").await;
                    drop(input);
                    // Drain bounded libtest output concurrently with wait so even
                    // harness diagnostics cannot deadlock a full stdout pipe.
                    let (status, tail) = tokio::join!(child.wait(), async {
                        let mut tail = String::new();
                        output.read_to_string(&mut tail).await.unwrap();
                        tail
                    });
                    assert!(status.unwrap().success(), "child failed: {tail}");
                    assert_eq!(
                        inventory.load(Ordering::SeqCst),
                        1,
                        "pinned source was re-resolved"
                    );
                    assert_eq!(opened.load(Ordering::SeqCst), 1);
                    assert_eq!(operations.load(Ordering::SeqCst), 2);
                    drop(proxy);
                })
                .await
                .expect("bounded offline producer/consumer process deadline");
            });
        }
    }

    fn start_proxy(
        listener: tokio::net::TcpListener,
        mode: Arc<AtomicU16>,
        accepts: Arc<AtomicUsize>,
        http_address: std::net::SocketAddr,
    ) -> ServerTask {
        ServerTask(tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut incoming, _) = accepted.unwrap();
                        accepts.fetch_add(1, Ordering::SeqCst);
                        if mode.load(Ordering::SeqCst) == 0 { continue; }
                        connections.spawn(async move {
                            let mut outgoing = tokio::net::TcpStream::connect(http_address).await.unwrap();
                            let _ = tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await;
                        });
                    }
                    Some(result) = connections.join_next() => { result.unwrap(); }
                }
            }
        }))
    }

    fn endpoint(
        source: WorkdirSessionHandle,
        mode: Arc<AtomicU16>,
        requests: Arc<AtomicUsize>,
        inventory: Arc<AtomicUsize>,
        opened: Arc<AtomicUsize>,
        operations: Arc<AtomicUsize>,
    ) -> axum::Router {
        axum::Router::new().fallback(move |request: axum::extract::Request| {
            let (source, mode, requests, inventory, opened, operations) = (
                source.clone(), mode.clone(), requests.clone(), inventory.clone(), opened.clone(), operations.clone(),
            );
            async move {
                use axum::response::IntoResponse;
                use workdir::http::{WorkdirTransportError, WorkdirTransportErrorCode};
                requests.fetch_add(1, Ordering::SeqCst);
                let mode = mode.load(Ordering::SeqCst);
                if mode == 401 || mode == 403 {
                    return (axum::http::StatusCode::from_u16(mode).unwrap(), axum::Json(
                        server_api::RepositoryApiError::new(mode, "Denied", "isolated transport denial", Vec::new()),
                    )).into_response();
                }
                let path = request.uri().path().to_owned();
                let base = format!("/api/w/{WORKSPACE}/workers/self");
                if path == format!("{base}/workdir-attachments") {
                    assert_eq!(request.method(), axum::http::Method::GET);
                    inventory.fetch_add(1, Ordering::SeqCst);
                    let current_connection = if mode == 409 { "replacement-connection" } else { CONNECTION };
                    return axum::Json(serde_json::json!({
                        "workspace_id": WORKSPACE, "items": [{
                            "alias":"checkout", "working_directory_id":"offline-process-workdir",
                            "connection_id":current_connection, "capabilities":WorkdirSessionCapabilities::READ_ONLY,
                        }], "next_offset":null, "digest":"isolated-inventory",
                    })).into_response();
                }
                assert_eq!(request.method(), axum::http::Method::POST);
                let bytes = axum::body::to_bytes(request.into_body(), 16 * 1024).await.unwrap();
                if path == format!("{base}/workdir-session/open") {
                    let input: workdir::workspace::WorkspaceWorkdirSessionOpenRequest = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(input.target_workdir, "checkout");
                    assert_eq!(input.expected_connection_id, CONNECTION);
                    opened.fetch_add(1, Ordering::SeqCst);
                    return axum::Json(source.environment()).into_response();
                }
                assert_eq!(path, format!("{base}/workdir-session/operations"));
                let input: workdir::workspace::WorkspaceWorkdirSessionOperationRequest = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(input.target_workdir, "checkout");
                assert_eq!(input.expected_connection_id, CONNECTION, "must retain the exact admitted connection");
                assert!(matches!(&input.operation, workdir::http::WorkdirSessionOperation::Read(_)));
                operations.fetch_add(1, Ordering::SeqCst);
                if mode == 409 {
                    let error = server_api::WorkdirOperationApiError::provider(WorkdirTransportError {
                        host_authorization: None,
                        operation_ref: None,
                        code: WorkdirTransportErrorCode::Conflict,
                        message: "isolated replacement connection".into(),
                        denial_reason: None,
                        failure_reason: None,
                    });
                    return (axum::http::StatusCode::CONFLICT, axum::Json(error)).into_response();
                }
                let result = workdir::http::dispatch_workdir_session_operation(
                    source.as_ref(), input.operation,
                ).await.unwrap();
                axum::Json(workdir::http::WorkdirSessionOperationResponse {
                    result,
                    audit_failures: Vec::new(),
                }).into_response()
            }
        })
    }
}
