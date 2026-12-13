//! Catalog-to-HTTP contract with a local synthetic SSE peer, not a live provider.

use std::sync::{Arc, Mutex};

use agen::llm_client::Request;
use agen::llm_client::event::{Event, StopReason};
use axum::{Json, Router, extract::State, http::HeaderMap, routing::post};
use futures::StreamExt;
use manifest::{AuthRef, ModelManifest, model_catalog};
use serde_json::{Value, json};

type Captures = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

async fn reply(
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

#[tokio::test]
async fn subscription_catalog_resolution_builds_authenticated_chat_request_and_stream() {
    let providers = model_catalog::load_builtin_providers().unwrap();
    let models = model_catalog::load_builtin_models().unwrap();
    let captures: Captures = Default::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/inference/go/openai/v1/chat/completions", post(reply))
        .route("/provider/v1/chat/completions", post(reply))
        .with_state(captures.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("fixture-key");
    std::fs::write(&key_path, "fixture-not-a-real-key\n").unwrap();

    for (reference, model_id) in [
        ("opencode-go/deepseek-v4-pro", "deepseek-v4-pro"),
        (
            "command-code/deepseek/deepseek-v4-flash",
            "deepseek/deepseek-v4-flash",
        ),
    ] {
        let manifest = ModelManifest {
            ref_: Some(reference.into()),
            ..Default::default()
        };
        let mut config =
            model_catalog::resolve_with_catalogs(&manifest, &providers, &models).unwrap();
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
            file: Some(key_path.clone()),
        };
        let client = worker::model_client::build_client_from_config(&config).unwrap();
        let mut stream = client
            .stream(Request::new().user("hello").cache_key("conversation-1"))
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.unwrap());
        }
        assert!(events.iter().any(
            |event| matches!(event, Event::BlockStop(s) if s.stop_reason == Some(StopReason::EndTurn))
        ));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Usage(u) if u.total_tokens == Some(4)))
        );
        let captured = captures.lock().unwrap();
        let (headers, body) = captured.last().unwrap();
        assert_eq!(headers["authorization"], "Bearer fixture-not-a-real-key");
        assert_eq!(body["model"], model_id);
        assert_eq!(
            body["messages"][0],
            json!({"role":"user","content":"hello"})
        );
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
    }
    assert_eq!(captures.lock().unwrap().len(), 2);
    server.abort();
}
