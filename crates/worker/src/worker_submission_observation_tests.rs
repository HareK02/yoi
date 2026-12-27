//! Real Submit admission -> Flow/input preparation -> committed receipt -> protocol
//! reconnect and reopened FsStore restore. Only source lookup and model responses
//! are scripted; no live Workspace or running Session is used.

use super::*;
use crate::controller::{WorkerController, WorkerHandle};
use agen::llm_client::event::{Event as ModelEvent, ResponseStatus, StatusEvent};
use protocol::{Event, Method, SubmissionFailureReason, SubmissionOutcome};
use session_store::{CombinedStore, FsStore, FsWorkerStore};

type TestStore = CombinedStore<FsStore, FsWorkerStore>;

#[derive(Clone, Default)]
struct Provider(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl LlmClient for Provider {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> Result<agen::llm_client::ResponseStream, agen::llm_client::ClientError> {
        let compact = request
            .tools
            .iter()
            .any(|tool| tool.name == "write_summary");
        let events = if compact && !request.items.iter().any(Item::is_tool_result) {
            vec![
                ModelEvent::tool_use_start(0, "summary", "write_summary"),
                ModelEvent::tool_input_delta(
                    0,
                    r###"{"text":"## Goal\nContinue.\n## Progress\nRecorded.\n## Next\nContinue."}"###,
                ),
                ModelEvent::tool_use_stop(0),
            ]
        } else {
            if !compact {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            vec![
                ModelEvent::text_block_start(0),
                ModelEvent::text_delta(0, "recorded"),
                ModelEvent::text_block_stop(0, None),
            ]
        };
        Ok(Box::pin(futures::stream::iter(
            events
                .into_iter()
                .chain([ModelEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                })])
                .map(Ok),
        )))
    }
}

fn pinned_flow(terminal: bool) -> flow::FlowRuntimeState {
    let definition = flow::compile_flow_source(r#"{
        schema_version = 1; name = "example"; initial = "complete";
        states = {
            complete = { instructions = "Continue."; transitions.finish = { target = "done"; condition = "Finished."; }; };
            done = { instructions = "Done."; terminal = true; };
        };
    }"#).unwrap();
    let mut state = flow::FlowRuntimeState::start(
        &flow::ResolvedFlowSource {
            selector: "workspace:example".parse().unwrap(),
            workspace_id: "test".into(),
            flow_id: "source-id".into(),
            content_digest: definition.content_digest.clone(),
            definition,
        },
        "instance-id",
    )
    .unwrap()
    .0;
    if terminal {
        state.instance.current_state = flow::StateId::new("done").unwrap();
        state.instance.status = flow::FlowInstanceStatus::Completed;
    }
    state
}

#[derive(Debug)]
struct Source;
impl WorkspaceClient for Source {
    fn workspace_id(&self) -> Option<&str> {
        Some("test")
    }
    fn kind(&self) -> &str {
        "test"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let body = if request.path.ends_with("/authorization/check") {
            "{}".into()
        } else {
            let state = pinned_flow(false);
            serde_json::to_string(&flow::ResolvedFlowSource {
                selector: "workspace:example".parse().unwrap(),
                workspace_id: "test".into(),
                flow_id: "source-id".into(),
                content_digest: state.definition.content_digest.clone(),
                definition: state.definition,
            })
            .unwrap()
        };
        Ok(WorkspaceResponse {
            status: 200,
            content_type: None,
            body,
        })
    }
}

