mod audit_tests;
mod workdir_delegation_tests;

use super::*;
use sha2::Digest;
use std::sync::atomic::AtomicI64;
use tokio::sync::{mpsc, oneshot};

const START: i64 = 1_800_000_000;
const BOUND: std::time::Duration = std::time::Duration::from_secs(5);

struct Fixture {
    _root: tempfile::TempDir,
    api: WorkspaceApi,
    server: WorkspaceServerApi,
    app: Router,
    identity: RuntimeIdentityMaterial,
    now: Arc<AtomicI64>,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut api = test_api(root.path()).await;
        let identity = RuntimeIdentityMaterial::generate("workdirless-runtime").unwrap();
        configure_runtime_request_auth(&mut api, &identity, "workdirless-runtime");
        let runtime = WorkdirlessFixtureRuntime::default();
        for worker in ["1", "2"] {
            seed_worker_source_member(&api, WorkdirlessFixtureRuntime::RUNTIME_ID, worker);
            // Runtime membership does not grant operation authority. Issue the
            // fixture's bounded operations through the normal owner resolver.
            let operation = WorkerControlOperation {
                operation_id: format!("admission-worker-{worker}"),
                input_fingerprint: format!("admission-worker-{worker}"),
            };
            let (_, _, _, grant) = core_worker_creation::resolve_creation_profile(
                &api,
                None,
                Some(&test_owner_actor().account_id),
                &server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                    assignment: Some(test_operation_assignment(
                        &api,
                        &[
                            "filesystem.read",
                            "filesystem.write",
                            "ticket.create",
                            "ticket.read",
                            "ticket.query",
                            "ticket.relation.read",
                        ],
                    )),
                },
                WorkdirlessFixtureRuntime::RUNTIME_ID,
                Some("builtin:coder".into()),
                Some(&operation),
                feature_initialization::CreationAuthority::Ordinary,
            )
            .unwrap();
            let mut grant = grant.unwrap();
            grant.worker_id = worker.into();
            api.config_store
                .bind_core_worker_execution_grant(&grant)
                .unwrap();
            runtime.workers.lock().unwrap().push(InternalWorkerSummary {
                last_finished_submission_request_id: None,
                observation: runtime_api::WorkerObservationState::Unavailable,
                restore_observation_token: None,
                lifecycle: Some(protocol::WorkerLifecycleState::Active),
                worker: RuntimeWorkerRef::new(WorkdirlessFixtureRuntime::RUNTIME_ID, worker),
                host_id: "fixture-host".into(),
                display_name: worker.into(),
                label: worker.into(),
                profile: None,
                singleton_key: None,
                tags: Vec::new(),
                workspace: InternalWorkerWorkspaceSummary {
                    visibility: "workspace".into(),
                    identity: TEST_WORKSPACE_ID.into(),
                    workspace_id: Some(TEST_WORKSPACE_ID.into()),
                },
                availability: protocol::subscription::SubscriptionWorkerAvailability::Observed,
                state: "idle".into(),
                execution_reconstructed: false,
                worker_state: None,
                last_seen_at: None,
                pinned: false,
                retention_state: "normal".into(),
                implementation: InternalWorkerImplementationSummary {
                    kind: "fixture".into(),
                    display_hint: "fixture".into(),
                },
                workdir_attachments: Vec::new(),
                diagnostics: Vec::new(),
            });
        }
        api.runtime.register_or_replace(runtime);
        let now = Arc::new(AtomicI64::new(START));
        let clock = now.clone();
        let mut server = WorkspaceServerApi::new_for_test(api.config.clone(), api.store.clone());
        server.proof_clock = Arc::new(move || clock.load(Ordering::SeqCst));
        server
            .apis
            .lock()
            .await
            .insert(TEST_WORKSPACE_ID.into(), api.clone());
        server
            .routers
            .lock()
            .await
            .insert(TEST_WORKSPACE_ID.into(), build_inner_router(api.clone()));
        let app = workspace_server_router(server.clone());
        Self {
            _root: root,
            api,
            server,
            app,
            identity,
            now,
        }
    }

    fn request(
        &self,
        worker: Option<&str>,
        path: &str,
        body: Vec<u8>,
        issued: i64,
        permission: &str,
    ) -> Request<Body> {
        let proof = worker_runtime::auth::RuntimeRequestSourceSigner::from_identity(&self.identity)
            .issue(
                "server-test",
                TEST_WORKSPACE_ID,
                worker,
                permission,
                "POST",
                path,
                &body,
                issued,
                60,
            )
            .unwrap();
        Request::builder()
            .method("POST")
            .uri(path)
            .header(CONTENT_TYPE, "application/json")
            .header(
                worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
                proof,
            )
            .body(Body::from(body))
            .unwrap()
    }

    fn connection_id(&self, worker: &str) -> String {
        self.api
            .store
            .list_worker_workdir_links(
                TEST_WORKSPACE_ID,
                &RuntimeWorkerRef::new(WorkdirlessFixtureRuntime::RUNTIME_ID, worker),
            )
            .unwrap()
            .into_iter()
            .find(|link| link.unlinked_at.is_none() && link.alias == "attachment")
            .map(|link| link.connection_id)
            .unwrap_or_else(|| "absent-attachment".into())
    }

    fn operation(&self, worker: &str) -> Request<Body> {
        let body = serde_json::to_vec(&WorkspaceWorkdirSessionOperationRequest {
            operation_ref: None,
            target_workdir: "attachment".into(),
            expected_connection_id: self.connection_id(worker),
            operation: WorkdirSessionOperation::Read(workdir::ReadRequest {
                path: workdir::WorkdirPath::new("visible.txt").unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: 1024,
            }),
        })
        .unwrap();
        self.request(
            Some(worker),
            &format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-session/operations"),
            body,
            self.now.load(Ordering::SeqCst),
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
        )
    }

    fn attach(&self, worker: &str) -> mpsc::Receiver<ExternalProviderCommand> {
        self.attach_with_capabilities(worker, workdir::WorkdirSessionCapabilities::READ_ONLY)
    }

    fn attach_with_capabilities(
        &self,
        worker: &str,
        capabilities: workdir::WorkdirSessionCapabilities,
    ) -> mpsc::Receiver<ExternalProviderCommand> {
        let id = format!("external-{worker}");
        let grant = ExternalWorkdirGrantRecord {
            grant_id: id.clone(),
            workspace_id: TEST_WORKSPACE_ID.into(),
            workdir_id: id.clone(),
            provider_instance_id: id.clone(),
            session_credential_digest: Some(crate::auth::token_hash(&"a".repeat(64))),
            reconnect_deadline_at: None,
            display_name: id.clone(),
            permissions: if capabilities == workdir::WorkdirSessionCapabilities::READ_ONLY {
                "read_only"
            } else {
                "read_write"
            }
            .into(),
            created_by: "account-test".into(),
            created_at: "1".into(),
            expires_at: None,
            generation: 1,
            status: "online".into(),
            updated_at: "1".into(),
        };
        self.api
            .store
            .create_external_workdir_grant(
                &grant,
                &WorkdirRegistryRecord {
                    workspace_id: TEST_WORKSPACE_ID.into(),
                    workdir_id: id.clone(),
                    display_name: Some(id.clone()),
                    source: WorkdirRegistrySource::ExternalGrant {
                        grant_id: id.clone(),
                    },
                    creation_selector: None,
                    creation_ref: None,
                    creation_tree: None,
                    current_selector: None,
                    current_ref: None,
                    current_tree: None,
                    observed_at_epoch_seconds: None,
                    materialization_status: "present".into(),
                    cleanliness: "clean".into(),
                    created_at: "1".into(),
                    updated_at: "1".into(),
                },
            )
            .unwrap();
        self.api
            .store
            .attach_worker_workdir(&WorkerWorkdirLinkRecord {
                connection_id: String::new(),
                workspace_id: TEST_WORKSPACE_ID.into(),
                worker: RuntimeWorkerRef::new("workdirless-runtime", worker),
                workdir_id: id.clone(),
                alias: "attachment".into(),
                capabilities,
                linked_at: "1".into(),
                unlinked_at: None,
            })
            .unwrap();
        let (sender, receiver) = mpsc::channel(16);
        self.api
            .external_workdir_providers
            .lock()
            .unwrap()
            .connected(Arc::new(ExternalProviderConnection {
                grant_id: id.clone(),
                workdir_id: id.clone(),
                provider_instance_id: id,
                generation: 1,
                expires_at: None,
                capabilities,
                access_fenced: std::sync::atomic::AtomicBool::new(false),
                admission: Arc::new(tokio::sync::Semaphore::new(16)),
                shutdown_confirmed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                sender,
            }));
        receiver
    }

    async fn start_read(
        &self,
        worker: &str,
        receiver: &mut mpsc::Receiver<ExternalProviderCommand>,
    ) -> (
        tokio::task::JoinHandle<Response>,
        oneshot::Sender<std::result::Result<WorkdirSessionOperationResult, WorkdirTransportError>>,
    ) {
        let request = self.operation(worker);
        let app = self.app.clone();
        let mut task = tokio::spawn(async move { app.oneshot(request).await.unwrap() });
        let command = loop {
            let command = tokio::select! {
            command = receiver.recv() => command.unwrap(),
            result = &mut task => {
                let result = result.unwrap();
                let status = result.status();
                let body = to_bytes(result.into_body(), usize::MAX).await.unwrap();
                panic!("read ended before provider: {status} {body:?}");
            }
            _ = tokio::time::sleep(BOUND) => panic!("read did not reach provider"),
            };
            if matches!(command, ExternalProviderCommand::Cancel { .. }) {
                continue;
            }
            if let ExternalProviderCommand::Operation {
                operation: WorkdirSessionOperation::AuthorizeScope(request),
                response,
                ..
            } = command
            {
                assert_eq!(
                    request.path,
                    workdir::WorkdirPath::new("visible.txt").unwrap()
                );
                assert_eq!(
                    request.permission,
                    workdir::WorkdirToolScopePermission::Read
                );
                assert_eq!(request.rules.len(), 1);
                assert_eq!(request.rules[0].target, request.path);
                assert_eq!(request.rules[0].permission, request.permission);
                response
                    .send(Ok(WorkdirSessionOperationResult::AuthorizeScope))
                    .unwrap();
                continue;
            }
            break command;
        };
        let ExternalProviderCommand::Operation {
            operation,
            response,
            ..
        } = command
        else {
            panic!("expected read")
        };
        assert!(
            matches!(operation, WorkdirSessionOperation::Read(_)),
            "{operation:?}"
        );
        (task, response)
    }
}

