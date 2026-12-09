//! Production editor/lifecycle with a scripted model; no live model or Subject data.
use super::*;
use agen::llm_client::Item;

#[derive(Clone)]
struct CorrectingClient {
    calls: Arc<AtomicUsize>,
    rejections: usize,
}

#[async_trait]
impl LlmClient for CorrectingClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let errors = request
            .items
            .iter()
            .filter(|item| matches!(item, Item::ToolResult { is_error: true, .. }))
            .count();
        assert_eq!(
            errors,
            call.min(self.rejections),
            "script must receive actual validation feedback"
        );
        let events = if call <= self.rejections {
            let reference = if call > 0 && call < self.rejections {
                "outside-materials"
            } else {
                "memory-1"
            };
            let body = if call == 0 && self.rejections > 0 {
                "x".repeat(5000)
            } else {
                "Keep the confirmed constraint.".into()
            };
            vec![
                LlmEvent::tool_use_start(0, format!("submit-{call}"), "SubmitMemorySurface"),
                LlmEvent::tool_input_delta(
                    0,
                    serde_json::json!({"points":[{
                        "body_md":body,
                        "memory_refs":[{"memory_id":reference,"change_id":"change-1"}]
                    }]})
                    .to_string(),
                ),
                LlmEvent::tool_use_stop(0),
                LlmEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                }),
            ]
        } else {
            assert_eq!(
                call,
                self.rejections + 1,
                "finite script unexpectedly continued"
            );
            assert!(request.items.iter().any(|item| matches!(
                item,
                Item::ToolResult {
                    is_error: false,
                    ..
                }
            )));
            vec![
                LlmEvent::text_block_start(0),
                LlmEvent::text_delta(0, "submitted"),
                LlmEvent::text_block_stop(0, None),
                LlmEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                }),
            ]
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn corrections_exceed_old_three_turn_limit_and_publish_only_after_finish() {
    // Baseline comparison uses the actual Engine and the same output Feature/validator,
    // not a copy of the turn-count algorithm. Only the legacy configuration differs.
    let state = MemorySurfaceOutputState::new(vec![material("memory-1", 32)], 1024);
    let mut tools = Vec::new();
    let mut hooks = crate::hook::HookRegistryBuilder::default();
    FeatureRegistryBuilder::new()
        .with_module(MemorySurfaceOutputFeature::new(state.clone()))
        .install_into_pending(&mut tools, &mut hooks);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut engine = agen::Engine::new(CorrectingClient {
        calls: calls.clone(),
        rejections: 2,
    });
    engine.register_tools(tools);
    engine.set_max_turns(Some(3)); // Historical configuration, test-only.
    let mut history = agen::History::new();
    let old = tokio::time::timeout(
        Duration::from_secs(5),
        engine.run(&mut history, "synthetic materials"),
    )
    .await
    .unwrap();
    assert!(matches!(
        old.result,
        agen::EngineRunExit::Interrupted(agen::RunInterruptionReason::LimitReached)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(
        state.submitted().is_some(),
        "valid submission was not sufficient for normal finish"
    );

    for rejections in [2, 4] {
        let workspace = Arc::new(SurfaceWorkspaceClient::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut task = test_task(workspace.clone(), calls.clone());
        task.client = Box::new(CorrectingClient {
            calls: calls.clone(),
            rejections,
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            task.generate(None, BackgroundTaskCancellation::default(), None),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(outcome["availability"], "ready");
        assert_eq!(calls.load(Ordering::SeqCst), rejections + 2);
        assert_eq!(workspace.publish_calls.load(Ordering::SeqCst), 1);
        assert!(workspace.failure_reasons.lock().unwrap().is_empty());
    }
}

#[derive(Clone)]
struct SlowResponseClient(Arc<AtomicUsize>);
#[async_trait]
impl LlmClient for SlowResponseClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        let first = self.0.load(Ordering::SeqCst) == 0;
        let response = SurfaceEditorClient {
            calls: self.0.clone(),
        }
        .stream(request)
        .await?;
        if !first {
            return Ok(response);
        }
        // Start the stream promptly so the general first-event timeout is not bypassed.
        let started = futures::stream::iter([
            Ok(LlmEvent::text_block_start(1)),
            Ok(LlmEvent::text_delta(1, "editing")),
        ]);
        let delayed = futures::stream::once(async {
            tokio::time::sleep(Duration::from_secs(301)).await;
            Ok(LlmEvent::text_block_stop(1, None))
        });
        Ok(Box::pin(started.chain(delayed).chain(response)))
    }
}

#[tokio::test(start_paused = true)]
async fn editor_can_finish_after_the_removed_surface_deadline() {
    let workspace = Arc::new(SurfaceWorkspaceClient::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut task = test_task(workspace.clone(), calls.clone());
    task.client = Box::new(SlowResponseClient(calls.clone()));
    let started = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(1000),
        task.generate(None, BackgroundTaskCancellation::default(), None),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(301));
    assert_eq!(outcome["availability"], "ready");
    assert_eq!(workspace.publish_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn nonfinished_lifecycle_cannot_authorize_even_valid_output() {
    // Acceptance is a product rule, not the enum's value range: even a populated
    // validated slot must not turn Ok(Paused/Cancelled/RolledBack) into publication.
    let state = MemorySurfaceOutputState::new(vec![material("memory-1", 32)], 1024);
    let mut tools = Vec::new();
    let mut hooks = crate::hook::HookRegistryBuilder::default();
    FeatureRegistryBuilder::new()
        .with_module(MemorySurfaceOutputFeature::new(state.clone()))
        .install_into_pending(&mut tools, &mut hooks);
    let (_, tool) = tools.remove(0)();
    tool.execute(r#"{"points":[{"body_md":"Keep it.","memory_refs":[{"memory_id":"memory-1","change_id":"change-1"}]}]}"#,agen::tool::ToolExecutionContext::direct()).await.unwrap();
    assert!(state.submitted().is_some());
    for outcome in [
        crate::WorkerRunResult::Paused,
        crate::WorkerRunResult::Cancelled,
        crate::WorkerRunResult::RolledBack,
    ] {
        assert!(require_finished_editor(outcome).is_err());
    }
    assert!(require_finished_editor(crate::WorkerRunResult::Finished).is_ok());
}

#[derive(Clone)]
struct AcceptedButUnfinishedClient {
    calls: Arc<AtomicUsize>,
    entered: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl LlmClient for AcceptedButUnfinishedClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        if self.calls.load(Ordering::SeqCst) == 0 {
            return SurfaceEditorClient {
                calls: self.calls.clone(),
            }
            .stream(request)
            .await;
        }
        assert!(request.items.iter().any(|item| matches!(
            item,
            Item::ToolResult {
                is_error: false,
                ..
            }
        )));
        self.entered.notify_one();
        Ok(Box::pin(
            futures::stream::iter([
                Ok(LlmEvent::text_block_start(0)),
                Ok(LlmEvent::text_delta(0, "still editing")),
            ])
            .chain(futures::stream::pending()),
        ))
    }
}

#[tokio::test(start_paused = true)]
async fn valid_submission_without_finish_never_publishes_and_can_be_cancelled() {
    let workspace = Arc::new(SurfaceWorkspaceClient::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut task = test_task(workspace.clone(), Arc::new(AtomicUsize::new(0)));
    task.client = Box::new(AcceptedButUnfinishedClient {
        calls: Arc::new(AtomicUsize::new(0)),
        entered: entered.clone(),
    });
    let cancellation = BackgroundTaskCancellation::default();
    let running_cancellation = cancellation.clone();
    let running =
        tokio::spawn(async move { task.generate(None, running_cancellation, None).await });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(301)).await;
    tokio::task::yield_now().await;
    assert!(
        !running.is_finished(),
        "submitted output alone must not finish generation"
    );
    assert_eq!(workspace.publish_calls.load(Ordering::SeqCst), 0);
    cancellation.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.unwrap_err().category, HookErrorCategory::Cancelled);
    assert_eq!(workspace.publish_calls.load(Ordering::SeqCst), 0);
    assert!(workspace.failure_reasons.lock().unwrap().is_empty());
}
