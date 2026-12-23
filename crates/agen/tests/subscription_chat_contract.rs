//! Synthetic Chat contract fixtures, not recordings or live service verification.
//! Connects HttpTransport + OpenAIScheme over loopback wiremock; run with
//! `cargo test -p agen --test subscription_chat_contract` (default features).

use agen::llm_client::event::{BlockType, DeltaContent, Event};
use agen::llm_client::scheme::{Scheme, openai_chat::OpenAIScheme};
use agen::llm_client::transport::{HttpTransport, ResolvedAuth, TransportPolicy};
use agen::llm_client::types::{Item, Request};
use agen::llm_client::{ClientError, LlmClient};
use futures::StreamExt;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn transport(server: &MockServer, policy: TransportPolicy) -> HttpTransport<OpenAIScheme> {
    let scheme = OpenAIScheme::new().with_reasoning_content(true);
    let capability = scheme.default_capability();
    HttpTransport::new(
        scheme,
        "deepseek-v4-pro",
        server.uri(),
        ResolvedAuth::ApiKey("synthetic-key".into()),
        capability,
    )
    .with_transport_policy(policy)
}

fn request() -> Request {
    let mut request = Request::new().user("Use the tool");
    request.cache_key = Some("synthetic-conversation".into());
    request
}

fn chunk(delta: Value, finish: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"id":"synthetic", "object":"chat.completion.chunk", "created":0,
        "model":"deepseek-v4-pro", "choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    )
}

#[tokio::test]
async fn fragmented_reasoning_tools_text_usage_roundtrip_and_opencode_headers() {
    let server = MockServer::start().await;
    let sse = [
        chunk(json!({"reasoning_content":"Think "}), Value::Null),
        chunk(json!({"reasoning_content":"first"}), Value::Null),
        chunk(json!({"content":"Checking "}), Value::Null),
        chunk(json!({"content":"now"}), Value::Null),
        chunk(json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{\"q\":"}}]}), Value::Null),
        chunk(json!({"tool_calls":[{"index":0,"function":{"arguments":"\"x\"}"}}]}), Value::Null),
        chunk(json!({}), json!("tool_calls")),
        format!("data: {}\n\n", json!({"id":"synthetic","object":"chat.completion.chunk","created":0,"model":"deepseek-v4-pro","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}})),
        "data: [DONE]\n\n".into(),
    ].concat();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;
    let client = transport(&server, TransportPolicy::opencode_go());
    let mut stream = client.stream(request()).await.unwrap();
    let collector = agen::timeline::ThinkingBlockCollector::new();
    let mut timeline = agen::timeline::Timeline::new();
    timeline.on_thinking_block(collector.clone());
    let mut thinking = String::new();
    let mut text = String::new();
    let mut args = String::new();
    let mut stopped = false;
    let mut usage = false;
    while let Some(event) = stream.next().await {
        let event = event.unwrap();
        timeline.dispatch(&event);
        match event {
            Event::BlockDelta(d) => match d.delta {
                DeltaContent::Thinking(t) => thinking.push_str(&t),
                DeltaContent::Text(t) => {
                    assert!(stopped);
                    text.push_str(&t);
                }
                DeltaContent::InputJson(t) => args.push_str(&t),
            },
            Event::BlockStop(s) if s.block_type == BlockType::Thinking => stopped = true,
            Event::Usage(u) => {
                assert_eq!(u.total_tokens, Some(15));
                usage = true;
            }
            _ => {}
        }
    }
    assert_eq!(thinking, "Think first");
    assert_eq!(text, "Checking now");
    assert_eq!(args, r#"{"q":"x"}"#);
    assert!(usage);
    let collected = collector.take_collected();
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0].text.as_deref(), Some(thinking.as_str()));
    // Project the reasoning retained by the production timeline collector.
    let next = request()
        .item(Item::assistant_response_boundary("response_1"))
        .item(Item::reasoning(collected[0].text.clone().unwrap()))
        .item(Item::assistant_message(text))
        .item(Item::tool_call("call_1", "lookup", args))
        .item(Item::tool_result("call_1", "found"));
    let mut stream = client.stream(next).await.unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for req in &requests {
        assert_eq!(
            req.headers.get("x-opencode-session").unwrap(),
            "synthetic-conversation"
        );
        assert_eq!(
            req.headers.get("authorization").unwrap(),
            "Bearer synthetic-key"
        );
        assert_eq!(
            req.headers.get("user-agent").unwrap(),
            concat!("yoi/", env!("CARGO_PKG_VERSION"))
        );
        assert!(req.headers.get("session-id").is_none());
        assert!(req.headers.get("content-encoding").is_none());
    }
    let body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(body["messages"][1]["reasoning_content"], "Think first");
    assert_eq!(body["messages"][1]["content"], "Checking now");
    assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "call_1");
    assert_eq!(body["messages"][2]["role"], "tool");
    assert_eq!(body["messages"][2]["tool_call_id"], "call_1");
}

