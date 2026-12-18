//! Runtime-originated HTTP requests bound to Workspace boundaries.
//!
//! Signs the actual request method/path/body with Runtime identity, using the Backend URL from
//! an explicit Workspace issuer bundle as audience. Connection hints alone do not create
//! Account/Worker authority. Reads bounded responses with an async client; no blocking HTTP
//! clients on async Worker/runtime paths.

use std::error::Error as _;
use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use reqwest::header::HeaderMap;
use thiserror::Error;

use crate::auth::{
    RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeAuthError, RuntimeIdentityMaterial,
    RuntimeRequestSourceSigner,
};

pub mod plugin_delivery;

const DEFAULT_REQUEST_PROOF_TTL_SECONDS: u64 = 60;
const RUNTIME_ID_HEADER: &str = "x-yoi-runtime-id";
const WORKER_ID_HEADER: &str = "x-yoi-worker-id";

/// Optional Host-local transport. Implementations select their owned routes and
/// authenticate the signed request just as the network transport does. Returning
/// None selects HTTP; an admitted failure must never fall back to HTTP.
#[async_trait::async_trait]
pub trait EmbeddedWorkspaceRequestDispatcher: std::fmt::Debug + Send + Sync {
    async fn dispatch(
        &self,
        method: &str,
        path_and_query: &str,
        body: &[u8],
        headers: &HeaderMap,
    ) -> Option<Result<worker::WorkspaceResponse, String>>;
}

#[derive(Clone, Debug)]
pub struct RuntimeWorkspaceRequestClient {
    workspace_id: String,
    base_url: String,
    runtime_id: String,
    request_source: Option<(RuntimeRequestSourceSigner, String)>,
    embedded_dispatcher: Option<std::sync::Arc<dyn EmbeddedWorkspaceRequestDispatcher>>,
}

#[derive(Clone, Debug)]
pub(crate) struct RuntimeWorkspaceRequest {
    pub method: reqwest::Method,
    pub path_and_query: String,
    pub body: Vec<u8>,
    pub headers: HeaderMap,
    pub permission: String,
    pub worker_id: Option<String>,
    pub timeout: Option<Duration>,
    pub max_response_bytes: usize,
}

pub(crate) enum TextPolicy {
    Ordinary,
    SingleAttempt,
    Ticket,
}

#[derive(Debug)]
pub(crate) struct RuntimeWorkspaceResponse {
    pub status: reqwest::StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

#[derive(Debug, Error)]
pub(crate) enum RuntimeWorkspaceRequestError {
    #[error("invalid Workspace request: {0}")]
    InvalidRequest(String),
    #[error("failed to sign Workspace request: {0}")]
    Sign(#[from] RuntimeAuthError),
    #[error("Workspace request failed: {message}")]
    Transport {
        message: String,
        timeout: bool,
        response_status: Option<u16>,
    },
    #[error("Workspace response exceeded {max_response_bytes} bytes")]
    ResponseTooLarge {
        status: u16,
        max_response_bytes: usize,
    },
}

impl RuntimeWorkspaceRequestError {
    fn transport(error: reqwest::Error) -> Self {
        let timeout = error.is_timeout();
        Self::Transport {
            message: reqwest_error_chain(&error),
            response_status: None,
            timeout,
        }
    }
}

#[derive(Clone)]
pub(crate) struct RuntimeWorkspaceRequestAuthorizer {
    workspace_id: String,
    runtime_id: String,
    request_source: Option<(RuntimeRequestSourceSigner, String)>,
    permission: String,
    worker_id: Option<String>,
    extra_headers: HeaderMap,
}

impl server_api::client_support::RequestAuthorizer for RuntimeWorkspaceRequestAuthorizer {
    fn authorize(
        &self,
        request: server_api::client_support::AuthorizerRequest<'_>,
    ) -> Result<HeaderMap, server_api::client_support::AuthorizationError> {
        let mut headers = self.extra_headers.clone();
        headers.insert(
            RUNTIME_ID_HEADER,
            reqwest::header::HeaderValue::from_str(&self.runtime_id)
                .map_err(|_| server_api::client_support::AuthorizationError::new())?,
        );
        if let Some(worker_id) = self.worker_id.as_deref() {
            headers.insert(
                WORKER_ID_HEADER,
                reqwest::header::HeaderValue::from_str(worker_id)
                    .map_err(|_| server_api::client_support::AuthorizationError::new())?,
            );
        }
        if let Some((signer, audience)) = self.request_source.as_ref() {
            let proof = signer
                .issue(
                    audience,
                    &self.workspace_id,
                    self.worker_id.as_deref(),
                    &self.permission,
                    request.method.as_str(),
                    request.path_and_query,
                    request.body,
                    unix_now_seconds(),
                    DEFAULT_REQUEST_PROOF_TTL_SECONDS,
                )
                .map_err(|_| server_api::client_support::AuthorizationError::new())?;
            headers.insert(
                RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
                reqwest::header::HeaderValue::from_str(&proof)
                    .map_err(|_| server_api::client_support::AuthorizationError::new())?,
            );
        }
        Ok(headers)
    }
}

impl RuntimeWorkspaceRequestClient {
    pub fn new(
        workspace_id: impl Into<String>,
        base_url: impl Into<String>,
        runtime_id: impl Into<String>,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            runtime_id: runtime_id.into(),
            request_source: None,
            embedded_dispatcher: None,
        }
    }

