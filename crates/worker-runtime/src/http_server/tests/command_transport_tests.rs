//! Loopback integration: production RemoteWorkdirSession, signed HTTP middleware,
//! command operation handler, local process pipes, and JSON DTOs. Only opening the
//! pre-seeded session is a fixture; no Runtime Worker/materializer is claimed here.

use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use workdir::http::{
    RemoteWorkdirSession, WorkdirHttpAuthorization, WorkdirHttpAuthorizationFuture,
};
use workdir::{CommandOutputRequest, CommandRequest, CommandStream, WorkdirSession};

// Only the selected silent read runs on a virtual clock. HTTP I/O and the real
// command remain on the caller's clock, so advancing the long poll cannot also
// expire the command or race socket readiness.
struct LongPollProbe {
    cursor: u64,
    calls: AtomicUsize,
    observed: tokio::sync::mpsc::UnboundedSender<CommandOutputRequest>,
}

async fn observed_command_operation(
    probe: Option<Arc<LongPollProbe>>,
    state: State<RuntimeHttpState>,
    path: Path<String>,
    auth: Option<Extension<RuntimeAuthContext>>,
    body: Result<Json<WorkdirSessionOperationRequest>, JsonRejection>,
) -> Result<Json<WorkdirSessionOperationResult>, RuntimeHttpWorkdirError> {
    if let Some(probe) = probe
        && let Ok(Json(operation_body)) = &body
        && let WorkdirSessionOperation::CommandOutput(request) = &operation_body.operation
        && request.wait
        && request.cursor == probe.cursor
    {
        probe.observed.send(request.clone()).unwrap();
        if probe.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let cursor = request.cursor;
            return tokio::task::spawn_blocking(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(true)
                    .build()
                    .unwrap()
                    .block_on(async move {
                        let started = tokio::time::Instant::now();
                        let result = tokio::time::timeout(
                            workdir::COMMAND_READ_WAIT + Duration::from_secs(1),
                            run_workdir_session_operation(state, path, auth, body),
                        )
                        .await
                        .expect("production bounded observation must expire within its virtual deadline")?;
                        assert_eq!(started.elapsed(), workdir::COMMAND_READ_WAIT);
                        let WorkdirSessionOperationResult::CommandOutput(output) = &result.0 else {
                            panic!("expected command output");
                        };
                        assert!(output.chunks.is_empty());
                        assert!(output.terminal.is_none());
                        assert_eq!(output.next_cursor, cursor);
                        Ok(result)
                    })
            })
            .await
            .unwrap();
        }
    }
    run_workdir_session_operation(state, path, auth, body).await
}

struct SignedAuthorization {
    identity: RuntimeIdentityMaterial,
    trust: WorkspaceIssuerTrustRecord,
}
impl std::fmt::Debug for SignedAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignedAuthorization")
    }
}
impl WorkdirHttpAuthorization for SignedAuthorization {
    fn bearer_token(
        &self,
        method: String,
        path: String,
        body: Vec<u8>,
    ) -> WorkdirHttpAuthorizationFuture {
        let claims = signed_claims(&self.trust, &method, &path, &body);
        let token =
            issue_workspace_capability_token(&self.identity.signing_key().unwrap(), &claims)
                .unwrap();
        Box::pin(async move { Ok(token) })
    }
}