#[tokio::test]
async fn empty_content_reasoning_chunks_coalesce_into_one_thinking_block() {
    // Compatible endpoints carry `content: ""` alongside each
    // reasoning_content fragment. Those empty deltas must not close the
    // thinking block per fragment.
    let server = MockServer::start().await;
    let sse = [
        chunk(
            json!({"reasoning_content":"Think ","content":""}),
            Value::Null,
        ),
        chunk(
            json!({"reasoning_content":"first","content":""}),
            Value::Null,
        ),
        chunk(json!({"content":"Checking now"}), Value::Null),
        chunk(json!({}), json!("stop")),
        "data: [DONE]\n\n".into(),
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;
    let client = transport(&server, TransportPolicy::opencode_go());
    let mut stream = client.stream(request()).await.unwrap();
    let collector = agen::timeline::ThinkingBlockCollector::new();
    let mut timeline = agen::timeline::Timeline::new();
    timeline.on_thinking_block(collector.clone());
    let mut thinking = String::new();
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        let event = event.unwrap();
        timeline.dispatch(&event);
        if let Event::BlockDelta(d) = event {
            match d.delta {
                DeltaContent::Thinking(t) => thinking.push_str(&t),
                DeltaContent::Text(t) => text.push_str(&t),
                DeltaContent::InputJson(_) => {}
            }
        }
    }
    assert_eq!(thinking, "Think first");
    assert_eq!(text, "Checking now");
    let collected = collector.take_collected();
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0].text.as_deref(), Some("Think first"));
}

#[tokio::test]
async fn sequential_tool_calls_finalize_on_stop_finish() {
    // Compatible providers may finish a tool-calling turn with `stop`
    // instead of `tool_calls`; started calls must still finalize.
    let server = MockServer::start().await;
    let sse = [
        chunk(
            json!({"reasoning_content":"Think ","content":""}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{\"q\":"}}]}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls":[{"index":0,"function":{"arguments":"\"x\"}"}}]}),
            Value::Null,
        ),
        chunk(
            json!({"tool_calls":[{"index":1,"id":"call_2","type":"function","function":{"name":"second","arguments":"{}"}}]}),
            Value::Null,
        ),
        chunk(json!({}), json!("stop")),
        "data: [DONE]\n\n".into(),
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&server)
        .await;
    let client = transport(&server, TransportPolicy::opencode_go());
    let mut stream = client.stream(request()).await.unwrap();
    let thinking_collector = agen::timeline::ThinkingBlockCollector::new();
    let tool_collector = agen::timeline::ToolCallCollector::new();
    let mut timeline = agen::timeline::Timeline::new();
    timeline.on_thinking_block(thinking_collector.clone());
    timeline.on_tool_use_block(tool_collector.clone());
    while let Some(event) = stream.next().await {
        timeline.dispatch(&event.unwrap());
    }

    assert_eq!(thinking_collector.take_collected().len(), 1);
    let calls = tool_collector.take_collected();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id, "call_1");
    assert_eq!(calls[0].name, "lookup");
    assert_eq!(calls[0].input, json!({"q": "x"}));
    assert_eq!(calls[1].id, "call_2");
    assert_eq!(calls[1].name, "second");
    assert_eq!(calls[1].input, json!({}));
}

#[tokio::test]
async fn subscription_http_failures_preserve_status_without_retry_or_fallback() {
    for policy in [TransportPolicy::opencode_go(), TransportPolicy::standard()] {
        for status in [400, 401, 403, 429, 500, 503] {
            let server = MockServer::start().await;
            Mock::given(method("POST")).and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({"error":{"message":"synthetic failure","type":"api_error","code":"synthetic_error"}})))
                .mount(&server).await;
            match transport(&server, policy.clone()).stream(request()).await {
                Err(ClientError::Api {
                    status: Some(actual),
                    ..
                }) => assert_eq!(actual, status),
                Err(other) => panic!("unexpected error: {other:?}"),
                Ok(_) => panic!("HTTP {status} must fail"),
            }
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1, "status {status} must not retry");
            assert_eq!(requests[0].url.path(), "/v1/chat/completions");
        }
    }
}
