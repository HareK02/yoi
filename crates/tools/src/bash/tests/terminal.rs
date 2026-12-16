//! tools --lib: a synthetic provider fixes the terminal before releasing the page.
//! The Engine case also exercises registration, receipts and final History with a
//! single synthetic model response; no Worker or external process participates.
use super::*;
use agen::llm_client::{
    ClientError, Event, LlmClient, Request, ResponseStatus, ResponseStream, StatusEvent,
};
use agen::tool::{ToolExecutionContext, ToolResultDisposition};
use agen::{Engine, EngineRunExit, History, Item, RunInterruptionReason};
use std::time::Duration;

const INPUT: &str = r#"{"cwd":".","command":"fixture-private-command","timeout":1}"#;
const BYTES: &[u8] = b"fixture-private-output";

fn fixed(status: CommandStatus, exit: Option<i32>, hold: bool, incomplete: bool) -> OutputMode {
    let count = BYTES.len() as u64;
    let mut terminal = immediate::terminal(status, count, 0, exit);
    if incomplete {
        terminal.output_collection = CommandOutputCollection::Incomplete {
            failure: CommandFailure {
                stage: CommandFailureStage::StderrDrain,
                reason: CommandIoErrorKind::TimedOut,
                os_code: None,
            },
        };
    }
    OutputMode::Terminal {
        page: CommandOutput {
            chunks: vec![CommandByteChunk {
                sequence: 0,
                stream: CommandStream::Stdout,
                offset: 0,
                bytes: BYTES.to_vec(),
            }],
            next_cursor: count,
            terminal: Some(terminal),
        },
        hold,
    }
}

#[tokio::test(start_paused = true)]
async fn request_does_not_replace_command_terminal_or_output_collection() {
    use CommandStatus::*;
    for (status, exit, label) in [
        (Completed, Some(0), "exit 0"),
        (Completed, Some(7), "exit 7"),
        (TimedOut, None, "timed out"),
        (Cancelled, None, "cancelled"),
    ] {
        for request in [false, true] {
            let incomplete = exit == Some(7);
            let (_dir, provider, bash) =
                fixture_with_output(0, fixed(status, exit, request, incomplete));
            let ctx = ToolExecutionContext::new("same-call", "attempt", 0);
            let cancel = async {
                if request {
                    provider.terminal_observed.notified().await;
                    bash.cancel_execution(&ctx).await.unwrap();
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(bash.execute(INPUT, ctx.clone()), cancel)
            })
            .await
            .unwrap();
            let output = match result {
                Err(ToolError::Cancelled(output)) if status == Cancelled => output,
                Err(ToolError::Interrupted(output))
                    if status != Cancelled && (request || status == TimedOut) =>
                {
                    output
                }
                Ok(output) if !request && status == Completed => output,
                _ => panic!("unexpected Tool disposition for {status:?}, request={request}"),
            };
            assert!(output.summary.contains(label));
            assert!(!output.summary.contains("fixture-private"));
            assert_eq!(output.summary.contains("cancelled"), status == Cancelled);
            assert_eq!(output.summary.contains("output incomplete"), incomplete);
            let content: serde_json::Value =
                serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
            let terminal = &content["output"]["terminal"];
            assert_eq!(terminal["status"], serde_json::json!(status));
            assert_eq!(terminal["exit_code"], serde_json::json!(exit));
            assert_eq!(terminal["transport_complete"], !incomplete);
            assert_eq!(content["cancellation_requested"], request);
            assert_eq!(content["cancel_acknowledged"], request);
            assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
        }
    }
}

struct OneCall;
#[async_trait]
impl LlmClient for OneCall {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(Self)
    }
    async fn stream(&self, _: Request) -> Result<ResponseStream, ClientError> {
        Ok(Box::pin(futures::stream::iter(
            [
                Event::tool_use_start(0, "fixture-call", "Bash"),
                Event::tool_input_delta(0, INPUT),
                Event::tool_use_stop(0),
                Event::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                }),
            ]
            .into_iter()
            .map(Ok),
        )))
    }
}

