//! Optional provider model-list fetching for dynamic catalog candidates.
//!
//! Fetching is never performed unless a provider declares a list source. The
//! response format is declared explicitly; a URL alone never implies a format
//! or an authentication scope. Credential-bearing headers are attached only to
//! the configured origin: cross-origin redirects are rejected before any auth
//! header is re-sent, and header values are marked sensitive so they never
//! appear in diagnostics.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue, LOCATION};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::llm_client::auth::AuthProvider;

/// Response format declared by a provider's model-list source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelListFormat {
    /// OpenAI-compatible `{"data":[{"id":"..."}]}`. Display and inference id
    /// are both `data[].id`.
    #[serde(rename = "openai_models")]
    OpenAiModels,
    /// Sign in with ChatGPT `{"models":[{"slug","display_name","visibility"}]}`.
    /// Only `visibility == "list"` entries are selectable, in server order;
    /// display uses `display_name`, inference uses `slug`.
    #[serde(rename = "signin_with_chatgpt")]
    SignInWithChatGpt,
}

/// One selectable model returned by a provider's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelListEntry {
    /// Inference id passed through to the provider (`slug` for Sign in with
    /// ChatGPT; `data[].id` for OpenAI-compatible lists).
    pub id: String,
    /// Optional display label. Consumers fall back to `id` when absent.
    pub display_name: Option<String>,
}

/// Resolved authentication for a model-list request.
///
/// Built by the caller from a provider's `AuthRef`; `agen` never reads secret
/// stores or Codex OAuth files on its own.
pub enum ModelListAuth {
    None,
    Bearer(String),
    Provider(Arc<dyn AuthProvider>),
}

impl fmt::Debug for ModelListAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "None"),
            Self::Bearer(_) => write!(f, "Bearer(..)"),
            Self::Provider(_) => write!(f, "Provider(..)"),
        }
    }
}

/// Bounds for one model-list fetch. Shared across all providers.
#[derive(Debug, Clone)]
pub struct ModelListLimits {
    /// Hard deadline covering DNS, connect, auth header resolution, redirects,
    /// body read, and decode.
    pub timeout: Duration,
    /// Maximum accumulated response body size. Lists are small; keep this
    /// bounded so a misconfigured endpoint cannot exhaust memory.
    pub max_body_bytes: usize,
    /// Maximum same-origin redirects to follow before giving up.
    pub max_redirects: u8,
}

impl Default for ModelListLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            max_body_bytes: 1024 * 1024,
            max_redirects: 3,
        }
    }
}

#[derive(Debug, Error)]
pub enum ModelListError {
    #[error("model list request failed")]
    Request,
    #[error("model list response body could not be read")]
    BodyRead,
    #[error("model list response was invalid")]
    InvalidResponse,
    #[error("model list URL was invalid")]
    InvalidUrl,
    #[error("model list authentication failed: {message}")]
    Auth { message: String },
    #[error("model list redirect to a different origin was denied")]
    RedirectDenied,
    #[error("model list request timed out after {0}s")]
    Timeout(u64),
    #[error("model list endpoint returned HTTP {0}")]
    HttpStatus(u16),
    #[error("model list response exceeded the size limit")]
    ResponseTooLarge,
    #[error("model list followed too many redirects")]
    TooManyRedirects,
}

/// Fetch a provider's model list with default limits.
pub async fn fetch(
    url: &str,
    format: ModelListFormat,
    auth: ModelListAuth,
) -> Result<Vec<ModelListEntry>, ModelListError> {
    fetch_with_limits(url, format, auth, &ModelListLimits::default()).await
}

/// Fetch a provider's model list with explicit limits (used by tests).
pub async fn fetch_with_limits(
    url: &str,
    format: ModelListFormat,
    auth: ModelListAuth,
    limits: &ModelListLimits,
) -> Result<Vec<ModelListEntry>, ModelListError> {
    tokio::time::timeout(limits.timeout, fetch_bounded(url, format, &auth, limits))
        .await
        .map_err(|_| ModelListError::Timeout(limits.timeout.as_secs()))?
}

async fn fetch_bounded(
    url: &str,
    format: ModelListFormat,
    auth: &ModelListAuth,
    limits: &ModelListLimits,
) -> Result<Vec<ModelListEntry>, ModelListError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| ModelListError::Request)?;
    let headers = auth_headers(auth).await?;

    let mut current = parse_url(url)?;
    for _ in 0..=limits.max_redirects {
        let response = client
            .get(current.clone())
            .headers(headers.clone())
            .send()
            .await
            .map_err(|_| ModelListError::Request)?;

        if response.status().is_redirection() {
            current = redirect_target(current, &response)?;
            continue;
        }
        if !response.status().is_success() {
            return Err(ModelListError::HttpStatus(response.status().as_u16()));
        }
        let body = read_body_bounded(response, limits.max_body_bytes).await?;
        return parse_entries(format, &body);
    }
    Err(ModelListError::TooManyRedirects)
}