fn read_result() -> WorkdirSessionOperationResult {
    WorkdirSessionOperationResult::Read(workdir::ReadResult {
        path: workdir::WorkdirPath::new("visible.txt").unwrap(),
        bytes: b"visible\n".to_vec(),
        start_line: 1,
        total_lines: 1,
        content_hash: sha2::Sha256::digest(b"visible\n").into(),
        truncated: false,
        byte_truncated: false,
    })
}

async fn assert_json(response: Response, status: StatusCode) -> Value {
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(actual, status, "{bytes:?}");
    if bytes.is_empty() {
        assert!(!status.is_success(), "successful route must return JSON");
        Value::Null // Existing non-repository dispatcher rejection is status-only.
    } else {
        serde_json::from_slice(&bytes).unwrap()
    }
}

#[tokio::test]
async fn attachment_inventory_resolves_without_reentering_restore_session_fence() {
    let f = Fixture::new().await;
    let _provider = f.attach("1");
    let worker = RuntimeWorkerRef::new(WorkdirlessFixtureRuntime::RUNTIME_ID, "1");
    let _session_guard = current_worker_session_lock(&f.api, &worker)
        .lock_owned()
        .await;
    let path =
        format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-attachments?limit=100&offset=0");
    let proof = worker_runtime::auth::RuntimeRequestSourceSigner::from_identity(&f.identity)
        .issue(
            "server-test",
            TEST_WORKSPACE_ID,
            Some("1"),
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
            "GET",
            &path,
            &[],
            START,
            60,
        )
        .unwrap();
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header(
            worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
            proof,
        )
        .body(Body::empty())
        .unwrap();
    let response = tokio::time::timeout(BOUND, f.app.clone().oneshot(request))
        .await
        .unwrap()
        .unwrap();
    let body = assert_json(response, StatusCode::OK).await;
    assert_eq!(body["items"][0]["connection_id"], f.connection_id("1"));
}

