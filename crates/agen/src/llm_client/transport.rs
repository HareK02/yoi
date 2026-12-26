//! `HttpTransport<S: Scheme>` handles all LLM wire schemes with one shared
//! HTTP client.
//!
//! Scheme-specific differences are delegated to [`Scheme`] implementations;
//! backend-specific HTTP policy is explicitly injected via [`TransportPolicy`].

use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt, TryStreamExt};
use reqwest::header::{
    ACCEPT, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue,
    RETRY_AFTER, TRANSFER_ENCODING,
};
use serde_json::{Map, Value, json};

use super::auth::{AuthProvider, AuthRequirement};
use super::capability::ModelCapability;
use super::client::{ConfigWarning, LlmClient, ResponseStream};
use super::error::ClientError;
use super::event::Event;
use super::scheme::Scheme;
use super::types::{Request, RequestConfig};

pub const DEFAULT_STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(20);
pub const DEFAULT_FIRST_STREAM_EVENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Runtime representation of authentication resolved for use in requests.
///
/// - `None`: send no authentication headers (opt-out for Ollama, etc.).
/// - `ApiKey`: static API key string.
/// - `Custom`: build headers dynamically for each request.
#[derive(Debug, Clone)]
pub enum ResolvedAuth {
    None,
    ApiKey(String),
    Custom(Arc<dyn AuthProvider>),
}

impl ResolvedAuth {
    /// Check whether resolved authentication matches the requirement at construction.
    ///
    /// - `ResolvedAuth::None` declares no authentication, so any `AuthRequirement`
    ///   is accepted (Ollama reuses the Anthropic scheme with
    ///   `required_auth = XApiKey`, but works without authentication headers).
    /// - `ResolvedAuth::Custom` declares that all header construction is handled
    ///   externally, so it is accepted regardless of the scheme's required format.
    pub fn matches(&self, req: AuthRequirement) -> bool {
        match (self, req) {
            (Self::None, _) => true,
            (Self::Custom(_), _) => true,
            (
                Self::ApiKey(_),
                AuthRequirement::Bearer
                | AuthRequirement::XApiKey
                | AuthRequirement::QueryParam { .. },
            ) => true,
            _ => false,
        }
    }
}

/// Request body encoding policy used by [`HttpTransport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestBodyEncoding {
    /// Send the request body as plain JSON.
    Json,
    /// Send the request body as zstd-compressed JSON with `Content-Encoding: zstd`.
    ZstdJson,
}

impl Default for RequestBodyEncoding {
    fn default() -> Self {
        Self::Json
    }
}

/// Conversation header policy used by [`HttpTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationHeaderPolicy {
    /// Do not derive any transport headers from [`Request::cache_key`].
    None,
    /// Require a stable coding conversation ID in [`Request::cache_key`] and
    /// identify Yoi to OpenCode Go with its own user agent.
    OpenCodeGo,
    /// Send OpenAI-compatible conversation headers from [`Request::cache_key`].
    OpenAiCompatible {
        /// Send the legacy `session_id` header in addition to `session-id`.
        include_legacy_session_id: bool,
        /// Send `thread-id` with the same value as `session-id`.
        include_thread_id: bool,
        /// Send `x-client-request-id` with the same value as `session-id`.
        include_client_request_id: bool,
    },
}

impl Default for ConversationHeaderPolicy {
    fn default() -> Self {
        Self::None
    }
}

/// Backend-specific HTTP transport policy.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TransportPolicy {
    /// How to serialize and encode the HTTP request body.
    pub request_body_encoding: RequestBodyEncoding,
    /// Optional backend-specific conversation headers derived from request metadata.
    pub conversation_headers: ConversationHeaderPolicy,
}

impl TransportPolicy {
    /// Plain JSON requests with no derived conversation headers.
    pub fn standard() -> Self {
        Self::default()
    }

    /// OpenCode Go requires the harness's own user agent and a stable coding
    /// conversation ID; keep its request body as plain JSON.
    pub fn opencode_go() -> Self {
        Self {
            request_body_encoding: RequestBodyEncoding::Json,
            conversation_headers: ConversationHeaderPolicy::OpenCodeGo,
        }
    }