fn parse_url(url: &str) -> Result<Url, ModelListError> {
    let parsed = Url::parse(url).map_err(|_| ModelListError::InvalidUrl)?;
    if parsed.scheme() != "https" && parsed.scheme() != "http" {
        return Err(ModelListError::InvalidUrl);
    }
    Ok(parsed)
}

async fn auth_headers(auth: &ModelListAuth) -> Result<HeaderMap, ModelListError> {
    let mut headers = HeaderMap::new();
    match auth {
        ModelListAuth::None => {}
        ModelListAuth::Bearer(token) => {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                ModelListError::Auth {
                    message: "invalid bearer token".into(),
                }
            })?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        ModelListAuth::Provider(provider) => {
            for (name, mut value) in
                provider
                    .headers()
                    .await
                    .map_err(|error| ModelListError::Auth {
                        message: error.to_string(),
                    })?
            {
                value.set_sensitive(true);
                headers.insert(name, value);
            }
        }
    }
    Ok(headers)
}

/// Follow only same-origin redirects. `url::Url::origin()` normalizes default
/// ports, so `https://host` and `https://host:443` compare equal while a
/// scheme, host, or port change is rejected before any header is re-sent.
fn redirect_target(current: Url, response: &reqwest::Response) -> Result<Url, ModelListError> {
    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|value| value.to_str().ok())
        .ok_or(ModelListError::RedirectDenied)?;
    let next = current
        .join(location)
        .map_err(|_| ModelListError::RedirectDenied)?;
    if current.origin() != next.origin() {
        return Err(ModelListError::RedirectDenied);
    }
    Ok(next)
}