#[tokio::test]
async fn stale_operation_connection_cannot_retarget_reused_alias() {
    let f = Fixture::new().await;
    let mut provider = f.attach("1");
    let stale_request = f.operation("1");
    let worker = RuntimeWorkerRef::new(WorkdirlessFixtureRuntime::RUNTIME_ID, "1");
    let mut link = f
        .api
        .store
        .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
        .unwrap()
        .into_iter()
        .find(|link| link.unlinked_at.is_none())
        .unwrap();
    let old_connection = link.connection_id.clone();
    f.api
        .store
        .detach_worker_workdir_connection(
            TEST_WORKSPACE_ID,
            &worker,
            "attachment",
            &old_connection,
            "2",
        )
        .unwrap();
    link.connection_id.clear();
    link.linked_at = "3".into();
    f.api.store.attach_worker_workdir(&link).unwrap();
    assert_ne!(f.connection_id("1"), old_connection);

    let response = tokio::time::timeout(BOUND, f.app.clone().oneshot(stale_request))
        .await
        .unwrap()
        .unwrap();
    assert_json(response, StatusCode::CONFLICT).await;
    assert!(
        provider.try_recv().is_err(),
        "stale connection must not reach the provider"
    );

    let (fresh, reply) = f.start_read("1", &mut provider).await;
    reply.send(Ok(read_result())).unwrap();
    let response = tokio::time::timeout(BOUND, fresh).await.unwrap().unwrap();
    assert_json(response, StatusCode::OK).await;
}