    /// OpenAI-compatible backend profile that uses zstd JSON bodies and
    /// conversation headers derived from [`Request::cache_key`].
    pub fn openai_compatible_zstd() -> Self {
        Self {
            request_body_encoding: RequestBodyEncoding::ZstdJson,
            conversation_headers: ConversationHeaderPolicy::OpenAiCompatible {
                include_legacy_session_id: true,
                include_thread_id: true,
                include_client_request_id: true,
            },
        }
    }
}
fn header_value_for_diagnostics(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn response_header_diagnostics(headers: &HeaderMap) -> serde_json::Value {
    serde_json::json!({
        "content_type": header_value_for_diagnostics(headers, CONTENT_TYPE.as_str()),
        "content_encoding": header_value_for_diagnostics(headers, CONTENT_ENCODING.as_str()),
        "transfer_encoding": header_value_for_diagnostics(headers, TRANSFER_ENCODING.as_str()),
        "content_length": header_value_for_diagnostics(headers, CONTENT_LENGTH.as_str()),
    })
}

fn request_header_diagnostics(headers: &HeaderMap) -> serde_json::Value {
    serde_json::json!({
        "content_type": header_value_for_diagnostics(headers, CONTENT_TYPE.as_str()),
        "content_encoding": header_value_for_diagnostics(headers, CONTENT_ENCODING.as_str()),
        "accept": header_value_for_diagnostics(headers, ACCEPT.as_str()),
        "openai_beta": header_value_for_diagnostics(headers, "openai-beta"),
        "session_id_present": headers.contains_key("session-id"),
        "thread_id_present": headers.contains_key("thread-id"),
        "legacy_session_id_present": headers.contains_key("session_id"),
        "legacy_thread_id_present": headers.contains_key("thread_id"),
        "x_client_request_id_present": headers.contains_key("x-client-request-id"),
        "chatgpt_account_id_present": headers.contains_key("chatgpt-account-id"),
    })
}

fn sse_error_context(status: u16, headers: &serde_json::Value, source: &str) -> String {
    let field = |name: &str| {
        headers
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<none>")
    };
    format!(
        "SSE stream parse failed after HTTP {status}: {source}; content-type={}, content-encoding={}, transfer-encoding={}, content-length={}",
        field("content_type"),
        field("content_encoding"),
        field("transfer_encoding"),
        field("content_length")
    )
}

/// Shared HTTP transport layer for schemes.
pub struct HttpTransport<S: Scheme> {
    http_client: reqwest::Client,
    scheme: S,
    model_id: String,
    base_url: String,
    auth: ResolvedAuth,
    capability: ModelCapability,
    context_window: Option<u64>,
    policy: TransportPolicy,
}

impl<S: Scheme> HttpTransport<S> {
    /// Create a transport. `base_url` accepts an optional trailing slash
    /// (normalized internally).
    pub fn new(
        scheme: S,
        model_id: impl Into<String>,
        base_url: impl Into<String>,
        auth: ResolvedAuth,
        capability: ModelCapability,
    ) -> Self {
        let base_url = base_url.into();
        let base_url = base_url.trim_end_matches('/').to_string();
        Self {
            http_client: reqwest::Client::new(),
            scheme,
            model_id: model_id.into(),
            base_url,
            auth,
            capability,
            context_window: None,
            policy: TransportPolicy::default(),
        }
    }

    /// Supply the resolved model's effective, backend-clamped context limit.
    ///
    /// Client-change validation fails closed when this metadata is missing.
    /// Ordinary streaming is unchanged; the construction layer owns resolution.
    pub fn with_context_window(mut self, context_window: u64) -> Self {
        self.context_window = Some(context_window);
        self
    }

    /// Set a backend-specific HTTP transport policy.
    pub fn with_transport_policy(mut self, policy: TransportPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Inject a custom HTTP client (e.g. for tests).
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        self.http_client = client;
        self
    }

    fn build_url(&self) -> String {
        let path = self.scheme.path(&self.model_id);
        let url = format!("{}{}", self.base_url, path);
        // Append the key to the URL for query-parameter authentication, as in Gemini.
        if let (AuthRequirement::QueryParam { name }, ResolvedAuth::ApiKey(key)) =
            (self.scheme.required_auth(), &self.auth)
        {
            let sep = if url.contains('?') { '&' } else { '?' };
            format!("{url}{sep}{name}={key}")
        } else {
            url
        }
    }

    async fn build_headers(&self) -> Result<HeaderMap, ClientError> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        match (&self.auth, self.scheme.required_auth()) {
            (ResolvedAuth::None, _) | (_, AuthRequirement::None) => {}
            (ResolvedAuth::Custom(provider), _) => {
                for (name, mut value) in provider.headers().await? {
                    value.set_sensitive(true);
                    headers.insert(name, value);
                }
            }
            (ResolvedAuth::ApiKey(key), AuthRequirement::Bearer) => {
                let mut val = HeaderValue::from_str(&format!("Bearer {key}"))
                    .map_err(|e| ClientError::Config(format!("invalid api key: {e}")))?;
                val.set_sensitive(true);
                headers.insert("Authorization", val);
            }
            (ResolvedAuth::ApiKey(key), AuthRequirement::XApiKey) => {
                let mut val = HeaderValue::from_str(key.as_str())
                    .map_err(|e| ClientError::Config(format!("invalid api key: {e}")))?;
                val.set_sensitive(true);
                headers.insert("x-api-key", val);
            }
            (_, AuthRequirement::QueryParam { .. }) => {
                // Query parameters were already added by `build_url`.
            }
            (ResolvedAuth::ApiKey(_), AuthRequirement::Custom) => {
                // ApiKey should never reach a scheme requiring Custom (`matches()`
                // rejects it). Do nothing as a conservative fallback.
            }
        }

        for (name, value) in self.scheme.additional_headers() {
            let hv = HeaderValue::from_str(&value)
                .map_err(|e| ClientError::Config(format!("invalid header {name}: {e}")))?;
            headers.insert(name, hv);
        }

        Ok(headers)
    }

    fn apply_stream_headers(
        &self,
        headers: &mut HeaderMap,
        request: &Request,
    ) -> Result<(), ClientError> {
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));

        if self.policy.conversation_headers == ConversationHeaderPolicy::OpenCodeGo {
            let cache_key = request
                .cache_key
                .as_deref()
                .filter(|key| !key.trim().is_empty())
                .ok_or_else(|| {
                    ClientError::Config(
                        "OpenCode Go requires a nonempty stable conversation cache_key".to_string(),
                    )
                })?;
            let value = HeaderValue::from_str(cache_key).map_err(|e| {
                ClientError::Config(format!(
                    "invalid OpenCode Go conversation header value: {e}"
                ))
            })?;
            headers.insert(HeaderName::from_static("x-opencode-session"), value);
            headers.insert(
                reqwest::header::USER_AGENT,
                HeaderValue::from_static(concat!("yoi/", env!("CARGO_PKG_VERSION"))),
            );
        }

        if let ConversationHeaderPolicy::OpenAiCompatible {
            include_legacy_session_id,
            include_thread_id,
            include_client_request_id,
        } = self.policy.conversation_headers
            && let Some(cache_key) = request.cache_key.as_deref()
        {
            let value = HeaderValue::from_str(cache_key).map_err(|e| {
                ClientError::Config(format!("invalid conversation header value: {e}"))
            })?;
            headers.insert(HeaderName::from_static("session-id"), value.clone());
            if include_thread_id {
                headers.insert(HeaderName::from_static("thread-id"), value.clone());
            }
            if include_legacy_session_id {
                headers.insert(HeaderName::from_static("session_id"), value.clone());
            }
            if include_client_request_id {
                headers.insert(HeaderName::from_static("x-client-request-id"), value);
            }
        }

        Ok(())
    }

    fn encode_request_body(
        &self,
        body: &serde_json::Value,
        headers: &mut HeaderMap,
    ) -> Result<RequestBody, ClientError> {
        match self.policy.request_body_encoding {
            RequestBodyEncoding::Json => Ok(RequestBody::Json(body.clone())),
            RequestBodyEncoding::ZstdJson => {
                let raw = serde_json::to_vec(body)?;
                let raw_json_bytes = raw.len();
                let compressed =
                    zstd::stream::encode_all(std::io::Cursor::new(raw), 3).map_err(|e| {
                        ClientError::Config(format!("failed to zstd-compress request: {e}"))
                    })?;
                headers.insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
                Ok(RequestBody::CompressedJson {
                    bytes: compressed,
                    raw_json_bytes,
                })
            }
        }
    }
}

