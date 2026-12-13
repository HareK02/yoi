//! Connects real Engine dispatch, ToolServer lookup, result publication and
//! history/next-request projection; only the provider stream is scripted.
//! Run with `cargo test -p agen --lib unavailable_tool_tests`.

use super::*;
use crate::interceptor::InterceptorResult;
use crate::llm_client::ToolCallCompletionSupport;
use crate::llm_client::event::{Event, ResponseStatus, StatusEvent};
use async_trait::async_trait;
use std::sync::Mutex;

const NAME: &str = "retired_tool";
const CALL: &str = "original-provider-call";
const DIAGNOSTIC: &str = "retired_tool is unavailable; use ordinary conversation";

#[derive(Clone, Default)]
struct MissingToolClient(Arc<Mutex<Vec<Request>>>);

#[async_trait]
impl LlmClient for MissingToolClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    fn tool_call_completion_support(&self) -> ToolCallCompletionSupport {
        ToolCallCompletionSupport::PerBlock
    }

    async fn stream(&self, request: Request) -> Result<ResponseStream, ClientError> {
        let mut requests = self.0.lock().unwrap();
        requests.push(request);
        let mut events = match requests.len() {
            1 => vec![
                Event::tool_use_start(0, CALL, NAME),
                Event::tool_input_delta(0, r#"{"original":true}"#),
                Event::tool_use_stop(0),
            ],
            2 => vec![Event::text_delta(0, "done")],
            _ => panic!("unexpected additional model request"),
        };
        events.push(Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }));
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

struct DiagnosticInterceptor {
    early: bool,
}

#[async_trait]
impl Interceptor for DiagnosticInterceptor {
    fn supports_early_tool_dispatch(&self) -> bool {
        true
    }

    fn unavailable_tool_message(&self, name: &str) -> String {
        assert_eq!(name, NAME);
        DIAGNOSTIC.into()
    }

    async fn pre_tool_call(&self, _: &mut ToolCallInfo<'_>) -> InterceptorResult<PreToolAction> {
        panic!("an unavailable tool must not enter execution policy")
    }

    async fn on_assistant_turn_end(
        &self,
        context: AssistantTurnEndContext<'_>,
    ) -> InterceptorResult<TurnEndAction> {
        if !context.tool_calls.is_empty() {
            assert_eq!(
                context
                    .history
                    .iter()
                    .any(|entry| entry.item.is_tool_result()),
                self.early,
                "early lookup must commit its diagnostic before turn-end policy"
            );
        }
        Ok(TurnEndAction::Finish)
    }
}

async fn assert_missing_tool(
    mode: ToolCallDispatchMode,
    interceptor: impl Interceptor + 'static,
    diagnostic: &str,
) {
    let client = MissingToolClient::default();
    let requests = client.0.clone();
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(mode);
    engine.set_interceptor(interceptor);
    let server = engine.tool_server_handle();
    assert!(server.get_tool(NAME).is_none());
    assert!(server.tool_definitions_sorted().is_empty());
    assert!(matches!(
        server.call_tool(NAME, "{}", ToolExecutionContext::new(CALL, "probe", 0)).await,
        Err(crate::tool_server::ToolServerError::ToolNotFound(name)) if name == NAME
    ));
    let published = Arc::new(Mutex::new(Vec::new()));
    let results = published.clone();
    engine.on_tool_result(move |result| results.lock().unwrap().push(result.clone()));
    let mut history = History::new();
    let output = engine.run(&mut history, "invoke missing tool").await;
    assert!(matches!(output.result, EngineRunExit::Finished));
    let calls: Vec<_> = history.items().filter(|item| item.is_tool_call()).collect();
    assert_eq!(calls.len(), 1);
    assert!(
        matches!(calls[0], Item::ToolCall { call_id, name, arguments, .. }
        if call_id == CALL && name == NAME && serde_json::from_str::<Value>(arguments).unwrap() == json!({"original": true}))
    );
    let results: Vec<_> = history
        .items()
        .filter(|item| item.is_tool_result())
        .collect();
    assert_eq!(results.len(), 1);
    assert!(
        matches!(results[0], Item::ToolResult { call_id, summary, is_error: true, disposition: ToolResultDisposition::Error, .. }
        if call_id == CALL && summary == diagnostic)
    );
    let published = published.lock().unwrap();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].tool_use_id, CALL);
    assert_eq!(published[0].summary, diagnostic);
    assert!(published[0].is_error);
    assert_eq!(published[0].disposition, ToolResultDisposition::Error);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| request.tools.is_empty()));
    assert!(requests[1].items.iter().any(|item| item == results[0]));
    assert!(server.get_tool(NAME).is_none());
}

#[tokio::test]
async fn unavailable_tool_custom_diagnostic_reaches_history_in_both_dispatch_modes() {
    for (mode, early) in [
        (ToolCallDispatchMode::AfterResponse, false),
        (ToolCallDispatchMode::OnToolCallComplete, true),
    ] {
        assert_missing_tool(mode, DiagnosticInterceptor { early }, DIAGNOSTIC).await;
    }
}

#[tokio::test]
async fn unavailable_tool_default_preserves_not_found_diagnostic_in_both_dispatch_modes() {
    for mode in [
        ToolCallDispatchMode::AfterResponse,
        ToolCallDispatchMode::OnToolCallComplete,
    ] {
        assert_missing_tool(
            mode,
            crate::interceptor::DefaultInterceptor,
            "Tool not found: retired_tool",
        )
        .await;
    }
}
