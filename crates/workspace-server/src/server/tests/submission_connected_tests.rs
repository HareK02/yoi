//! Public WorkerSendInput -> signed Backend -> Embedded/RuntimeHTTP Controller ->
//! authorized capture over a new protocol connection. Real grants and FsStore;
//! only the external model is substituted. Run in the normal Server lib suite.
use super::*;
use agen::tool::{Tool, ToolExecutionContext};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
struct CountModel(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl agen::llm_client::LlmClient for CountModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        use agen::llm_client::event::{Event, StopReason};
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Box::pin(futures::stream::iter([
            Ok(Event::text_block_start(0)),
            Ok(Event::text_delta(0, "Recorded.")),
            Ok(Event::text_block_stop(0, Some(StopReason::EndTurn))),
        ])))
    }
}

struct EmbeddedFixture {
    api: WorkspaceApi,
    base: String,
    _server: AuthorizationCallbackServer,
    _root: tempfile::TempDir,
}
impl EmbeddedFixture {
    async fn new(model: CountModel) -> Self {
        let root = super::super::restored_parent_control_tests::connected_restore_tempdir();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut config = test_server_config(root.path());
        config.repositories.clear();
        config.backend_base_url = Some(base.clone());
        let control = Arc::new(test_control_store(&config));
        seed_test_registered_workspace(control.as_ref(), &config)
            .await
            .unwrap();
        let api = WorkspaceApi::new_with_embedded_configurators(
            config,
            control,
            HostExecutors::default(),
            |f| f.with_spawn_model_client_factory(move || Box::new(model.clone())),
            |_| {},
        )
        .await
        .unwrap();
        let server = AuthorizationCallbackServer::start(listener, build_router(api.clone()));
        Self {
            api,
            base,
            _server: server,
            _root: root,
        }
    }
}

