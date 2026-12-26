//! Host prepare/replace -> Engine pause/resume -> real scheme/HTTP request path.
//! Only the old model stream and new model endpoint are fixtures; history,
//! tool dispatch, run budgeting, validation, and wire conversion are production.
use super::*;
use agen::HistoryEntry;
use agen::llm_client::capability::{ModelCapability, ToolCallingSupport};
use agen::llm_client::scheme::{
    Scheme, anthropic::AnthropicScheme, gemini::GeminiScheme, openai_chat::OpenAIScheme,
    openai_responses::OpenAIResponsesScheme,
};
use agen::llm_client::transport::{HttpTransport, ResolvedAuth};
use agen::tool::{Attachment, ImageAttachment};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn candidate<S: Scheme>(scheme: S, capability: ModelCapability, limit: u64) -> Box<dyn LlmClient> {
    Box::new(
        HttpTransport::new(
            scheme,
            "new-model",
            "http://unused.invalid",
            ResolvedAuth::None,
            capability,
        )
        .with_context_window(limit),
    )
}

fn chat_candidate(limit: u64) -> Box<dyn LlmClient> {
    let scheme = OpenAIScheme::new();
    let capability = scheme.default_capability();
    candidate(scheme, capability, limit)
}

async fn completion_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(concat!(
                "data: {\"id\":\"response-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"new-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"continued\"}}]}\n\n",
                "data: {\"id\":\"response-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"new-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )))
        .mount(&server).await;
    server
}

fn server_client(server: &MockServer) -> Box<dyn LlmClient> {
    let scheme = OpenAIScheme::new();
    Box::new(
        HttpTransport::new(
            scheme.clone(),
            "new-model",
            server.uri(),
            ResolvedAuth::None,
            scheme.default_capability(),
        )
        .with_context_window(20_000),
    )
}

