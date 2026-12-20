#[cfg(all(feature = "fs-store", feature = "ws-server"))]
mod sub_worker_runtime_recovery_tests {
    //! Runtime create/stop -> real FsRuntimeStore reopen/migration admission ->
    //! Profile factory restore -> SubWorker Feature recovery and public Snapshot
    //! / WorkerList / WorkerSendInput. Model transport, cached builtin Prompt
    //! projection, and the Backend authorization/Workdir HTTP routing are fixtures.
    //! The HTTP bridge dispatches into the fixture-owned real readonly provider;
    //! it does not claim to test Backend grant admission. Registry, metadata,
    //! aggregate snapshot, child Sessions, scope delegation, Controller and Read
    //! Tool remain production-owned. Run in the isolated worker_allocation
    //! environment, with fs-store and ws-server. This is a same-process owner
    //! restart, not an OS-crash E2E.
    use super::*;
    use serde_json::{Value, json};

    const RUNTIME_ID: &str = "child-material-recovery";
    const WORKSPACE: &str = "child-recovery-workspace";
    fn scope() -> crate::runtime::RuntimeWorkspaceScope {
        crate::runtime::RuntimeWorkspaceScope::new(WORKSPACE, "child-recovery-server")
    }
    type Backend = WorkerRuntimeExecutionBackend<ProfileRuntimeWorkerFactory>;

    struct Action {
        trigger: String,
        id: String,
        tool: String,
        input: Value,
    }

    #[derive(Clone, Default)]
    struct Model {
        action: Arc<Mutex<Option<Action>>>,
        requests: Arc<Mutex<Vec<Request>>>,
        child_calls: Arc<AtomicUsize>,
        child_reads: Arc<AtomicUsize>,
    }

    impl Model {
        fn arm(&self, submission: &str, id: &str, tool: &str, input: Value) -> String {
            let trigger = format!("parent-action-{submission}");
            assert!(
                self.action
                    .lock()
                    .unwrap()
                    .replace(Action {
                        trigger: trigger.clone(),
                        id: id.into(),
                        tool: tool.into(),
                        input,
                    })
                    .is_none()
            );
            trigger
        }