    pub fn with_embedded_dispatcher(
        mut self,
        dispatcher: std::sync::Arc<dyn EmbeddedWorkspaceRequestDispatcher>,
    ) -> Self {
        self.embedded_dispatcher = Some(dispatcher);
        self
    }

    pub fn with_runtime_request_source(
        mut self,
        identity: &RuntimeIdentityMaterial,
        audience: impl Into<String>,
    ) -> Self {
        self.request_source = Some((
            RuntimeRequestSourceSigner::from_identity(identity),
            audience.into(),
        ));
        self
    }

    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn runtime_id(&self) -> &str {
        &self.runtime_id
    }

    pub fn audience(&self) -> Option<&str> {
        self.request_source
            .as_ref()
            .map(|(_, audience)| audience.as_str())
    }

    pub fn matches_workspace(&self, workspace_id: &str, base_url: &str) -> bool {
        self.workspace_id == workspace_id
            && self.base_url.trim_end_matches('/') == base_url.trim_end_matches('/')
    }

    /// Expose the existing Runtime signer only as a request-bound authorizer for
    /// the in-process Plugin Host adapter. This does not authenticate a request;
    /// the Server still verifies its method/path/body proof on every operation.
    pub fn plugin_host_authorizer(
        &self,
        worker_id: String,
    ) -> std::sync::Arc<dyn server_api::client_support::RequestAuthorizer> {
        std::sync::Arc::new(RuntimeWorkspaceRequestAuthorizer {
            workspace_id: self.workspace_id.clone(),
            runtime_id: self.runtime_id.clone(),
            request_source: self.request_source.clone(),
            permission: crate::auth::WORKSPACE_REQUEST_PERMISSION.into(),
            worker_id: Some(worker_id),
            extra_headers: HeaderMap::new(),
        })
    }

    pub(crate) fn plugin_host_client(
        &self,
        worker_id: String,
    ) -> Result<
        server_api::ServerApiClient<RuntimeWorkspaceRequestAuthorizer>,
        RuntimeWorkspaceRequestError,
    > {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(RuntimeWorkspaceRequestError::transport)?;
        let authorizer = RuntimeWorkspaceRequestAuthorizer {
            workspace_id: self.workspace_id.clone(),
            runtime_id: self.runtime_id.clone(),
            request_source: self.request_source.clone(),
            permission: crate::auth::WORKSPACE_REQUEST_PERMISSION.into(),
            worker_id: Some(worker_id),
            extra_headers: HeaderMap::new(),
        };
        server_api::ServerApiClient::builder(&self.base_url)
            .map_err(|error| RuntimeWorkspaceRequestError::InvalidRequest(error.to_string()))?
            .client(http)
            .authorizer(authorizer)
            .request_timeout(Duration::from_secs(30))
            .response_body_limit(yoi_plugin_runtime::owner::PLUGIN_HOST_RESPONSE_BODY_LIMIT)
            .build()
            .map_err(|error| RuntimeWorkspaceRequestError::InvalidRequest(error.to_string()))
    }

    pub(crate) fn server_api_client(
        &self,
        permission: impl Into<String>,
        worker_id: Option<String>,
        extra_headers: HeaderMap,
        timeout: Option<Duration>,
        response_body_limit: usize,
    ) -> Result<
        server_api::ServerApiClient<RuntimeWorkspaceRequestAuthorizer>,
        RuntimeWorkspaceRequestError,
    > {
        self.server_api_builder(
            permission,
            worker_id,
            extra_headers,
            timeout,
            response_body_limit,
        )?
        .build()
        .map(server_api::ServerApiClient::from_core)
        .map_err(|error| RuntimeWorkspaceRequestError::InvalidRequest(error.to_string()))
    }