enum RequestBody {
    Json(serde_json::Value),
    CompressedJson {
        bytes: Vec<u8>,
        raw_json_bytes: usize,
    },
}

impl RequestBody {
    fn encoding(&self) -> &'static str {
        match self {
            Self::Json(_) => "json",
            Self::CompressedJson { .. } => "zstd",
        }
    }

    fn raw_json_bytes(&self) -> Option<usize> {
        match self {
            Self::Json(body) => serde_json::to_vec(body).ok().map(|bytes| bytes.len()),
            Self::CompressedJson { raw_json_bytes, .. } => Some(*raw_json_bytes),
        }
    }

    fn wire_bytes(&self) -> Option<usize> {
        match self {
            Self::Json(body) => serde_json::to_vec(body).ok().map(|bytes| bytes.len()),
            Self::CompressedJson { bytes, .. } => Some(bytes.len()),
        }
    }
}

fn auth_kind(auth: &ResolvedAuth) -> &'static str {
    match auth {
        ResolvedAuth::None => "none",
        ResolvedAuth::ApiKey(_) => "api_key",
        ResolvedAuth::Custom(_) => "custom",
    }
}

fn emit_transport_trace(request: &Request, label: &str, data: Value) {
    if let Some(trace) = &request.transport_trace {
        trace.emit(label, data);
    }
}

fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn request_body_shape_payload(body: &Value) -> Value {
    let mut map = Map::new();
    if let Some(input) = body.get("input").and_then(Value::as_array) {
        let items_json_bytes = serde_json::to_vec(input).map(|bytes| bytes.len()).ok();
        let mut reasoning_items = 0usize;
        let mut reasoning_encrypted_content_count = 0usize;
        let mut reasoning_encrypted_content_bytes = 0usize;
        for item in input {
            if item.get("type").and_then(Value::as_str) != Some("reasoning") {
                continue;
            }
            reasoning_items += 1;
            if let Some(encrypted) = item.get("encrypted_content").and_then(Value::as_str) {
                reasoning_encrypted_content_count += 1;
                reasoning_encrypted_content_bytes += encrypted.len();
            }
        }
        map.insert("items_len".to_string(), json!(input.len()));
        map.insert("items_json_bytes".to_string(), json!(items_json_bytes));
        map.insert("reasoning_items".to_string(), json!(reasoning_items));
        map.insert(
            "reasoning_encrypted_content_count".to_string(),
            json!(reasoning_encrypted_content_count),
        );
        map.insert(
            "reasoning_encrypted_content_bytes".to_string(),
            json!(reasoning_encrypted_content_bytes),
        );
    }
    Value::Object(map)
}

fn api_error_code(error: &ClientError) -> Option<&str> {
    match error {
        ClientError::Api { code, .. } => code.as_deref(),
        _ => None,
    }
}

fn is_context_length_exceeded(error: &ClientError) -> bool {
    matches!(error, ClientError::ContextWindowExceeded)
}

async fn response_with_timeout(
    future: impl std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
    timeout: Duration,
    phase: &'static str,
) -> Result<reqwest::Response, ClientError> {
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| ClientError::Timeout { phase, timeout })?
        .map_err(ClientError::Http)
}

impl<S: Scheme + Clone> Clone for HttpTransport<S> {
    fn clone(&self) -> Self {
        Self {
            http_client: self.http_client.clone(),
            scheme: self.scheme.clone(),
            model_id: self.model_id.clone(),
            base_url: self.base_url.clone(),
            auth: self.auth.clone(),
            capability: self.capability.clone(),
            context_window: self.context_window,
            policy: self.policy.clone(),
        }
    }
}

/// Convert an error response to `ClientError::Api`.
async fn classify_error_response(resp: reqwest::Response) -> ClientError {
    let status = resp.status().as_u16();
    let retry_after = resp
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let text = resp.text().await.unwrap_or_default();
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
        let error = json.get("error").unwrap_or(&json);
        let code = error
            .get("code")
            .and_then(|v| v.as_str())
            .or_else(|| error.get("type").and_then(|v| v.as_str()))
            .map(String::from);
        let message = error
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or(&text)
            .to_string();
        if code.as_deref() == Some("context_length_exceeded") {
            return ClientError::ContextWindowExceeded;
        }
        ClientError::Api {
            status: Some(status),
            code,
            message,
            retry_after,
        }
    } else {
        ClientError::Api {
            status: Some(status),
            code: None,
            message: text,
            retry_after,
        }
    }
}