async fn spawn(api: &WorkspaceApi, runtime: &str, name: &str) -> RuntimeWorkerRef {
    let Json(result) = create_workspace_worker_as_owner(
        State(api.clone()),
        HeaderMap::new(),
        Json(CreateWorkspaceWorkerRequest {
            runtime_id: runtime.into(),
            display_name: name.into(),
            singleton_key: None,
            profile: Some("project:authority-editor".into()),
            initial_submit: vec![],
            workdir_attachments: vec![],
            feature_connections: Default::default(),
            control_operation_id: Some(uuid::Uuid::now_v7().to_string()),
            authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: None,
            },
        }),
    )
    .await
    .unwrap();
    RuntimeWorkerRef::new(result.runtime_id, result.worker_id)
}
fn client(
    base: &str,
    identity: &RuntimeIdentityMaterial,
    parent: &RuntimeWorkerRef,
) -> Arc<dyn worker::WorkspaceClient> {
    Arc::new(
        worker_runtime::worker_source::RuntimeOwnedWorkspaceClient::new(
            TEST_WORKSPACE_ID,
            base,
            &parent.runtime_id,
            &parent.worker_id,
        )
        .with_runtime_request_source(identity, base),
    )
}
async fn capture(
    client: Arc<dyn worker::WorkspaceClient>,
    target: &RuntimeWorkerRef,
) -> worker::WorkspaceResponse {
    let target = target.clone();
    tokio::task::spawn_blocking(move || {
        client.execute_server_operation(worker::WorkspaceServerOperation::WorkerObservationCapture(
            server_api::WorkerObservationSubjectRef::RuntimeWorker {
                runtime_id: target.runtime_id,
                worker_id: target.worker_id,
            },
        ))
    })
    .await
    .unwrap()
    .unwrap()
}
async fn observed(
    client: Arc<dyn worker::WorkspaceClient>,
    target: &RuntimeWorkerRef,
    receipt: &runtime_api::WorkerSubmissionAck,
    expected: protocol::SubmissionOutcome,
) -> protocol::SessionSnapshot {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        // The endpoint opens and drops a new authorized protocol connection on
        // each capture. No live event receiver is used to recover the result.
        let response = capture(client.clone(), target).await;
        assert_eq!(response.status, 200, "{}", response.body);
        let snapshot: server_api::WorkerObservationCaptureResponse =
            serde_json::from_str(&response.body).unwrap();
        if let Some(outcome) = snapshot
            .session
            .pending_submissions
            .outcomes
            .iter()
            .find(|o| o.submission_request_id == receipt.submission_request_id)
        {
            assert_eq!(outcome.submission_id, receipt.submission_id);
            if outcome.outcome == expected {
                return snapshot.session;
            }
            assert_eq!(outcome.outcome, protocol::SubmissionOutcome::Accepted);
        }
        assert!(Instant::now() < deadline, "outcome missing: {:?}", receipt);
        tokio::task::yield_now().await;
    }
}
async fn observe_completed_turn(
    client: Arc<dyn worker::WorkspaceClient>,
    target: &RuntimeWorkerRef,
    count: usize,
) -> protocol::SessionSnapshot {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let response = capture(client.clone(), target).await;
        assert_eq!(response.status, 200, "{}", response.body);
        let snapshot: server_api::WorkerObservationCaptureResponse =
            serde_json::from_str(&response.body).unwrap();
        let recorded = snapshot.session.entries.iter().filter(|entry| matches!(&entry.data,
            protocol::SessionSnapshotEntryData::Message { role: protocol::SessionMessageRole::Assistant, content }
                if content.iter().any(|part| matches!(part, protocol::SessionContentPart::Text { text } if text == "Recorded."))
        )).count();
        if recorded == count {
            return snapshot.session;
        }
        assert!(Instant::now() < deadline, "missing committed model result");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn send(
    tool: &Arc<dyn Tool>,
    target: &RuntimeWorkerRef,
    request: &str,
    segments: Vec<protocol::Segment>,
    expect_active_refusal: bool,
) -> runtime_api::WorkerSubmissionAck {
    use agen::tool::ToolError;
    let result = tool.execute(
        &json!({
            "target":{"kind":"runtime_worker","runtime_id":target.runtime_id,"worker_id":target.worker_id},
            "content":"submission marker",
            "segments":(!segments.is_empty()).then_some(segments),
            "submission_request_id":request,
        }).to_string(),
        ToolExecutionContext::new(request,"submit-caller",0),
    ).await;
    let result: server_api::RuntimeWorkerInputResult = if expect_active_refusal {
        let ToolError::ExecutionFailure(output) =
            result.expect_err("active Flow must be refused in the first tool response")
        else {
            panic!("expected structured refusal");
        };
        let text = output.content.as_deref().unwrap();
        assert!(!text.contains("submission marker"));
        assert!(!text.contains("workspace:example"));
        let failure: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(failure["boundary"], "execution");
        let result: server_api::RuntimeWorkerInputResult =
            serde_json::from_value(failure["result"].clone()).unwrap();
        assert_eq!(
            result.disposition,
            server_api::WorkerInputDisposition::Rejected
        );
        assert_eq!(result.state, server_api::WorkerOperationState::Rejected);
        assert_eq!(result.diagnostics.len(), 1);
        let diagnostic = &result.diagnostics[0];
        assert_eq!(diagnostic.code, "active_flow");
        assert!(diagnostic.message.contains("ordinary text message"));
        assert!(diagnostic.message.len() < 256);
        result
    } else {
        let output = result.unwrap();
        let result: server_api::RuntimeWorkerInputResult =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(
            result.disposition,
            server_api::WorkerInputDisposition::Accepted
        );
        result
    };
    let receipt = result
        .submission
        .expect("public caller must receive correlation");
    assert!(!receipt.submission_request_id.is_empty());
    assert!(!receipt.submission_id.is_empty());
    receipt
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn embedded_public_submit_failure_is_correlated_after_caller_reconnect() {
    exercise(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn remote_public_submit_failure_is_correlated_after_caller_reconnect() {
    exercise(true).await;
}

async fn exercise(remote: bool) {
    crate::restore_test_environment::require_restore_test_environment();
    let model = CountModel::default();
    let calls = model.0.clone();
    let remote_fixture = if remote {
        Some(ConnectedWorkerHarness::start(model.clone()).await)
    } else {
        None
    };
    let embedded_fixture = if remote {
        None
    } else {
        Some(EmbeddedFixture::new(model).await)
    };
    let (api, base, identity, runtime) = if let Some(f) = remote_fixture.as_ref() {
        (
            &f.api,
            f.backend_url.as_str(),
            &f.identity,
            CONNECTED_RUNTIME,
        )
    } else {
        let f = embedded_fixture.as_ref().unwrap();
        (
            &f.api,
            f.base.as_str(),
            &*EMBEDDED_RUNTIME_REQUEST_IDENTITY,
            EMBEDDED_WORKER_RUNTIME_ID,
        )
    };
    install_subject_profiles(api, "workspace_read");
    api.store.put_flow_source_for_kind(TEST_WORKSPACE_ID,FlowSourceKind::Workspace,"flows/example.dcdl",r#"{
        schema_version=1; name="example"; initial="complete";
        states={complete={instructions="Continue."; transitions.finish={target="done";condition="Explicitly finished.";};};done={instructions="Done.";terminal=true;};};
    }"#,"2026-12-02T00:00:00Z").unwrap();
    let parent = spawn(api, runtime, "Submit caller").await;
    let active = spawn(api, runtime, "Active Flow").await;
    let invalid = spawn(api, runtime, "Resolution failure").await;
    for (i, target) in [&active, &invalid].iter().enumerate() {
        api.store
            .create_worker_control_grant(&WorkerControlGrantRecord {
                workspace_id: TEST_WORKSPACE_ID.into(),
                grant_id: format!("submit-control-{i}"),
                controller: parent.clone(),
                subject: (*target).clone(),
                relation: "spawned".into(),
                origin: "test".into(),
                permissions: vec!["send_input".into(), "observe".into()],
                operation_id: format!("submit-control-{i}"),
                created_at: now_registry_timestamp(),
                revoked_at: None,
            })
            .unwrap();
    }
    let root = tempfile::tempdir().unwrap();
    let sender = client(base, identity, &parent);
    let tools = super::super::restored_parent_control_tests::tools_for_restored_client(
        root.path(),
        sender.clone(),
    )
    .await;
    let start = send(
        &tools["WorkerSendInput"],
        &active,
        "start-flow",
        vec![protocol::Segment::Flow {
            selector: "workspace:example".into(),
        }],
        false,
    )
    .await;
    assert_eq!(start.outcome, protocol::SubmissionOutcome::Accepted);
    assert_eq!(start.disposition, protocol::SubmissionDisposition::Started);
    let started = observed(
        sender.clone(),
        &active,
        &start,
        protocol::SubmissionOutcome::InputCommitted,
    )
    .await;
    // An accepted receipt is not model completion. Observe the committed model
    // response separately before sending the active-Flow contrast.
    let completed = observe_completed_turn(sender.clone(), &active, 1).await;
    assert!(completed.entries.starts_with(&started.entries));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    for (target, selector, reason) in [
        (
            &active,
            "workspace:example",
            protocol::SubmissionFailureReason::ActiveFlow,
        ),
        (
            &invalid,
            "invalid-selector PRIVATE_MARKER",
            protocol::SubmissionFailureReason::FlowResolution,
        ),
    ] {
        let request = format!("failed-{}", target.worker_id);
        let segments = vec![protocol::Segment::Flow {
            selector: selector.into(),
        }];
        let before = capture(sender.clone(), target).await;
        assert_eq!(before.status, 200, "{}", before.body);
        let before: server_api::WorkerObservationCaptureResponse =
            serde_json::from_str(&before.body).unwrap();
        let active_refusal = reason == protocol::SubmissionFailureReason::ActiveFlow;
        let receipt = send(
            &tools["WorkerSendInput"],
            target,
            &request,
            segments.clone(),
            active_refusal,
        )
        .await;
        let expected = protocol::SubmissionOutcome::FailedBeforeCommit { reason };
        assert_eq!(
            receipt.outcome,
            if active_refusal {
                expected
            } else {
                protocol::SubmissionOutcome::Accepted
            }
        );
        let after = observed(sender.clone(), target, &receipt, expected).await;
        assert_eq!(
            after.entries, before.session.entries,
            "failed input must not become a user turn"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "precommit failure must not call model"
        );
        // New caller transport, same authenticated source and explicit request.
        let reconnected = client(base, identity, &parent);
        observed(reconnected.clone(), target, &receipt, expected).await;
        let new_root = tempfile::tempdir().unwrap();
        let new_tools = super::super::restored_parent_control_tests::tools_for_restored_client(
            new_root.path(),
            reconnected.clone(),
        )
        .await;
        let replay = send(
            &new_tools["WorkerSendInput"],
            target,
            &request,
            segments,
            active_refusal,
        )
        .await;
        assert_eq!(replay.submission_request_id, receipt.submission_request_id);
        assert_eq!(replay.submission_id, receipt.submission_id);
        assert_eq!(replay.disposition, receipt.disposition);
        assert_eq!(
            replay.outcome, expected,
            "replay must expose advanced outcome, not frozen Ack"
        );
        let final_snapshot = observed(reconnected.clone(), target, &replay, expected).await;
        assert_eq!(final_snapshot.entries, before.session.entries);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "retry must never execute failed input"
        );
    }
    let continued = send(
        &tools["WorkerSendInput"],
        &active,
        "ordinary-continuation",
        vec![],
        false,
    )
    .await;
    assert_eq!(continued.outcome, protocol::SubmissionOutcome::Accepted);
    observed(
        sender.clone(),
        &active,
        &continued,
        protocol::SubmissionOutcome::InputCommitted,
    )
    .await;
    observe_completed_turn(sender.clone(), &active, 2).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    api.store
        .revoke_worker_control_grant(
            TEST_WORKSPACE_ID,
            "submit-control-0",
            &now_registry_timestamp(),
        )
        .unwrap();
    // The production client fails on non-success. Inspect the same signed HTTP
    // endpoint raw to assert the exact authorization response and non-disclosure.
    let (denied_status, denied) = connected_worker_request(base, identity, &parent, "POST",
        &format!("/api/w/{TEST_WORKSPACE_ID}/worker-observation/session"),
        &json!({"kind":"runtime_worker","runtime_id":active.runtime_id,"worker_id":active.worker_id})).await;
    assert_eq!(denied_status, StatusCode::NOT_FOUND);
    assert!(!denied.to_string().contains(&start.submission_id));
    for target in [&parent, &active, &invalid] {
        WorkspaceWorker::resolve(api, &target.runtime_id, &target.worker_id)
            .unwrap()
            .stop(
                &WorkerOperationContext::Backend,
                WorkerLifecycleRequest {
                    stop_intent: None,
                    reason: Some("fixture cleanup".into()),
                },
            )
            .await
            .unwrap();
    }
    shutdown_workspace_feature_storage(api).await.unwrap();
}

// The real Server route and Tool must keep two observations separate: the
// saved precommit failure and the uncertain outcome of the surrounding call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_flow_receipt_preserves_unknown_input_outcome_through_tool() {
    use agen::tool::ToolError;
    use protocol::control_failure::RuntimeControlCause as Cause;

    crate::restore_test_environment::require_restore_test_environment();
    let mut fixture = guarded_spawn_fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    fixture.api.config.backend_base_url = Some(base.clone());
    seed_test_delivery_binding(&fixture.api);
    let response = post_guarded_spawn(
        &fixture,
        guarded_spawn_payload(&fixture, "active-flow-unknown-control"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 128 * 1024).await.unwrap();
    let created: BrowserCreateWorkerResponse = serde_json::from_slice(&bytes).unwrap();
    let target = RuntimeWorkerRef::new(&created.runtime_id, &created.worker_id);
    let _server = AuthorizationCallbackServer::start(listener, build_router(fixture.api.clone()));
    let caller = client(
        &base,
        &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
        &fixture.controller,
    );
    let root = tempfile::tempdir().unwrap();
    let tools = super::super::restored_parent_control_tests::tools_for_restored_client(
        root.path(),
        caller.clone(),
    )
    .await;

    for (i, cause) in [Cause::ResultUnavailable, Cause::StateUnavailable]
        .into_iter()
        .enumerate()
    {
        let request = format!("unknown-flow-{i}");
        let receipt = runtime_api::WorkerSubmissionAck {
            submission_request_id: format!("public-submit:{request}"),
            submission_id: format!("saved-submission-{i}"),
            disposition: protocol::SubmissionDisposition::Started,
            outcome: protocol::SubmissionOutcome::FailedBeforeCommit {
                reason: protocol::SubmissionFailureReason::ActiveFlow,
            },
        };
        let mut diagnostic = RuntimeDiagnostic::new(cause.reason(), "error", cause.explanation());
        diagnostic.control = Some(cause);
        *fixture.runtime.next_input_result.lock().unwrap() = Some(WorkerInputResult {
            submission: Some(receipt.clone()),
            command: None,
            state: InternalWorkerOperationState::Rejected,
            disposition: WorkerInputDisposition::Unknown,
            worker: target.clone(),
            runtime_run_id: None,
            diagnostics: vec![diagnostic.clone()],
        });
        let error = tools["WorkerSendInput"]
            .execute(
                &json!({
                    "target": {"kind":"runtime_worker", "runtime_id":target.runtime_id, "worker_id":target.worker_id},
                    "content":"start",
                    "segments":[{"kind":"flow", "selector":"builtin:coder-review"}],
                    "submission_request_id":request,
                }).to_string(),
                ToolExecutionContext::new(&request, "unknown-flow", 0),
            )
            .await
            .unwrap_err();
        let ToolError::ExecutionFailure(output) = error else {
            panic!("expected structured Tool error, got {error:?}");
        };
        let report: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(report["boundary"], "observation");
        assert_eq!(report["failure"]["reason"], cause.reason(), "{report}");
        let result: server_api::RuntimeWorkerInputResult =
            serde_json::from_value(report["result"].clone()).unwrap();
        assert_eq!(
            result.disposition,
            server_api::WorkerInputDisposition::Unknown
        );
        assert_eq!(result.control, Some(cause));
        assert_eq!(result.submission, Some(receipt));
        assert_eq!(result.diagnostics, vec![diagnostic.into()]);

        let requests = fixture.runtime.input_requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            i + 1,
            "no automatic redispatch on uncertainty"
        );
        assert_eq!(requests[i].kind, WorkerInputKind::UserIfIdle);
    }
    shutdown_workspace_feature_storage(&fixture.api)
        .await
        .unwrap();
}
