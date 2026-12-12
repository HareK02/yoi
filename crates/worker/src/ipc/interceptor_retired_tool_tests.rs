//! Real Engine lookup/history with the production Worker interceptor. Only the model stream
//! is scripted. Missing names stay unregistered and never enter execution policy or HTTP.
use super::*;
use agen::llm_client::client::LlmClient;
use agen::llm_client::event::{Event, ResponseStatus, StatusEvent};
use agen::llm_client::{ClientError, Request, ResponseStream, ToolCallCompletionSupport};
use agen::{Engine, EngineRunExit, History, ToolCallDispatchMode};

#[derive(Clone)]
struct StaleToolClient {
    name: &'static str,
    requests: Arc<Mutex<Vec<Request>>>,
}
#[async_trait]
impl LlmClient for StaleToolClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    fn tool_call_completion_support(&self) -> ToolCallCompletionSupport {
        ToolCallCompletionSupport::PerBlock
    }
    async fn stream(&self, request: Request) -> Result<ResponseStream, ClientError> {
        let mut requests = self.requests.lock().unwrap();
        requests.push(request);
        let mut events = match requests.len() {
            1 => vec![
                Event::tool_use_start(0, "stale-call", self.name),
                Event::tool_input_delta(0, r#"{"ticket":"T-1","original":true}"#),
                Event::tool_use_stop(0),
            ],
            2 => vec![Event::text_delta(
                0,
                "Request retired; no replacement posted",
            )],
            _ => panic!("missing tool must not cause a retry or redirect"),
        };
        events.push(Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }));
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

struct NoExecution;
#[async_trait]
impl crate::hook::Hook<crate::hook::PreToolCall> for NoExecution {
    async fn call(
        &self,
        _: &crate::hook::ToolCallSummary,
    ) -> Result<crate::hook::HookPreToolAction, crate::hook::HookError> {
        panic!("retired missing tools must never enter execution/authorization policy")
    }
}

#[tokio::test]
async fn stale_ticket_requests_use_worker_diagnostics_without_advertising_or_dispatching_tools() {
    let prompts = Arc::new(ArcSwap::from(PromptCatalog::builtins_only().unwrap()));
    for mode in [
        ToolCallDispatchMode::AfterResponse,
        ToolCallDispatchMode::OnToolCallComplete,
    ] {
        for name in [
            "TicketOrchestratorAssign",
            "TicketAssignmentAnswer",
            "TicketQueue",
            "QueueReady",
        ] {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let mut hooks = crate::hook::HookRegistryBuilder::new();
            hooks.add_pre_tool_call(NoExecution);
            let interceptor = WorkerInterceptor::new(
                Arc::new(hooks.build()),
                None,
                None,
                NotifyBuffer::new(),
                Arc::new(Mutex::new(Vec::new())),
                prompts.clone(),
                None,
            );
            assert_eq!(
                interceptor.unavailable_tool_message("OtherMissingTool"),
                "Tool not found: OtherMissingTool"
            );
            let mut engine =
                Engine::<_, agen::state::Mutable, SessionHistoryMetadata>::new_annotated(
                    StaleToolClient {
                        name,
                        requests: requests.clone(),
                    },
                );
            engine.set_tool_call_dispatch_mode(mode);
            engine.set_interceptor(interceptor);
            let server = engine.tool_server_handle();
            assert!(server.get_tool(name).is_none());
            assert!(server.tool_definitions_sorted().is_empty());
            let mut history = History::new();
            let mut annotate = |_: &Item| {
                Ok(crate::session_history::metadata(
                    session_store::LoggedSessionHistoryOrigin::LegacyUnknown,
                    None,
                ))
            };
            let output = engine
                .run_with_annotation(&mut history, "Old pinned instruction", &mut annotate)
                .await;
            assert!(
                matches!(output.result, EngineRunExit::Finished),
                "{:?}",
                output.result
            );
            let calls: Vec<_> = history.items().filter(|item| item.is_tool_call()).collect();
            assert_eq!(calls.len(), 1);
            assert!(
                matches!(calls[0], Item::ToolCall { call_id, name: actual, arguments, .. } if call_id == "stale-call" && actual == name && serde_json::from_str::<serde_json::Value>(arguments).unwrap() == serde_json::json!({"ticket":"T-1","original":true}))
            );
            let results: Vec<_> = history
                .items()
                .filter(|item| item.is_tool_result())
                .collect();
            assert_eq!(results.len(), 1);
            assert!(
                matches!(results[0], Item::ToolResult { call_id, summary, is_error: true, .. } if call_id == "stale-call" && summary == crate::feature::builtin::ticket::retired_request_diagnostic(name).unwrap())
            );
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests.iter().all(|request| request.tools.is_empty()));
            assert!(requests[1].items.iter().any(|item| item == results[0]));
            assert!(server.get_tool(name).is_none());
        }
    }
}