    pub(crate) fn server_api_builder(
        &self,
        permission: impl Into<String>,
        worker_id: Option<String>,
        extra_headers: HeaderMap,
        timeout: Option<Duration>,
        response_body_limit: usize,
    ) -> Result<
        server_api::client_support::ClientBuilder<RuntimeWorkspaceRequestAuthorizer>,
        RuntimeWorkspaceRequestError,
    > {
        let authorizer = RuntimeWorkspaceRequestAuthorizer {
            workspace_id: self.workspace_id.clone(),
            runtime_id: self.runtime_id.clone(),
            request_source: self.request_source.clone(),
            permission: permission.into(),
            worker_id,
            extra_headers,
        };
        Ok(
            server_api::client_support::ClientBuilder::try_new(&self.base_url)
                .map_err(|error| RuntimeWorkspaceRequestError::InvalidRequest(error.to_string()))?
                .authorizer(authorizer)
                .request_timeout(timeout)
                .response_body_limit(response_body_limit),
        )
    }

    pub(crate) async fn execute(
        &self,
        request: RuntimeWorkspaceRequest,
    ) -> Result<RuntimeWorkspaceResponse, RuntimeWorkspaceRequestError> {
        let prepared = self.prepare(&request)?;
        if let Some(response) = self.dispatch_embedded(&request, &prepared).await? {
            return Ok(response);
        }
        let mut client_builder = reqwest::Client::builder();
        if let Some(timeout) = request.timeout {
            client_builder = client_builder.timeout(timeout);
        }
        let client = client_builder
            .build()
            .map_err(RuntimeWorkspaceRequestError::transport)?;
        let mut builder = client
            .request(request.method, prepared.url)
            .headers(request.headers)
            .header(RUNTIME_ID_HEADER, &self.runtime_id);
        if let Some(worker_id) = request.worker_id.as_deref() {
            builder = builder.header(WORKER_ID_HEADER, worker_id);
        }
        if let Some(proof) = prepared.proof {
            builder = builder.header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof);
        }
        if !request.body.is_empty() {
            builder = builder.body(request.body);
        }
        let response = builder
            .send()
            .await
            .map_err(RuntimeWorkspaceRequestError::transport)?;
        let status = response.status();
        let headers = response.headers().clone();
        if response
            .content_length()
            .is_some_and(|size| size > request.max_response_bytes as u64)
        {
            return Err(RuntimeWorkspaceRequestError::ResponseTooLarge {
                status: status.as_u16(),
                max_response_bytes: request.max_response_bytes,
            });
        }
        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(RuntimeWorkspaceRequestError::transport)?;
            if body.len().saturating_add(chunk.len()) > request.max_response_bytes {
                return Err(RuntimeWorkspaceRequestError::ResponseTooLarge {
                    status: status.as_u16(),
                    max_response_bytes: request.max_response_bytes,
                });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(RuntimeWorkspaceResponse {
            status,
            headers,
            body,
        })
    }

    #[cfg(test)]
    fn execute_blocking(
        &self,
        request: RuntimeWorkspaceRequest,
    ) -> Result<RuntimeWorkspaceResponse, RuntimeWorkspaceRequestError> {
        self.execute_text_blocking(TextPolicy::Ordinary, request)
    }

    pub(crate) fn execute_text_blocking(
        &self,
        policy: TextPolicy,
        request: RuntimeWorkspaceRequest,
    ) -> Result<RuntimeWorkspaceResponse, RuntimeWorkspaceRequestError> {
        let client = self.clone();
        let diagnostics = tracing::dispatcher::get_default(Clone::clone);
        std::thread::spawn(move || {
            let _diagnostics = tracing::dispatcher::set_default(&diagnostics);
            // Ticket, Job and review requests are bound to one destination. Do not
            // follow redirects or replay a write on transport failure.
            let builder = reqwest::blocking::Client::builder();
            let builder = match policy {
                TextPolicy::Ordinary => builder,
                TextPolicy::SingleAttempt | TextPolicy::Ticket => builder
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never()),
            };
            client.execute_blocking_inner(request, !matches!(policy, TextPolicy::Ticket), builder)
        })
        .join()
        .map_err(|_| RuntimeWorkspaceRequestError::Transport {
            response_status: None,
            message: "Workspace request thread panicked".to_string(),
            timeout: false,
        })?
    }

    /// Binary requests must retain their exact target and never follow redirects.
    pub(crate) fn execute_binary_blocking(
        &self,
        request: RuntimeWorkspaceRequest,
    ) -> Result<RuntimeWorkspaceResponse, RuntimeWorkspaceRequestError> {
        let client = self.clone();
        std::thread::spawn(move || {
            client.execute_blocking_inner(request, false, reqwest::blocking::Client::builder())
        })
        .join()
        .map_err(|_| RuntimeWorkspaceRequestError::Transport {
            response_status: None,
            message: "Workspace binary request thread panicked".to_string(),
            timeout: false,
        })?
    }