        fn result(&self, id: &str) -> Option<(bool, Option<String>)> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find_map(|request| {
                    request.items.iter().rev().find_map(|item| match item {
                        agen::Item::ToolResult {
                            call_id,
                            is_error,
                            content,
                            ..
                        } if call_id == id => Some((*is_error, content.clone())),
                        _ => None,
                    })
                })
        }
    }

    #[async_trait]
    impl LlmClient for Model {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }

        async fn stream(
            &self,
            request: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            let users = request
                .items
                .iter()
                .filter(|item| {
                    matches!(
                        item,
                        agen::Item::Message {
                            role: agen::llm_client::types::Role::User,
                            ..
                        }
                    )
                })
                .map(|item| serde_json::to_string(item).unwrap())
                .collect::<Vec<_>>();
            let child = users
                .first()
                .is_some_and(|text| text.contains("child-initial-"));
            let events = if child {
                self.child_calls.fetch_add(1, Ordering::SeqCst);
                let continued = users.iter().any(|text| text.contains("child-continue-"));
                let read_done = request.items.iter().any(|item| {
                    matches!(item,
                        agen::Item::ToolResult { call_id, .. } if call_id == "child-read-once"
                    )
                });
                if read_done {
                    assert!(request.items.iter().any(|item| matches!(item,
                        agen::Item::ToolResult { call_id, is_error: false, .. } if call_id == "child-read-once"
                    )), "the real child Read must succeed before testing retained history: {:?}", request.items);
                }
                if !continued && !read_done {
                    self.child_reads.fetch_add(1, Ordering::SeqCst);
                    tool_events("child-read-once", "Read", json!({"file_path":"README.md"}))
                } else {
                    simple_text_events()
                }
            } else {
                let mut pending = self.action.lock().unwrap();
                if pending
                    .as_ref()
                    .is_some_and(|action| users.iter().any(|text| text.contains(&action.trigger)))
                {
                    let action = pending.take().unwrap();
                    tool_events(&action.id, &action.tool, action.input)
                } else {
                    simple_text_events()
                }
            };
            self.requests.lock().unwrap().push(request);
            Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
        }
    }

    fn tool_events(id: &str, tool: &str, input: Value) -> Vec<LlmEvent> {
        vec![
            LlmEvent::tool_use_start(0, id, tool),
            LlmEvent::tool_input_delta(0, input.to_string()),
            LlmEvent::tool_use_stop(0),
            LlmEvent::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ]
    }

    struct AuthorizationHost {
        url: String,
        session: Arc<Mutex<Option<WorkdirSessionHandle>>>,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl AuthorizationHost {
        fn new() -> Self {
            let session = Arc::new(Mutex::new(None::<WorkdirSessionHandle>));
            let served_session = session.clone();
            let (ready, address) = std::sync::mpsc::channel();
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let thread = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    ready.send(format!("http://{}", listener.local_addr().unwrap())).unwrap();
                    let app = axum::Router::new().route("/api/w/child-recovery-workspace/authorization/check", axum::routing::post(|axum::Json(input): axum::Json<server_api::authorization::OperationAuthorizationRequest>| async move {
                        use server_api::authorization::{PermissionResource, OperationAuthorizationResponse};
                        let allowed = input.operation == "filesystem.read" && input.validate().is_ok() && matches!(&input.resource, PermissionResource::Workdir { path, .. } if path == "README.md" || path == ".");
                        eprintln!("fixture authorization: allowed={allowed}; operation={}; resource={:?}", input.operation, input.resource);
                        if allowed {
                            (axum::http::StatusCode::OK, axum::Json(OperationAuthorizationResponse { scope: Some(input.resource) }))
                        } else {
                            (axum::http::StatusCode::FORBIDDEN, axum::Json(OperationAuthorizationResponse { scope: None }))
                        }
                    }));
                    let inventory_session = served_session.clone();
                    let app = app.route("/api/w/child-recovery-workspace/workers/self/workdir-attachments", axum::routing::get(move || {
                        let session = inventory_session.lock().unwrap().clone().expect("restore fixture owns its provider");
                        async move { axum::Json(server_api::CurrentWorkerWorkdirAttachmentListResponse {
                            workspace_id: WORKSPACE.into(),
                            items: vec![server_api::CurrentWorkerWorkdirAttachmentItem {
                                alias: "checkout".into(), working_directory_id: session.workdir().id().to_string(),
                                capabilities: WorkdirSessionCapabilities::READ_ONLY,
                                connection_id: "fixture-restore-connection".into(),
                            }], next_offset: None, digest: "fixture-inventory".into(),
                        }) }
                    }));
                    let open_session = served_session.clone();
                    let app = app.route("/api/w/child-recovery-workspace/workers/self/workdir-session/open", axum::routing::post(move |axum::Json(input): axum::Json<workdir::workspace::WorkspaceWorkdirSessionOpenRequest>| {
                        let session = open_session.lock().unwrap().clone().expect("restore fixture owns its provider");
                        async move {
                            assert_eq!(input.target_workdir, "checkout");
                            assert_eq!(input.expected_connection_id, "fixture-restore-connection");
                            let environment = session.environment();
                            assert_eq!(session.capabilities(), WorkdirSessionCapabilities::READ_ONLY);
                            assert_eq!(environment.capabilities, session.capabilities());
                            axum::Json(environment)
                        }
                    }));
                    let app = app.route("/api/w/child-recovery-workspace/workers/self/workdir-session/operations", axum::routing::post(move |axum::Json(input): axum::Json<workdir::workspace::WorkspaceWorkdirSessionOperationRequest>| {
                        let session = served_session.lock().unwrap().clone().expect("ordinary create attached the fixture Workdir");
                        async move {
                            assert_eq!(input.target_workdir, "checkout");
                            assert_eq!(input.expected_connection_id, "fixture-restore-connection");
                            use workdir::http::WorkdirSessionOperation as Op;
                            assert!(matches!(&input.operation, Op::AuthorizeScope(_) | Op::ScopeRulesOverlap(_) | Op::Read(_)), "unexpected fixture provider operation: {:?}", input.operation);
                            eprintln!("fixture provider operation: {:?}", input.operation);
                            axum::Json(workdir::http::dispatch_workdir_session_operation(session.as_ref(), input.operation).await.unwrap())
                        }
                    }));
                    axum::serve(listener, app).with_graceful_shutdown(async { let _ = stopped.await; }).await.unwrap();
                });
            });
            Self {
                session,
                url: address.recv().unwrap(),
                stop: Some(stop),
                thread: Some(thread),
            }
        }
    }
    impl Drop for AuthorizationHost {
        fn drop(&mut self) {
            let _ = self.stop.take().unwrap().send(());
            self.thread.take().unwrap().join().unwrap();
        }
    }

    struct Fixture {
        authorization: AuthorizationHost,
        identity: RuntimeIdentityMaterial,
        root: tempfile::TempDir,
        _repository: tempfile::TempDir,
        model: Model,
        worker: WorkerRef,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let files = persisted_files(&self.runtime_root());
                eprintln!(
                    "failed fixture worker={:?}; files={:?}",
                    self.worker,
                    files
                        .iter()
                        .map(|(path, bytes)| (path, bytes.len()))
                        .collect::<Vec<_>>()
                );
                eprintln!(
                    "failed fixture registry={:?}",
                    fs::read_to_string(
                        self.aggregate()
                            .join("external/builtin.sub-worker/registry.json")
                    )
                );
            }
        }
    }

    impl Fixture {
        fn runtime_root(&self) -> PathBuf {
            self.root.path().join("runtime")
        }
        fn aggregate(&self) -> PathBuf {
            self.runtime_root()
                .join("workers")
                .join(self.worker.worker_id.to_string())
        }
        fn children(&self) -> PathBuf {
            self.aggregate()
                .join("external/builtin.sub-worker/children")
        }
        fn open(&self) -> (EmbeddedRuntime, Arc<Backend>) {
            let model = self.model.clone();
            let factory =
                ProfileRuntimeWorkerFactory::new(self.root.path().join("no-current-profile"))
                    .with_runtime_store_dir(self.runtime_root())
                    .with_runtime_id(RUNTIME_ID)
                    .with_workspace_request_client(
                        RuntimeWorkspaceRequestClient::new(
                            WORKSPACE,
                            &self.authorization.url,
                            RUNTIME_ID,
                        )
                        .with_runtime_request_source(&self.identity, "child-recovery-server"),
                    )
                    .with_spawn_model_client_factory(move || Box::new(model.clone()));
            // Supply the ordinary cached Prompt projection; model transport is
            // scripted; the fixture below supplies only read authorization and Workdir transport.
            let catalog = worker::PromptCatalog::builtins_only()
                .unwrap()
                .projection()
                .clone();
            factory
                .observe_workspace_prompt_projection(
                    worker::WorkspacePromptProjection::new(
                        WORKSPACE,
                        "child-recovery-fixture",
                        catalog.catalog_digest.clone(),
                        catalog,
                    )
                    .unwrap(),
                )
                .unwrap();
            let backend = Arc::new(
                WorkerRuntimeExecutionBackend::new(factory)
                    .unwrap()
                    .with_working_directory_materializer(RuntimeGitMaterializer::new(
                        self.root.path().join("workdirs"),
                    )),
            );
            let runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
                crate::FsRuntimeStoreOptions::new(self.runtime_root()).with_runtime_id(RUNTIME_ID),
                backend.clone(),
            )
            .unwrap_or_else(|error| {
                panic!("real Runtime store must admit child-local damage: {error:?}")
            });
            (runtime, backend)
        }

        fn new() -> (
            Self,
            protocol::InternalWorkerSnapshot,
            protocol::InternalWorkerSnapshot,
        ) {
            require_restore_test_environment();
            let repository = create_clean_repo();
            let authorization = AuthorizationHost::new();
            let mut request = create_request("persistent parent");
            request.config_bundle = None;
            request.workspace_api = Some(WorkspaceApiRef {
                workspace_id: WORKSPACE.into(),
                base_url: authorization.url.clone(),
            });
            request.memory_settings = None;
            request.profile_source = ProfileSourceArchiveSource::Embedded {
                archive: crate::profile_archive::ProfileSourceArchive::build_evaluated_profile(
                    "profile-source-archive:child-recovery".into(), "builtin:companion".into(),
                    json!({"slug":"child-recovery", "description":"Runtime child recovery fixture", "scope":"workspace_read", "delegation_scope":"workspace_read",
                        "model":{"scheme":"anthropic", "model_id":"scripted", "auth":{"kind":"none"}},
                        "engine":{"max_tokens":100},
                        "feature":{"sub_worker":{"enabled":true}, "worker":{"enabled":false},
                            "subjektiv":{"enabled":false}}}),
                ).unwrap(),
            };
            request.workdir_attachment_requests = vec![WorkingDirectoryAttachmentRequest {
                alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                working_directory: working_directory_request(repository.path()),
            }];
            let fixture = Self {
                authorization,
                identity: RuntimeIdentityMaterial::generate(RUNTIME_ID).unwrap(),
                root: tempfile::tempdir().unwrap(),
                _repository: repository,
                model: Model::default(),
                worker: WorkerRef::new(request.worker_id),
            };
            let (runtime, backend) = fixture.open();
            runtime.create_worker_scoped(&scope(), request).unwrap();
            // Restore intentionally uses the Workspace operation route, not a
            // stale local opener. Bridge only the fixture-owned real provider.
            let materializer = RuntimeGitMaterializer::new(fixture.root.path().join("workdirs"));
            let statuses = materializer.list_working_directories().unwrap();
            assert_eq!(statuses.len(), 1);
            let id = &statuses[0].summary.working_directory_id;
            let binding = materializer.bind_working_directory(id, None).unwrap();
            *fixture.authorization.session.lock().unwrap() = Some(runtime_local_workdir_session(
                id,
                binding.root(),
                binding.cwd(),
                runtime_attachment_scope(binding.root(), WorkdirSessionCapabilities::READ_ONLY)
                    .unwrap(),
                WorkdirSessionCapabilities::READ_ONLY,
                binding.command_host(),
                binding.command_environment(),
                binding.session_resources().unwrap(),
            ));
            for name in ["damaged", "healthy"] {
                fixture.call(
                    &runtime,
                    &backend,
                    &format!("spawn-{name}"),
                    "SubWorkerSpawn",
                    json!({
                        "name":name, "profile":"inherit", "task":format!("child-initial-{name}"),
                        "scope":[{"target_workdir":"checkout", "target":".", "permission":"read"}]
                    }),
                    false,
                );
            }
            let snapshot = wait_snapshot(&backend, &fixture.worker, |event| {
                matches!(event, protocol::Event::Snapshot { internal_workers, .. }
                    if internal_workers.len() == 2 && internal_workers.iter().all(child_idle))
            });
            let protocol::Event::Snapshot {
                internal_workers, ..
            } = snapshot
            else {
                unreachable!()
            };
            let damaged = internal_workers
                .iter()
                .find(|child| child.worker.name == "damaged")
                .unwrap()
                .clone();
            let healthy = internal_workers
                .iter()
                .find(|child| child.worker.name == "healthy")
                .unwrap()
                .clone();
            assert_eq!(fixture.model.child_calls.load(Ordering::SeqCst), 4);
            assert_eq!(fixture.model.child_reads.load(Ordering::SeqCst), 2);
            runtime
                .stop_worker_scoped(&scope(), &fixture.worker, None)
                .unwrap();
            drop(runtime);
            drop(backend);
            (fixture, damaged, healthy)
        }

        fn call(
            &self,
            runtime: &EmbeddedRuntime,
            backend: &Arc<Backend>,
            id: &str,
            tool: &str,
            input: Value,
            error: bool,
        ) -> Option<String> {
            let submission = protocol::new_submission_request_id();
            let trigger = self.model.arm(&submission, id, tool, input);
            let mut input = WorkerInput::user(trigger.clone());
            input.submission_request_id = Some(submission.clone());
            runtime
                .send_input_scoped(&scope(), &self.worker, input)
                .unwrap();
            let finished = wait_snapshot(backend, &self.worker, move |event| {
                matches!(event,
                    protocol::Event::Snapshot { state, .. }
                        if state.last_finished_submission_request_id.as_deref() == Some(submission.as_str())
                            && matches!(state.state, protocol::WorkerState::Idle)
                )
            });
            let protocol::Event::Snapshot { session, .. } = &finished else {
                unreachable!()
            };
            // Provider call IDs can be reused. Do not mistake an old committed
            // result for the result of this newly submitted test action.
            let current_input = session
                .entries
                .iter()
                .rposition(|entry| {
                    matches!(
                        &entry.data,
                        protocol::SessionSnapshotEntryData::UserInput { segments }
                            if segments.as_slice() == [protocol::Segment::text(trigger.as_str())]
                    )
                })
                .expect("finished submission must have its committed input");
            let (actual_error, content) = session.entries[current_input + 1..]
                .iter()
                .find_map(|entry| match &entry.data {
                    protocol::SessionSnapshotEntryData::ToolResult {
                        call_id,
                        is_error,
                        content,
                        ..
                    } if call_id == id => Some((*is_error, content.clone())),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    panic!(
                        "missing committed Tool result: {tool}/{id}; {finished:?}; requests={:?}",
                        self.model.requests.lock().unwrap()
                    )
                });
            assert_eq!(actual_error, error, "{tool}/{id}: {content:?}");
            content
        }

        fn assert_new_spawn_does_not_adopt_unused_reservation(
            &self,
            runtime: &EmbeddedRuntime,
            backend: &Arc<Backend>,
            provider_call_id: &str,
            input: Value,
            unused: &Value,
        ) -> String {
            let registry_path = self
                .aggregate()
                .join("external/builtin.sub-worker/registry.json");
            let read_registry =
                || -> Value { serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap() };
            let before = read_registry();
            let mut ids = self.child_ids();
            let unused_id = unused["id"].as_str().unwrap();
            let unused_root = self.children().join(unused_id);
            let scaffold = persisted_files(&unused_root);
            let calls = self.model.child_calls.load(Ordering::SeqCst);
            let reads = self.model.child_reads.load(Ordering::SeqCst);
            let name = input["name"].as_str().unwrap().to_owned();

            // The same provider ID and input in a new Submit are a different
            // logical operation. The unused ledger row is not a name lease.
            self.call(
                runtime,
                backend,
                provider_call_id,
                "SubWorkerSpawn",
                input,
                false,
            );
            let observed_name = name.clone();
            let observed_model = self.model.clone();
            let snapshot = wait_snapshot(backend, &self.worker, move |event| {
                matches!(event, protocol::Event::Snapshot { internal_workers, .. }
                    if internal_workers.len() == 3 && internal_workers.iter().all(child_idle)
                        && internal_workers.iter().any(|child| child.worker.name == observed_name)
                        && observed_model.child_calls.load(Ordering::SeqCst) == calls + 2)
            });
            let protocol::Event::Snapshot {
                internal_workers, ..
            } = snapshot
            else {
                unreachable!();
            };
            let child = internal_workers
                .iter()
                .find(|child| child.worker.name == name)
                .unwrap();
            let mut after = read_registry();
            let rows = after["rows"].as_array_mut().unwrap();
            let fresh = rows
                .iter()
                .position(|row| row["name"] == name && row["registered"] == true)
                .expect("the explicit spawn must publish a distinct row");
            let fresh = rows.remove(fresh);
            assert_eq!(after, before, "new operation must not change existing rows");
            assert_ne!(fresh["operation_id"], unused["operation_id"]);
            assert_ne!(fresh["initial_input_id"], unused["initial_input_id"]);
            assert_eq!(fresh["config"], unused["config"]);
            assert_eq!(fresh["creation_started"], true);
            let fresh_id = fresh["id"].as_str().unwrap();
            assert!(
                ids.insert(fresh_id.to_owned()),
                "new operation must allocate its own child"
            );
            assert_eq!(self.child_ids(), ids);
            let store =
                WorkerSessionStore::open_read_only(self.children().join(fresh_id).join("session"))
                    .unwrap();
            assert_eq!(
                store.session_id().unwrap().unwrap().to_string(),
                child.worker.session_id
            );
            assert_eq!(persisted_files(&unused_root), scaffold);
            assert!(!unused_root.join("session/session.json").exists());
            assert_eq!(self.model.child_calls.load(Ordering::SeqCst), calls + 2);
            assert_eq!(self.model.child_reads.load(Ordering::SeqCst), reads + 1);
            fresh_id.to_owned()
        }

        fn child_root(&self, session: &str) -> PathBuf {
            fs::read_dir(self.children())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    let store = WorkerSessionStore::open_read_only(path.join("session")).unwrap();
                    store.session_id().unwrap().unwrap().to_string() == session
                })
                .expect("ordinary spawn produced child Session directory")
        }

        fn child_ids(&self) -> BTreeSet<String> {
            fs::read_dir(self.children())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        }
    }

    fn child_idle(child: &protocol::InternalWorkerSnapshot) -> bool {
        child
            .state
            .as_ref()
            .is_some_and(|state| matches!(state.state, protocol::WorkerState::Idle))
    }

    #[track_caller]
    fn wait_snapshot(
        backend: &Arc<Backend>,
        worker: &WorkerRef,
        predicate: impl Fn(&protocol::Event) -> bool + Send + Sync + 'static,
    ) -> protocol::Event {
        let phase = std::panic::Location::caller().to_string();
        let handle = backend.workers.lock().unwrap()[worker].handle.clone();
        let after_failure = handle.clone();
        let mut events = handle.subscribe();
        backend
            .run_on_adapter_runtime(async move {
                // Leave time to collect facts before the adapter's outer 10s deadline.
                tokio::time::timeout(Duration::from_secs(8), async {
                    loop {
                        let snapshot = handle.snapshot_event();
                        if predicate(&snapshot) {
                            return snapshot;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .map_err(|_| {
                    let mut observed = Vec::new();
                    while let Ok(event) = events.try_recv() {
                        if observed.len() == 16 { observed.remove(0); }
                        observed.push(event);
                    }
                    format!("Snapshot predicate timeout at {phase}; latest={:?}; controller_events={observed:?}", handle.snapshot_event())
                })
            })
            .unwrap_or_else(|error| panic!("{error}; final snapshot={:?}", after_failure.snapshot_event()))
    }

    #[derive(Clone, Copy, Debug)]
    enum Damage {
        MissingMetadata,
        CorruptMetadata,
        MissingManifest,
        CorruptManifest,
        MissingLog,
        CorruptLog,
    }
    impl Damage {
        fn inject(self, root: &Path) -> PathBuf {
            let path = match self {
                Self::MissingMetadata | Self::CorruptMetadata => root.join("metadata.json"),
                Self::MissingManifest | Self::CorruptManifest => root.join("session/session.json"),
                Self::MissingLog | Self::CorruptLog => {
                    let logs = fs::read_dir(root.join("session/segments"))
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .filter(|path| {
                            path.extension()
                                .is_some_and(|extension| extension == "jsonl")
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        logs.len(),
                        1,
                        "fixture has one real committed child segment"
                    );
                    logs[0].clone()
                }
            };
            assert!(path.is_file());
            match self {
                Self::MissingMetadata | Self::MissingManifest | Self::MissingLog => {
                    fs::remove_file(&path).unwrap()
                }
                _ => fs::write(&path, b"corrupt saved child material\n").unwrap(),
            }
            path
        }
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    fn runtime_reopen_isolates_unreadable_spawned_child_and_preserves_parent_and_sibling() {
        for damage in [
            Damage::MissingMetadata,
            Damage::CorruptMetadata,
            Damage::MissingManifest,
            Damage::CorruptManifest,
            Damage::MissingLog,
            Damage::CorruptLog,
        ] {
            let (fixture, damaged, healthy) = Fixture::new();
            let healthy_root = fixture.child_root(&healthy.worker.session_id);
            let retained_before = session_store::read_retained_session_snapshot(
                &healthy_root,
                "healthy",
                1024 * 1024,
            )
            .unwrap();
            let damaged_root = fixture.child_root(&damaged.worker.session_id);
            let child_id = damaged_root
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let path = damage.inject(&damaged_root);
            let bytes = persisted_files(&damaged_root);
            let child_ids = fixture.child_ids();
            let parent_metadata = fs::read(fixture.aggregate().join("metadata.json")).unwrap();
            let saved_parent: Value = serde_json::from_slice(&parent_metadata).unwrap();
            let saved_aggregate = fs::read(fixture.aggregate().join("worker.json")).unwrap();
            let saved_aggregate: Value = serde_json::from_slice(&saved_aggregate).unwrap();
            assert_eq!(saved_aggregate["workspace_id"], WORKSPACE);
            assert_eq!(saved_parent["workspace_id"], WORKSPACE);
            assert!(saved_parent["active"]["session_id"].is_string());
            assert!(saved_aggregate["execution_state"]["execution"]["request"].is_object());
            for generation in 0..2 {
                // The regression is opening this Runtime, before factory restore:
                // current-schema sessions_require_migration must not reject it.
                let (runtime, backend) = fixture.open();
                assert_eq!(
                    fs::read(fixture.aggregate().join("metadata.json")).unwrap(),
                    parent_metadata
                );
                runtime
                    .restore_worker_scoped(
                        &scope(),
                        &fixture.worker,
                        runtime.test_restore_request(&fixture.worker),
                    )
                    .unwrap();
                let restored = wait_snapshot(&backend, &fixture.worker, |event| {
                    matches!(event,
                        protocol::Event::Snapshot { internal_workers, sub_worker_restore_diagnostics, state, .. }
                            if internal_workers.len() == 1 && internal_workers.iter().all(child_idle)
                                && sub_worker_restore_diagnostics.len() == 1 && matches!(state.state, protocol::WorkerState::Idle)
                    )
                });
                let protocol::Event::Snapshot {
                    internal_workers,
                    sub_worker_restore_diagnostics,
                    session,
                    ..
                } = restored
                else {
                    unreachable!()
                };
                let diagnostic = &sub_worker_restore_diagnostics[0];
                assert_eq!(diagnostic.child_id, child_id);
                assert_eq!(diagnostic.name, "damaged");
                assert!(
                    diagnostic
                        .error
                        .contains("execution and history are unavailable"),
                    "{damage:?}: {diagnostic:?}"
                );
                assert!(diagnostic.error.contains(
                    if matches!(damage, Damage::MissingMetadata | Damage::CorruptMetadata) {
                        "metadata"
                    } else {
                        "Session or history"
                    }
                ));
                let parent_after: Value = serde_json::from_slice(
                    &fs::read(fixture.aggregate().join("metadata.json")).unwrap(),
                )
                .unwrap();
                assert_eq!(
                    parent_after["active"]["session_id"],
                    saved_parent["active"]["session_id"]
                );
                assert!(!session.entries.is_empty(), "real parent history survived");
                let sibling = &internal_workers[0];
                assert_eq!(sibling.worker, healthy.worker);
                // The engine's auxiliary Invoke/Usage entries use mirror indices,
                // which are rebuilt on restore. Assert the full persisted history
                // (including auxiliaries) separately from public conversation IDs.
                let retained_after = session_store::read_retained_session_snapshot(
                    &healthy_root,
                    "healthy",
                    1024 * 1024,
                )
                .unwrap();
                assert_eq!(
                    retained_after.identity.session_id,
                    retained_before.identity.session_id
                );
                assert_eq!(
                    retained_after.identity.segment_id,
                    retained_before.identity.segment_id
                );
                assert!(
                    retained_after
                        .snapshot
                        .entries
                        .starts_with(&retained_before.snapshot.entries)
                );
                let conversation = |entry: &&protocol::SessionSnapshotEntry| {
                    matches!(
                        &entry.data,
                        protocol::SessionSnapshotEntryData::UserInput { .. }
                            | protocol::SessionSnapshotEntryData::Message { .. }
                            | protocol::SessionSnapshotEntryData::ToolCall { .. }
                            | protocol::SessionSnapshotEntryData::ToolResult { .. }
                    )
                };
                let expected = healthy
                    .session
                    .as_ref()
                    .unwrap()
                    .entries
                    .iter()
                    .filter(conversation)
                    .collect::<Vec<_>>();
                let actual = sibling
                    .session
                    .as_ref()
                    .unwrap()
                    .entries
                    .iter()
                    .filter(conversation)
                    .collect::<Vec<_>>();
                assert!(
                    actual.starts_with(&expected),
                    "public conversation identity/content/order changed"
                );
                assert_eq!(
                    fixture.model.child_calls.load(Ordering::SeqCst),
                    4 + generation
                );
                let listing = fixture
                    .call(
                        &runtime,
                        &backend,
                        &format!("list-{generation}"),
                        "WorkerList",
                        json!({}),
                        false,
                    )
                    .unwrap();
                let listing: Value = serde_json::from_str(&listing).unwrap();
                assert_eq!(
                    listing["sub_worker_restore_diagnostics"],
                    serde_json::to_value(&sub_worker_restore_diagnostics).unwrap()
                );
                assert!(
                    !listing["items"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|item| item["target"]["session_id"] == damaged.worker.session_id)
                );
                fixture.call(&runtime, &backend, &format!("deny-{generation}"), "WorkerSendInput", json!({
                    "target":{"kind":"sub_worker", "name":"damaged", "session_id":damaged.worker.session_id},
                    "content":"must not execute"
                }), true);
                fixture.call(&runtime, &backend, &format!("continue-{generation}"), "WorkerSendInput", json!({
                    "target":{"kind":"sub_worker", "name":"healthy", "session_id":healthy.worker.session_id},
                    "content":format!("child-continue-{generation}")
                }), false);
                let expected_calls = 5 + generation;
                let model = fixture.model.clone();
                wait_snapshot(&backend, &fixture.worker, move |event| {
                    matches!(event,
                        protocol::Event::Snapshot { internal_workers, .. }
                            if internal_workers.len() == 1 && internal_workers.iter().all(child_idle)
                                && model.child_calls.load(Ordering::SeqCst) == expected_calls
                    )
                });
                assert_eq!(
                    fixture.model.child_reads.load(Ordering::SeqCst),
                    2,
                    "committed child Tool is not requested again"
                );
                assert_eq!(
                    fixture.child_ids(),
                    child_ids,
                    "no replacement child or duplicate allocation"
                );
                assert_eq!(
                    persisted_files(&damaged_root),
                    bytes,
                    "{damage:?}: damaged child bytes must not be repaired or recreated"
                );
                runtime
                    .stop_worker_scoped(&scope(), &fixture.worker, None)
                    .unwrap();
                drop(runtime);
                drop(backend);
                assert_eq!(
                    persisted_files(&damaged_root),
                    bytes,
                    "{damage:?}: shutdown preserves damage"
                );
                assert_eq!(
                    fs::read(&path).ok(),
                    bytes
                        .get(path.strip_prefix(&damaged_root).unwrap())
                        .cloned()
                );
            }
        }
    }

    fn reservation(namespace: &Path, name: &str) -> Value {
        let registry: Value =
            serde_json::from_slice(&fs::read(namespace.join("registry.json")).unwrap()).unwrap();
        let rows = registry["rows"].as_array().unwrap();
        let matching = rows
            .iter()
            .filter(|row| row["name"] == name)
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "one genuine reservation for {name}");
        matching[0].clone()
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    fn unused_spawn_allocation_survives_real_runtime_reopen_without_reexecution() {
        let (fixture, first, healthy) = Fixture::new();
        let namespace = fixture.aggregate().join("external/builtin.sub-worker");
        let backup = fixture
            .root
            .path()
            .join("reserved-registry-before-publication.json");
        let (runtime, backend) = fixture.open();
        runtime
            .restore_worker_scoped(
                &scope(),
                &fixture.worker,
                runtime.test_restore_request(&fixture.worker),
            )
            .unwrap();
        wait_snapshot(&backend, &fixture.worker, |event| {
            matches!(event,
                protocol::Event::Snapshot { internal_workers, .. }
                    if internal_workers.len() == 2 && internal_workers.iter().all(child_idle)
            )
        });
        let captured = Arc::new(Mutex::new(None::<Value>));
        let observed = captured.clone();
        let fault_namespace = namespace.clone();
        let fault_backup = backup.clone();
        let handle = backend.workers.lock().unwrap()[&fixture.worker]
            .handle
            .clone();
        handle
            .before_sub_worker_creation_publication(move || {
                let row = reservation(&fault_namespace, "unused");
                assert_eq!(row["registered"], false);
                assert_eq!(row["creation_started"], false);
                let root = fault_namespace
                    .join("children")
                    .join(row["id"].as_str().unwrap());
                assert!(root.join("session/segments").is_dir());
                assert!(!root.join("metadata.json").exists());
                assert!(!root.join("session/session.json").exists());
                assert!(
                    persisted_files(&root).is_empty(),
                    "allocator has not published a child Session"
                );
                *observed.lock().unwrap() = Some(row);
                // Preserve the actual reserved registry bytes outside the Feature
                // namespace. The real publisher, not a fake registry, now fails.
                fs::rename(fault_namespace.join("registry.json"), &fault_backup).unwrap();
                fs::create_dir(fault_namespace.join("registry.json")).unwrap();
            })
            .unwrap();
        let input = json!({"name":"unused", "profile":"inherit", "task":"child-initial-unused",
            "scope":[{"target_workdir":"checkout", "target":".", "permission":"read"}]});
        fixture.call(
            &runtime,
            &backend,
            "spawn-unused",
            "SubWorkerSpawn",
            input.clone(),
            true,
        );
        let original = captured
            .lock()
            .unwrap()
            .take()
            .expect("real creation publication hook executed");
        assert_eq!(fixture.model.child_calls.load(Ordering::SeqCst), 4);
        fs::remove_dir(namespace.join("registry.json")).unwrap();
        fs::rename(&backup, namespace.join("registry.json")).unwrap();
        assert!(!backup.exists());
        assert_eq!(reservation(&namespace, "unused"), original);
        let root = namespace
            .join("children")
            .join(original["id"].as_str().unwrap());
        let ids = fixture.child_ids();
        assert_eq!(ids.len(), 3);
        let scaffold = persisted_files(&root);
        assert!(scaffold.is_empty());
        runtime
            .stop_worker_scoped(&scope(), &fixture.worker, None)
            .unwrap();
        drop(handle);
        drop(runtime);
        drop(backend);

        // This is the reported startup gate: metadata and Session are genuinely
        // absent because the owned allocator ran before fence publication failed.
        let (runtime, backend) = fixture.open();
        runtime
            .restore_worker_scoped(
                &scope(),
                &fixture.worker,
                runtime.test_restore_request(&fixture.worker),
            )
            .unwrap();
        let restored = wait_snapshot(&backend, &fixture.worker, |event| {
            matches!(event,
                protocol::Event::Snapshot { internal_workers, .. }
                    if internal_workers.len() == 2 && internal_workers.iter().all(child_idle)
            )
        });
        let protocol::Event::Snapshot {
            internal_workers, ..
        } = restored
        else {
            unreachable!()
        };
        for old in [&first, &healthy] {
            let current = internal_workers
                .iter()
                .find(|child| child.worker == old.worker)
                .unwrap();
            for entry in &old.session.as_ref().unwrap().entries {
                assert!(current.session.as_ref().unwrap().entries.contains(entry));
            }
        }
        assert_eq!(reservation(&namespace, "unused"), original);
        assert_eq!(fixture.child_ids(), ids);
        assert_eq!(persisted_files(&root), scaffold);
        assert!(root.join("session/segments").is_dir());
        assert_eq!(fixture.model.child_calls.load(Ordering::SeqCst), 4);
        fixture.call(
            &runtime,
            &backend,
            "unused-list",
            "WorkerList",
            json!({}),
            false,
        );
        assert_eq!(reservation(&namespace, "unused"), original);
        assert_eq!(fixture.child_ids(), ids);
        assert_eq!(persisted_files(&root), scaffold);
        assert_eq!(fixture.model.child_calls.load(Ordering::SeqCst), 4);
        fixture.call(&runtime, &backend, "unused-healthy-continue", "WorkerSendInput", json!({
            "target":{"kind":"sub_worker", "name":"healthy", "session_id":healthy.worker.session_id},
            "content":"child-continue-after-unused-allocation"
        }), false);
        let model = fixture.model.clone();
        wait_snapshot(&backend, &fixture.worker, move |event| {
            matches!(event,
                protocol::Event::Snapshot { internal_workers, .. }
                    if internal_workers.len() == 2 && internal_workers.iter().all(child_idle)
                        && model.child_calls.load(Ordering::SeqCst) == 5
            )
        });
        assert_eq!(fixture.model.child_reads.load(Ordering::SeqCst), 2);
        assert_eq!(reservation(&namespace, "unused"), original);
        let fresh_id = fixture.assert_new_spawn_does_not_adopt_unused_reservation(
            &runtime,
            &backend,
            "spawn-unused",
            input,
            &original,
        );
        runtime
            .stop_worker_scoped(&scope(), &fixture.worker, None)
            .unwrap();
        drop(runtime);
        drop(backend);
        let mut final_ids = fixture.child_ids();
        assert!(final_ids.remove(&fresh_id));
        assert_eq!(final_ids, ids);
        assert_eq!(persisted_files(&root), scaffold);
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    fn real_unpublished_registry_temp_survives_owner_reopen_then_feature_reconciles() {
        let (fixture, first, healthy) = Fixture::new();
        let namespace = fixture.aggregate().join("external/builtin.sub-worker");
        let registry = namespace.join("registry.json");
        let name = "interrupted-real-registry-temp";
        let (runtime, backend) = fixture.open();
        runtime
            .restore_worker_scoped(
                &scope(),
                &fixture.worker,
                runtime.test_restore_request(&fixture.worker),
            )
            .unwrap();
        let baseline = wait_snapshot(&backend, &fixture.worker, |event| {
            matches!(event,
                protocol::Event::Snapshot { internal_workers, .. }
                    if internal_workers.len() == 2 && internal_workers.iter().all(child_idle)
            )
        });
        let protocol::Event::Snapshot {
            internal_workers: mut expected_children,
            ..
        } = baseline
        else {
            unreachable!()
        };
        // Resolve existing Session roots before adding an intentionally unseeded
        // reservation; child_root() requires every examined slot to have a Session.
        let child_roots =
            [&first, &healthy].map(|child| fixture.child_root(&child.worker.session_id));
        let reserved = Arc::new(Mutex::new(None::<(Value, Vec<u8>)>));
        let published_temp = Arc::new(Mutex::new(None::<(PathBuf, Vec<u8>)>));
        let handle = backend.workers.lock().unwrap()[&fixture.worker]
            .handle
            .clone();
        let arm_handle = handle.clone();
        let fault_namespace = namespace.clone();
        let observed_reservation = reserved.clone();
        let observed_temp = published_temp.clone();
        handle
            .before_sub_worker_creation_publication(move || {
                let row = reservation(&fault_namespace, name);
                assert_eq!(row["registered"], false);
                assert_eq!(row["creation_started"], false);
                let root = fault_namespace
                    .join("children")
                    .join(row["id"].as_str().unwrap());
                assert!(root.join("session/segments").is_dir());
                assert!(persisted_files(&root).is_empty());
                *observed_reservation.lock().unwrap() = Some((
                    row,
                    fs::read(fault_namespace.join("registry.json")).unwrap(),
                ));
                // Arm only after the real reservation and allocation exist. The
                // next actual publisher writes/syncs/drops its own temp before
                // this callback interrupts the creation-fence rename.
                arm_handle
                    .after_sub_worker_registry_temp_sync(move |path| {
                        assert_eq!(path.parent(), Some(fault_namespace.as_path()));
                        assert_ne!(path, fault_namespace.join("registry.json"));
                        assert!(fs::symlink_metadata(path).unwrap().file_type().is_file());
                        let bytes = fs::read(path).unwrap();
                        assert!(!bytes.is_empty());
                        assert!(
                            observed_temp
                                .lock()
                                .unwrap()
                                .replace((path.to_path_buf(), bytes))
                                .is_none()
                        );
                        Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "test interruption after real registry temp sync",
                        ))
                    })
                    .unwrap();
            })
            .unwrap();
        let input = json!({"name":name, "profile":"inherit", "task":"child-initial-interrupted-real-registry-temp",
            "scope":[{"target_workdir":"checkout", "target":".", "permission":"read"}]});
        // call() waits for the committed ordinary spawn failure, with bounded
        // Snapshot/controller-event diagnostics if that phase fails to finish.
        fixture.call(
            &runtime,
            &backend,
            "spawn-real-temp-interruption",
            "SubWorkerSpawn",
            input.clone(),
            true,
        );
        let (original, canonical) = reserved.lock().unwrap().take().unwrap();
        let (temp_path, temp_bytes) = published_temp.lock().unwrap().take().unwrap();
        assert_eq!(fs::read(&registry).unwrap(), canonical);
        assert_eq!(fs::read(&temp_path).unwrap(), temp_bytes);
        assert_ne!(
            temp_bytes, canonical,
            "unpublished fence is not the reservation"
        );
        let root = fixture.children().join(original["id"].as_str().unwrap());
        let ids = fixture.child_ids();
        assert_eq!(ids.len(), 3);
        let scaffold = persisted_files(&root);
        assert!(scaffold.is_empty());
        assert!(!root.join("metadata.json").exists());
        assert!(!root.join("session/session.json").exists());
        assert_eq!(fixture.model.child_calls.load(Ordering::SeqCst), 4);
        assert_eq!(fixture.model.child_reads.load(Ordering::SeqCst), 2);
        let child_metadata = child_roots
            .each_ref()
            .map(|root| fs::read(root.join("metadata.json")).unwrap());
        runtime
            .stop_worker_scoped(&scope(), &fixture.worker, None)
            .unwrap();
        drop(handle);
        drop(runtime);
        drop(backend);
        assert_eq!(fs::read(&temp_path).unwrap(), temp_bytes);
        assert_eq!(fs::read(&registry).unwrap(), canonical);
        let parent_metadata: Value =
            serde_json::from_slice(&fs::read(fixture.aggregate().join("metadata.json")).unwrap())
                .unwrap();
        let aggregate: Value =
            serde_json::from_slice(&fs::read(fixture.aggregate().join("worker.json")).unwrap())
                .unwrap();
        let request = &aggregate["execution_state"]["execution"]["request"];
        assert!(request.is_object());
        let assert_registry_identity = |fresh_id: Option<&str>| {
            let mut current: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
            if let Some(fresh_id) = fresh_id {
                let rows = current["rows"].as_array_mut().unwrap();
                let fresh = rows.iter().position(|row| row["id"] == fresh_id).unwrap();
                rows.remove(fresh);
            }
            let mut expected: Value = serde_json::from_slice(&canonical).unwrap();
            // Restore acknowledges each healthy child's newly committed Stop
            // notification. Only that projection may advance; verify its exact
            // source exists in this child's own persisted lifecycle history.
            for (index, child) in [&first, &healthy].into_iter().enumerate() {
                let row = current["rows"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["name"] == child.worker.name)
                    .unwrap();
                let source = row["last_notified_source"].as_str().unwrap();
                assert!(source.starts_with(&format!(
                    "internal-lifecycle:{}:stop-",
                    child.worker.session_id
                )));
                assert!(
                    persisted_files(&child_roots[index])
                        .iter()
                        .any(|(_, bytes)| bytes
                            .windows(source.len())
                            .any(|part| part == source.as_bytes()))
                );
                let expected_row = expected["rows"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|row| row["name"] == child.worker.name)
                    .unwrap();
                expected_row["last_notified_source"] = row["last_notified_source"].clone();
            }
            assert_eq!(
                current, expected,
                "no unpublished fence/config/identity is promoted"
            );
        };
        let conversation = |child: &protocol::InternalWorkerSnapshot| {
            child
                .session
                .as_ref()
                .unwrap()
                .entries
                .iter()
                .filter(|entry| {
                    matches!(
                        &entry.data,
                        protocol::SessionSnapshotEntryData::UserInput { .. }
                            | protocol::SessionSnapshotEntryData::Message { .. }
                            | protocol::SessionSnapshotEntryData::ToolCall { .. }
                            | protocol::SessionSnapshotEntryData::ToolResult { .. }
                    )
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        for generation in 0..2 {
            let retained = child_roots
                .iter()
                .zip([&first, &healthy])
                .map(|(root, child)| {
                    session_store::read_retained_session_snapshot(
                        root,
                        &child.worker.name,
                        1024 * 1024,
                    )
                    .unwrap()
                })
                .collect::<Vec<_>>();
            let before_open = persisted_files(&namespace);
            // Real Runtime inventory admits the publisher-owned name but must
            // not reconcile or otherwise mutate any Feature material on read.
            let (runtime, backend) = fixture.open();
            assert_eq!(persisted_files(&namespace), before_open);
            if generation == 0 {
                assert_eq!(fs::read(&temp_path).unwrap(), temp_bytes);
            } else {
                assert!(!temp_path.exists());
            }
            runtime
                .restore_worker_scoped(
                    &scope(),
                    &fixture.worker,
                    runtime.test_restore_request(&fixture.worker),
                )
                .unwrap();
            let restored = wait_snapshot(&backend, &fixture.worker, |event| {
                matches!(event,
                    protocol::Event::Snapshot { internal_workers, sub_worker_restore_diagnostics, state, .. }
                        if internal_workers.len() == 2 && internal_workers.iter().all(child_idle)
                            && sub_worker_restore_diagnostics.is_empty()
                            && matches!(state.state, protocol::WorkerState::Idle)
                )
            });
            let protocol::Event::Snapshot {
                internal_workers, ..
            } = restored
            else {
                unreachable!()
            };
            assert!(
                !temp_path.exists(),
                "Feature initialization removes only the unpublished temp"
            );
            assert_registry_identity(None);
            assert_eq!(reservation(&namespace, name), original);
            assert_eq!(fixture.child_ids(), ids);
            assert_eq!(persisted_files(&root), scaffold);
            assert!(root.join("session/segments").is_dir());
            for (index, old) in [&first, &healthy].into_iter().enumerate() {
                let current = internal_workers
                    .iter()
                    .find(|child| child.worker == old.worker)
                    .unwrap();
                let expected = expected_children
                    .iter()
                    .find(|child| child.worker == old.worker)
                    .unwrap();
                assert_eq!(
                    conversation(current),
                    conversation(expected),
                    "no new child input or conversation entries on restore"
                );
                assert_eq!(
                    fs::read(child_roots[index].join("metadata.json")).unwrap(),
                    child_metadata[index]
                );
                let after = session_store::read_retained_session_snapshot(
                    &child_roots[index],
                    &old.worker.name,
                    1024 * 1024,
                )
                .unwrap();
                assert_eq!(
                    after.identity.session_id,
                    retained[index].identity.session_id
                );
                assert_eq!(
                    after.identity.segment_id,
                    retained[index].identity.segment_id
                );
                // Full canonical history includes auxiliary entries; public
                // conversation IDs/content above are checked independently.
                assert!(
                    after
                        .snapshot
                        .entries
                        .starts_with(&retained[index].snapshot.entries)
                );
            }
            let current_parent: Value = serde_json::from_slice(
                &fs::read(fixture.aggregate().join("metadata.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(
                current_parent["active"]["session_id"],
                parent_metadata["active"]["session_id"]
            );
            let current_aggregate: Value =
                serde_json::from_slice(&fs::read(fixture.aggregate().join("worker.json")).unwrap())
                    .unwrap();
            assert_eq!(
                &current_aggregate["execution_state"]["execution"]["request"],
                request
            );
            let expected_calls = if generation == 0 { 4 } else { 6 };
            assert_eq!(
                fixture.model.child_calls.load(Ordering::SeqCst),
                expected_calls
            );
            assert_eq!(fixture.model.child_reads.load(Ordering::SeqCst), 2);
            let listing = fixture
                .call(
                    &runtime,
                    &backend,
                    &format!("real-temp-list-{generation}"),
                    "WorkerList",
                    json!({}),
                    false,
                )
                .unwrap();
            let listing: Value = serde_json::from_str(&listing).unwrap();
            assert_eq!(listing["sub_worker_restore_diagnostics"], json!([]));
            let items = listing["items"].as_array().unwrap();
            assert_eq!(items.len(), 2);
            for child in [&first, &healthy] {
                assert!(
                    items
                        .iter()
                        .any(|item| item["target"]["session_id"] == child.worker.session_id)
                );
            }
            // WorkerList and restore must not replay the interrupted spawn.
            assert_eq!(reservation(&namespace, name), original);
            assert_eq!(
                fixture.model.child_calls.load(Ordering::SeqCst),
                expected_calls
            );
            if generation == 0 {
                for child in [&first, &healthy] {
                    fixture.call(&runtime, &backend, &format!("real-temp-continue-{}", child.worker.name), "WorkerSendInput", json!({
                        "target":{"kind":"sub_worker", "name":child.worker.name, "session_id":child.worker.session_id},
                        "content":format!("child-continue-after-real-temp-{}", child.worker.name)
                    }), false);
                }
                let model = fixture.model.clone();
                let continued = wait_snapshot(&backend, &fixture.worker, move |event| {
                    matches!(event,
                        protocol::Event::Snapshot { internal_workers, .. }
                            if internal_workers.len() == 2 && internal_workers.iter().all(child_idle)
                                && model.child_calls.load(Ordering::SeqCst) == 6
                    )
                });
                let protocol::Event::Snapshot {
                    internal_workers, ..
                } = continued
                else {
                    unreachable!()
                };
                expected_children = internal_workers;
            }
            assert_eq!(fixture.model.child_calls.load(Ordering::SeqCst), 6);
            assert_eq!(fixture.model.child_reads.load(Ordering::SeqCst), 2);
            let fresh_id = (generation == 1).then(|| {
                fixture.assert_new_spawn_does_not_adopt_unused_reservation(
                    &runtime,
                    &backend,
                    "spawn-real-temp-interruption",
                    input.clone(),
                    &original,
                )
            });
            runtime
                .stop_worker_scoped(&scope(), &fixture.worker, None)
                .unwrap();
            drop(runtime);
            drop(backend);
            assert!(!temp_path.exists());
            assert_registry_identity(fresh_id.as_deref());
            let mut final_ids = fixture.child_ids();
            if let Some(fresh_id) = fresh_id {
                assert!(final_ids.remove(&fresh_id));
            }
            assert_eq!(final_ids, ids);
            assert_eq!(persisted_files(&root), scaffold);
        }
    }

    #[test]
    #[serial_test::serial(worker_allocation)]
    fn runtime_reopen_still_rejects_corrupt_runtime_or_parent_aggregate_authority() {
        for runtime_authority in [true, false] {
            let (fixture, _, _) = Fixture::new();
            let path = if runtime_authority {
                fixture.runtime_root().join("runtime.json")
            } else {
                fixture.aggregate().join("worker.json")
            };
            assert!(path.is_file());
            fs::write(
                &path,
                b"corrupt authoritative Runtime or parent aggregate\n",
            )
            .unwrap();
            let before = persisted_files(&fixture.runtime_root());
            let result = EmbeddedRuntime::with_fs_store(
                crate::FsRuntimeStoreOptions::new(fixture.runtime_root())
                    .with_runtime_id(RUNTIME_ID),
            );
            assert!(
                result.is_err(),
                "genuine authority corruption must not be isolated as a child diagnostic"
            );
            assert_eq!(persisted_files(&fixture.runtime_root()), before);
            assert_eq!(fixture.model.child_calls.load(Ordering::SeqCst), 4);
        }
    }
}