#[async_trait]
impl<S: Scheme + Clone + 'static> LlmClient for HttpTransport<S> {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    fn validate_request_for_client_change(&self, request: &Request) -> Result<(), String> {
        use super::{Item, ToolCallingSupport};

        let has_tool_history = request
            .items
            .iter()
            .any(|item| matches!(item, Item::ToolCall { .. } | Item::ToolResult { .. }));
        if self.capability.tool_calling == ToolCallingSupport::None
            && (has_tool_history || !request.tools.is_empty())
        {
            return Err("new model cannot preserve tool calls/results or registered tools".into());
        }
        let mut image_estimate = 0_u64;
        for item in &request.items {
            match item {
                Item::ToolResult { attachments, .. } => {
                    if !attachments.is_empty() && !self.capability.vision {
                        return Err("new model cannot preserve history image attachments".into());
                    }
                    for attachment in attachments {
                        let crate::tool::Attachment::Image(image) = attachment;
                        let size = imagesize::blob_size(image.data()).map_err(|_| {
                            "cannot assess image context for model change: unreadable dimensions".to_string()
                        })?;
                        let pixels = (size.width as u64).saturating_mul(size.height as u64);
                        if pixels == 0 {
                            return Err(
                                "cannot assess image context for model change: zero dimensions"
                                    .into(),
                            );
                        }
                        // Compressed bytes can conceal arbitrarily large images.
                        // Without model-specific image tokenizers, reserve one
                        // token per pixel in addition to the wire-byte estimate.
                        image_estimate = image_estimate.saturating_add(pixels);
                    }
                }
                Item::Reasoning { summary, .. } => {
                    // The engine excludes provider-bound reasoning before
                    // validation; a direct caller passing it unfiltered
                    // still fails here rather than sending it cross-model.
                    if item.is_opaque_or_signed_reasoning() {
                        return Err(
                            "model change cannot safely transfer opaque or signed reasoning".into(),
                        );
                    }
                    if !self
                        .scheme
                        .preserves_unsigned_reasoning(!summary.is_empty(), &self.capability)
                    {
                        return Err("new scheme cannot preserve reasoning text and summary".into());
                    }
                }
                _ => {}
            }
        }

        let limit = self
            .context_window
            .filter(|limit| *limit > 0)
            .ok_or_else(|| "new model context limit is unavailable".to_string())?;
        let body = self
            .scheme
            .build_request_body(&self.model_id, request, &self.capability);
        // No old-model usage measurements: use the complete new wire body at
        // one token per serialized byte, deliberately more conservative than
        // the ordinary bytes/4 fallback. This includes system/tools and binary
        // encodings rather than pretending images cost no context. It remains
        // an estimate, not a tokenizer or a provider acceptance guarantee.
        let wire_bytes = serde_json::to_vec(&body)
            .map_err(|error| format!("new model request estimate failed: {error}"))?
            .len() as u64;
        let input_estimate = wire_bytes.saturating_add(image_estimate);
        let reserved_output = self.scheme.output_token_reserve(request);
        if input_estimate.saturating_add(reserved_output) > limit {
            return Err(format!(
                "new model context estimate exceeds limit (input={input_estimate}, output={reserved_output}, limit={limit})"
            ));
        }
        Ok(())
    }

    fn validate_config(&self, config: &RequestConfig) -> Vec<ConfigWarning> {
        self.scheme.validate_config(config)
    }

    fn tool_call_completion_support(&self) -> super::ToolCallCompletionSupport {
        self.scheme.tool_call_completion_support()
    }

    async fn stream(&self, request: Request) -> Result<ResponseStream, ClientError> {
        let total_started = Instant::now();
        let path = self.scheme.path(&self.model_id);
        emit_transport_trace(
            &request,
            "transport_start",
            json!({
                "model": &self.model_id,
                "path": path,
                "auth_kind": auth_kind(&self.auth),
                "required_auth": format!("{:?}", self.scheme.required_auth()),
                "request_body_encoding": format!("{:?}", self.policy.request_body_encoding),
                "conversation_headers": format!("{:?}", self.policy.conversation_headers),
                "cache_key_present": request.cache_key.is_some(),
                "stream_open_timeout_ms": DEFAULT_STREAM_OPEN_TIMEOUT.as_millis() as u64,
            }),
        );

        let url = self.build_url();
        let headers_started = Instant::now();
        emit_transport_trace(
            &request,
            "transport_headers_start",
            json!({
                "auth_kind": auth_kind(&self.auth),
                "required_auth": format!("{:?}", self.scheme.required_auth()),
            }),
        );
        let mut headers = match self.build_headers().await {
            Ok(headers) => {
                emit_transport_trace(
                    &request,
                    "transport_headers_done",
                    json!({
                        "elapsed_ms": headers_started.elapsed().as_millis() as u64,
                        "headers_len": headers.len(),
                        "headers": request_header_diagnostics(&headers),
                    }),
                );
                headers
            }
            Err(error) => {
                emit_transport_trace(
                    &request,
                    "transport_headers_error",
                    json!({
                        "elapsed_ms": headers_started.elapsed().as_millis() as u64,
                        "error": error.to_string(),
                    }),
                );
                return Err(error);
            }
        };

        let stream_headers_started = Instant::now();
        if let Err(error) = self.apply_stream_headers(&mut headers, &request) {
            emit_transport_trace(
                &request,
                "transport_stream_headers_error",
                json!({
                    "elapsed_ms": stream_headers_started.elapsed().as_millis() as u64,
                    "error": error.to_string(),
                }),
            );
            return Err(error);
        }
        emit_transport_trace(
            &request,
            "transport_stream_headers_done",
            json!({
                "elapsed_ms": stream_headers_started.elapsed().as_millis() as u64,
                "headers_len": headers.len(),
                "headers": request_header_diagnostics(&headers),
            }),
        );

        let body_started = Instant::now();
        emit_transport_trace(&request, "transport_body_build_start", json!({}));
        let body = self
            .scheme
            .build_request_body(&self.model_id, &request, &self.capability);
        let body_shape = request_body_shape_payload(&body);
        emit_transport_trace(
            &request,
            "transport_body_build_done",
            json!({
                "elapsed_ms": body_started.elapsed().as_millis() as u64,
                "body_kind": json_value_kind(&body),
                "request_shape": body_shape.clone(),
            }),
        );

        let encode_started = Instant::now();
        let request_body = match self.encode_request_body(&body, &mut headers) {
            Ok(body) => body,
            Err(error) => {
                emit_transport_trace(
                    &request,
                    "transport_body_encode_error",
                    json!({
                        "elapsed_ms": encode_started.elapsed().as_millis() as u64,
                        "error": error.to_string(),
                    }),
                );
                return Err(error);
            }
        };
        let final_request_headers = request_header_diagnostics(&headers);
        let body_compression = request_body.encoding().to_string();
        emit_transport_trace(
            &request,
            "transport_body_encode_done",
            json!({
                "elapsed_ms": encode_started.elapsed().as_millis() as u64,
                "encoding": body_compression.as_str(),
                "body_compression": body_compression.as_str(),
                "raw_json_bytes": request_body.raw_json_bytes(),
                "wire_bytes": request_body.wire_bytes(),
                "request_shape": body_shape.clone(),
                "headers": final_request_headers.clone(),
            }),
        );

        let builder = self.http_client.post(&url).headers(headers);
        let builder = match request_body {
            RequestBody::Json(body) => builder.json(&body),
            RequestBody::CompressedJson { bytes, .. } => builder.body(bytes),
        };

        let send_started = Instant::now();
        emit_transport_trace(&request, "transport_http_send_start", json!({}));
        let response =
            match response_with_timeout(builder.send(), DEFAULT_STREAM_OPEN_TIMEOUT, "stream_open")
                .await
            {
                Ok(response) => {
                    let response_headers = response_header_diagnostics(response.headers());
                    emit_transport_trace(
                        &request,
                        "transport_http_headers_received",
                        json!({
                            "elapsed_ms": send_started.elapsed().as_millis() as u64,
                            "status": response.status().as_u16(),
                            "success": response.status().is_success(),
                            "headers": response_headers,
                        }),
                    );
                    response
                }
                Err(error) => {
                    emit_transport_trace(
                        &request,
                        "transport_http_send_error",
                        json!({
                            "elapsed_ms": send_started.elapsed().as_millis() as u64,
                            "error": error.to_string(),
                        }),
                    );
                    return Err(error);
                }
            };

        if !response.status().is_success() {
            let status = response.status().as_u16();
            let retry_after_present = response.headers().get(RETRY_AFTER).is_some();
            let error = classify_error_response(response).await;
            let context_length_exceeded = is_context_length_exceeded(&error);
            emit_transport_trace(
                &request,
                "transport_http_status_error",
                json!({
                    "status": status,
                    "retry_after_present": retry_after_present,
                    "api_error_code": api_error_code(&error),
                    "context_length_exceeded": context_length_exceeded,
                    "provider_usage_absent": context_length_exceeded,
                    "request_shape": body_shape.clone(),
                    "request_headers": final_request_headers.clone(),
                    "body_compression": body_compression.as_str(),
                }),
            );
            return Err(error);
        }

        emit_transport_trace(
            &request,
            "transport_stream_ready",
            json!({
                "elapsed_ms": total_started.elapsed().as_millis() as u64,
            }),
        );

        let scheme = self.scheme.clone();
        let status = response.status().as_u16();
        let response_headers = response_header_diagnostics(response.headers());
        let transport_trace = request.transport_trace.clone();
        let byte_stream = response.bytes_stream().map_err(std::io::Error::other);
        let event_stream = byte_stream.eventsource();

        // Keep scheme-specific parsing state for each stream.
        let mut state = <S::State as Default>::default();

        let stream = event_stream
            .map(move |result| match result {
                Ok(frame) => match scheme.parse_sse(&frame.event, &frame.data, &mut state) {
                    Ok(events) => Ok(events),
                    Err(e) => Err(e),
                },
                Err(e) => {
                    let source = e.to_string();
                    let message = sse_error_context(status, &response_headers, &source);
                    if let Some(trace) = &transport_trace {
                        trace.emit(
                            "transport_sse_parse_error",
                            json!({
                                "status": status,
                                "headers": response_headers.clone(),
                                "error": source,
                            }),
                        );
                    }
                    Err(ClientError::Sse(message))
                }
            })
            .map(|res| {
                let s: Pin<Box<dyn Stream<Item = Result<Event, ClientError>> + Send>> = match res {
                    Ok(events) => Box::pin(futures::stream::iter(events.into_iter().map(Ok))),
                    Err(e) => Box::pin(futures::stream::once(async move { Err(e) })),
                };
                s
            })
            .flatten();

        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug)]
    struct TestAuthProvider;

    #[async_trait]
    impl AuthProvider for TestAuthProvider {
        async fn headers(&self) -> Result<Vec<(HeaderName, HeaderValue)>, ClientError> {
            Ok(vec![
                (
                    HeaderName::from_static("authorization"),
                    HeaderValue::from_static("Bearer test-token"),
                ),
                (
                    HeaderName::from_static("chatgpt-account-id"),
                    HeaderValue::from_static("account-1"),
                ),
            ])
        }
    }

    #[derive(Clone)]
    struct TestScheme;

    impl Scheme for TestScheme {
        type State = ();

        fn default_base_url(&self) -> &'static str {
            "https://example.test"
        }

        fn path(&self, _model_id: &str) -> String {
            "/responses".to_string()
        }

        fn required_auth(&self) -> AuthRequirement {
            AuthRequirement::Bearer
        }

        fn build_request_body(
            &self,
            model_id: &str,
            request: &Request,
            _capability: &ModelCapability,
        ) -> serde_json::Value {
            json!({
                "model": model_id,
                "input_len": request.items.len(),
                "prompt_cache_key": request.cache_key,
            })
        }

        fn parse_sse(
            &self,
            _event_type: &str,
            _data: &str,
            _state: &mut Self::State,
        ) -> Result<Vec<Event>, ClientError> {
            Ok(Vec::new())
        }

        fn default_capability(&self) -> ModelCapability {
            ModelCapability::minimal()
        }
    }

    fn transport(auth: ResolvedAuth) -> HttpTransport<TestScheme> {
        HttpTransport::new(
            TestScheme,
            "gpt-test",
            "https://example.test",
            auth,
            ModelCapability::minimal(),
        )
    }

    #[test]
    fn sse_error_context_includes_response_headers() {
        let headers = json!({
            "content_type": "application/octet-stream",
            "content_encoding": "gzip",
            "transfer_encoding": "chunked",
            "content_length": "123",
        });

        let message = sse_error_context(200, &headers, "stream did not contain valid UTF-8");

        assert!(message.contains("HTTP 200"));
        assert!(message.contains("stream did not contain valid UTF-8"));
        assert!(message.contains("content-type=application/octet-stream"));
        assert!(message.contains("content-encoding=gzip"));
        assert!(message.contains("transfer-encoding=chunked"));
        assert!(message.contains("content-length=123"));
    }

    #[test]
    fn response_header_diagnostics_redacts_to_safe_header_subset() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("identity"));
        headers.insert("authorization", HeaderValue::from_static("Bearer secret"));

        let diagnostics = response_header_diagnostics(&headers);

        assert_eq!(diagnostics["content_type"], "text/event-stream");
        assert_eq!(diagnostics["content_encoding"], "identity");
        assert!(diagnostics.get("authorization").is_none());
    }

    #[test]
    fn request_body_shape_counts_reasoning_encrypted_content() {
        let payload = request_body_shape_payload(&json!({
            "reasoning": { "summary": "auto" },
            "input": [
                { "type": "message", "role": "user", "content": [] },
                { "type": "reasoning", "encrypted_content": "abc", "summary": [] },
                { "type": "reasoning", "encrypted_content": "defgh", "summary": [] }
            ]
        }));
        assert_eq!(payload["items_len"], 3);
        assert_eq!(payload["reasoning_items"], 2);
        assert_eq!(payload["reasoning_encrypted_content_count"], 2);
        assert_eq!(payload["reasoning_encrypted_content_bytes"], 8);
        assert!(payload["items_json_bytes"].as_u64().unwrap() > 0);
    }

    #[tokio::test]
    async fn response_timeout_returns_retryable_lifecycle_timeout() {
        let err = response_with_timeout(
            std::future::pending::<Result<reqwest::Response, reqwest::Error>>(),
            Duration::from_millis(5),
            "stream_open",
        )
        .await
        .unwrap_err();

        assert!(crate::llm_client::error::is_retryable(&err));
        assert!(matches!(
            err,
            ClientError::Timeout {
                phase: "stream_open",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn transport_policy_adds_conversation_headers_and_zstd_body() {
        let transport = transport(ResolvedAuth::Custom(Arc::new(TestAuthProvider)))
            .with_transport_policy(TransportPolicy::openai_compatible_zstd());
        let request = Request::new().user("hello").cache_key("segment-123");
        let mut headers = transport.build_headers().await.unwrap();
        transport
            .apply_stream_headers(&mut headers, &request)
            .unwrap();
        let body = transport.scheme.build_request_body(
            &transport.model_id,
            &request,
            &transport.capability,
        );
        let encoded = transport.encode_request_body(&body, &mut headers).unwrap();

        assert_eq!(headers.get(ACCEPT).unwrap(), "text/event-stream");
        assert_eq!(headers.get("session-id").unwrap(), "segment-123");
        assert_eq!(headers.get("thread-id").unwrap(), "segment-123");
        assert_eq!(headers.get("session_id").unwrap(), "segment-123");
        assert_eq!(headers.get("x-client-request-id").unwrap(), "segment-123");
        assert_eq!(headers.get(CONTENT_ENCODING).unwrap(), "zstd");
        assert!(headers.get("x-opencode-session").is_none());
        assert!(headers.get("user-agent").is_none());

        let diagnostics = request_header_diagnostics(&headers);
        assert_eq!(diagnostics["content_type"], "application/json");
        assert_eq!(diagnostics["content_encoding"], "zstd");
        assert_eq!(diagnostics["accept"], "text/event-stream");
        assert!(diagnostics["session_id_present"].as_bool().unwrap());
        assert!(diagnostics["thread_id_present"].as_bool().unwrap());
        assert!(diagnostics["legacy_session_id_present"].as_bool().unwrap());
        assert!(
            diagnostics["x_client_request_id_present"]
                .as_bool()
                .unwrap()
        );
        assert!(diagnostics["chatgpt_account_id_present"].as_bool().unwrap());

        let RequestBody::CompressedJson {
            bytes: compressed,
            raw_json_bytes,
        } = encoded
        else {
            panic!("transport policy should zstd-compress request body");
        };
        assert!(raw_json_bytes > 0);
        let decoded = zstd::stream::decode_all(std::io::Cursor::new(compressed)).unwrap();
        let decoded: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(decoded["prompt_cache_key"], "segment-123");
    }

    #[tokio::test]
    async fn opencode_go_policy_sends_own_headers_and_plain_json() {
        let transport = transport(ResolvedAuth::ApiKey("api-key".to_string()))
            .with_transport_policy(TransportPolicy::opencode_go());
        let request = Request::new().user("hello").cache_key("conversation-123");
        let mut headers = transport.build_headers().await.unwrap();
        headers.insert("user-agent", HeaderValue::from_static("other-harness/1"));
        transport
            .apply_stream_headers(&mut headers, &request)
            .unwrap();
        let body = transport.scheme.build_request_body(
            &transport.model_id,
            &request,
            &transport.capability,
        );
        let encoded = transport.encode_request_body(&body, &mut headers).unwrap();

        assert_eq!(headers.get(ACCEPT).unwrap(), "text/event-stream");
        assert_eq!(headers.get(CONTENT_TYPE).unwrap(), "application/json");
        assert_eq!(headers.get("authorization").unwrap(), "Bearer api-key");
        assert_eq!(
            headers.get("x-opencode-session").unwrap(),
            "conversation-123"
        );
        assert_eq!(
            headers.get("user-agent").unwrap(),
            concat!("yoi/", env!("CARGO_PKG_VERSION"))
        );
        for name in [
            "session-id",
            "session_id",
            "thread-id",
            "x-client-request-id",
        ] {
            assert!(headers.get(name).is_none(), "unexpected {name}");
        }
        assert!(headers.get(CONTENT_ENCODING).is_none());
        let RequestBody::Json(decoded) = encoded else {
            panic!("OpenCode Go should keep request body as JSON");
        };
        assert_eq!(decoded, body);
    }

    #[test]
    fn opencode_go_session_is_stable_across_requests() {
        let transport =
            transport(ResolvedAuth::None).with_transport_policy(TransportPolicy::opencode_go());
        for message in ["first turn", "second turn"] {
            let request = Request::new().user(message).cache_key("conversation-123");
            let mut headers = HeaderMap::new();
            transport
                .apply_stream_headers(&mut headers, &request)
                .unwrap();
            assert_eq!(
                headers.get("x-opencode-session").unwrap(),
                "conversation-123"
            );
        }
    }

    #[test]
    fn opencode_go_rejects_missing_empty_or_invalid_session() {
        let transport =
            transport(ResolvedAuth::None).with_transport_policy(TransportPolicy::opencode_go());
        for key in [
            None,
            Some(""),
            Some(" \t "),
            Some("bad\r\nvalue"),
            Some("bad\0value"),
        ] {
            let mut request = Request::new().user("hello");
            request.cache_key = key.map(str::to_string);
            let mut headers = HeaderMap::new();
            assert!(
                matches!(
                    transport.apply_stream_headers(&mut headers, &request),
                    Err(ClientError::Config(_))
                ),
                "session {key:?} should be rejected"
            );
            assert!(headers.get("x-opencode-session").is_none());
            assert!(headers.get("user-agent").is_none());
        }
    }

    #[test]
    fn standard_policy_does_not_require_or_validate_conversation_key() {
        let transport = transport(ResolvedAuth::None);
        for key in [None, Some(""), Some("bad\r\nvalue")] {
            let mut request = Request::new();
            request.cache_key = key.map(str::to_string);
            let mut headers = HeaderMap::new();
            headers.insert("user-agent", HeaderValue::from_static("custom-client/1"));
            transport
                .apply_stream_headers(&mut headers, &request)
                .unwrap();
            assert!(headers.get("x-opencode-session").is_none());
            assert_eq!(headers.get("user-agent").unwrap(), "custom-client/1");
        }
    }

    #[tokio::test]
    async fn standard_policy_does_not_get_conversation_headers_or_compression() {
        let transport = transport(ResolvedAuth::ApiKey("api-key".to_string()));
        let request = Request::new().user("hello").cache_key("segment-123");
        let mut headers = transport.build_headers().await.unwrap();
        transport
            .apply_stream_headers(&mut headers, &request)
            .unwrap();
        let body = transport.scheme.build_request_body(
            &transport.model_id,
            &request,
            &transport.capability,
        );
        let encoded = transport.encode_request_body(&body, &mut headers).unwrap();

        assert_eq!(headers.get(ACCEPT).unwrap(), "text/event-stream");
        assert!(headers.get("session-id").is_none());
        assert!(headers.get("thread-id").is_none());
        assert!(headers.get("session_id").is_none());
        assert!(headers.get("x-client-request-id").is_none());
        assert!(headers.get(CONTENT_ENCODING).is_none());
        assert!(headers.get("x-opencode-session").is_none());
        assert!(headers.get("user-agent").is_none());

        let RequestBody::Json(decoded) = encoded else {
            panic!("standard transport policy should keep request body as JSON");
        };
        assert_eq!(decoded["prompt_cache_key"], "segment-123");
    }
}