    fn execute_blocking_inner(
        &self,
        request: RuntimeWorkspaceRequest,
        text_request: bool,
        client_builder: reqwest::blocking::ClientBuilder,
    ) -> Result<RuntimeWorkspaceResponse, RuntimeWorkspaceRequestError> {
        let prepared = self.prepare(&request)?;
        let trace = WorkspaceRequestTrace::new(&request, &prepared);
        trace.emit("client_prepared", None, None);
        let result = (|| {
            if !text_request {
                let mut target = prepared.url.path().to_string();
                if let Some(query) = prepared.url.query() {
                    target.push('?');
                    target.push_str(query);
                }
                if prepared.url.fragment().is_some() || target != request.path_and_query {
                    return Err(RuntimeWorkspaceRequestError::InvalidRequest(
                        "binary request target must be exact".to_string(),
                    ));
                }
            }
            // Only text requests opt into a Host-local route. Binary requests retain
            // their existing exact-target, redirect and response-budget boundary.
            if text_request && self.embedded_dispatcher.is_some() {
                trace.emit("client_local_dispatch", None, None);
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| RuntimeWorkspaceRequestError::Transport {
                        response_status: None,
                        message: "Workspace local transport unavailable".into(),
                        timeout: false,
                    })?;
                if let Some(response) =
                    runtime.block_on(self.dispatch_embedded(&request, &prepared))?
                {
                    return Ok(response);
                }
            }
            // The blocking client defaults to 30 seconds. Apply None explicitly so
            // provider-owned command waits are not cut short by an HTTP deadline.
            trace.emit("client_http_build", None, None);
            let mut client_builder = client_builder.timeout(request.timeout);
            if !text_request {
                client_builder = client_builder.redirect(reqwest::redirect::Policy::none());
            }
            let client = client_builder
                .build()
                .map_err(RuntimeWorkspaceRequestError::transport)?;
            let mut builder = client
                .request(request.method, prepared.url)
                .headers(request.headers)
                .header(RUNTIME_ID_HEADER, &self.runtime_id);
            if let Some(worker_id) = request.worker_id.as_deref() {
                builder = builder.header(WORKER_ID_HEADER, worker_id);
            }
            if let Some(proof) = prepared.proof {
                builder = builder.header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof);
            }
            if !request.body.is_empty() {
                builder = builder.body(request.body);
            }
            trace.emit("client_http_send", None, None);
            let response = builder
                .send()
                .map_err(RuntimeWorkspaceRequestError::transport)?;
            trace.emit(
                "client_http_headers",
                Some(response.status().as_u16()),
                None,
            );
            let status = response.status();
            let headers = response.headers().clone();
            if response
                .content_length()
                .is_some_and(|size| size > request.max_response_bytes as u64)
            {
                return Err(RuntimeWorkspaceRequestError::ResponseTooLarge {
                    status: status.as_u16(),
                    max_response_bytes: request.max_response_bytes,
                });
            }
            let limit = u64::try_from(request.max_response_bytes)
                .unwrap_or(u64::MAX)
                .saturating_add(1);
            let mut body = Vec::new();
            response
                .take(limit)
                .read_to_end(&mut body)
                .map_err(|error| RuntimeWorkspaceRequestError::Transport {
                    response_status: Some(status.as_u16()),
                    message: error.to_string(),
                    timeout: false,
                })?;
            if body.len() > request.max_response_bytes {
                return Err(RuntimeWorkspaceRequestError::ResponseTooLarge {
                    status: status.as_u16(),
                    max_response_bytes: request.max_response_bytes,
                });
            }
            Ok(RuntimeWorkspaceResponse {
                status,
                headers,
                body,
            })
        })();
        match &result {
            Ok(response) => trace.emit("client_finished", Some(response.status.as_u16()), None),
            Err(error) => trace.emit(
                "client_failed",
                None,
                Some(match error {
                    RuntimeWorkspaceRequestError::InvalidRequest(_) => "invalid_request",
                    RuntimeWorkspaceRequestError::Sign(_) => "signing",
                    RuntimeWorkspaceRequestError::ResponseTooLarge { .. } => "response_budget",
                    RuntimeWorkspaceRequestError::Transport { timeout: true, .. } => "timeout",
                    RuntimeWorkspaceRequestError::Transport { .. } => "transport",
                }),
            ),
        }
        result
    }

    async fn dispatch_embedded(
        &self,
        request: &RuntimeWorkspaceRequest,
        prepared: &PreparedRuntimeWorkspaceRequest,
    ) -> Result<Option<RuntimeWorkspaceResponse>, RuntimeWorkspaceRequestError> {
        let Some(dispatcher) = &self.embedded_dispatcher else {
            return Ok(None);
        };
        let mut headers = request.headers.clone();
        let header = |value: &str| {
            reqwest::header::HeaderValue::from_str(value).map_err(|_| {
                RuntimeWorkspaceRequestError::InvalidRequest("invalid source header".into())
            })
        };
        headers.insert(RUNTIME_ID_HEADER, header(&self.runtime_id)?);
        if let Some(worker_id) = &request.worker_id {
            headers.insert(WORKER_ID_HEADER, header(worker_id)?);
        }
        if let Some(proof) = &prepared.proof {
            headers.insert(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, header(proof)?);
        }
        let mut target = prepared.url.path().to_owned();
        if let Some(query) = prepared.url.query() {
            target.push('?');
            target.push_str(query);
        }
        let dispatch =
            dispatcher.dispatch(request.method.as_str(), &target, &request.body, &headers);
        let response = match request.timeout {
            Some(timeout) => tokio::time::timeout(timeout, dispatch).await.map_err(|_| {
                RuntimeWorkspaceRequestError::Transport {
                    response_status: None,
                    message: "Workspace local request timed out".into(),
                    timeout: true,
                }
            })?,
            None => dispatch.await,
        };
        let Some(response) = response else {
            return Ok(None);
        };
        let response = response.map_err(|_| RuntimeWorkspaceRequestError::Transport {
            response_status: None,
            message: "Workspace local request failed".into(),
            timeout: false,
        })?;
        if response.body.len() > request.max_response_bytes {
            return Err(RuntimeWorkspaceRequestError::ResponseTooLarge {
                status: response.status,
                max_response_bytes: request.max_response_bytes,
            });
        }
        let mut headers = HeaderMap::new();
        if let Some(content_type) = response.content_type {
            headers.insert(reqwest::header::CONTENT_TYPE, header(&content_type)?);
        }
        Ok(Some(RuntimeWorkspaceResponse {
            status: reqwest::StatusCode::from_u16(response.status).map_err(|_| {
                RuntimeWorkspaceRequestError::InvalidRequest("invalid local response status".into())
            })?,
            headers,
            body: response.body.into_bytes(),
        }))
    }

    fn prepare(
        &self,
        request: &RuntimeWorkspaceRequest,
    ) -> Result<PreparedRuntimeWorkspaceRequest, RuntimeWorkspaceRequestError> {
        if !request.path_and_query.starts_with('/') || request.path_and_query.starts_with("//") {
            return Err(RuntimeWorkspaceRequestError::InvalidRequest(
                "path must start with '/'".to_string(),
            ));
        }
        let url = reqwest::Url::parse(&format!("{}{}", self.base_url, request.path_and_query))
            .map_err(|error| RuntimeWorkspaceRequestError::InvalidRequest(error.to_string()))?;
        let mut request_target = url.path().to_string();
        if let Some(query) = url.query() {
            request_target.push('?');
            request_target.push_str(query);
        }
        let proof = self
            .request_source
            .as_ref()
            .map(|(signer, audience)| {
                signer.issue(
                    audience,
                    &self.workspace_id,
                    request.worker_id.as_deref(),
                    &request.permission,
                    request.method.as_str(),
                    &request_target,
                    &request.body,
                    unix_now_seconds(),
                    DEFAULT_REQUEST_PROOF_TTL_SECONDS,
                )
            })
            .transpose()?;
        Ok(PreparedRuntimeWorkspaceRequest { url, proof })
    }
}

