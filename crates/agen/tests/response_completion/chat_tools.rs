//! Connect production Chat decoding, Engine dispatch/history and next-request encoding.
//! Only the wire transport and a side-effect-free echo tool are substituted; no
//! external model, Host authorization, or durable store is exercised.
use super::*;
use agen::Item;
use agen::tool::{Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolMeta, ToolOutput};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;

#[derive(Clone, Default)]
enum Ending {
    #[default]
    Eof,
    Error,
    Wait(Arc<tokio::sync::Notify>),
}

#[derive(Clone)]
struct ChatClient {
    replies: Arc<Vec<Vec<String>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    ending: Ending,
}

impl ChatClient {
    fn new(frames: Vec<String>) -> Self {
        Self {
            replies: Arc::new(vec![frames, finished_text()]),
            requests: Arc::default(),
            ending: Ending::Eof,
        }
    }
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    json!({"id":"chatcmpl-test", "object":"chat.completion.chunk", "created":0,
        "model":"fixture", "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    .to_string()
}

fn tool_start(index: usize, id: &str, args: &str) -> Value {
    json!({"index":index,"id":id,"type":"function","function":{"name":"echo","arguments":args}})
}

fn finished_text() -> Vec<String> {
    vec![
        chunk(json!({"content":"done"}), Some("stop")),
        "[DONE]".into(),
    ]
}

#[async_trait]
impl LlmClient for ChatClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    fn tool_call_completion_support(&self) -> ToolCallCompletionSupport {
        OpenAIScheme::new().tool_call_completion_support()
    }
    async fn stream(&self, request: Request) -> Result<ResponseStream, ClientError> {
        let scheme = OpenAIScheme::new();
        let index = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(scheme.build_request_body(
                "fixture",
                &request,
                &scheme.default_capability(),
            ));
            requests.len() - 1
        };
        let frames = self
            .replies
            .get(index)
            .expect("unexpected continuation request");
        let mut state = Default::default();
        let mut events = Vec::new();
        for data in frames {
            match scheme.parse_sse("message", data, &mut state) {
                Ok(output) => events.extend(output.into_iter().map(Ok)),
                Err(error) => {
                    events.push(Err(error));
                    break;
                }
            }
        }
        let stream = futures::stream::iter(events);
        let ending = if index == 0 {
            self.ending.clone()
        } else {
            Ending::Eof
        };
        Ok(match ending {
            Ending::Eof => Box::pin(stream),
            Ending::Error => Box::pin(stream.chain(futures::stream::once(async {
                Err(ClientError::Sse("fixture disconnect".into()))
            }))),
            Ending::Wait(reached) => Box::pin(stream.chain(futures::stream::once(async move {
                reached.notify_one();
                std::future::pending().await
            }))),
        })
    }
}

#[derive(Clone, Default)]
struct Echo(Arc<Mutex<Vec<Value>>>);
impl Echo {
    fn definition(&self) -> ToolDefinition {
        let tool = self.clone();
        Arc::new(move || {
            (
                ToolMeta::new("echo").input_schema(json!({"type":"object"})),
                Arc::new(tool.clone()) as Arc<dyn Tool>,
            )
        })
    }
}
#[async_trait]
impl Tool for Echo {
    async fn execute(
        &self,
        input: &str,
        _ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        self.0
            .lock()
            .unwrap()
            .push(serde_json::from_str(input).unwrap());
        Ok(format!("echo:{input}").into())
    }
}