async fn read_body_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, ModelListError> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(ModelListError::ResponseTooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ModelListError::BodyRead)?
    {
        if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
            return Err(ModelListError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn parse_entries(
    format: ModelListFormat,
    body: &[u8],
) -> Result<Vec<ModelListEntry>, ModelListError> {
    match format {
        ModelListFormat::OpenAiModels => {
            #[derive(Deserialize)]
            struct Response {
                data: Vec<Item>,
            }
            #[derive(Deserialize)]
            struct Item {
                id: String,
            }
            let parsed: Response =
                serde_json::from_slice(body).map_err(|_| ModelListError::InvalidResponse)?;
            Ok(parsed
                .data
                .into_iter()
                .filter(|item| !item.id.is_empty())
                .map(|item| ModelListEntry {
                    id: item.id,
                    display_name: None,
                })
                .collect())
        }
        ModelListFormat::SignInWithChatGpt => {
            #[derive(Deserialize)]
            struct Response {
                models: Vec<Item>,
            }
            #[derive(Deserialize)]
            struct Item {
                slug: String,
                #[serde(default)]
                display_name: Option<String>,
                #[serde(default)]
                visibility: Option<String>,
            }
            let parsed: Response =
                serde_json::from_slice(body).map_err(|_| ModelListError::InvalidResponse)?;
            Ok(parsed
                .models
                .into_iter()
                .filter(|item| item.visibility.as_deref() == Some("list") && !item.slug.is_empty())
                .map(|item| ModelListEntry {
                    id: item.slug,
                    display_name: item.display_name.filter(|name| !name.trim().is_empty()),
                })
                .collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm_client::ClientError;
    use reqwest::header::{HeaderName, HeaderValue};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn quick_limits() -> ModelListLimits {
        ModelListLimits {
            timeout: Duration::from_secs(5),
            max_body_bytes: 1024 * 1024,
            max_redirects: 3,
        }
    }

    #[tokio::test]
    async fn openai_models_format_maps_ids_in_order() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [
                    {"id": "vendor/model-a"},
                    {"id": "vendor/model-b"}
                ]
            })))
            .mount(&server)
            .await;

        let entries = fetch_with_limits(
            &format!("{}/v1/models", server.uri()),
            ModelListFormat::OpenAiModels,
            ModelListAuth::None,
            &quick_limits(),
        )
        .await
        .unwrap();

        assert_eq!(
            entries,
            vec![
                ModelListEntry {
                    id: "vendor/model-a".into(),
                    display_name: None,
                },
                ModelListEntry {
                    id: "vendor/model-b".into(),
                    display_name: None,
                },
            ]
        );
    }

    #[tokio::test]
    async fn signin_with_chatgpt_filters_visibility_and_uses_slug() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": [
                    {"slug": "gpt-6", "display_name": "GPT 6", "visibility": "list"},
                    {"slug": "gpt-6-hidden", "display_name": "Hidden", "visibility": "hidden"},
                    {"slug": "no-display", "visibility": "list"}
                ]
            })))
            .mount(&server)
            .await;

        let entries = fetch_with_limits(
            &format!("{}/models", server.uri()),
            ModelListFormat::SignInWithChatGpt,
            ModelListAuth::None,
            &quick_limits(),
        )
        .await
        .unwrap();

        assert_eq!(
            entries,
            vec![
                ModelListEntry {
                    id: "gpt-6".into(),
                    display_name: Some("GPT 6".into()),
                },
                ModelListEntry {
                    id: "no-display".into(),
                    display_name: None,
                },
            ]
        );
    }

    #[tokio::test]
    async fn empty_lists_are_ok_not_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": []
            })))
            .mount(&server)
            .await;

        let entries = fetch_with_limits(
            &format!("{}/models", server.uri()),
            ModelListFormat::OpenAiModels,
            ModelListAuth::None,
            &quick_limits(),
        )
        .await
        .unwrap();
        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn invalid_response_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;

        let result = fetch_with_limits(
            &format!("{}/models", server.uri()),
            ModelListFormat::OpenAiModels,
            ModelListAuth::None,
            &quick_limits(),
        )
        .await;
        assert!(matches!(result, Err(ModelListError::InvalidResponse)));
    }

    #[tokio::test]
    async fn missing_id_field_is_invalid() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"not_id": "x"}]
            })))
            .mount(&server)
            .await;

        let result = fetch_with_limits(
            &format!("{}/models", server.uri()),
            ModelListFormat::OpenAiModels,
            ModelListAuth::None,
            &quick_limits(),
        )
        .await;
        assert!(matches!(result, Err(ModelListError::InvalidResponse)));
    }

    #[tokio::test]
    async fn cross_origin_redirect_is_denied_without_following() {
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "vendor/model-a"}]
            })))
            .mount(&target)
            .await;

        let origin = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/models", target.uri())),
            )
            .mount(&origin)
            .await;

        let result = fetch_with_limits(
            &format!("{}/models", origin.uri()),
            ModelListFormat::OpenAiModels,
            ModelListAuth::Bearer("secret-token".into()),
            &quick_limits(),
        )
        .await;
        assert!(matches!(result, Err(ModelListError::RedirectDenied)));
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn same_origin_redirect_is_followed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/list"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/models"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "vendor/model-a"}]
            })))
            .mount(&server)
            .await;

        let entries = fetch_with_limits(
            &format!("{}/list", server.uri()),
            ModelListFormat::OpenAiModels,
            ModelListAuth::None,
            &quick_limits(),
        )
        .await
        .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "vendor/model-a");
    }

    #[tokio::test]
    async fn bearer_auth_header_is_sent() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("Authorization", "Bearer secret-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "vendor/model-a"}]
            })))
            .mount(&server)
            .await;

        let entries = fetch_with_limits(
            &format!("{}/models", server.uri()),
            ModelListFormat::OpenAiModels,
            ModelListAuth::Bearer("secret-token".into()),
            &quick_limits(),
        )
        .await
        .unwrap();
        assert_eq!(entries.len(), 1);
    }

    #[derive(Debug)]
    struct FixedHeaderProvider;

    #[async_trait::async_trait]
    impl AuthProvider for FixedHeaderProvider {
        async fn headers(&self) -> Result<Vec<(HeaderName, HeaderValue)>, ClientError> {
            Ok(vec![(
                HeaderName::from_static("x-test-auth"),
                HeaderValue::from_static("provider-value"),
            )])
        }
    }

    #[tokio::test]
    async fn provider_auth_headers_are_sent() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .and(header("x-test-auth", "provider-value"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{"id": "vendor/model-a"}]
            })))
            .mount(&server)
            .await;

        let entries = fetch_with_limits(
            &format!("{}/models", server.uri()),
            ModelListFormat::OpenAiModels,
            ModelListAuth::Provider(Arc::new(FixedHeaderProvider)),
            &quick_limits(),
        )
        .await
        .unwrap();
        assert_eq!(entries.len(), 1);
    }

    #[tokio::test]
    async fn timeout_is_classified() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data": []}))
                    .set_delay(Duration::from_secs(5)),
            )
            .mount(&server)
            .await;

        let limits = ModelListLimits {
            timeout: Duration::from_millis(50),
            max_body_bytes: 1024 * 1024,
            max_redirects: 3,
        };
        let result = fetch_with_limits(
            &format!("{}/models", server.uri()),
            ModelListFormat::OpenAiModels,
            ModelListAuth::None,
            &limits,
        )
        .await;
        assert!(matches!(result, Err(ModelListError::Timeout(_))));
    }
}