#[tokio::test(start_paused = true)]
async fn engine_cancel_keeps_confirmed_exit_and_scoped_reference_in_final_history() {
    let (_dir, provider, bash) =
        fixture_with_output(0, fixed(CommandStatus::Completed, Some(0), true, true));
    let view = bash.output.child(Arc::new(|| true));
    let mut engine = Engine::new(OneCall);
    engine.register_tool(bash_tool(provider.clone(), view.clone()));
    let cancel = engine.cancel_sender();
    let mut history = History::new();
    let (output, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(engine.run(&mut history, "fixture"), async {
            provider.terminal_observed.notified().await;
            cancel.send(()).await.unwrap();
        })
    })
    .await
    .unwrap();
    assert!(matches!(
        output.result,
        EngineRunExit::Interrupted(RunInterruptionReason::Cancelled)
    ));
    let mut results = history
        .items()
        .filter(|item| matches!(item, Item::ToolResult { .. }));
    let Some(Item::ToolResult {
        call_id,
        disposition,
        summary,
        content: Some(content),
        ..
    }) = results.next()
    else {
        panic!("missing terminal")
    };
    assert!(results.next().is_none());
    assert_eq!(call_id, "fixture-call");
    assert_eq!(*disposition, ToolResultDisposition::Interrupted);
    assert!(summary.contains("exit 0") && summary.contains("output incomplete"));
    assert!(!summary.contains("fixture-private"));
    let body: serde_json::Value = serde_json::from_str(content).unwrap();
    let id = body["stdout_source"]["output_id"].as_str().unwrap();
    assert_eq!(body["output"]["id"], id);
    assert_eq!(body["output"]["terminal"]["exit_code"], 0);
    assert_eq!(body["cancel_acknowledged"], true);
    let read = |v: &BashOutputView| v.read(id, CommandStream::Stdout, 0, 128);
    assert_eq!(read(&view).as_deref(), Some(BYTES));
    assert!(read(&bash.output.child(Arc::new(|| true))).is_none());
    view.revoke();
    assert!(read(&view).is_none());
    assert_eq!(read(&bash.output).as_deref(), Some(BYTES));
    tokio::time::advance(Duration::from_secs(7200)).await;
    assert!(read(&bash.output).is_none());
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn missing_terminal_keeps_unknown_outcome_instead_of_claiming_cancellation() {
    let (_dir, provider, bash) = fixture(3600, false);
    let ctx = ToolExecutionContext::new("call", "attempt", 0);
    bash.cancel_execution(&ctx).await.unwrap();
    let Err(ToolError::ExecutionFailure(output)) = bash.execute(INPUT, ctx).await else {
        panic!("expected missing terminal")
    };
    assert!(output.summary.contains("Outcome unknown"));
    assert!(!output.summary.contains("fixture-private"));
    assert!(output.content.unwrap().contains("command_terminal_missing"));
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_legacy_cancel_does_not_claim_acknowledgement_or_stop() {
    let (_dir, provider, bash) =
        fixture_with_output(0, fixed(CommandStatus::Failed, Some(3), true, false));
    provider.hold_ack.store(true, Ordering::SeqCst);
    let ctx = ToolExecutionContext::new("legacy", "one", 0);
    let cancel = async {
        provider.terminal_observed.notified().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), bash.cancel(&ctx.call_id))
                .await
                .is_err()
        );
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(bash.execute(INPUT, ctx.clone()), cancel)
    })
    .await
    .unwrap();
    let Err(ToolError::Interrupted(output)) = result else {
        panic!("expected interruption")
    };
    assert!(output.summary.contains("exit 3"));
    let body: serde_json::Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert_eq!(body["cancellation_requested"], true);
    assert_eq!(body["cancel_acknowledged"], false);
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn legacy_cancel_signals_only_matching_live_attempts_including_pending_starts() {
    for both_starting in [false, true] {
        let (_dir, provider, bash) = fixture(0, false);
        let bash = Arc::new(bash);
        let launch = |batch| {
            let bash = bash.clone();
            let ctx = ToolExecutionContext::new("shared", batch, 0);
            tokio::spawn(async move { bash.execute(INPUT, ctx).await })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            provider.hold_start.store(both_starting, Ordering::SeqCst);
            let first = launch("first");
            provider.entered_start.notified().await;
            if !both_starting {
                // The delayed output cannot finish until paused time advances.
                provider.entered_output.notified().await;
            }
            provider.hold_start.store(true, Ordering::SeqCst);
            let second = launch("second");
            provider.entered_start.notified().await;
            bash.cancel("shared").await.unwrap();
            provider.hold_start.store(false, Ordering::SeqCst);
            provider.release_start.notify_waiters();
            for execution in [first, second] {
                let Err(ToolError::Interrupted(output)) = execution.await.unwrap() else {
                    panic!("live call missed interruption")
                };
                assert!(output.summary.contains("exit 0"));
                assert!(output.summary.contains("request acknowledged"));
            }
            // An unmatched legacy notification is not a reservation on a future call.
            bash.cancel("shared").await.unwrap();
            assert!(launch("later").await.unwrap().is_ok());
            assert_eq!(provider.starts.load(Ordering::SeqCst), 3);
            let handles = provider.cancelled_handles.lock().unwrap();
            assert_eq!(handles.len(), 2);
            assert_ne!(handles[0], handles[1]);
        })
        .await
        .unwrap();
    }
}