struct Harness {
    server: tokio::task::JoinHandle<()>,
    session: WorkdirSessionHandle,
    _root: tempfile::TempDir,
    remote: RemoteWorkdirSession,
    client: reqwest::Client,
    operation_url: url::Url,
    authorization: Arc<SignedAuthorization>,
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl Harness {
    async fn raw_operation(&self, operation: serde_json::Value) -> reqwest::Response {
        self.raw_body(serde_json::json!({"operation": operation}))
            .await
    }

    async fn raw_body(&self, request: serde_json::Value) -> reqwest::Response {
        let body = serde_json::to_vec(&request).unwrap();
        let token = self
            .authorization
            .bearer_token(
                "POST".into(),
                self.operation_url.path().into(),
                body.clone(),
            )
            .await
            .unwrap();
        self.client
            .post(self.operation_url.clone())
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    async fn new() -> Self {
        Self::with_environment(tempfile::tempdir().unwrap(), BTreeMap::new()).await
    }

    async fn with_environment(
        root: tempfile::TempDir,
        command_environment: BTreeMap<String, String>,
    ) -> Self {
        Self::with_long_poll_probe(root, command_environment, None).await
    }

    async fn with_long_poll_probe(
        root: tempfile::TempDir,
        command_environment: BTreeMap<String, String>,
        probe: Option<Arc<LongPollProbe>>,
    ) -> Self {
        let session: WorkdirSessionHandle = Arc::new(
            LocalWorkdirSession::materialized_bound_with_environment(
                Workdir::new("wd-transport"),
                root.path().to_path_buf(),
                root.path().to_path_buf(),
                SharedScope::new(Scope::writable(root.path()).unwrap()),
                WorkdirSessionCapabilities::ALL,
                command_environment,
                Vec::new(),
            )
            .with_command_host(workdir::CommandHost::unconfined())
            .unwrap(),
        );
        let identity = RuntimeIdentityMaterial::generate("transport-key").unwrap();
        let trust = workspace_trust(&identity);
        let state = RuntimeHttpState {
            runtime: Runtime::new_memory(),
            local_token: None,
            workspace_auth: Some(Arc::new(workspace_test_auth(vec![trust.clone()]))),
            closed_workdir_sessions: Default::default(),
            workdir_sessions: Arc::new(Mutex::new(HashMap::from([(
                "session-transport".into(),
                RuntimeHttpWorkdirSession {
                    owner: RuntimeWorkspaceScope::new("workspace-a", "https://backend.test"),
                    session: session.clone(),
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
                "/v1/working-directories/{id}/sessions",
                post(|| async {
                    Json(OpenWorkdirSessionResponse {
                        session_id: WorkdirSessionId::new("session-transport").unwrap(),
                        workdir_id: Workdir::new("wd-transport").id().clone(),
                        capabilities: WorkdirSessionCapabilities::ALL,
                        environment: workdir::WorkdirSessionEnvironment::root(
                            WorkdirSessionCapabilities::ALL,
                        ),
                    })
                }),
            )
            .route(
                "/v1/workdir-sessions/{session_id}/operations",
                post(move |state, path, auth, body| {
                    observed_command_operation(probe.clone(), state, path, auth, body)
                }),
            )
            .route(
                "/v1/workdir-sessions/{session_id}",
                delete(close_workdir_session),
            )
            .with_state(state.clone())
            .layer(middleware::from_fn_with_state(state, require_runtime_auth));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base: url::Url = format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            RUNTIME_WORKSPACE_SCOPE_HEADER,
            "workspace-a".parse().unwrap(),
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .default_headers(headers)
            .build()
            .unwrap();
        let authorization = Arc::new(SignedAuthorization { identity, trust });
        let operation_url = base
            .join("/v1/workdir-sessions/session-transport/operations")
            .unwrap();
        let remote = RemoteWorkdirSession::open_with_authorization(
            client.clone(),
            base,
            authorization.clone(),
            Workdir::new("wd-transport").id().clone(),
            OpenWorkdirSessionRequest {
                session_id: WorkdirSessionId::new("session-transport").unwrap(),
                owner_worker_id: None,
                prepared_binding: None,
                source_policy: None,
            },
        )
        .await
        .unwrap();
        Self {
            server,
            session,
            _root: root,
            remote,
            client,
            operation_url,
            authorization,
        }
    }
}

#[tokio::test]
async fn signed_http_operation_failures_keep_each_reference_and_reject_non_reference_text() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let harness = Harness::new().await;
        let first = workdir::diagnostic::OperationRef::fresh();
        let second = workdir::diagnostic::OperationRef::fresh();
        assert_ne!(first, second);
        let operation = serde_json::to_value(WorkdirSessionOperation::Stat(StatRequest {
            path: WorkdirPath::new("private-missing-file-marker").unwrap(),
        }))
        .unwrap();
        let first_request = serde_json::json!({"operation_ref": first, "operation": operation});
        let second_request = serde_json::json!({"operation_ref": second, "operation": operation});
        let (first_response, second_response) = tokio::join!(
            harness.raw_body(first_request),
            harness.raw_body(second_request),
        );
        for (response, reference) in [(first_response, first), (second_response, second)] {
            assert_eq!(response.status().as_u16(), 404);
            let text = response.text().await.unwrap();
            assert!(!text.contains("private-missing-file-marker"));
            let failure: WorkdirTransportError = serde_json::from_str(&text).unwrap();
            assert_eq!(failure.operation_ref, Some(reference));
            assert_eq!(failure.code, WorkdirTransportErrorCode::NotFound);
        }
        let response = harness
            .raw_body(serde_json::json!({"operation": operation}))
            .await;
        assert_eq!(response.status().as_u16(), 404);
        let failure: WorkdirTransportError = response.json().await.unwrap();
        let fresh = failure
            .operation_ref
            .expect("old callers get a fresh safe reference");
        assert_ne!(fresh, first);
        assert_ne!(fresh, second);
        let response = harness
            .raw_body(serde_json::json!({
                "operation_ref": "private-not-a-reference-marker",
                "operation": operation,
            }))
            .await;
        assert_eq!(response.status().as_u16(), 400);
        let text = response.text().await.unwrap();
        assert!(!text.contains("private-not-a-reference-marker"));
        assert!(!text.contains("private-missing-file-marker"));
    })
    .await
    .expect("bounded signed HTTP diagnostic checks");
}

#[tokio::test]
async fn real_http_bounded_observation_returns_empty_without_expiring_or_restarting_command() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (observed, mut polls) = tokio::sync::mpsc::unbounded_channel();
        let probe = Arc::new(LongPollProbe {
            cursor: b"ready".len() as u64,
            calls: AtomicUsize::new(0),
            observed,
        });
        let harness = Harness::with_long_poll_probe(
            tempfile::tempdir().unwrap(),
            BTreeMap::new(),
            Some(probe.clone()),
        ).await;
        let handle = harness
            .remote
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: 1024,
                command: "printf ready; while [ ! -e release ]; do sleep 0.05; done; printf after; printf err >&2; exit 7".into(),
                timeout_secs: 40,
                cwd: WorkdirPath::root(),
                tool_call_id: None,
            })
            .await
            .unwrap();
        let mut request = CommandOutputRequest {
            handle,
            cursor: 0,
            limit: 1024,
            wait: true,
        };
        let ready = harness.remote.command_output(request.clone()).await.unwrap();
        assert_eq!(ready.chunks.iter().flat_map(|c| c.bytes.iter().copied()).collect::<Vec<_>>(), b"ready");
        assert!(ready.terminal.is_none());
        request.cursor = ready.next_cursor;

        // The healthy empty observation is returned to the caller. No hidden
        // client loop spends the command lifetime waiting for output; the caller
        // retains the exact handle and cursor for continuation or cancellation.
        let empty = harness.remote.command_output(request.clone()).await.unwrap();
        assert_eq!(polls.recv().await.unwrap(), request);
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        assert!(empty.chunks.is_empty());
        assert!(empty.terminal.is_none());
        assert_eq!(empty.next_cursor, request.cursor);
        assert_eq!(harness.remote.command_status(request.handle.clone()).await.unwrap(), workdir::CommandStatus::Running);
        std::fs::write(harness._root.path().join("release"), b"").unwrap();
        let mut page = harness.remote.command_output(request.clone()).await.unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let terminal = loop {
            // Only byte/terminal pages are retained; empty observations must not
            // stick to the cursor and suppress later output.
            if !page.chunks.is_empty() || page.terminal.is_some() {
                assert_eq!(harness.remote.command_output(request.clone()).await.unwrap(), page);
            }
            for chunk in &page.chunks {
                assert_eq!(chunk.sequence, request.cursor);
                request.cursor += chunk.bytes.len() as u64;
                match chunk.stream {
                    CommandStream::Stdout => stdout.extend_from_slice(&chunk.bytes),
                    CommandStream::Stderr => stderr.extend_from_slice(&chunk.bytes),
                }
            }
            assert_eq!(page.next_cursor, request.cursor);
            if let Some(terminal) = page.terminal {
                break terminal;
            }
            page = harness.remote.command_output(request.clone()).await.unwrap();
        };
        assert_eq!(stdout, b"after");
        assert_eq!(stderr, b"err");
        assert_eq!(terminal.status, workdir::CommandStatus::Failed);
        assert_eq!(terminal.exit_code, Some(7));
        harness.remote.close().await.unwrap();
    })
    .await
    .expect("bounded long-poll continuation over HTTP");
}