#[tokio::test]
async fn completed_chat_calls_execute_once_and_feed_committed_results_to_next_request() {
    // Some compatible providers end tool-calling turns with `stop` instead
    // of `tool_calls`; a non-truncating finish still completes the calls.
    for finish_reason in ["tool_calls", "stop"] {
        for mode in [None, Some(ToolCallDispatchMode::AfterResponse)] {
            let finish = chunk(json!({}), Some(finish_reason));
            let frames = vec![
                chunk(
                    json!({"role":"assistant", "tool_calls":[tool_start(0,"call_a", "{\"n\":"), tool_start(1,"call_b", "{")]}),
                    None,
                ),
                chunk(
                    json!({"tool_calls":[{"index":1,"function":{"arguments":"\"n\":2}"}},{"index":0,"function":{"arguments":"1}"}}]}),
                    None,
                ),
                finish.clone(),
                finish,
                "[DONE]".into(),
                "[DONE]".into(),
            ];
            let client = ChatClient::new(frames);
            let requests = client.requests.clone();
            let tool = Echo::default();
            let mut engine = Engine::new(client);
            if let Some(mode) = mode {
                engine.set_tool_call_dispatch_mode(mode);
            }
            engine.register_tool(tool.definition());
            let published = Arc::new(AtomicUsize::new(0));
            let probe = published.clone();
            engine.on_tool_result(move |_| {
                probe.fetch_add(1, Ordering::SeqCst);
            });
            let mut history = History::new();
            let output = tokio::time::timeout(
                Duration::from_secs(5),
                engine.run(&mut history, "echo twice"),
            )
            .await
            .unwrap();
            assert!(
                matches!(output.result, EngineRunExit::Finished),
                "{:?}",
                output.result
            );
            let mut inputs = tool.0.lock().unwrap().clone();
            inputs.sort_by_key(|v| v["n"].as_u64());
            assert_eq!(
                inputs,
                vec![json!({"n":1}), json!({"n":2})],
                "mode {mode:?}"
            );
            assert_eq!(published.load(Ordering::SeqCst), 2);
            assert_eq!(
                history
                    .items()
                    .filter(|i| matches!(i, Item::ToolCall { .. }))
                    .count(),
                2
            );
            assert_eq!(
                history
                    .items()
                    .filter(|i| matches!(i, Item::ToolResult { .. }))
                    .count(),
                2
            );
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let messages = requests[1]["messages"].as_array().unwrap();
            let calls = messages
                .iter()
                .find_map(|m| m.get("tool_calls"))
                .unwrap()
                .as_array()
                .unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0]["id"], "call_a");
            assert_eq!(calls[1]["id"], "call_b");
            for id in ["call_a", "call_b"] {
                let results: Vec<_> = messages
                    .iter()
                    .filter(|m| m["role"] == "tool" && m["tool_call_id"] == id)
                    .collect();
                assert_eq!(results.len(), 1);
                assert!(results[0]["content"].as_str().unwrap().contains("echo:"));
            }
        }
    }
}