#[tokio::test]
async fn long_worker_operation_does_not_block_other_worker_ticket_posts_or_workdir_read() {
    let f = Fixture::new().await;
    let mut a = f.attach("1");
    let mut b = f.attach("2");
    let ticket = browser_ticket_backend(&f.api)
        .unwrap()
        .create(ticket::NewTicket::new("parallel ticket"))
        .unwrap();
    let (long, response) = f.start_read("1", &mut a).await;
    // A's proof will now be expired, but was already verified before entering
    // its provider. B's freshly issued proof must not wait for A's operation.
    f.now.store(START + 120, Ordering::SeqCst);
    for (path, body) in [
        (
            format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{}/show", ticket.id),
            b"{}".to_vec(),
        ),
        (
            format!("/api/w/{TEST_WORKSPACE_ID}/tickets/query"),
            b"{}".to_vec(),
        ),
    ] {
        let request = f.request(
            Some("2"),
            &path,
            body,
            START + 120,
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
        );
        let result = tokio::time::timeout(BOUND, f.app.clone().oneshot(request))
            .await
            .expect("B ticket POST blocked by A")
            .unwrap();
        let body = assert_json(result, StatusCode::OK).await;
        assert!(body.is_object());
    }
    let (read, reply) = f.start_read("2", &mut b).await;
    reply.send(Ok(read_result())).unwrap();
    let body = assert_json(
        tokio::time::timeout(BOUND, read).await.unwrap().unwrap(),
        StatusCode::OK,
    )
    .await;
    assert!(
        serde_json::to_string(&body)
            .unwrap()
            .contains("visible.txt")
    );
    assert!(!long.is_finished(), "A was not controlled by the fixture");
    response.send(Ok(read_result())).unwrap();
    assert_json(long.await.unwrap(), StatusCode::OK).await;
}