#[tokio::test]
async fn real_http_spawn_failure_preserves_safe_cause_counts_and_terminal_replay() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let root = tempfile::tempdir().unwrap();
        let missing_path = root.path().join("private-spawn-path-must-not-exist");
        assert!(!missing_path.exists());
        let private_path = missing_path.to_str().unwrap().to_owned();
        let environment_secret = "spawn-environment-secret-must-not-leak";
        let command_secret = "spawn-command-secret-must-not-leak";
        let tool_call_secret = "spawn-tool-call-secret-must-not-leak";
        // This is an OS spawn failure in the production local provider, not a
        // fabricated terminal: PATH contains no bash. The test process environment
        // is untouched, so parallel command tests retain their normal PATH.
        let harness = Harness::with_environment(
            root,
            BTreeMap::from([
                ("PATH".into(), private_path.clone()),
                ("PRIVATE_AUTH_TOKEN".into(), environment_secret.into()),
            ]),
        )
        .await;
        let command = format!("printf '{command_secret}'; printf ran > must-not-run");
        let handle = harness
            .remote
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: 1024,
                command: command.clone(),
                timeout_secs: 5,
                cwd: WorkdirPath::root(),
                tool_call_id: Some(tool_call_secret.into()),
            })
            .await
            .unwrap();
        let request = CommandOutputRequest {
            handle,
            cursor: 0,
            limit: 16,
            wait: true,
        };
        let page = harness.remote.command_output(request.clone()).await.unwrap();
        assert!(page.chunks.is_empty());
        assert_eq!(page.next_cursor, 0);
        let terminal = page.terminal.as_ref().expect("spawn failure is terminal");
        assert_eq!(terminal.status, workdir::CommandStatus::Failed);
        assert_eq!(terminal.exit_code, None);
        assert_eq!(
            terminal.process_failure,
            Some(workdir::CommandFailure {
                stage: workdir::CommandFailureStage::Spawn,
                reason: workdir::CommandIoErrorKind::NotFound,
                os_code: Some(libc::ENOENT),
            })
        );
        assert_eq!(
            terminal.output_collection,
            workdir::CommandOutputCollection::NotStarted
        );
        assert_eq!(terminal.stdout_bytes, 0);
        assert_eq!(terminal.stderr_bytes, 0);
        assert_eq!(terminal.stdout_delivered_bytes, 0);
        assert_eq!(terminal.stderr_delivered_bytes, 0);
        assert_eq!(terminal.truncation_reason, None);

        // A zero-byte terminal page remains replayable at its unchanged cursor;
        // neither a retry nor a smaller nonwaiting read changes its accounting.
        assert_eq!(
            harness.remote.command_output(request.clone()).await.unwrap(),
            page
        );
        let replay_request = CommandOutputRequest {
            wait: false,
            limit: 1,
            ..request
        };
        assert_eq!(
            harness
                .remote
                .command_output(replay_request.clone())
                .await
                .unwrap(),
            page
        );
        let response = harness
            .raw_operation(
                serde_json::to_value(WorkdirSessionOperation::CommandOutput(
                    replay_request.clone(),
                ))
                .unwrap(),
            )
            .await;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body = response.text().await.unwrap();
        for secret in [
            private_path.as_str(),
            harness._root.path().to_str().unwrap(),
            "private-spawn-path-must-not-exist",
            "PRIVATE_AUTH_TOKEN",
            environment_secret,
            command_secret,
            command.as_str(),
            tool_call_secret,
        ] {
            assert!(
                !body.contains(secret),
                "private input leaked into HTTP terminal"
            );
        }
        let wire: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "operation": "command_output",
                "result": {
                    "chunks": [],
                    "next_cursor": 0,
                    "terminal": {
                        "status": "failed",
                        "exit_code": null,
                        "signal": null,
                        "resource_outcome": {"kind": "unconfined"},
                        "process_failure": {"stage": "spawn", "reason": "not_found", "os_code": libc::ENOENT},
                        "output_collection": {"state": "not_started"},
                        "stdout_bytes": 0,
                        "stderr_bytes": 0,
                        "stdout_delivered_bytes": 0,
                        "stderr_delivered_bytes": 0,
                        "truncation_reason": null
                    }
                }
            })
        );
        assert_eq!(
            harness.remote.command_output(replay_request).await.unwrap(),
            page
        );
        // Exercise the same real spawn failure through Bash, not a terminal
        // fixture. Opening another remote client reuses the pre-seeded provider
        // session and still passes through the signed HTTP middleware.
        let bash_remote: WorkdirSessionHandle = Arc::new(
            RemoteWorkdirSession::open_with_authorization(
                harness.client.clone(),
                harness.operation_url.join("/").unwrap(),
                harness.authorization.clone(),
                Workdir::new("wd-transport").id().clone(),
                OpenWorkdirSessionRequest {
                    session_id: WorkdirSessionId::new("session-transport").unwrap(),
                    owner_worker_id: None,
                    prepared_binding: None,
                    source_policy: None,
                },
            )
            .await
            .unwrap(),
        );
        let view = tools::bash_output::BashOutputView::new();
        let (_, bash) = tools::bash_tool(bash_remote, view.clone())();
        let input = serde_json::json!({
            "command": command,
            "cwd": ".",
            "timeout": 5
        })
        .to_string();
        let output = bash
            .execute(
                &input,
                agen::tool::ToolExecutionContext::new(tool_call_secret, "http-spawn-attempt", 0),
            )
            .await
            .expect("Bash returns a structured failed-command result");
        let content = output.content.as_deref().expect("Bash ToolOutput body");
        let tool_body: serde_json::Value = serde_json::from_str(content).unwrap();
        assert_eq!(tool_body["stdout_preview"], "");
        assert_eq!(tool_body["stderr_preview"], "");
        assert_eq!(tool_body["preview_omitted"], false);
        assert_eq!(
            tool_body["output"]["terminal"],
            serde_json::json!({
                "status": "failed",
                "exit_code": null,
                "signal": null,
                "resource_outcome": {"kind": "unconfined"},
                "process_failure": {"stage": "spawn", "reason": "not_found", "os_code": libc::ENOENT},
                "output_collection": {"state": "not_started"},
                "transport_complete": false
            })
        );
        let output_id = tool_body["output"]["id"].as_str().unwrap();
        let retained = view.metadata(output_id).expect("retained spawn failure");
        assert_eq!(retained.terminal.status, Some(workdir::CommandStatus::Failed));
        assert_eq!(retained.terminal.exit_code, None);
        assert_eq!(retained.terminal.process_failure, terminal.process_failure);
        assert_eq!(
            retained.terminal.output_collection,
            Some(workdir::CommandOutputCollection::NotStarted)
        );
        assert!(!retained.terminal.transport_complete);
        assert_eq!(retained.stdout_saved, 0);
        assert_eq!(retained.stderr_saved, 0);
        assert_eq!(retained.stdout_seen, 0);
        assert_eq!(retained.stderr_seen, 0);
        assert_eq!(retained.stdout_delivered, 0);
        assert_eq!(retained.stderr_delivered, 0);
        assert!(!retained.storage_truncated);
        assert!(retained.retention_limit.is_none());
        assert_eq!(retained.transport_truncation, None);
        let retained_wire = serde_json::to_value(&retained).unwrap();
        assert_eq!(retained_wire, tool_body["output"]);
        for stream in [CommandStream::Stdout, CommandStream::Stderr] {
            assert_eq!(view.read(output_id, stream, 0, 1), Some(Vec::new()));
        }
        for secret in [
            private_path.as_str(),
            harness._root.path().to_str().unwrap(),
            "private-spawn-path-must-not-exist",
            "PRIVATE_AUTH_TOKEN",
            environment_secret,
            command_secret,
            command.as_str(),
            tool_call_secret,
        ] {
            assert!(
                !content.contains(secret),
                "private input leaked into Bash ToolOutput body"
            );
        }
        assert!(!harness._root.path().join("must-not-run").exists());
        harness.remote.close().await.unwrap();
        assert!(harness.session.command_snapshot().is_empty());
        assert_eq!(
            serde_json::to_value(view.metadata(output_id).unwrap()).unwrap(),
            retained_wire
        );
    })
    .await
    .expect("bounded real spawn failure over signed HTTP");
}