#[tokio::test]
async fn unfinished_or_truncated_chat_calls_never_execute() {
    for mode in [None, Some(ToolCallDispatchMode::AfterResponse)] {
        for (label, tail) in [
            ("bare eof", vec![]),
            ("done without tool finish", vec!["[DONE]".into()]),
            (
                "length",
                vec![chunk(json!({}), Some("length")), "[DONE]".into()],
            ),
            (
                "content filter",
                vec![chunk(json!({}), Some("content_filter")), "[DONE]".into()],
            ),
        ] {
            // Arguments that never close prove nothing: without a closing
            // bracket or a non-truncating finish, the call never completes.
            let mut frames = vec![chunk(
                json!({"tool_calls":[tool_start(0,"unfinished", "{")] }),
                None,
            )];
            frames.extend(tail);
            let client = ChatClient::new(frames);
            let requests = client.requests.clone();
            let tool = Echo::default();
            let mut engine = Engine::new(client);
            if let Some(mode) = mode {
                engine.set_tool_call_dispatch_mode(mode);
            }
            engine.register_tool(tool.definition());
            let mut history = History::new();
            let output =
                tokio::time::timeout(Duration::from_secs(5), engine.run(&mut history, "run"))
                    .await
                    .unwrap();
            assert!(
                matches!(output.result, EngineRunExit::Finished),
                "{label}: {:?}",
                output.result
            );
            assert!(tool.0.lock().unwrap().is_empty(), "{label} {mode:?}");
            assert!(
                !history
                    .items()
                    .any(|i| matches!(i, Item::ToolCall { .. } | Item::ToolResult { .. }))
            );
            assert_eq!(requests.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn malformed_completed_chat_arguments_commit_error_without_execution() {
    for mode in [None, Some(ToolCallDispatchMode::AfterResponse)] {
        for args in ["{", "[]", "null"] {
            let client = ChatClient::new(vec![
                chunk(json!({"tool_calls":[tool_start(0,"bad_args", args)]}), None),
                chunk(json!({}), Some("tool_calls")),
                "[DONE]".into(),
            ]);
            let requests = client.requests.clone();
            let tool = Echo::default();
            let mut engine = Engine::new(client);
            if let Some(mode) = mode {
                engine.set_tool_call_dispatch_mode(mode);
            }
            engine.register_tool(tool.definition());
            let mut history = History::new();
            let output =
                tokio::time::timeout(Duration::from_secs(5), engine.run(&mut history, "run"))
                    .await
                    .unwrap();
            assert!(
                matches!(output.result, EngineRunExit::Finished),
                "{:?}",
                output.result
            );
            assert!(tool.0.lock().unwrap().is_empty());
            assert_eq!(
                history
                    .items()
                    .filter(|i| matches!(i, Item::ToolResult { is_error: true, .. }))
                    .count(),
                1
            );
            assert_eq!(requests.lock().unwrap().len(), 2);
        }
    }
}

#[tokio::test]
async fn chat_stream_error_discards_calls_even_after_tool_finish() {
    for mode in [None, Some(ToolCallDispatchMode::AfterResponse)] {
        for finished in [false, true] {
            let mut frames = vec![chunk(
                json!({"tool_calls":[tool_start(0,"disconnected", "{}")] }),
                None,
            )];
            if finished {
                frames.push(chunk(json!({}), Some("tool_calls")));
            }
            let mut client = ChatClient::new(frames);
            client.ending = Ending::Error;
            let requests = client.requests.clone();
            let tool = Echo::default();
            let mut engine = Engine::new(client);
            if let Some(mode) = mode {
                engine.set_tool_call_dispatch_mode(mode);
            }
            engine.register_tool(tool.definition());
            let mut history = History::new();
            let output =
                tokio::time::timeout(Duration::from_secs(5), engine.run(&mut history, "run"))
                    .await
                    .unwrap();
            assert!(
                matches!(output.result, EngineRunExit::Finished),
                "{:?}",
                output.result
            );
            assert_eq!(
                requests.lock().unwrap().len(),
                2,
                "stream error must reach the safe continuation"
            );
            assert!(tool.0.lock().unwrap().is_empty());
            assert!(
                !history
                    .items()
                    .any(|i| matches!(i, Item::ToolCall { .. } | Item::ToolResult { .. }))
            );
        }
    }
}

#[tokio::test]
async fn chat_fallback_waits_for_response_and_cancel_never_dispatches() {
    for mode in [None, Some(ToolCallDispatchMode::AfterResponse)] {
        for finished in [false, true] {
            let mut frames = vec![chunk(
                json!({"tool_calls":[tool_start(0,"cancelled", "{}")] }),
                None,
            )];
            if finished {
                frames.push(chunk(json!({}), Some("tool_calls")));
            }
            let reached = Arc::new(tokio::sync::Notify::new());
            let mut client = ChatClient::new(frames);
            client.ending = Ending::Wait(reached.clone());
            let tool = Echo::default();
            let mut engine = Engine::new(client);
            if let Some(mode) = mode {
                engine.set_tool_call_dispatch_mode(mode);
            }
            engine.register_tool(tool.definition());
            let cancel = engine.cancel_sender();
            let run = tokio::spawn(async move {
                let mut history = History::new();
                let output = engine.run(&mut history, "run").await;
                (output, history)
            });
            tokio::time::timeout(Duration::from_secs(5), reached.notified())
                .await
                .unwrap();
            assert!(
                tool.0.lock().unwrap().is_empty(),
                "must not dispatch before EOF"
            );
            cancel.send(()).await.unwrap();
            let (output, history) = tokio::time::timeout(Duration::from_secs(5), run)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                output.result,
                EngineRunExit::Interrupted(agen::RunInterruptionReason::Cancelled)
            ));
            assert!(tool.0.lock().unwrap().is_empty());
            assert!(
                !history
                    .items()
                    .any(|i| matches!(i, Item::ToolCall { .. } | Item::ToolResult { .. }))
            );
        }
    }
}