async fn fixture(
    temp: &tempfile::TempDir,
    initial: Option<bool>,
) -> (Worker<Provider, TestStore>, TestStore, Provider) {
    let store = CombinedStore::new(
        FsStore::new(temp.path().join("sessions")).unwrap(),
        FsWorkerStore::new(temp.path().join("workers")).unwrap(),
    );
    let mut manifest = WorkerManifest::from_toml("[worker]\nname='submission-observation'\n[model]\nscheme='anthropic'\nmodel_id='scripted'\n[engine]\n[scope]\nallow=[]").unwrap();
    manifest.feature.flow.enabled = true;
    manifest.compaction = Some(manifest::CompactionConfig {
        retained_tokens: 0,
        ..Default::default()
    });
    let provider = Provider::default();
    let mut worker = Worker::new(
        manifest,
        Engine::<_, Mutable, SessionHistoryMetadata>::new_annotated(provider.clone()),
        store.clone(),
        WorkerWorkspaceContext::with_client(
            Some(WorkspaceId::new("test").unwrap()),
            Arc::new(Source),
        ),
        WorkerFilesystemAuthority::None,
        Scope::empty(),
    )
    .await
    .unwrap();
    worker.install_compaction_feature().unwrap();
    worker.set_system_prompt_template(
        crate::SystemPromptTemplate::parse("default", PromptCatalogSource::builtins_only())
            .unwrap(),
    );
    worker.ensure_segment_head().await.unwrap();
    assert!(
        !worker
            .install_runtime_flow_transition_feature()
            .unwrap()
            .has_errors()
    );
    if let Some(terminal) = initial {
        let state = pinned_flow(terminal);
        worker
            .commit_entry(LogEntry::Extension {
                ts: 1,
                domain: FLOW_RUNTIME_EXTENSION_DOMAIN.into(),
                payload: serde_json::to_value(&state).unwrap(),
            })
            .unwrap();
        *worker.flow_runtime_state.lock().unwrap() = Some(state);
    }
    (worker, store, provider)
}

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("submission observation deadline")
}

async fn submit(handle: &WorkerHandle, request: &str, input: Vec<Segment>) -> SubmissionOutcome {
    let mut events = handle.subscribe();
    handle
        .send(Method::Submit {
            submission_request_id: request.into(),
            input,
        })
        .await
        .unwrap();
    bounded(async {
        let mut accepted = false;
        loop {
            match events.recv().await.unwrap() {
                Event::SubmissionAccepted {
                    submission_request_id,
                    ..
                } if submission_request_id == request => accepted = true,
                Event::WorkerState { snapshot }
                    if accepted
                        && snapshot.state == protocol::WorkerState::Idle
                        && snapshot.last_finished_submission_request_id.as_deref()
                            == Some(request) =>
                {
                    let Event::Snapshot { session, .. } = handle.snapshot_event() else {
                        panic!("snapshot")
                    };
                    break session
                        .pending_submissions
                        .outcomes
                        .into_iter()
                        .find(|outcome| outcome.submission_request_id == request)
                        .unwrap()
                        .outcome;
                }
                _ => {}
            }
        }
    })
    .await
}