#[tokio::test]
async fn real_http_closed_session_retains_failure_reason() {
    let harness = Harness::new().await;
    let handle = harness
        .remote
        .start_command(CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            transport_byte_budget: 1024,
            command: "printf done".into(),
            timeout_secs: 5,
            cwd: WorkdirPath::root(),
            tool_call_id: None,
        })
        .await
        .unwrap();
    // Keep the HTTP session identity registered, but close the underlying provider.
    harness.session.close().await.unwrap();
    let error = harness
        .remote
        .command_output(CommandOutputRequest {
            handle,
            cursor: 0,
            limit: 16,
            wait: true,
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.failure_reason(),
        Some(workdir::WorkdirFailureReason::SessionClosed)
    );
    assert!(matches!(
        error.classification_source(),
        workdir::WorkdirError::Unavailable(_)
    ));
}

#[tokio::test]
async fn real_http_command_pages_preserve_binary_streams_replay_and_nonzero_exit() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let harness = Harness::new().await;
        let handle = harness.remote.start_command(CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            transport_byte_budget: workdir::MAX_COMMAND_TRANSPORT_BYTES,
            command: "head -c 2097152 /dev/zero | tr '\\0' x; printf '\\342\\202\\254\\377\\000'; printf 'stderr\\346\\227\\245' >&2; exit 9".into(),
            timeout_secs: 15, cwd: WorkdirPath::root(), tool_call_id: Some("http-tool-call".into()),
        }).await.unwrap();
        let mut cursor = 0;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let terminal = loop {
            let request = CommandOutputRequest { handle: handle.clone(), cursor, limit: 16384, wait: true };
            let page = harness.remote.command_output(request.clone()).await.unwrap();
            assert_eq!(harness.remote.command_output(request).await.unwrap(), page);
            assert!(page.chunks.iter().map(|chunk| chunk.bytes.len()).sum::<usize>() <= 16384);
            for chunk in page.chunks {
                assert_eq!(chunk.sequence, cursor);
                cursor += chunk.bytes.len() as u64;
                let target = match chunk.stream { CommandStream::Stdout => &mut stdout, CommandStream::Stderr => &mut stderr };
                assert_eq!(chunk.offset, target.len() as u64);
                target.extend(chunk.bytes);
            }
            assert_eq!(cursor, page.next_cursor);
            if let Some(terminal) = page.terminal { break terminal; }
        };
        let mut expected = vec![b'x'; 2097152];
        expected.extend_from_slice(b"\xe2\x82\xac\xff\0");
        assert_eq!(stdout, expected);
        assert_eq!(stderr, b"stderr\xe6\x97\xa5");
        assert_eq!(terminal.status, workdir::CommandStatus::Failed);
        assert_eq!(terminal.exit_code, Some(9));
        assert_eq!(terminal.process_failure, None);
        assert_eq!(
            terminal.output_collection,
            workdir::CommandOutputCollection::Complete
        );
        assert!(harness.remote.command_output(CommandOutputRequest { handle, cursor: 0, limit: 1, wait: false }).await.is_err());
        harness.remote.close().await.unwrap();
        assert!(harness.session.command_snapshot().is_empty());
    }).await.expect("bounded HTTP command transport");
}

