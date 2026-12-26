//! Catalog-to-HTTP contracts with a local synthetic SSE peer, not live providers.

use std::sync::{Arc, Mutex};

use agen::llm_client::Request;
use agen::llm_client::event::Event;
use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use futures::StreamExt;
use manifest::{AuthRef, ModelManifest, model_catalog};
use serde_json::{Value, json};

type Captures = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

async fn reply_chat(
    State(captures): State<Captures>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    captures.lock().unwrap().push((headers, body));
    let frames = [
        json!({"index":0,"delta":{"role":"assistant","content":"ok"},"finish_reason":null}),
        json!({"index":0,"delta":{},"finish_reason":"stop"}),
    ];
    let mut sse = String::new();
    for choice in frames {
        let frame = json!({"id":"reply","object":"chat.completion.chunk","created":0,"model":"fixture","choices":[choice]});
        sse.push_str(&format!("data: {frame}\n\n"));
    }
    let usage = json!({"id":"reply","object":"chat.completion.chunk","created":0,"model":"fixture","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}});
    sse.push_str(&format!("data: {usage}\n\ndata: [DONE]\n\n"));
    ([("content-type", "text/event-stream")], sse)
}

async fn reply_responses(
    State(captures): State<Captures>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl axum::response::IntoResponse {
    captures.lock().unwrap().push((headers, body));
    let events = [
        ("response.created", json!({"response": {"id": "resp_1"}})),
        (
            "response.output_item.added",
            json!({"output_index": 0, "item": {"type": "message", "id": "msg_1"}}),
        ),
        (
            "response.content_part.added",
            json!({"output_index": 0, "content_index": 0, "item_id": "msg_1", "part": {"type": "output_text", "text": ""}}),
        ),
        (
            "response.output_text.delta",
            json!({"output_index": 0, "content_index": 0, "item_id": "msg_1", "delta": "ok"}),
        ),
        (
            "response.content_part.done",
            json!({"output_index": 0, "content_index": 0, "item_id": "msg_1", "part": {"type": "output_text", "text": "ok"}}),
        ),
        (
            "response.completed",
            json!({"response": {"id": "resp_1", "usage": {"input_tokens": 3, "output_tokens": 1, "total_tokens": 4}}}),
        ),
    ];
    let mut sse = String::new();
    for (event, data) in events {
        sse.push_str(&format!("event: {event}\ndata: {data}\n\n"));
    }
    ([("content-type", "text/event-stream")], sse)
}

fn loopback_config(
    reference: &str,
    addr: std::net::SocketAddr,
    key_path: &std::path::Path,
) -> manifest::model_catalog::ModelConfig {
    let providers = model_catalog::load_builtin_providers().unwrap();
    let models = model_catalog::load_builtin_models().unwrap();
    let manifest = ModelManifest {
        ref_: Some(reference.into()),
        ..Default::default()
    };
    let mut config = model_catalog::resolve_with_catalogs(&manifest, &providers, &models).unwrap();
    // Replace only the authority, retaining the catalog's full path prefix
    // so a duplicated /v1 or a lost subscription path fails at the peer.
    let official = config.base_url.as_deref().unwrap();
    let prefix = official
        .strip_prefix("https://")
        .unwrap()
        .split_once('/')
        .unwrap()
        .1;
    config.base_url = Some(format!("http://{addr}/{prefix}"));
    config.auth = AuthRef::ApiKey {
        file: Some(key_path.to_path_buf()),
    };
    config
}

#[tokio::test]
async fn subscription_chat_catalog_resolution_builds_authenticated_chat_request_and_stream() {
    let captures: Captures = Default::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/provider/v1/chat/completions", post(reply_chat))
        .with_state(captures.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("fixture-key");
    std::fs::write(&key_path, "fixture-not-a-real-key\n").unwrap();

    let config = loopback_config("command-code/deepseek/deepseek-v4-flash", addr, &key_path);
    let client = worker::model_client::build_client_from_config(&config).unwrap();
    let mut stream = client
        .stream(Request::new().user("hello").cache_key("conversation-1"))
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert!(
        events
            .iter()
            .any(|event| { matches!(event, Event::Usage(u) if u.total_tokens == Some(4)) })
    );
    let captured = captures.lock().unwrap();
    let (headers, body) = captured.last().unwrap();
    assert_eq!(headers["authorization"], "Bearer fixture-not-a-real-key");
    assert_eq!(body["model"], "deepseek/deepseek-v4-flash");
    assert_eq!(
        body["messages"][0],
        json!({"role":"user","content":"hello"})
    );
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(captured.len(), 1);
    server.abort();
}

#[tokio::test]
async fn opencode_go_catalog_resolution_uses_responses_route() {
    let captures: Captures = Default::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/inference/go/openai/v1/responses", post(reply_responses))
        .with_state(captures.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("fixture-key");
    std::fs::write(&key_path, "fixture-not-a-real-key\n").unwrap();

    let config = loopback_config("opencode-go/deepseek-v4-pro", addr, &key_path);
    // Go transport-policy selection for the official endpoint is covered
    // by the model_client unit test; this peer verifies the Responses
    // request shape and stream decoding over the preserved path prefix.
    let client = worker::model_client::build_client_from_config(&config).unwrap();
    let mut stream = client
        .stream(Request::new().user("hello").cache_key("conversation-1"))
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert!(
        events
            .iter()
            .any(|event| { matches!(event, Event::Usage(u) if u.total_tokens == Some(4)) })
    );
    assert!(events.iter().any(|event| {
        matches!(event, Event::BlockDelta(d) if matches!(&d.delta, agen::llm_client::event::DeltaContent::Text(t) if t == "ok"))
    }));
    let captured = captures.lock().unwrap();
    let (headers, body) = captured.last().unwrap();
    assert_eq!(headers["authorization"], "Bearer fixture-not-a-real-key");
    assert_eq!(body["model"], "deepseek-v4-pro");
    assert_eq!(body["stream"], true);
    assert_eq!(
        body["input"][0]["content"][0],
        json!({"type": "input_text", "text": "hello"})
    );
    assert_eq!(body["prompt_cache_key"], "conversation-1");
    assert_eq!(captured.len(), 1);
    server.abort();
}