// Only fingerprints of the proof minted for this request cross the diagnostic boundary.
// Decoding here does not authenticate at the Server; verification remains unchanged.
struct WorkspaceRequestTrace {
    identity: Option<(Option<String>, String)>,
    started: std::time::Instant,
}

impl WorkspaceRequestTrace {
    fn new(request: &RuntimeWorkspaceRequest, prepared: &PreparedRuntimeWorkspaceRequest) -> Self {
        let identity =
            (tracing::enabled!(target: "yoi::workspace_request_timing", tracing::Level::DEBUG)
                && request
                    .path_and_query
                    .split('?')
                    .next()
                    .is_some_and(|path| path.ends_with("/authorization/bound-check")))
            .then(|| {
                prepared
                    .proof
                    .as_deref()
                    .and_then(|proof| crate::auth::decode_runtime_request_source_claims(proof).ok())
            })
            .flatten()
            .map(|claims| {
                (
                    claims
                        .worker_id
                        .as_deref()
                        .map(crate::auth::runtime_request_diagnostic_id_hash),
                    crate::auth::runtime_request_diagnostic_id_hash(&claims.jti),
                )
            });
        Self {
            identity,
            started: std::time::Instant::now(),
        }
    }

    fn emit(&self, stage: &'static str, status: Option<u16>, kind: Option<&'static str>) {
        if let Some((worker_hash, token_id_hash)) = &self.identity {
            tracing::debug!(target: "yoi::workspace_request_timing", stage, request_kind = "bound_check", ?worker_hash, %token_id_hash, elapsed_ms = self.started.elapsed().as_millis(), ?status, ?kind);
        }
    }
}