#[tokio::test]
async fn real_http_cancel_drains_tail_before_terminal_and_timeout_is_distinct() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let harness = Harness::new().await;
        for (command, timeout, cancel, expected) in [
            (
                "printf ready; exec yes x",
                10,
                true,
                workdir::CommandStatus::Cancelled,
            ),
            (
                "printf ready; exec tail -f /dev/null",
                1,
                false,
                workdir::CommandStatus::TimedOut,
            ),
        ] {
            let handle = harness
                .remote
                .start_command(CommandRequest {
                    start_id: uuid::Uuid::now_v7().to_string(),
                    transport_byte_budget: workdir::MAX_COMMAND_TRANSPORT_BYTES,
                    command: command.into(),
                    timeout_secs: timeout,
                    cwd: WorkdirPath::root(),
                    tool_call_id: None,
                })
                .await
                .unwrap();
            let mut cursor = 0;
            let first = harness
                .remote
                .command_output(CommandOutputRequest {
                    handle: handle.clone(),
                    cursor,
                    limit: 5,
                    wait: true,
                })
                .await
                .unwrap();
            assert_eq!(
                first
                    .chunks
                    .iter()
                    .flat_map(|chunk| chunk.bytes.iter().copied())
                    .collect::<Vec<_>>(),
                b"ready"
            );
            cursor = first.next_cursor;
            if cancel {
                harness.remote.cancel_command(handle.clone()).await.unwrap();
            } else {
                // Readiness is observed over HTTP before expiring the process deadline.
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(timeout)).await;
                tokio::time::resume();
            }
            loop {
                let page = harness
                    .remote
                    .command_output(CommandOutputRequest {
                        handle: handle.clone(),
                        cursor,
                        limit: workdir::MAX_COMMAND_READ_BYTES,
                        wait: true,
                    })
                    .await
                    .unwrap();
                cursor = page.next_cursor;
                if let Some(terminal) = page.terminal {
                    assert_eq!(terminal.status, expected);
                    break;
                }
            }
        }
        harness.remote.close().await.unwrap();
    })
    .await
    .expect("bounded cancellation and timeout over HTTP");
}