#[tokio::test]
async fn accepted_precommit_failures_survive_disconnect_exact_retry_and_real_restore() {
    for initial in [Some(false), None] {
        let temp = tempfile::tempdir().unwrap();
        let _runtime =
            crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
        let (worker, store, provider) = fixture(&temp, initial).await;
        let session = worker.session_id();
        let segment = worker.segment_id();
        let manifest = worker.manifest().clone();
        let expected_flow = flow_observation(worker.flow_runtime_state.lock().unwrap().as_ref());
        let (handle, stopped, task) =
            WorkerController::spawn_owned(worker, &temp.path().join("runtime"))
                .await
                .unwrap();
        assert_eq!(handle.shared_state.snapshot().flow, expected_flow);
        // Same and different names must both reject before source lookup when active.
        for selector in ["workspace:example", "workspace:other"] {
            let input = if initial.is_some() {
                vec![Segment::Flow {
                    selector: selector.into(),
                }]
            } else {
                vec![Segment::Flow {
                    selector: "invalid-selector SECRET_INPUT".into(),
                }]
            };
            let request = format!("failed-{selector}");
            let expected = SubmissionOutcome::FailedBeforeCommit {
                reason: if initial.is_some() {
                    SubmissionFailureReason::ActiveFlow
                } else {
                    SubmissionFailureReason::FlowResolution
                },
            };
            assert_eq!(submit(&handle, &request, input.clone()).await, expected);
            assert_eq!(handle.shared_state.snapshot().flow, expected_flow);
            // No event receiver is retained. Reconnect reads the same saved failure.
            let receipt = handle
                .reconcile_submission(
                    &request,
                    &input,
                    &protocol::AuthenticatedInputSource::UntrustedWire,
                )
                .unwrap()
                .unwrap();
            assert_eq!(receipt.outcome, expected);
            let mut events = handle.subscribe();
            handle
                .send(Method::Submit {
                    submission_request_id: request.clone(),
                    input: input.clone(),
                })
                .await
                .unwrap();
            bounded(async {
                loop {
                    if let Event::SubmissionAccepted {
                        submission_request_id,
                        submission_id,
                        outcome,
                        ..
                    } = events.recv().await.unwrap()
                    {
                        if submission_request_id == request {
                            assert_eq!(submission_id, receipt.submission_id);
                            assert_eq!(outcome, expected);
                            break;
                        }
                    }
                }
            })
            .await;
        }
        assert_eq!(
            provider.0.load(Ordering::SeqCst),
            0,
            "rejected input never starts the model"
        );
        assert!(
            !store
                .read_all(session, segment)
                .unwrap()
                .iter()
                .any(|entry| matches!(entry, LogEntry::AnnotatedUserInput { .. }))
        );
        handle
            .send_host_command(protocol::WorkerCommandKind::Shutdown)
            .await
            .unwrap();
        bounded(stopped).await.unwrap();
        bounded(task).await.unwrap();
        drop(handle);
        drop(store);
        let store = CombinedStore::new(
            FsStore::new(temp.path().join("sessions")).unwrap(),
            FsWorkerStore::new(temp.path().join("workers")).unwrap(),
        );
        let mut restored =
            Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context_and_model_client(
                session,
                segment,
                manifest,
                store,
                PromptCatalogSource::builtins_only(),
                WorkerWorkspaceContext::with_client(
                    Some(WorkspaceId::new("test").unwrap()),
                    Arc::new(Source),
                ),
                WorkerFilesystemAuthority::None,
                Some(Box::new(provider.clone())),
            )
            .await
            .unwrap();
        restored.install_compaction_feature().unwrap();
        assert_eq!(restored.pending_submissions().outcomes.len(), 2);
        assert!(restored.pending_submissions().submissions.is_empty());
        assert_eq!(
            flow_observation(restored.flow_runtime_state.lock().unwrap().as_ref()),
            expected_flow
        );
        // A normal text continuation still runs after a failed new-Flow start.
        restored.run_text("continue normally").await.unwrap();
        assert_eq!(provider.0.load(Ordering::SeqCst), 1);
        assert_eq!(restored.pending_submissions().outcomes.len(), 2);
        let outcomes = restored.pending_submissions().outcomes;
        let old_segment = restored.segment_id();
        let compacted = restored.compact(0).await.unwrap();
        assert_ne!(compacted, old_segment);
        assert_eq!(restored.pending_submissions().outcomes, outcomes);
        assert_eq!(
            flow_observation(restored.flow_runtime_state.lock().unwrap().as_ref()),
            expected_flow
        );
        let compact_store = restored.store().clone();
        let compact_manifest = restored.manifest().clone();
        drop(restored);
        let reopened =
            Worker::<Box<dyn LlmClient>, _>::restore_from_manifest_with_context_and_model_client(
                session,
                compacted,
                compact_manifest,
                compact_store,
                PromptCatalogSource::builtins_only(),
                WorkerWorkspaceContext::with_client(
                    Some(WorkspaceId::new("test").unwrap()),
                    Arc::new(Source),
                ),
                WorkerFilesystemAuthority::None,
                Some(Box::new(provider.clone())),
            )
            .await
            .unwrap();
        assert_eq!(reopened.pending_submissions().outcomes, outcomes);
        assert_eq!(
            flow_observation(reopened.flow_runtime_state.lock().unwrap().as_ref()),
            expected_flow
        );
    }
}