#[tokio::test]
async fn client_change_preserves_paused_tool_and_consumed_budget() {
    for max_turns in [1, 2] {
        let server = completion_server().await;
        let old = MockLlmClient::new(vec![
            Event::tool_use_start(0, "call_1", "count_tool"),
            Event::tool_input_delta(0, "{}"),
            Event::tool_use_stop(0),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ]);
        let old_observer = old.clone();
        let tool = CountingTool::new("count_tool");
        let mut engine = Engine::new(Box::new(old) as Box<dyn LlmClient>);
        engine.set_max_turns(Some(max_turns));
        engine.set_system_prompt("same system");
        engine.register_tool(tool.definition());
        engine.set_interceptor(PauseToolOnce {
            calls: AtomicUsize::new(0),
        });
        engine.set_cache_anchor(Some(0));
        engine.set_cache_key(Some("conversation".into()));
        let mut history = History::new();
        let mut engine = engine.lock(&history);
        assert!(matches!(
            engine.run(&mut history, "call it").await,
            EngineRunExit::Paused
        ));
        let mut engine = engine.unlock();
        assert_eq!(engine.active_run_turn_count(), Some(1));
        assert_eq!(tool.call_count(), 0);
        let before = history.clone();
        let new = server_client(&server);
        assert!(engine.validate_client_change(&new, &history).is_ok());
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "prepare must not infer"
        );
        engine.replace_client(new); // The host's durable commit belongs before this call.
        assert_eq!(history, before);
        assert_eq!(engine.turn_count(), 1);
        assert_eq!(engine.llm_call_count(), 1);
        assert_eq!(engine.active_run_turn_count(), Some(1));
        let mut engine = engine.lock(&history);
        let exit = engine.resume(&mut history).await;
        assert_eq!(tool.call_count(), 1, "pending tool executes exactly once");
        assert_eq!(old_observer.requests().len(), 1);
        assert_eq!(engine.active_run_turn_count(), None);
        if max_turns == 1 {
            assert!(matches!(
                exit,
                EngineRunExit::Interrupted(RunInterruptionReason::LimitReached)
            ));
            assert_eq!(engine.turn_count(), 1);
            assert!(server.received_requests().await.unwrap().is_empty());
        } else {
            assert!(matches!(exit, EngineRunExit::Finished), "{exit:?}");
            assert_eq!(engine.turn_count(), 2);
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
            assert_eq!(body["model"], "new-model");
            assert_eq!(body["messages"][0]["content"], "same system");
            let messages = body["messages"].as_array().unwrap();
            assert!(
                messages
                    .iter()
                    .any(|message| message["role"] == "user" && message["content"] == "call it")
            );
            assert!(
                messages
                    .iter()
                    .any(|message| message["tool_calls"][0]["id"] == "call_1")
            );
            assert!(messages.iter().any(|message| message["role"] == "tool" && message["tool_call_id"] == "call_1"));
            assert_eq!(body["tools"][0]["function"]["name"], "count_tool");
        }
        assert_eq!(
            history
                .items()
                .filter(
                    |item| matches!(item, Item::ToolResult { call_id, .. } if call_id == "call_1")
                )
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn client_change_does_not_reexecute_result_unknown_tools_on_continuation() {
    use agen::ToolResultDisposition;
    use agen::llm_client::ItemStatus;
    let server = completion_server().await;
    let tool = CountingTool::new("count_tool");
    let mut engine = Engine::new(Box::new(MockLlmClient::new(Vec::new())) as Box<dyn LlmClient>);
    engine.register_tool(tool.definition());
    engine.tool_server_handle().flush_pending();
    let mut history = History::from_items(vec![
        Item::user_message("prior operation"),
        Item::tool_call("unknown", "count_tool", "{}")
            .with_tool_execution_metadata(0, Some("previous-batch:unknown".into()))
            .with_status(ItemStatus::InProgress),
        Item::tool_result_item_with_disposition_and_attachments(
            "unknown",
            "provider result unknown",
            None,
            ToolResultDisposition::OutcomeUnknown,
            Vec::new(),
        ),
    ]);
    let prefix = history.clone();
    let new = server_client(&server);
    engine.validate_client_change(&new, &history).unwrap();
    engine.replace_client(new);
    let mut engine = engine.lock(&history);
    assert!(matches!(
        engine.resume(&mut history).await,
        EngineRunExit::Finished
    ));
    assert_eq!(
        tool.call_count(),
        0,
        "model replacement must not turn unknown into pending"
    );
    assert_eq!(&history.entries()[..prefix.len()], prefix.entries());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(body["messages"].as_array().unwrap().iter().any(|message| {
        message["tool_call_id"] == "unknown"
            && message["content"]
                .as_str()
                .unwrap_or_default()
                .contains("provider result unknown")
    }));
}

#[test]
fn client_change_excludes_opaque_reasoning_from_candidate_validation() {
    let mut identified = Item::reasoning("plain");
    if let Item::Reasoning { id, .. } = &mut identified {
        *id = Some("provider-item".into());
    }
    for item in [
        Item::reasoning("plan").with_signature("signed"),
        Item::reasoning("").with_encrypted_content("opaque"),
        identified,
    ] {
        let history =
            History::from_entries(vec![HistoryEntry::new(item, "saved-entry".to_string())]);
        let before = history.clone();
        let old: Box<dyn LlmClient> = Box::new(MockLlmClient::new(completed_text_events()));
        let engine = Engine::new_annotated(old);
        // Provider-bound reasoning is excluded from the candidate
        // request instead of rejecting the switch; validation itself
        // never mutates the caller's annotated history. The host drops
        // the same items from its in-memory history at apply time.
        engine
            .validate_client_change(&chat_candidate(20_000), &history)
            .unwrap();
        assert_eq!(history, before);
        assert_eq!(engine.turn_count(), 0);
    }
}

#[test]
fn client_change_accepts_only_lossless_unsigned_reasoning_projection() {
    let engine = Engine::new(Box::new(MockLlmClient::new(Vec::new())) as Box<dyn LlmClient>);
    let plain = History::from_items(vec![Item::reasoning("portable plan")]);
    let summary = History::from_items(vec![
        Item::reasoning("portable plan").with_reasoning_summary(vec!["summary".into()]),
    ]);
    let mut capability = OpenAIResponsesScheme::new().default_capability();
    capability.reasoning = None;
    assert!(
        engine
            .validate_client_change(
                &candidate(OpenAIResponsesScheme::new(), capability, 20_000),
                &plain
            )
            .is_err(),
        "native reasoning requires model support"
    );
    let mut reasoning_capability = OpenAIResponsesScheme::new().default_capability();
    reasoning_capability.reasoning = Some(agen::llm_client::ReasoningSupport::Effort);
    for (client, plain_ok, summary_ok) in [
        (chat_candidate(20_000), true, false),
        (
            candidate(
                GeminiScheme::new(),
                GeminiScheme::new().default_capability(),
                20_000,
            ),
            true,
            false,
        ),
        (
            candidate(OpenAIResponsesScheme::new(), reasoning_capability, 20_000),
            true,
            true,
        ),
        (
            candidate(
                AnthropicScheme::new(),
                AnthropicScheme::new().default_capability(),
                20_000,
            ),
            false,
            false,
        ),
    ] {
        assert_eq!(
            engine.validate_client_change(&client, &plain).is_ok(),
            plain_ok
        );
        assert_eq!(
            engine.validate_client_change(&client, &summary).is_ok(),
            summary_ok
        );
    }
}

fn image_history(data: Vec<u8>) -> History {
    History::from_items(vec![
        Item::tool_call("image", "view", "{}"),
        Item::tool_result_item_with_attachments(
            "image",
            "image",
            None,
            false,
            vec![Attachment::Image(ImageAttachment::new("image/png", data))],
        ),
    ])
}

fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.resize(40, 0);
    bytes
}

#[test]
fn client_change_checks_images_tools_context_and_unknown_clients() {
    let mut engine = Engine::new(Box::new(MockLlmClient::new(Vec::new())) as Box<dyn LlmClient>);
    let image_history = image_history(png_header(10, 10));
    let mut cap = OpenAIScheme::new().default_capability();
    cap.vision = false;
    assert!(
        engine
            .validate_client_change(
                &candidate(OpenAIScheme::new(), cap.clone(), 20_000),
                &image_history
            )
            .unwrap_err()
            .contains("image")
    );
    cap.vision = true;
    assert!(
        engine
            .validate_client_change(
                &candidate(OpenAIScheme::new(), cap.clone(), 20_000),
                &image_history
            )
            .is_ok()
    );
    cap.tool_calling = ToolCallingSupport::None;
    assert!(
        engine
            .validate_client_change(
                &candidate(OpenAIScheme::new(), cap.clone(), 20_000),
                &image_history
            )
            .unwrap_err()
            .contains("tool")
    );
    let text_history = History::from_items(vec![Item::user_message("long input ".repeat(50))]);
    assert!(
        engine
            .validate_client_change(&chat_candidate(100), &text_history)
            .unwrap_err()
            .contains("context")
    );
    engine.set_system_prompt("large system ".repeat(100));
    assert!(
        engine
            .validate_client_change(&chat_candidate(1000), &History::new())
            .unwrap_err()
            .contains("context")
    );
    let unknown: Box<dyn LlmClient> = Box::new(MockLlmClient::new(Vec::new()));
    assert!(
        engine
            .validate_client_change(&unknown, &History::new())
            .unwrap_err()
            .contains("does not support")
    );
    let missing_limit: Box<dyn LlmClient> = Box::new(HttpTransport::new(
        OpenAIScheme::new(),
        "model",
        "http://unused.invalid",
        ResolvedAuth::None,
        cap,
    ));
    assert!(
        engine
            .validate_client_change(&missing_limit, &History::new())
            .unwrap_err()
            .contains("limit")
    );
}

#[test]
fn client_change_rejects_unassessable_or_oversized_image_context() {
    let engine = Engine::new(Box::new(MockLlmClient::new(Vec::new())) as Box<dyn LlmClient>);
    let mut capability = OpenAIScheme::new().default_capability();
    capability.vision = true;
    let client = candidate(OpenAIScheme::new(), capability, 20_000);
    for data in [vec![1, 2, 3], png_header(0, 20), png_header(2000, 2000)] {
        let history = image_history(data);
        let before = history.clone();
        assert!(
            engine
                .validate_client_change(&client, &history)
                .unwrap_err()
                .contains("context")
        );
        assert_eq!(history, before, "do not resize or strip images to fit");
    }
}

#[test]
fn client_change_requires_tool_schemas_and_accounts_for_output_budget() {
    let mut engine = Engine::new(Box::new(MockLlmClient::new(Vec::new())) as Box<dyn LlmClient>);
    let tool = CountingTool::new("tool");
    engine.register_tool(tool.definition());
    assert!(
        engine
            .validate_client_change(&chat_candidate(20_000), &History::new())
            .unwrap_err()
            .contains("deferred tools")
    );
    engine.tool_server_handle().flush_pending();
    let default_output = candidate(
        AnthropicScheme::new(),
        AnthropicScheme::new().default_capability(),
        4_000,
    );
    assert!(
        engine
            .validate_client_change(&default_output, &History::new())
            .unwrap_err()
            .contains("context"),
        "scheme-owned output default must be reserved"
    );
    let mut cap = OpenAIScheme::new().default_capability();
    cap.tool_calling = ToolCallingSupport::None;
    assert!(
        engine
            .validate_client_change(
                &candidate(OpenAIScheme::new(), cap, 20_000),
                &History::new()
            )
            .unwrap_err()
            .contains("registered tools")
    );
    engine.set_request_config(agen::llm_client::RequestConfig::new().with_max_tokens(20_000));
    assert!(
        engine
            .validate_client_change(&chat_candidate(20_000), &History::new())
            .unwrap_err()
            .contains("context")
    );
    assert_eq!(tool.call_count(), 0);
    assert_eq!(engine.turn_count(), 0);
}