#[tokio::test]
async fn real_http_command_budget_bounds_unique_payload_and_reports_larger_seen_totals() {
    tokio::time::timeout(Duration::from_secs(20), async {
        let harness = Harness::new().await;
        for budget in [0, 12345] {
            let handle = harness
                .remote
                .start_command(CommandRequest {
                    start_id: uuid::Uuid::now_v7().to_string(),
                    command: "head -c 1048576 /dev/zero; head -c 65536 /dev/zero >&2; exit 9"
                        .into(),
                    timeout_secs: 10,
                    transport_byte_budget: budget,
                    cwd: WorkdirPath::root(),
                    tool_call_id: None,
                })
                .await
                .unwrap();
            let mut cursor = 0;
            let mut delivered = [0_u64; 2];
            let terminal = loop {
                let request = CommandOutputRequest {
                    handle: handle.clone(),
                    cursor,
                    limit: 997,
                    wait: true,
                };
                let page = harness
                    .remote
                    .command_output(request.clone())
                    .await
                    .unwrap();
                assert_eq!(harness.remote.command_output(request).await.unwrap(), page);
                for chunk in page.chunks {
                    assert_eq!(chunk.sequence, cursor);
                    cursor += chunk.bytes.len() as u64;
                    let index = match chunk.stream {
                        CommandStream::Stdout => 0,
                        CommandStream::Stderr => 1,
                    };
                    assert_eq!(chunk.offset, delivered[index]);
                    delivered[index] += chunk.bytes.len() as u64;
                }
                assert_eq!(cursor, page.next_cursor);
                assert!(
                    cursor <= budget,
                    "RemoteWorkdirSession must not receive bytes beyond budget"
                );
                if let Some(terminal) = page.terminal {
                    break terminal;
                }
            };
            assert_eq!(cursor, budget);
            assert_eq!(terminal.stdout_bytes, 1048576);
            assert_eq!(terminal.stderr_bytes, 65536);
            assert_eq!(terminal.stdout_delivered_bytes, delivered[0]);
            assert_eq!(terminal.stderr_delivered_bytes, delivered[1]);
            assert_eq!(
                terminal.truncation_reason,
                Some(workdir::CommandOutputTruncation::ByteBudget)
            );
            assert_eq!(terminal.status, workdir::CommandStatus::Failed);
            assert_eq!(terminal.exit_code, Some(9));
            assert_eq!(terminal.process_failure, None);
            assert_eq!(
                terminal.output_collection,
                workdir::CommandOutputCollection::Complete
            );
            assert!(
                harness
                    .remote
                    .command_output(CommandOutputRequest {
                        handle: handle.clone(),
                        cursor: budget + 1,
                        limit: 1,
                        wait: false,
                    })
                    .await
                    .is_err()
            );
            if budget > 0 {
                assert!(
                    harness
                        .remote
                        .command_output(CommandOutputRequest {
                            handle,
                            cursor: 0,
                            limit: 1,
                            wait: false,
                        })
                        .await
                        .is_err()
                );
            }
        }
        harness.remote.close().await.unwrap();
    })
    .await
    .expect("bounded HTTP byte-budget transport");
}