struct PreparedRuntimeWorkspaceRequest {
    url: reqwest::Url,
    proof: Option<String>,
}

fn reqwest_error_chain(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message.push_str(": ");
        message.push_str(&error.to_string());
        source = error.source();
    }
    message
}

fn unix_now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::decode_runtime_request_source_claims;

    #[derive(Debug)]
    struct LocalTransport {
        mode: &'static str,
        public_key: String,
    }

    #[async_trait::async_trait]
    impl EmbeddedWorkspaceRequestDispatcher for LocalTransport {
        async fn dispatch(
            &self,
            method: &str,
            path: &str,
            body: &[u8],
            headers: &HeaderMap,
        ) -> Option<Result<worker::WorkspaceResponse, String>> {
            use crate::auth::{RuntimeRequestSourceExpectation, verify_runtime_request_source};
            let token = headers
                .get(RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
                .unwrap()
                .to_str()
                .unwrap();
            let expected = RuntimeRequestSourceExpectation {
                identity_id: "runtime-a",
                audience: "http://127.0.0.1:1",
                workspace_id: "workspace-a",
                worker_id: Some("worker-a"),
                permission: "test",
                method,
                path,
                body_digest: &crate::auth::request_body_digest(body),
                now_unix: unix_now_seconds(),
            };
            verify_runtime_request_source(token, &self.public_key, &expected).unwrap();
            assert_eq!(headers.get(WORKER_ID_HEADER).unwrap(), "worker-a");
            match self.mode {
                "timeout" => futures::future::pending().await,
                "failure" => Some(Err("private local failure".into())),
                mode => Some(Ok(worker::WorkspaceResponse {
                    status: if mode == "denied" { 403 } else { 200 },
                    content_type: Some("application/json".into()),
                    body: if mode == "large" {
                        "x".repeat(1025)
                    } else {
                        "{}".into()
                    },
                })),
            }
        }
    }

    // The real request signer and local text transport run without an HTTP
    // listener. Local refusals/errors must not issue a second network request.
    #[tokio::test]
    async fn local_transport_preserves_signed_target_deadline_refusal_and_budget() {
        for mode in ["success", "denied", "failure", "timeout", "large"] {
            let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
            let client = RuntimeWorkspaceRequestClient::new(
                "workspace-a",
                "http://127.0.0.1:1",
                "runtime-a",
            )
            .with_runtime_request_source(&identity, "http://127.0.0.1:1")
            .with_embedded_dispatcher(std::sync::Arc::new(LocalTransport {
                mode,
                public_key: identity.public_key.clone(),
            }));
            let result = client
                .execute(RuntimeWorkspaceRequest {
                    method: reqwest::Method::POST,
                    path_and_query: "/api/local?limit=2".into(),
                    body: b"{}".to_vec(),
                    headers: HeaderMap::new(),
                    permission: "test".into(),
                    worker_id: Some("worker-a".into()),
                    timeout: Some(Duration::from_millis(100)),
                    max_response_bytes: 1024,
                })
                .await;
            match mode {
                "success" => assert_eq!(result.unwrap().status.as_u16(), 200),
                "denied" => assert_eq!(result.unwrap().status.as_u16(), 403),
                "failure" => assert!(matches!(
                    result,
                    Err(RuntimeWorkspaceRequestError::Transport { timeout: false, .. })
                )),
                "timeout" => assert!(matches!(
                    result,
                    Err(RuntimeWorkspaceRequestError::Transport { timeout: true, .. })
                )),
                "large" => assert!(matches!(
                    result,
                    Err(RuntimeWorkspaceRequestError::ResponseTooLarge { .. })
                )),
                _ => unreachable!(),
            }
        }
    }

    // Component boundary: production request preparation, timeout policy and HTTP execution;
    // only the initial client deadline and remote Workspace are supplied by the fixture.
    #[tokio::test]
    async fn blocking_workspace_client_clears_initial_request_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let initial_timeout = Duration::from_millis(20);
            let mut request = tokio::task::spawn_blocking(move || {
                let builder = reqwest::blocking::Client::builder()
                    .no_proxy()
                    .timeout(initial_timeout);
                RuntimeWorkspaceRequestClient::new("workspace-a", format!("http://{address}"), "runtime-a")
                    .execute_blocking_inner(
                        RuntimeWorkspaceRequest {
                            method: reqwest::Method::GET,
                            path_and_query: "/api/test".into(),
                            body: Vec::new(),
                            headers: HeaderMap::new(),
                            permission: "test".into(),
                            worker_id: None,
                            timeout: None,
                            max_response_bytes: 1024,
                        },
                        true,
                        builder,
                    )
            });

            let receive_and_cross_deadline = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    headers.push(stream.read_u8().await.unwrap());
                    assert!(headers.len() <= 8192, "unbounded request headers");
                }
                // Deliberately cross the inherited deadline after request arrival.
                // This timer supplies the fault stimulus, not a completion signal.
                tokio::time::sleep(initial_timeout * 2).await;
                stream
            };
            let mut stream = tokio::select! {
                result = &mut request => panic!("request ended before response: {result:?}"),
                stream = receive_and_cross_deadline => stream,
            };
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                .await
                .unwrap();
            drop(stream);
            let response = request.await.unwrap().unwrap();
            assert_eq!(response.status, reqwest::StatusCode::OK);
            assert_eq!(response.body, br#"{"ok":true}"#);
        })
        .await
        .expect("loopback request did not complete");
    }

    #[derive(Clone)]
    struct TraceWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for TraceWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // The real signer, thread boundary and HTTP transport are connected; only the
    // remote response is supplied. Repeated requests share a Worker ID, not a JTI.
    #[tokio::test]
    async fn signed_http_diagnostics_correlate_each_proof_without_disclosing_request_data() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        tokio::time::timeout(Duration::from_secs(8), async {
            let identity = RuntimeIdentityMaterial::generate("private-runtime-id").unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let client = RuntimeWorkspaceRequestClient::new("private-workspace-id", &base, "private-runtime-id")
                .with_runtime_request_source(&identity, &base);
            let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let writer = TraceWriter(bytes.clone());
            let subscriber = tracing_subscriber::fmt().without_time().with_ansi(false)
                .with_env_filter("yoi::workspace_request_timing=debug").with_writer(move || writer.clone()).finish();
            let caller = tokio::task::spawn_blocking(move || {
                tracing::subscriber::with_default(subscriber, || {
                    for index in 0..3 {
                        let result = client.execute_blocking(RuntimeWorkspaceRequest {
                            method: reqwest::Method::POST,
                            path_and_query: "/api/w/private-workspace-id/authorization/bound-check?private-query".into(),
                            body: b"private-body".to_vec(), headers: HeaderMap::new(), permission: "test".into(),
                            worker_id: Some("private-worker-id".into()), timeout: Some(Duration::from_secs(3)), max_response_bytes: 8,
                        });
                        match index {
                            0 => assert_eq!(result.unwrap().status.as_u16(), 200),
                            1 => assert_eq!(result.unwrap().status.as_u16(), 403),
                            _ => assert!(matches!(result, Err(RuntimeWorkspaceRequestError::ResponseTooLarge { .. }))),
                        }
                    }
                });
            });
            let mut proofs = Vec::new();
            let mut hashes = Vec::new();
            for index in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    headers.push(stream.read_u8().await.unwrap());
                    assert!(headers.len() <= 8192);
                }
                let headers = String::from_utf8(headers).unwrap();
                let proof = headers.lines().find_map(|line| line.split_once(':')
                    .filter(|(key, _)| key.eq_ignore_ascii_case(RUNTIME_REQUEST_SOURCE_PROOF_HEADER))
                    .map(|(_, value)| value.trim().to_owned())).unwrap();
                let claims = crate::auth::verify_runtime_request_source(&proof, &identity.public_key, &crate::auth::RuntimeRequestSourceExpectation {
                    identity_id: "private-runtime-id", audience: &base, workspace_id: "private-workspace-id", worker_id: Some("private-worker-id"),
                    permission: "test", method: "POST", path: "/api/w/private-workspace-id/authorization/bound-check?private-query",
                    body_digest: &crate::auth::request_body_digest(b"private-body"), now_unix: unix_now_seconds(),
                }).unwrap();
                let mut body = [0; 12];
                stream.read_exact(&mut body).await.unwrap();
                assert_eq!(&body, b"private-body");
                hashes.push(crate::auth::runtime_request_diagnostic_id_hash(&claims.jti));
                proofs.push(proof);
                let status = if index == 1 { "403 Forbidden" } else { "200 OK" };
                let payload = if index == 2 { "private-response" } else { "{}" };
                stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).as_bytes()).await.unwrap();
            }
            caller.await.unwrap();
            assert_ne!(hashes[0], hashes[1]);
            assert_ne!(hashes[1], hashes[2]);
            let logs = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            for (index, hash) in hashes.iter().enumerate() {
                let events: Vec<_> = logs.lines().filter(|line| line.contains(hash)).collect();
                for stage in ["client_prepared", "client_http_build", "client_http_send", "client_http_headers", if index == 2 { "client_failed" } else { "client_finished" }] {
                    assert!(events.iter().any(|line| line.contains(stage)), "missing safe stage {stage}");
                }
            }
            assert!(logs.contains("response_budget"));
            for secret in proofs.iter().map(String::as_str).chain([identity.private_key.as_str(), base.as_str(), "private-workspace-id", "private-runtime-id", "private-worker-id", "private-query", "private-body", "private-response"]) {
                assert!(!logs.contains(secret), "request data disclosed");
            }
        }).await.expect("signed loopback diagnostics did not finish");
    }

    #[test]
    fn signed_local_diagnostics_keep_refusal_failure_and_deadline_distinct() {
        for mode in ["success", "denied", "failure", "timeout", "large"] {
            let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
            let client = RuntimeWorkspaceRequestClient::new(
                "workspace-a",
                "http://127.0.0.1:1",
                "runtime-a",
            )
            .with_runtime_request_source(&identity, "http://127.0.0.1:1")
            .with_embedded_dispatcher(std::sync::Arc::new(LocalTransport {
                mode,
                public_key: identity.public_key,
            }));
            let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let writer = TraceWriter(bytes.clone());
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_env_filter("yoi::workspace_request_timing=debug")
                .with_writer(move || writer.clone())
                .finish();
            let result = tracing::subscriber::with_default(subscriber, || {
                client.execute_blocking(RuntimeWorkspaceRequest {
                    method: reqwest::Method::POST,
                    path_and_query: "/api/w/workspace-a/authorization/bound-check".into(),
                    body: b"{}".to_vec(),
                    headers: HeaderMap::new(),
                    permission: "test".into(),
                    worker_id: Some("worker-a".into()),
                    timeout: Some(Duration::from_millis(100)),
                    max_response_bytes: 1024,
                })
            });
            let logs = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            assert!(logs.contains("client_local_dispatch"));
            assert!(
                !logs.contains("client_http_send"),
                "an admitted local result must not fall back"
            );
            match mode {
                "success" => assert_eq!(result.unwrap().status.as_u16(), 200),
                "denied" => assert_eq!(result.unwrap().status.as_u16(), 403),
                "failure" => {
                    assert!(matches!(
                        result,
                        Err(RuntimeWorkspaceRequestError::Transport { timeout: false, .. })
                    ));
                    assert!(logs.contains("transport"));
                }
                "timeout" => {
                    assert!(matches!(
                        result,
                        Err(RuntimeWorkspaceRequestError::Transport { timeout: true, .. })
                    ));
                    assert!(logs.contains("timeout"));
                }
                "large" => {
                    assert!(matches!(
                        result,
                        Err(RuntimeWorkspaceRequestError::ResponseTooLarge { .. })
                    ));
                    assert!(logs.contains("response_budget"));
                }
                _ => unreachable!(),
            }
            assert!(!logs.contains("private local failure"));
        }
    }

    #[test]
    fn route_issues_workspace_scoped_request_proof() {
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let client = RuntimeWorkspaceRequestClient::new(
            "workspace-a",
            "https://workspace.example.test/",
            "runtime-a",
        )
        .with_runtime_request_source(&identity, "workspace-server-a");
        let request = RuntimeWorkspaceRequest {
            method: reqwest::Method::GET,
            path_and_query: "/api/w/workspace-a/runtime-config?profile=coder".to_string(),
            body: Vec::new(),
            headers: HeaderMap::new(),
            permission: "backend.resource.fetch".to_string(),
            worker_id: None,
            timeout: Some(Duration::from_secs(5)),
            max_response_bytes: 1024,
        };

        let prepared = client.prepare(&request).unwrap();
        let claims = decode_runtime_request_source_claims(&prepared.proof.unwrap()).unwrap();
        assert_eq!(claims.aud, "workspace-server-a");
        assert_eq!(claims.workspace_id, "workspace-a");
        assert_eq!(claims.worker_id, None);
        assert_eq!(claims.method, "GET");
        assert_eq!(
            claims.path,
            "/api/w/workspace-a/runtime-config?profile=coder"
        );
    }

    #[test]
    fn route_matches_only_its_workspace_and_backend() {
        let client = RuntimeWorkspaceRequestClient::new(
            "workspace-a",
            "https://workspace.example.test/",
            "runtime-a",
        );

        assert!(client.matches_workspace("workspace-a", "https://workspace.example.test"));
        assert!(!client.matches_workspace("workspace-b", "https://workspace.example.test"));
        assert!(!client.matches_workspace("workspace-a", "https://other.example.test"));
    }
}