#[tokio::test]
async fn idle_submit_reports_saved_active_flow_rejection_to_caller() {
    let temp = tempfile::tempdir().unwrap();
    let _runtime =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (worker, _store, provider) = fixture(&temp, Some(false)).await;
    let (handle, stopped, task) =
        WorkerController::spawn_owned(worker, &temp.path().join("runtime"))
            .await
            .unwrap();
    let flow = handle.shared_state.snapshot().flow;
    let source = protocol::AuthenticatedInputSource::UntrustedWire;
    let expected = SubmissionOutcome::FailedBeforeCommit {
        reason: SubmissionFailureReason::ActiveFlow,
    };
    for selector in ["workspace:example", "workspace:other"] {
        let request = format!("rejected-{selector}");
        let input = vec![Segment::Flow {
            selector: selector.into(),
        }];
        let receipt =
            bounded(handle.submit_if_idle(request.clone(), input.clone(), source.clone()))
                .await
                .unwrap();
        assert_eq!(receipt.outcome, expected, "immediate caller receipt");
        let saved = handle
            .reconcile_submission(&request, &input, &source)
            .unwrap()
            .unwrap();
        assert_eq!(saved, receipt);
        let Event::Snapshot { session, .. } = handle.snapshot_event() else {
            panic!("snapshot")
        };
        assert!(session.pending_submissions.outcomes.iter().any(|outcome| {
            outcome.submission_request_id == request
                && outcome.submission_id == receipt.submission_id
                && outcome.outcome == expected
        }));
        assert_eq!(handle.shared_state.snapshot().flow, flow);
        assert_eq!(
            handle.shared_state.snapshot().state,
            protocol::WorkerState::Idle
        );
    }
    assert_eq!(provider.0.load(Ordering::SeqCst), 0);
    assert_eq!(
        submit(
            &handle,
            "text-continuation",
            vec![Segment::text("continue")]
        )
        .await,
        SubmissionOutcome::InputCommitted
    );
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    assert_eq!(handle.shared_state.snapshot().flow, flow);
    handle
        .send_host_command(protocol::WorkerCommandKind::Shutdown)
        .await
        .unwrap();
    bounded(stopped).await.unwrap();
    bounded(task).await.unwrap();
}

#[tokio::test]
async fn terminal_flow_allows_new_start_with_input_commit_not_model_result_claim() {
    let temp = tempfile::tempdir().unwrap();
    let _runtime =
        crate::runtime::worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let (worker, _, provider) = fixture(&temp, Some(true)).await;
    let (handle, stopped, task) =
        WorkerController::spawn_owned(worker, &temp.path().join("runtime"))
            .await
            .unwrap();
    assert_eq!(
        submit(
            &handle,
            "new-instance",
            vec![
                Segment::Flow {
                    selector: "workspace:example".into()
                },
                Segment::text("start")
            ]
        )
        .await,
        SubmissionOutcome::InputCommitted
    );
    let protocol::WorkerFlowObservation::Observed { flow } = handle.shared_state.snapshot().flow
    else {
        panic!("observed Flow")
    };
    assert_eq!(flow.current_state, "complete");
    assert!(!flow.current_state_terminal);
    assert_eq!(flow.status, protocol::WorkerFlowStatus::Active);
    assert_ne!(flow.instance_id, "instance-id");
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    handle
        .send_host_command(protocol::WorkerCommandKind::Shutdown)
        .await
        .unwrap();
    bounded(stopped).await.unwrap();
    bounded(task).await.unwrap();
}