#[tokio::test]
async fn real_http_rejects_invalid_or_legacy_budget_requests_before_process_start() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let harness = Harness::new().await;
        let request = CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            command: "touch must-not-exist".into(),
            timeout_secs: 1,
            transport_byte_budget: workdir::MAX_COMMAND_TRANSPORT_BYTES + 1,
            cwd: WorkdirPath::root(),
            tool_call_id: None,
        };
        let oversize =
            serde_json::to_value(WorkdirSessionOperation::CommandStart(request)).unwrap();
        assert_eq!(
            harness.raw_operation(oversize.clone()).await.status(),
            reqwest::StatusCode::BAD_REQUEST
        );
        let mut missing = oversize.clone();
        // CommandStart is externally tagged by operation / request.
        let object = missing.as_object_mut().unwrap();
        let request = object.get_mut("request").unwrap().as_object_mut().unwrap();
        request.remove("transport_byte_budget");
        assert_eq!(
            harness.raw_operation(missing).await.status(),
            reqwest::StatusCode::BAD_REQUEST
        );
        let mut legacy = oversize;
        let request = legacy["request"].as_object_mut().unwrap();
        request.insert("transport_byte_budget".into(), serde_json::json!(0));
        request.insert("spill_dir".into(), serde_json::json!("/private/host"));
        assert_eq!(
            harness.raw_operation(legacy).await.status(),
            reqwest::StatusCode::BAD_REQUEST
        );
        assert!(!harness._root.path().join("must-not-exist").exists());
        harness.remote.close().await.unwrap();
    })
    .await
    .expect("bounded HTTP budget admission");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn signed_remote_capacity_measures_provider_and_keeps_atomic_scope_layers() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("visible")).unwrap();
        std::fs::create_dir(root.path().join("private")).unwrap();
        let harness = Harness::with_environment(root, BTreeMap::new()).await;
        let request = workdir::FilesystemCapacityRequest {
            path: WorkdirPath::new("visible").unwrap(),
        };
        let local = harness
            .session
            .filesystem_capacity(request.clone())
            .await
            .unwrap();
        let remote = harness
            .remote
            .filesystem_capacity(request.clone())
            .await
            .unwrap();
        assert_eq!(remote.path, local.path);
        assert_eq!(remote.total_bytes, local.total_bytes);
        assert_eq!(
            remote.inodes.as_ref().map(|value| &value.total),
            local.inodes.as_ref().map(|value| &value.total)
        );
        let rule = workdir::WorkdirToolScopeRule {
            target: WorkdirPath::new("visible").unwrap(),
            recursive: true,
            permission: workdir::WorkdirToolScopePermission::Read,
            symlink_policy: manifest::SymlinkPolicy::Resolved,
        };
        let mut checked = workdir::CheckedFilesystemCapacityRequest::new(request);
        checked.scope_layers.push(vec![rule]);
        harness
            .remote
            .checked_filesystem_capacity(checked.clone())
            .await
            .unwrap();
        checked.request.path = WorkdirPath::new("private").unwrap();
        let error = harness
            .remote
            .checked_filesystem_capacity(checked)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error.classification_source(),
                workdir::WorkdirError::OutOfScope(_)
            ),
            "{error:?}"
        );
        assert_eq!(
            error.denial_reason(),
            Some(workdir::WorkdirDenialReason::CheckoutTargetDenied)
        );
        harness.remote.close().await.unwrap();
    })
    .await
    .expect("bounded signed HTTP capacity roundtrip");
}