#[tokio::test]
async fn same_worker_session_stays_exclusive_but_proof_is_verified_before_waiting() {
    let f = Fixture::new().await;
    let mut a = f.attach("1");
    let (first, reply) = f.start_read("1", &mut a).await;
    let request = f.operation("1");
    let proof = request
        .headers()
        .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        .unwrap()
        .to_str()
        .unwrap();
    let jti = worker_runtime::auth::decode_runtime_request_source_claims(proof)
        .unwrap()
        .jti;
    let mut second = Box::pin(f.app.clone().oneshot(request));
    // DB auth is now genuinely asynchronous. Observe durable proof consumption,
    // not a guessed number of polls, before advancing the injected proof clock.
    let connection = rusqlite::Connection::open(&f.api.config.database_path).unwrap();
    tokio::time::timeout(BOUND, async {
        loop {
            assert!(futures::poll!(&mut second).is_pending());
            let consumed: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM worker_mutation_source_proof_jtis WHERE jti=?1)",
                    [&jti],
                    |row| row.get(0),
                )
                .unwrap();
            if consumed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("second request never authenticated before resource wait");
    assert!(
        a.try_recv().is_err(),
        "same session read escaped resource exclusion"
    );
    f.now.store(START + 120, Ordering::SeqCst);
    reply.send(Ok(read_result())).unwrap();
    assert_json(first.await.unwrap(), StatusCode::OK).await;
    assert!(futures::poll!(&mut second).is_pending());
    loop {
        let Some(ExternalProviderCommand::Operation { operation, response, .. }) =
            tokio::time::timeout(BOUND, async {
                tokio::select! {
                    command = a.recv() => command,
                    result = second.as_mut() => panic!("second read ended before provider dispatch: {:?}", result.unwrap().status()),
                }
            }).await.unwrap()
        else {
            panic!("expected second read")
        };
        match operation {
            WorkdirSessionOperation::AuthorizeScope(request) => {
                assert_eq!(
                    request.path,
                    workdir::WorkdirPath::new("visible.txt").unwrap()
                );
                assert_eq!(
                    request.permission,
                    workdir::WorkdirToolScopePermission::Read
                );
                response
                    .send(Ok(WorkdirSessionOperationResult::AuthorizeScope))
                    .unwrap();
            }
            WorkdirSessionOperation::Read(_) => {
                response.send(Ok(read_result())).unwrap();
                break;
            }
            other => panic!("unexpected second operation: {other:?}"),
        }
    }
    assert_json(
        tokio::time::timeout(BOUND, second).await.unwrap().unwrap(),
        StatusCode::OK,
    )
    .await;
}

#[tokio::test]
async fn deletion_fences_new_requests_then_drains_without_callback_starvation() {
    let f = Fixture::new().await;
    let mut a = f.attach("1");
    let (long, reply) = f.start_read("1", &mut a).await;
    let gate = f.server.admission_for_workspace(TEST_WORKSPACE_ID).await;
    let mut deletion = Box::pin(gate.lock_deletion());
    assert!(futures::poll!(&mut deletion).is_pending());
    let blocked = f.app.clone().oneshot(f.operation("2")).await.unwrap();
    assert_json(blocked, StatusCode::CONFLICT).await;
    let callback = gate.admit(true).expect("parent may still need callback");
    reply.send(Ok(read_result())).unwrap();
    assert_json(long.await.unwrap(), StatusCode::OK).await;
    // HTTP completion may precede cleanup of retained DB/Host request leases.
    // Keep the callback alive while observing the real parent-drain condition.
    tokio::time::timeout(BOUND, gate.wait_for_parent_requests_to_drain())
        .await
        .expect("completed HTTP request retained its admission through the drain deadline");
    // No new callbacks may prolong the drain once all parents have left.
    assert!(gate.admit(true).is_none());
    assert!(futures::poll!(&mut deletion).is_pending());
    drop(callback);
    let deletion = tokio::time::timeout(BOUND, deletion).await.unwrap();
    assert!(gate.admit(false).is_none());
    assert!(gate.admit(true).is_none());
    drop(deletion);
    assert!(gate.admit(false).is_some());
}

#[tokio::test]
async fn cancelled_deletion_reopens_admission_and_cancelled_dispatch_releases_drain() {
    let f = Fixture::new().await;
    let mut a = f.attach("1");
    let (long, _reply) = f.start_read("1", &mut a).await;
    let gate = f.server.admission_for_workspace(TEST_WORKSPACE_ID).await;
    let mut deletion = Box::pin(gate.lock_deletion());
    assert!(futures::poll!(&mut deletion).is_pending());
    drop(deletion);
    assert!(gate.admit(false).is_some());
    long.abort();
    assert!(long.await.unwrap_err().is_cancelled());
    let deletion = tokio::time::timeout(BOUND, gate.lock_deletion())
        .await
        .expect("cancel leaked admission");
    drop(deletion);
    // Retry via the real dispatcher and resource lock, not only the gate.
    let (retry, reply) = f.start_read("1", &mut a).await;
    reply.send(Ok(read_result())).unwrap();
    assert_json(retry.await.unwrap(), StatusCode::OK).await;
}

#[tokio::test]
async fn provider_error_and_disconnect_release_dispatch_admission() {
    for disconnect in [false, true] {
        let f = Fixture::new().await;
        let mut a = f.attach("1");
        let (long, reply) = f.start_read("1", &mut a).await;
        if disconnect {
            drop(reply);
        } else {
            reply
                .send(Err(WorkdirTransportError::from_workdir_error(
                    &workdir::WorkdirError::Denied("fixture denied".into()),
                )))
                .unwrap();
        }
        let result = tokio::time::timeout(BOUND, long).await.unwrap().unwrap();
        assert_json(
            result,
            if disconnect {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::FORBIDDEN
            },
        )
        .await;
        let gate = f.server.admission_for_workspace(TEST_WORKSPACE_ID).await;
        let deletion = tokio::time::timeout(BOUND, gate.lock_deletion())
            .await
            .expect("error leaked admission");
        drop(deletion);
        let (retry, reply) = f.start_read("1", &mut a).await;
        reply.send(Ok(read_result())).unwrap();
        assert_json(retry.await.unwrap(), StatusCode::OK).await;
    }
}

#[tokio::test]
async fn runtime_proof_expiry_tamper_binding_replay_and_membership_are_not_relaxed() {
    let f = Fixture::new().await;
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/query");
    for case in [
        "expired",
        "future",
        "body",
        "path",
        "method",
        "signature",
        "membership",
        "replay",
    ] {
        let issued = match case {
            "expired" => START - 61,
            "future" => START + 61,
            _ => START,
        };
        let mut request = f.request(
            Some(if case == "membership" {
                "not-a-member"
            } else {
                "2"
            }),
            &path,
            b"{}".to_vec(),
            issued,
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
        );
        match case {
            "body" => *request.body_mut() = Body::from("{\"limit\":1}"),
            "path" => *request.uri_mut() = format!("{path}?limit=1").parse().unwrap(),
            "method" => *request.method_mut() = Method::GET,
            "signature" => {
                let key = worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER;
                let proof = request.headers()[key].to_str().unwrap().to_owned();
                let mut bytes = proof.into_bytes();
                let index = bytes.iter().position(|b| *b == b'.').unwrap() + 1;
                bytes[index] = if bytes[index] == b'A' { b'B' } else { b'A' };
                request
                    .headers_mut()
                    .insert(key, HeaderValue::from_bytes(&bytes).unwrap());
            }
            "replay" => {
                let proof = request.headers()
                    [worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER]
                    .clone();
                let mut first = f.request(
                    Some("2"),
                    &path,
                    b"{}".to_vec(),
                    START,
                    worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
                );
                first.headers_mut().insert(
                    worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
                    proof,
                );
                assert_json(f.app.clone().oneshot(first).await.unwrap(), StatusCode::OK).await;
            }
            _ => {}
        }
        assert_json(
            f.app.clone().oneshot(request).await.unwrap(),
            StatusCode::UNAUTHORIZED,
        )
        .await;
    }
    let gate = f.server.admission_for_workspace(TEST_WORKSPACE_ID).await;
    drop(
        tokio::time::timeout(BOUND, gate.lock_deletion())
            .await
            .unwrap(),
    );
    assert_json(
        f.app
            .clone()
            .oneshot(f.request(
                Some("2"),
                &path,
                b"{}".to_vec(),
                START,
                worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
            ))
            .await
            .unwrap(),
        StatusCode::OK,
    )
    .await;
}

#[tokio::test]
async fn provider_timeout_releases_admission_without_wall_clock_wait() {
    let f = Fixture::new().await;
    let mut a = f.attach("1");
    let (long, _reply) = f.start_read("1", &mut a).await;
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(31)).await;
    let body = assert_json(long.await.unwrap(), StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_eq!(
        body["yoi_failure"]["details"]["classification"], "outcome_unknown",
        "{body}"
    );
    tokio::time::resume();
    let gate = f.server.admission_for_workspace(TEST_WORKSPACE_ID).await;
    drop(
        tokio::time::timeout(BOUND, gate.lock_deletion())
            .await
            .unwrap(),
    );
    let (retry, reply) = f.start_read("1", &mut a).await;
    reply.send(Ok(read_result())).unwrap();
    assert_json(retry.await.unwrap(), StatusCode::OK).await;
}

#[tokio::test]
async fn same_workdir_attachment_conflict_is_preserved_while_owner_operation_runs() {
    let f = Fixture::new().await;
    let mut a = f.attach("1");
    let (first, reply) = f.start_read("1", &mut a).await;
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-attachments");
    let request = f.request(
        Some("2"),
        &path,
        serde_json::to_vec(&json!({"alias":"attachment", "working_directory_id":"external-1"}))
            .unwrap(),
        START,
        worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
    );
    let body = assert_json(
        tokio::time::timeout(BOUND, f.app.clone().oneshot(request))
            .await
            .unwrap()
            .unwrap(),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        body["yoi_failure"]["details"]["reason"], "workdir_occupied",
        "{body}"
    );
    assert!(!first.is_finished());
    reply.send(Ok(read_result())).unwrap();
    assert_json(first.await.unwrap(), StatusCode::OK).await;
}

#[tokio::test]
async fn runtime_callbacks_during_deletion_drain_still_require_bound_proofs() {
    let f = Fixture::new().await;
    let gate = f.server.admission_for_workspace(TEST_WORKSPACE_ID).await;
    let parent = gate.admit(false).unwrap();
    let mut deletion = Box::pin(gate.lock_deletion());
    assert!(futures::poll!(&mut deletion).is_pending());
    let path = format!("/api/runtime/v1/workspaces/{TEST_WORKSPACE_ID}/resources/fetch");
    let handle = f
        .api
        .resource_broker
        .issue_repository_ssh_access_handle(
            TEST_WORKSPACE_ID,
            WorkdirlessFixtureRuntime::RUNTIME_ID,
            "fixture-resource",
            Utc::now().timestamp() + 60,
            worker_runtime::resource::RepositorySshAccessSecret {
                credential_candidates: Vec::new(),
                known_hosts_entry: "fixture".into(),
            },
        )
        .unwrap();
    let body = serde_json::to_vec(&worker_runtime::resource::BackendResourceFetchRequest {
        runtime_id: WorkdirlessFixtureRuntime::RUNTIME_ID.into(),
        worker_id: None,
        audit_correlation_id: handle.audit_correlation_id.clone(),
        handle,
    })
    .unwrap();
    for (permission, expected) in [
        (
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
            StatusCode::UNAUTHORIZED,
        ),
        (
            worker_runtime::auth::BACKEND_RESOURCE_FETCH_PERMISSION,
            StatusCode::OK,
        ),
        (
            worker_runtime::auth::BACKEND_RESOURCE_FETCH_PERMISSION,
            StatusCode::NOT_FOUND,
        ),
    ] {
        let request = f.request(None, &path, body.clone(), START, permission);
        let response = tokio::time::timeout(BOUND, f.app.clone().oneshot(request))
            .await
            .unwrap()
            .unwrap();
        assert_json(response, expected).await;
    }
    for (path, permission) in [
        (
            format!("/api/w/{TEST_WORKSPACE_ID}/runtime-config?profile=builtin%3Acompanion"),
            worker_runtime::auth::BACKEND_RESOURCE_FETCH_PERMISSION,
        ),
        (
            format!("/api/w/{TEST_WORKSPACE_ID}/worker-discovery/workers?limit=1"),
            worker_runtime::auth::WORKSPACE_WORKER_DISCOVERY_PERMISSION,
        ),
    ] {
        let proof = worker_runtime::auth::RuntimeRequestSourceSigner::from_identity(&f.identity)
            .issue(
                "server-test",
                TEST_WORKSPACE_ID,
                None,
                permission,
                "GET",
                &path,
                b"",
                START,
                60,
            )
            .unwrap();
        let request = Request::builder()
            .uri(&path)
            .header(
                worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
                proof,
            )
            .body(Body::empty())
            .unwrap();
        assert_json(
            tokio::time::timeout(BOUND, f.app.clone().oneshot(request))
                .await
                .unwrap()
                .unwrap(),
            StatusCode::OK,
        )
        .await;
    }
    assert!(futures::poll!(&mut deletion).is_pending());
    drop(parent);
    drop(tokio::time::timeout(BOUND, deletion).await.unwrap());
}

#[tokio::test]
async fn revoked_runtime_and_persisted_workspace_fence_reject_new_requests() {
    for revoked in [true, false] {
        let f = Fixture::new().await;
        if revoked {
            let mut binding = f
                .api
                .store
                .get_workspace_runtime_binding(
                    TEST_WORKSPACE_ID,
                    WorkdirlessFixtureRuntime::RUNTIME_ID,
                )
                .await
                .unwrap()
                .unwrap();
            binding.revoked_at = Some("revoked".into());
            f.api
                .store
                .upsert_workspace_runtime_binding_record(binding, true)
                .await
                .unwrap();
        } else {
            let mut workspace = f
                .api
                .store
                .get_workspace(TEST_WORKSPACE_ID)
                .await
                .unwrap()
                .unwrap();
            workspace.state = "deleting".into();
            f.api.store.upsert_workspace(&workspace).await.unwrap();
        }
        let path = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/query");
        let request = f.request(
            Some("2"),
            &path,
            b"{}".to_vec(),
            START,
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
        );
        assert_json(
            f.app.clone().oneshot(request).await.unwrap(),
            if revoked {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::CONFLICT
            },
        )
        .await;
        let path = format!("/api/w/{TEST_WORKSPACE_ID}/working-directories");
        let proof = worker_runtime::auth::RuntimeRequestSourceSigner::from_identity(&f.identity)
            .issue(
                "server-test",
                TEST_WORKSPACE_ID,
                Some("2"),
                worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
                "GET",
                &path,
                b"",
                START,
                60,
            )
            .unwrap();
        let request = Request::builder()
            .uri(&path)
            .header(
                worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
                proof,
            )
            .body(Body::empty())
            .unwrap();
        assert_json(
            f.app.clone().oneshot(request).await.unwrap(),
            if revoked {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::CONFLICT
            },
        )
        .await;
        drop(
            tokio::time::timeout(
                BOUND,
                f.server
                    .admission_for_workspace(TEST_WORKSPACE_ID)
                    .await
                    .lock_deletion(),
            )
            .await
            .unwrap(),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_and_restore_session_callbacks_finish_while_deletion_start_waits() {
    let f = Fixture::new().await;
    let subjektiv = open_subjektiv_store(&f.api).unwrap();
    let subject = subjektiv
        .create_subject(crate::subjektiv::SubjectRole::new("companion").unwrap())
        .unwrap();
    set_test_subject_policy_as_owner(
        &f.api,
        &subject.id,
        test_operation_assignment(&f.api, &["session.record"]),
        Default::default(),
    );
    let (entered, mut entries) = mpsc::unbounded_channel();
    let (release, released) = std::sync::mpsc::channel();
    let released = Arc::new(Mutex::new(released));
    let runtime = WorkdirlessFixtureRuntime {
        lifecycle_callback: Some(Arc::new(move |worker| {
            entered.send(worker.to_owned()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(BOUND)
                .expect("callback parent was not released");
        })),
        ..Default::default()
    };
    f.api.runtime.register_or_replace(runtime.clone());
    let token = seed_test_api_token(f.api.store.as_ref(), TEST_WORKSPACE_ID);
    let owner_request = |path: &str, body: Value| {
        Request::builder()
            .method("POST")
            .uri(path)
            .header(CONTENT_TYPE, "application/json")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap()
    };
    let mut worker_id = String::new();
    for restore in [false, true] {
        let request = if !restore {
            owner_request(
                &format!("/api/w/{TEST_WORKSPACE_ID}/workers"),
                json!({
                    "runtime_id": WorkdirlessFixtureRuntime::RUNTIME_ID, "display_name": "callback parent",
                    "control_operation_id": "admission-callback-parent",
                    "profile": "builtin:companion", "initial_submit": [],
                    "feature_connections": [{"feature_id":"builtin:subjektiv","version":1,"payload":{"subject_id":subject.id}}],
                }),
            )
        } else {
            let worker = RuntimeWorkerRef::new(WorkdirlessFixtureRuntime::RUNTIME_ID, &worker_id);
            let observation = f
                .api
                .runtime
                .worker(&worker)
                .unwrap()
                .restore_observation_token
                .unwrap();
            owner_request(
                &format!(
                    "/api/w/{TEST_WORKSPACE_ID}/runtimes/{}/workers/{worker_id}/restore",
                    WorkdirlessFixtureRuntime::RUNTIME_ID
                ),
                json!({"expected_observation_token":observation, "request_id":"restore-callback"}),
            )
        };
        let app = f.app.clone();
        let mut parent = tokio::spawn(async move { app.oneshot(request).await.unwrap() });
        let entry_or_response = tokio::time::timeout(BOUND, async {
            tokio::select! {
                entry = entries.recv() => Ok(entry.unwrap_or_else(|| {
                    panic!("Runtime callback channel closed (restore={restore})")
                })),
                response = &mut parent => Err(response.unwrap_or_else(|error| {
                    panic!("create/restore task failed before callback (restore={restore}): {error}")
                })),
            }
        })
        .await
        .unwrap_or_else(|_| {
            let _ = release.send(());
            panic!(
                "create/restore did not reach Runtime or return a response (restore={restore}, parent_finished={})",
                parent.is_finished()
            );
        });
        worker_id = match entry_or_response {
            Ok(worker_id) => worker_id,
            Err(response) => {
                // Keep response headers distinct from bounded body collection failures.
                let status = response.status();
                let body =
                    match tokio::time::timeout(BOUND, to_bytes(response.into_body(), 64 * 1024))
                        .await
                    {
                        Ok(Ok(bytes)) => format!("{bytes:?}"),
                        Ok(Err(error)) => format!("body unavailable or over 64KiB: {error}"),
                        Err(_) => "body collection timed out after response headers".into(),
                    };
                panic!(
                    "create/restore returned before Runtime callback (restore={restore}): HTTP {status}: {body}"
                );
            }
        };
        // Use the actual deletion start route, not just the admission helper.
        // Cancel it before preflight: this fixture keeps its Workspace assets.
        let request = owner_request(
            &format!("/api/workspaces/{TEST_WORKSPACE_ID}/deletion"),
            json!({
                "operation_id": if restore {"delete-during-restore"} else {"delete-during-create"},
                "expected_workspace_updated_at": "fixture-updated-at", "confirmation":"fixture",
            }),
        );
        let mut deletion = Box::pin(f.app.clone().oneshot(request));
        let gate = f.server.admission_for_workspace(TEST_WORKSPACE_ID).await;
        tokio::time::timeout(BOUND, async {
            loop {
                assert!(futures::poll!(&mut deletion).is_pending());
                if gate.admit(false).is_none() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("deletion start did not fence admission after async authentication");
        let session_id = session_store::new_session_id().to_string();
        let callback_path = format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/sessions");
        let callback = f.request(
            Some(&worker_id),
            &callback_path,
            serde_json::to_vec(&json!({"session_id":session_id,"create_if_missing":true})).unwrap(),
            START,
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
        );
        let body = assert_json(
            tokio::time::timeout(BOUND, f.app.clone().oneshot(callback))
                .await
                .unwrap()
                .unwrap(),
            StatusCode::OK,
        )
        .await;
        assert_eq!(body["subject_id"], subject.id);
        assert_eq!(
            subjektiv
                .session_attribution(&session_id)
                .unwrap()
                .unwrap()
                .worker_id,
            worker_id
        );
        assert!(!parent.is_finished());
        assert!(futures::poll!(&mut deletion).is_pending());
        drop(deletion);
        release.send(()).unwrap();
        let body = assert_json(
            tokio::time::timeout(BOUND, parent).await.unwrap().unwrap(),
            StatusCode::OK,
        )
        .await;
        if restore {
            assert_eq!(body["result"]["state"], "accepted", "{body}");
        }
        assert!(gate.admit(false).is_some());
        drop(
            tokio::time::timeout(BOUND, gate.lock_deletion())
                .await
                .unwrap(),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proof_replay_consumption_is_atomic_across_concurrent_admissions() {
    let f = Fixture::new().await;
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/tickets/query");
    let original = f.request(
        Some("2"),
        &path,
        b"{}".to_vec(),
        START,
        worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
    );
    let proof =
        original.headers()[worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER].clone();
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut requests = Vec::new();
    for _ in 0..2 {
        let mut request = f.request(
            Some("2"),
            &path,
            b"{}".to_vec(),
            START,
            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
        );
        request.headers_mut().insert(
            worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
            proof.clone(),
        );
        let app = f.app.clone();
        let barrier = barrier.clone();
        requests.push(tokio::spawn(async move {
            barrier.wait().await;
            app.oneshot(request).await.unwrap()
        }));
    }
    barrier.wait().await;
    let mut statuses = Vec::new();
    for request in requests {
        let response = tokio::time::timeout(BOUND, request).await.unwrap().unwrap();
        let status = response.status();
        assert!(matches!(status, StatusCode::OK | StatusCode::UNAUTHORIZED));
        assert_json(response, status).await;
        statuses.push(status.as_u16());
    }
    statuses.sort();
    assert_eq!(statuses, [200, 401]);
}
