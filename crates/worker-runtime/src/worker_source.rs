use std::sync::Arc;
#[cfg(feature = "http-server")]
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "http-server")]
use crate::workspace_request::{
    RuntimeWorkspaceRequest, RuntimeWorkspaceRequestClient, RuntimeWorkspaceRequestError,
    TextPolicy,
};
use worker::WorkspaceResponse;
#[cfg(feature = "http-server")]
use worker::{
    WorkspaceBinaryRequest, WorkspaceBinaryResponse, WorkspaceClient, WorkspaceClientError,
    WorkspacePromptCatalogResolution, WorkspacePromptProjection, WorkspaceRequest,
    WorkspaceRequestMethod, WorkspaceServerOperation,
};

use crate::auth::{
    RuntimeAuthError, RuntimeIdentityMaterial, RuntimeWorkerMutationSourceSigner,
    WORKER_REMOVE_PERMISSION, WorkerMutationActorKind, WorkerMutationOperation,
    WorkerMutationSourceClaims, new_token_id,
};
#[cfg(feature = "http-server")]
use crate::auth::{WORKSPACE_REQUEST_PERMISSION, WORKSPACE_WORKER_DISCOVERY_PERMISSION};
use crate::runtime::RuntimeWorkspaceScope;
#[cfg(feature = "http-server")]
use crate::worker_backend::WorkspacePromptProjectionCache;

#[cfg(feature = "http-server")]
fn host_authorization_transport_error(error: RuntimeWorkspaceRequestError) -> WorkspaceClientError {
    use workdir::authorization::{
        HostAuthorizationClassification as C, HostAuthorizationFailure as F,
        HostAuthorizationReason as R,
    };
    let (classification, reason) = match error {
        RuntimeWorkspaceRequestError::InvalidRequest(_)
        | RuntimeWorkspaceRequestError::ResponseTooLarge { .. } => {
            (C::InvalidResponse, R::ResponseInvalid)
        }
        RuntimeWorkspaceRequestError::Sign(_) => (C::Unavailable, R::HostUnavailable),
        RuntimeWorkspaceRequestError::Transport { timeout: true, .. } => {
            (C::OutcomeUnknown, R::OutcomeUnknown)
        }
        RuntimeWorkspaceRequestError::Transport { .. } => (C::Transport, R::Transport),
    };
    WorkspaceClientError::AuthorizationFailed(F::local(classification, reason))
}

pub const DEFAULT_WORKER_MUTATION_SOURCE_TTL_SECONDS: u64 = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeOwnedWorkerMutationProof {
    Remote(String),
    InProcess(InProcessWorkerMutationProof),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InProcessWorkerMutationProof {
    claims: WorkerMutationSourceClaims,
}

impl InProcessWorkerMutationProof {
    pub fn claims(&self) -> &WorkerMutationSourceClaims {
        &self.claims
    }

    pub fn into_claims(self) -> WorkerMutationSourceClaims {
        self.claims
    }
}

#[derive(Clone)]
pub struct RuntimeWorkerMutationSourceAuthority {
    mode: RuntimeWorkerMutationSourceMode,
}

#[derive(Clone)]
enum RuntimeWorkerMutationSourceMode {
    Remote {
        signer: RuntimeWorkerMutationSourceSigner,
    },
    Embedded {
        runtime_id: String,
        audience: String,
    },
}

impl RuntimeWorkerMutationSourceAuthority {
    pub fn remote(identity: &RuntimeIdentityMaterial) -> Self {
        Self {
            mode: RuntimeWorkerMutationSourceMode::Remote {
                signer: RuntimeWorkerMutationSourceSigner::from_identity(identity),
            },
        }
    }

    pub fn embedded(runtime_id: impl Into<String>, workspace_id: impl AsRef<str>) -> Self {
        Self {
            mode: RuntimeWorkerMutationSourceMode::Embedded {
                runtime_id: runtime_id.into(),
                audience: format!("embedded:{}", workspace_id.as_ref()),
            },
        }
    }

    pub fn issue_worker_remove(
        &self,
        scope: &RuntimeWorkspaceScope,
        source_worker_id: &str,
        target_runtime_id: &str,
        target_worker_id: &str,
    ) -> Result<RuntimeOwnedWorkerMutationProof, RuntimeAuthError> {
        match &self.mode {
            RuntimeWorkerMutationSourceMode::Remote { signer } => {
                let token = signer.issue_worker_remove(
                    &scope.server_id,
                    &scope.workspace_id,
                    source_worker_id,
                    target_runtime_id,
                    target_worker_id,
                    DEFAULT_WORKER_MUTATION_SOURCE_TTL_SECONDS,
                )?;
                Ok(RuntimeOwnedWorkerMutationProof::Remote(token))
            }
            RuntimeWorkerMutationSourceMode::Embedded {
                runtime_id,
                audience,
            } => {
                let issued_at = unix_now_seconds();
                Ok(RuntimeOwnedWorkerMutationProof::InProcess(
                    InProcessWorkerMutationProof {
                        claims: WorkerMutationSourceClaims {
                            iss: runtime_id.clone(),
                            aud: audience.clone(),
                            workspace_id: scope.workspace_id.clone(),
                            worker_id: source_worker_id.to_string(),
                            actor_kind: WorkerMutationActorKind::Worker,
                            operation: WorkerMutationOperation::WorkerRemove,
                            target_runtime_id: target_runtime_id.to_string(),
                            target_worker_id: target_worker_id.to_string(),
                            permission: WORKER_REMOVE_PERMISSION.to_string(),
                            iat: issued_at,
                            exp: issued_at
                                .saturating_add(DEFAULT_WORKER_MUTATION_SOURCE_TTL_SECONDS),
                            jti: new_token_id()?,
                        },
                    },
                ))
            }
        }
    }
}

pub trait EmbeddedWorkerMutationDispatcher: Send + Sync {
    fn execute_worker_remove(
        &self,
        proof: InProcessWorkerMutationProof,
        target_runtime_id: &str,
        target_worker_id: &str,
        reason: &str,
    ) -> Result<WorkspaceResponse, RuntimeWorkerMutationForwardError>;
}

#[derive(Clone)]
enum RuntimeWorkerMutationTransport {
    #[cfg(feature = "http-server")]
    Remote {
        request_client: RuntimeWorkspaceRequestClient,
    },
    Embedded {
        dispatcher: Arc<dyn EmbeddedWorkerMutationDispatcher>,
    },
}

#[derive(Clone)]
pub struct RuntimeWorkerMutationForwarder {
    authority: RuntimeWorkerMutationSourceAuthority,
    scope: RuntimeWorkspaceScope,
    source_worker_id: String,
    transport: RuntimeWorkerMutationTransport,
}

impl RuntimeWorkerMutationForwarder {
    #[cfg(feature = "http-server")]
    pub fn remote(
        identity: &RuntimeIdentityMaterial,
        scope: RuntimeWorkspaceScope,
        source_worker_id: impl Into<String>,
        request_client: RuntimeWorkspaceRequestClient,
    ) -> Self {
        Self {
            authority: RuntimeWorkerMutationSourceAuthority::remote(identity),
            scope: scope.clone(),
            source_worker_id: source_worker_id.into(),
            transport: RuntimeWorkerMutationTransport::Remote { request_client },
        }
    }

    pub fn embedded(
        runtime_id: impl Into<String>,
        scope: RuntimeWorkspaceScope,
        source_worker_id: impl Into<String>,
        dispatcher: Arc<dyn EmbeddedWorkerMutationDispatcher>,
    ) -> Self {
        let runtime_id = runtime_id.into();
        Self {
            authority: RuntimeWorkerMutationSourceAuthority::embedded(
                &runtime_id,
                &scope.workspace_id,
            ),
            scope,
            source_worker_id: source_worker_id.into(),
            transport: RuntimeWorkerMutationTransport::Embedded { dispatcher },
        }
    }

    pub fn execute_worker_remove(
        &self,
        target_runtime_id: &str,
        target_worker_id: &str,
        reason: &str,
    ) -> Result<WorkspaceResponse, RuntimeWorkerMutationForwardError> {
        let proof = self.authority.issue_worker_remove(
            &self.scope,
            &self.source_worker_id,
            target_runtime_id,
            target_worker_id,
        )?;
        match (&self.transport, proof) {
            #[cfg(feature = "http-server")]
            (
                RuntimeWorkerMutationTransport::Remote { request_client },
                RuntimeOwnedWorkerMutationProof::Remote(token),
            ) => execute_remote_worker_remove_http(RemoteWorkerRemoveHttpRequest {
                request_client: request_client.clone(),
                source_worker_id: self.source_worker_id.clone(),
                token,
                target_runtime_id: target_runtime_id.to_string(),
                target_worker_id: target_worker_id.to_string(),
                reason: reason.to_string(),
            }),
            (
                RuntimeWorkerMutationTransport::Embedded { dispatcher },
                RuntimeOwnedWorkerMutationProof::InProcess(claims),
            ) => dispatcher.execute_worker_remove(
                claims,
                target_runtime_id,
                target_worker_id,
                reason,
            ),
            _ => Err(RuntimeWorkerMutationForwardError::AuthorityTransportMismatch),
        }
    }
}

#[cfg(feature = "http-server")]
struct RemoteWorkerRemoveHttpRequest {
    request_client: RuntimeWorkspaceRequestClient,
    source_worker_id: String,
    token: String,
    target_runtime_id: String,
    target_worker_id: String,
    reason: String,
}

#[cfg(feature = "http-server")]
fn execute_remote_worker_remove_http(
    request: RemoteWorkerRemoveHttpRequest,
) -> Result<WorkspaceResponse, RuntimeWorkerMutationForwardError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::Builder::new()
            .name("yoi-worker-mutation-http".to_string())
            .spawn(move || execute_remote_worker_remove_http_blocking(request))
            .map_err(|error| {
                RuntimeWorkerMutationForwardError::Transport(format!(
                    "failed to start Worker mutation HTTP thread: {error}"
                ))
            })?
            .join()
            .map_err(|_| {
                RuntimeWorkerMutationForwardError::Transport(
                    "Worker mutation HTTP thread panicked".to_string(),
                )
            })?;
    }

    execute_remote_worker_remove_http_blocking(request)
}

#[cfg(feature = "http-server")]
fn execute_remote_worker_remove_http_blocking(
    request: RemoteWorkerRemoveHttpRequest,
) -> Result<WorkspaceResponse, RuntimeWorkerMutationForwardError> {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        crate::auth::WORKER_MUTATION_SOURCE_PROOF_HEADER,
        reqwest::header::HeaderValue::from_str(&request.token)
            .map_err(|error| RuntimeWorkerMutationForwardError::Transport(error.to_string()))?,
    );
    let client = request
        .request_client
        .server_api_client(
            WORKSPACE_REQUEST_PERMISSION,
            Some(request.source_worker_id),
            headers,
            Some(Duration::from_secs(5)),
            8 * 1024 * 1024,
        )
        .map_err(|error| RuntimeWorkerMutationForwardError::Transport(error.to_string()))?;
    let workspace_id = request.request_client.workspace_id().to_string();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| RuntimeWorkerMutationForwardError::Transport(error.to_string()))?;
    let result = runtime.block_on(client.workspace_worker_remove_with_status(
        workspace_id,
        server_api::WorkerRemoveRequest {
            target_runtime_id: request.target_runtime_id,
            target_worker_id: request.target_worker_id,
            reason: request.reason,
        },
    ));
    match result {
        // The Tool checks the received status against `removed`; deriving one
        // from the other would turn a contradictory observation into success.
        Ok((status, response)) => Ok(WorkspaceResponse {
            content_type: Some("application/json".into()),
            status,
            body: serde_json::to_string(&response)
                .map_err(|error| RuntimeWorkerMutationForwardError::Transport(error.to_string()))?,
        }),
        Err(server_api::client_support::ClientError::Public { status, error }) => {
            if let Some(response) = api_macros::HttpError::custom_response(&error) {
                return Ok(WorkspaceResponse {
                    content_type: Some(response.content_type.into()),
                    status: response.status,
                    body: String::from_utf8(response.body.to_vec()).map_err(|error| {
                        RuntimeWorkerMutationForwardError::Transport(error.to_string())
                    })?,
                });
            }
            Ok(WorkspaceResponse {
                content_type: Some("application/json".into()),
                status: status.as_u16(),
                body: serde_json::to_string(&error).map_err(|error| {
                    RuntimeWorkerMutationForwardError::Transport(error.to_string())
                })?,
            })
        }
        Err(error) => Err(RuntimeWorkerMutationForwardError::Transport(
            error.to_string(),
        )),
    }
}

#[cfg(feature = "http-server")]
#[derive(Clone)]
pub struct RuntimeOwnedWorkspaceClient {
    workspace_id: String,
    request_client: RuntimeWorkspaceRequestClient,
    worker_id: String,
    request_timeout: Option<Duration>,
    worker_remove: Option<RuntimeWorkerMutationForwarder>,
    prompt_projection_cache: Option<Arc<WorkspacePromptProjectionCache>>,
}

#[cfg(feature = "http-server")]
impl RuntimeOwnedWorkspaceClient {
    pub fn new(
        workspace_id: impl Into<String>,
        base_url: impl Into<String>,
        runtime_id: impl Into<String>,
        worker_id: impl Into<String>,
    ) -> Self {
        let workspace_id = workspace_id.into();
        Self {
            request_client: RuntimeWorkspaceRequestClient::new(
                workspace_id.clone(),
                base_url,
                runtime_id,
            ),
            workspace_id,
            worker_id: worker_id.into(),
            request_timeout: None,
            worker_remove: None,
            prompt_projection_cache: None,
        }
    }

    pub(crate) fn from_request_client(
        request_client: RuntimeWorkspaceRequestClient,
        worker_id: impl Into<String>,
    ) -> Self {
        let workspace_id = request_client.workspace_id().to_string();
        Self {
            workspace_id,
            request_client,
            worker_id: worker_id.into(),
            request_timeout: None,
            worker_remove: None,
            prompt_projection_cache: None,
        }
    }

    pub fn with_worker_remove(mut self, worker_remove: RuntimeWorkerMutationForwarder) -> Self {
        self.worker_remove = Some(worker_remove);
        self
    }

    pub fn with_runtime_request_source(
        mut self,
        identity: &RuntimeIdentityMaterial,
        audience: impl Into<String>,
    ) -> Self {
        self.request_client = self
            .request_client
            .with_runtime_request_source(identity, audience);
        self
    }

    pub(crate) fn with_prompt_projection_cache(
        mut self,
        cache: Arc<WorkspacePromptProjectionCache>,
    ) -> Self {
        self.prompt_projection_cache = Some(cache);
        self
    }

    #[cfg(test)]
    fn with_request_timeout(mut self, request_timeout: Option<Duration>) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    fn execute_binary_with_optional_timeout(
        &self,
        request: WorkspaceBinaryRequest,
        timeout: Option<Duration>,
    ) -> Result<WorkspaceBinaryResponse, WorkspaceClientError> {
        let method = match request.method {
            WorkspaceRequestMethod::Get => reqwest::Method::GET,
            WorkspaceRequestMethod::Post => reqwest::Method::POST,
            WorkspaceRequestMethod::Put => reqwest::Method::PUT,
            WorkspaceRequestMethod::Patch => reqwest::Method::PATCH,
            WorkspaceRequestMethod::Delete => reqwest::Method::DELETE,
        };
        let mut headers = reqwest::header::HeaderMap::new();
        if request.body.is_some() {
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/octet-stream"),
            );
        }
        let response = self
            .request_client
            .execute_binary_blocking(RuntimeWorkspaceRequest {
                method,
                path_and_query: request.path,
                body: request.body.unwrap_or_default(),
                headers,
                permission: WORKSPACE_REQUEST_PERMISSION.to_string(),
                worker_id: Some(self.worker_id.clone()),
                timeout,
                max_response_bytes: request.max_response_bytes,
            })
            .map_err(|error| {
                // Never expose request URLs, signed proofs, or binary bodies in transport errors.
                let message = match error {
                    RuntimeWorkspaceRequestError::InvalidRequest(_) => {
                        "invalid Workspace binary request"
                    }
                    RuntimeWorkspaceRequestError::Sign(_) => {
                        "Workspace binary request authorization failed"
                    }
                    RuntimeWorkspaceRequestError::ResponseTooLarge { .. } => {
                        "Workspace binary response exceeded limit"
                    }
                    RuntimeWorkspaceRequestError::Transport { timeout: true, .. } => {
                        "Workspace binary request timed out"
                    }
                    RuntimeWorkspaceRequestError::Transport { .. } => {
                        "Workspace binary request failed"
                    }
                };
                WorkspaceClientError::Request(message.to_string())
            })?;
        Ok(WorkspaceBinaryResponse {
            content_type: response_content_type(&response.headers),
            status: response.status.as_u16(),
            body: response.body,
        })
    }

    fn text_method(method: WorkspaceRequestMethod) -> reqwest::Method {
        match method {
            WorkspaceRequestMethod::Get => reqwest::Method::GET,
            WorkspaceRequestMethod::Post => reqwest::Method::POST,
            WorkspaceRequestMethod::Put => reqwest::Method::PUT,
            WorkspaceRequestMethod::Patch => reqwest::Method::PATCH,
            WorkspaceRequestMethod::Delete => reqwest::Method::DELETE,
        }
    }

    fn send_text(
        &self,
        policy: TextPolicy,
        request: WorkspaceRequest,
        timeout: Option<Duration>,
    ) -> Result<crate::workspace_request::RuntimeWorkspaceResponse, RuntimeWorkspaceRequestError>
    {
        let method = Self::text_method(request.method);
        let body = request.body.unwrap_or_default().into_bytes();
        let mut headers = reqwest::header::HeaderMap::new();
        if !body.is_empty() {
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
        }
        let started = std::time::Instant::now();
        tracing::debug!(target: "yoi::workspace_request_timing", stage = "text_request_started", timeout_ms = ?timeout.map(|value| value.as_millis()));
        let response = self
            .request_client
            .execute_text_blocking(
                policy,
                RuntimeWorkspaceRequest {
                    method,
                    path_and_query: request.path,
                    body,
                    headers,
                    permission: WORKSPACE_REQUEST_PERMISSION.to_string(),
                    worker_id: Some(self.worker_id.clone()),
                    timeout,
                    max_response_bytes: 8 * 1024 * 1024,
                },
            )
            .inspect_err(|error| {
                // Keep transport classification before the legacy text conversion.
                // No URL, proof, response body, or source error enters this event.
                let kind = match error {
                    RuntimeWorkspaceRequestError::InvalidRequest(_) => "invalid_request",
                    RuntimeWorkspaceRequestError::Sign(_) => "signing",
                    RuntimeWorkspaceRequestError::ResponseTooLarge { .. } => "response_budget",
                    RuntimeWorkspaceRequestError::Transport { timeout: true, .. } => "timeout",
                    RuntimeWorkspaceRequestError::Transport { .. } => "transport",
                };
                tracing::warn!(
                    stage = "text_request",
                    kind,
                    elapsed_ms = started.elapsed().as_millis(),
                    "Runtime Workspace request failed"
                );
            })?;
        tracing::debug!(target: "yoi::workspace_request_timing", stage = "text_request_finished", elapsed_ms = started.elapsed().as_millis(), status = response.status.as_u16());
        Ok(response)
    }

    fn execute_subjektiv_operation(
        &self,
        operation: WorkspaceServerOperation,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        use server_api::client_support::{ClientFailure as F, DecodeKind, encode_json};
        let timeout = operation.subjektiv_timeout().or(self.request_timeout);
        let (suffix, body) = match operation {
            WorkspaceServerOperation::ChatWorker(request) => {
                (&["chat", "worker"][..], encode_json(&request))
            }
            WorkspaceServerOperation::SubjektivMemory(request) => {
                (&["memory"][..], encode_json(&request))
            }
            _ => unreachable!("only Conversation and Memory use this response boundary"),
        };
        let body = body.map_err(WorkspaceClientError::Http)?;
        let segments = ["api", "w", self.workspace_id.as_str(), "subjektiv"]
            .into_iter()
            .chain(suffix.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let headers = reqwest::header::HeaderMap::new();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| WorkspaceClientError::Http(F::RequestEncoding))?;
        let core = self
            .request_client
            .server_api_builder(
                WORKSPACE_REQUEST_PERMISSION,
                Some(self.worker_id.clone()),
                headers.clone(),
                timeout,
                8 * 1024 * 1024,
            )
            .map_err(|_| WorkspaceClientError::Http(F::RequestEncoding))?
            .client(client)
            .build()
            .map_err(|_| WorkspaceClientError::Http(F::RequestEncoding))?;
        let url = core
            .endpoint(&segments)
            .map_err(WorkspaceClientError::Http)?;
        // Keep the generated client's signed, bounded, single-attempt transport,
        // but let the Host validate the original public response and its media.
        std::thread::Builder::new()
            .name("yoi-subjektiv-server-api".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| WorkspaceClientError::Http(F::RequestEncoding))?;
                let response = runtime
                    .block_on(core.send(reqwest::Method::POST, url, headers, Some(body)))
                    .map_err(WorkspaceClientError::Http)?;
                let status = response.status().as_u16();
                if status != 200 && !(400..=599).contains(&status) {
                    return Err(WorkspaceClientError::Http(F::UnexpectedStatus {
                        expected: 200,
                        actual: status,
                    }));
                }
                let content_type = response
                    .content_type()
                    .map_err(WorkspaceClientError::Http)?;
                worker::subjektiv::validate_operation_response_media(status, Some(content_type))
                    .map_err(WorkspaceClientError::Http)?;
                let body = std::str::from_utf8(response.body())
                    .map_err(|_| {
                        WorkspaceClientError::Http(F::Decode {
                            status,
                            kind: if status == 200 {
                                DecodeKind::Success
                            } else {
                                DecodeKind::PublicError
                            },
                        })
                    })?
                    .to_owned();
                Ok(WorkspaceResponse {
                    status,
                    content_type: Some(content_type.to_owned()),
                    body,
                })
            })
            .map_err(|_| WorkspaceClientError::Http(F::RequestEncoding))?
            .join()
            .map_err(|_| WorkspaceClientError::Http(F::Transport))?
    }

    fn execute_with_optional_timeout(
        &self,
        request: WorkspaceRequest,
        timeout: Option<Duration>,
        exact_target: bool,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let exact_target = exact_target || is_ticket_endpoint(&request.path);
        let job_result = request.path.ends_with("/workers/self/backend-job-result");
        let merge_request_mutation = is_merge_request_mutation(request.method, &request.path);
        let authorization_request = request.path.split('?').next().is_some_and(|path| {
            path.ends_with("/authorization/check") || path.ends_with("/authorization/bound-check")
        });
        let request_label = format!("{} {}", Self::text_method(request.method), request.path);
        let response = self
            .send_text(
                if exact_target {
                    TextPolicy::Ticket
                } else if job_result || merge_request_mutation {
                    // Job results (including receipt lookup) and MR writes must not be replayed.
                    TextPolicy::SingleAttempt
                } else {
                    TextPolicy::Ordinary
                },
                request,
                timeout,
            )
            .map_err(|error| {
                if authorization_request {
                    return host_authorization_transport_error(error);
                }
                if exact_target || job_result {
                    match error {
                        RuntimeWorkspaceRequestError::ResponseTooLarge { status, .. } => {
                            return WorkspaceClientError::ResponseTooLarge { status };
                        }
                        RuntimeWorkspaceRequestError::Transport {
                            response_status: Some(status),
                            ..
                        } => return WorkspaceClientError::ResponseInterrupted { status },
                        _ => {}
                    }
                }
                WorkspaceClientError::Request(format!("{request_label} failed: {error}"))
            })?;
        let content_type = response_content_type(&response.headers);
        let body = String::from_utf8(response.body).map_err(|error| {
            if authorization_request {
                use workdir::authorization::{
                    HostAuthorizationClassification as C, HostAuthorizationFailure as F,
                    HostAuthorizationReason as R,
                };
                WorkspaceClientError::AuthorizationFailed(F::local(
                    C::InvalidResponse,
                    R::ResponseInvalid,
                ))
            } else if exact_target || job_result {
                WorkspaceClientError::InvalidResponseEncoding {
                    status: response.status.as_u16(),
                }
            } else {
                WorkspaceClientError::Request(error.to_string())
            }
        })?;
        Ok(WorkspaceResponse {
            content_type,
            status: response.status.as_u16(),
            body,
        })
    }
}

#[cfg(feature = "http-server")]
fn is_ticket_endpoint(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or_default();
    let Some(rest) = path
        .strip_prefix("/api/w/")
        .or_else(|| path.strip_prefix("/workspaces/"))
    else {
        return false;
    };
    rest.split('/')
        .nth(1)
        .is_some_and(|s| matches!(s, "tickets" | "ticket-tags"))
}

#[cfg(feature = "http-server")]
fn is_merge_request_mutation(method: WorkspaceRequestMethod, path: &str) -> bool {
    let path = path.split('?').next().unwrap_or_default();
    let Some(rest) = path.strip_prefix("/api/w/") else {
        return false;
    };
    let mut segments = rest.split('/');
    let (Some(workspace), Some("merge-requests"), Some(id), Some(action), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return false;
    };
    !workspace.is_empty()
        && !id.is_empty()
        && matches!(
            (method, action),
            (WorkspaceRequestMethod::Post, "complete" | "comments")
                | (WorkspaceRequestMethod::Put, "worker")
        )
}

#[cfg(feature = "http-server")]
fn response_content_type(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let mut values = headers.get_all(reqwest::header::CONTENT_TYPE).iter();
    let media = values.next()?.to_str().ok()?;
    // Multiple media declarations cannot be trusted as an HTTP representation.
    if values.next().is_some() {
        return None;
    }
    Some(media.to_owned())
}

#[cfg(feature = "http-server")]
impl std::fmt::Debug for RuntimeOwnedWorkspaceClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeOwnedWorkspaceClient")
            .field("workspace_id", &self.request_client.workspace_id())
            .field("base_url", &self.request_client.base_url())
            .field("source", &"Runtime-owned")
            .field(
                "worker_remove",
                &self.worker_remove.as_ref().map(|_| "enabled"),
            )
            .finish()
    }
}

#[cfg(feature = "http-server")]
fn observation_authorization_response(
    response: Result<(), server_api::client_support::ClientError<server_api::RepositoryApiError>>,
) -> Result<WorkspaceResponse, WorkspaceClientError> {
    use api_macros::reqwest::ClientFailure;
    use server_api::client_support::ClientError;
    use workdir::authorization::{
        HostAuthorizationClassification as C, HostAuthorizationFailure as F,
        HostAuthorizationReason as R,
    };

    // Preserve the decoded unit and the closed failure before the generic
    // adapter turns them into 200/null and an opaque request string.
    match response {
        Ok(()) => Ok(WorkspaceResponse {
            status: 204,
            content_type: None,
            body: String::new(),
        }),
        Err(ClientError::Failure(failure)) => {
            let (classification, reason) = match failure {
                ClientFailure::Timeout | ClientFailure::BodyTimeout { .. } => {
                    (C::OutcomeUnknown, R::OutcomeUnknown)
                }
                ClientFailure::Connect
                | ClientFailure::Transport
                | ClientFailure::BodyTransport { .. } => (C::Transport, R::Transport),
                ClientFailure::Authorization => (C::Unavailable, R::HostUnavailable),
                ClientFailure::RequestEncoding => (C::RequestFailed, R::RequestFailed),
                _ => (C::InvalidResponse, R::ResponseInvalid),
            };
            Err(WorkspaceClientError::AuthorizationFailed(F::local(
                classification,
                reason,
            )))
        }
        Err(ClientError::Public { status, error }) => {
            if let Some(diagnostic) = error.authorization.filter(|d| {
                d.is_consistent()
                    && matches!(
                        (d.classification, status.as_u16()),
                        (C::Denied, 401 | 403) | (C::Unavailable, 503) | (C::RequestFailed, 500)
                    )
            }) {
                return Err(WorkspaceClientError::AuthorizationFailed(diagnostic));
            }
            Err(WorkspaceClientError::AuthorizationRejected {
                status: status.as_u16(),
            })
        }
    }
}

#[cfg(feature = "http-server")]
fn generated_workspace_response<
    T: serde::Serialize,
    E: serde::Serialize + api_macros::HttpError,
>(
    response: Result<T, server_api::client_support::ClientError<E>>,
) -> Result<WorkspaceResponse, WorkspaceClientError> {
    match response {
        Ok(response) => Ok(WorkspaceResponse {
            content_type: Some("application/json".to_owned()),
            status: 200,
            body: serde_json::to_string(&response)
                .map_err(|error| WorkspaceClientError::Request(error.to_string()))?,
        }),
        Err(server_api::client_support::ClientError::Public { status, error }) => {
            // Resolve each typed boundary projection, including Startup and Control.
            // Never forward a legacy body under a fabricated Problem media type.
            if let Some(problem) = error.custom_response() {
                if problem.status != status.as_u16() {
                    return Err(WorkspaceClientError::Request(
                        "error projection status mismatch".into(),
                    ));
                }
                return Ok(WorkspaceResponse {
                    status: status.as_u16(),
                    content_type: Some(problem.content_type.to_owned()),
                    body: String::from_utf8(problem.body.to_vec()).map_err(|_| {
                        WorkspaceClientError::Request("failure encoding unavailable".into())
                    })?,
                });
            }
            Ok(WorkspaceResponse {
                content_type: Some("application/json".to_owned()),
                status: status.as_u16(),
                body: serde_json::to_string(&error)
                    .map_err(|error| WorkspaceClientError::Request(error.to_string()))?,
            })
        }
        Err(error) => Err(WorkspaceClientError::Request(error.to_string())),
    }
}

#[cfg(feature = "http-server")]
impl WorkspaceClient for RuntimeOwnedWorkspaceClient {
    fn workspace_id(&self) -> Option<&str> {
        Some(self.request_client.workspace_id())
    }

    fn kind(&self) -> &str {
        "runtime-owned-workspace-client"
    }

    fn is_available(&self) -> bool {
        true
    }

    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.execute_with_optional_timeout(request, self.request_timeout, false)
    }

    fn execute_review(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, worker::ReviewDispatchError> {
        use RuntimeWorkspaceRequestError as R;
        use worker::ReviewDispatchError as E;
        let response = self
            .send_text(TextPolicy::SingleAttempt, request, self.request_timeout)
            .map_err(|error| match error {
                R::InvalidRequest(_) | R::Sign(_) => E::Preparation,
                R::ResponseTooLarge { .. } => E::TooLarge,
                R::Transport {
                    response_status: Some(status),
                    ..
                } => E::Interrupted(status),
                R::Transport { timeout: true, .. } => E::Timeout,
                R::Transport { .. } => E::Transport,
            })?;
        let status = response.status.as_u16();
        Ok(WorkspaceResponse {
            status,
            content_type: response_content_type(&response.headers),
            body: String::from_utf8(response.body).map_err(|_| E::Encoding(status))?,
        })
    }

    fn execute_binary(
        &self,
        request: WorkspaceBinaryRequest,
    ) -> Result<WorkspaceBinaryResponse, WorkspaceClientError> {
        self.execute_binary_with_optional_timeout(request, self.request_timeout)
    }

    fn execute_binary_with_timeout(
        &self,
        request: WorkspaceBinaryRequest,
        timeout: Duration,
    ) -> Result<WorkspaceBinaryResponse, WorkspaceClientError> {
        self.execute_binary_with_optional_timeout(request, Some(timeout))
    }

    fn execute_with_timeout(
        &self,
        request: WorkspaceRequest,
        timeout: Duration,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.execute_with_optional_timeout(request, Some(timeout), false)
    }

    fn execute_server_operation(
        &self,
        operation: WorkspaceServerOperation,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        // Retain the original response/media and never follow redirects or retry a write.
        if matches!(
            &operation,
            WorkspaceServerOperation::ChatWorker(_) | WorkspaceServerOperation::SubjektivMemory(_)
        ) {
            return self.execute_subjektiv_operation(operation);
        }
        let request_client = self.request_client.clone();
        let workspace_id = self.workspace_id.clone();
        let worker_id = self.worker_id.clone();
        let timeout = self.request_timeout;
        let transport = self.clone();
        std::thread::Builder::new()
            .name("yoi-workspace-server-api".to_string())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| WorkspaceClientError::Request(error.to_string()))?;
                let client = request_client
                    .server_api_client(
                        WORKSPACE_REQUEST_PERMISSION,
                        Some(worker_id),
                        reqwest::header::HeaderMap::new(),
                        timeout,
                        8 * 1024 * 1024,
                    )
                    .map_err(|error| WorkspaceClientError::Request(error.to_string()))?;
                runtime.block_on(async move {
                    match operation {
                        WorkspaceServerOperation::WorkerControlWorkdirInspect(request) => generated_workspace_response(
                            client.worker_workdir_inspect(workspace_id, request).await,
                        ),
                        WorkspaceServerOperation::WorkerControlWorkdirChange(request) => generated_workspace_response(
                            client.worker_workdir_change(workspace_id, request).await,
                        ),
                        WorkspaceServerOperation::WorkerControlWorkdirEvidence(request) => generated_workspace_response(
                            client.worker_workdir_evidence(workspace_id, request).await,
                        ),
                        WorkspaceServerOperation::WorkerControlWorkdirStatus(request) => generated_workspace_response(
                            client.worker_workdir_status(workspace_id, request).await,
                        ),
                        // Ticket consumers distinguish malformed success, public errors and
                        // transport loss. A decoded/re-serialized DTO would erase the media,
                        // status and original byte budget. Use the same signed transport as Case.
                        op @ (WorkspaceServerOperation::IdentitySearch(_)
                            | WorkspaceServerOperation::TicketRelatedWorkerAdd {..}
                            | WorkspaceServerOperation::TicketRelatedWorkersQuery {..}
                            | WorkspaceServerOperation::NotificationDiagnostics {..}
                            | WorkspaceServerOperation::TicketImplementationResult {..}
                            | WorkspaceServerOperation::TicketImplementationResultGet {..}) => transport.execute_with_optional_timeout(op.into_workspace_request(&workspace_id)?,timeout,true),
                        WorkspaceServerOperation::WorkerControlList => {
                            generated_workspace_response(
                                client.worker_control_list(workspace_id).await,
                            )
                        }
                        WorkspaceServerOperation::WorkerControlDetails { runtime_id, worker_id } => generated_workspace_response(
                            client.worker_control_details(workspace_id, runtime_id, worker_id).await,
                        ),
                        WorkspaceServerOperation::WorkerControlAuthorize {
                            runtime_id,
                            worker_id,
                            permission,
                        } => {
                            let observe = permission == "observe";
                            let result = client.worker_control_authorize(workspace_id, runtime_id, worker_id, permission).await;
                            if observe {
                                observation_authorization_response(result)
                            } else {
                                generated_workspace_response(result)
                            }
                        }
                        WorkspaceServerOperation::WorkerControlSpawn(request) => {
                            generated_workspace_response(
                                client.worker_control_spawn(workspace_id, request).await.map_err(|error| match error {
                                    server_api::client_support::ClientError::Public { status, error } => {
                                        let error = match error.failure().cloned() {
                                            // This already authenticated Worker control caller may
                                            // receive the enum-only public startup cause. The domain
                                            // allowlist reprojects it, never forwards upstream text.
                                            Some(failure) => server_api::WorkerCreateApiError::startup(failure, &protocol::session_failure::SessionFailureVisibility { can_view_cause: true }),
                                            None => error,
                                        };
                                        server_api::client_support::ClientError::Public { status, error }
                                    }
                                    other => other,
                                }),
                            )
                        }
                        WorkspaceServerOperation::WorkerControlInput {
                            runtime_id,
                            worker_id,
                            request,
                        } => generated_workspace_response(
                            client
                                .worker_control_input(workspace_id, runtime_id, worker_id, request)
                                .await,
                        ),
                        WorkspaceServerOperation::WorkerControlCancel {
                            runtime_id,
                            worker_id,
                            request,
                        } => generated_workspace_response(
                            client
                                .worker_control_cancel(workspace_id, runtime_id, worker_id, request)
                                .await,
                        ),
                        WorkspaceServerOperation::WorkerControlCancelOutcome {
                            runtime_id,
                            worker_id,
                            request,
                        } => generated_workspace_response(
                            client
                                .worker_control_cancel_outcome(workspace_id, runtime_id, worker_id, request)
                                .await,
                        ),
                        WorkspaceServerOperation::WorkerControlStop {
                            runtime_id,
                            worker_id,
                            request,
                        } => generated_workspace_response(
                            client
                                .worker_control_stop(workspace_id, runtime_id, worker_id, request)
                                .await,
                        ),
                        WorkspaceServerOperation::WorkerControlRestore {
                            runtime_id,
                            worker_id,
                            request,
                        } => generated_workspace_response(
                            client
                                .worker_control_restore(
                                    workspace_id,
                                    runtime_id,
                                    worker_id,
                                    request,
                                )
                                .await,
                        ),
                        WorkspaceServerOperation::WorkerObservationSessions => {
                            generated_workspace_response(
                                client.worker_observation_sessions(workspace_id).await,
                            )
                        }
                        WorkspaceServerOperation::WorkerObservationCapture(request) => {
                            generated_workspace_response(
                                client
                                    .worker_observation_capture(workspace_id, request)
                                    .await,
                            )
                        }
                        WorkspaceServerOperation::SubjektivStageCandidate(request) => {
                            generated_workspace_response(
                                client
                                    .subjektiv_stage_candidate(workspace_id, request)
                                    .await,
                            )
                        }
                        WorkspaceServerOperation::SubjektivRecordSession(request) => {
                            generated_workspace_response(
                                client.subjektiv_record_session(workspace_id, request).await,
                            )
                        }
                        WorkspaceServerOperation::ChatWorker(_) | WorkspaceServerOperation::SubjektivMemory(_) => {
                            unreachable!("Conversation and Memory use single-attempt transport")
                        }
                        WorkspaceServerOperation::SubjektivSession(request) => {
                            generated_workspace_response(
                                client
                                    .subjektiv_session_backend(workspace_id, request)
                                    .await,
                            )
                        }
                    }
                })
            })
            .map_err(|error| WorkspaceClientError::Request(error.to_string()))?
            .join()
            .map_err(|_| {
                WorkspaceClientError::Request(
                    "Workspace Server API request thread panicked".to_string(),
                )
            })?
    }

    fn list_workspace_workers(
        &self,
        request: worker::WorkspaceWorkerDiscoveryRequest,
    ) -> Result<server_api::WorkspaceWorkerDiscoveryPage, WorkspaceClientError> {
        let request_client = self.request_client.clone();
        let workspace_id = self.workspace_id.clone();
        let worker_id = self.worker_id.clone();
        let timeout = self.request_timeout;
        let query = server_api::WorkspaceWorkerDiscoveryQuery {
            cursor: request.cursor,
            limit: Some(request.limit),
            query: request.query,
        };
        let result = std::thread::Builder::new()
            .name("yoi-worker-discovery-http".to_string())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                let client = request_client
                    .server_api_client(
                        WORKSPACE_WORKER_DISCOVERY_PERMISSION,
                        Some(worker_id),
                        reqwest::header::HeaderMap::new(),
                        timeout,
                        8 * 1024 * 1024,
                    )
                    .map_err(|error| error.to_string())?;
                runtime
                    .block_on(client.workspace_worker_discovery(workspace_id, query))
                    .map_err(|error| error.to_string())
            })
            .map_err(|error| WorkspaceClientError::Request(error.to_string()))?
            .join()
            .map_err(|_| {
                WorkspaceClientError::Request(
                    "Workspace Worker discovery HTTP thread panicked".to_string(),
                )
            })?;
        result.map_err(|error| {
            WorkspaceClientError::Request(format!("Workspace Worker discovery failed: {error}"))
        })
    }

    fn current_prompt_projection(
        &self,
    ) -> Result<Option<WorkspacePromptCatalogResolution>, WorkspaceClientError> {
        let Some(cache) = self.prompt_projection_cache.as_ref() else {
            return Ok(None);
        };
        if let Some(resolution) = cache
            .active(&self.workspace_id)
            .map_err(WorkspaceClientError::Request)?
        {
            return Ok(Some((*resolution).clone()));
        }
        let fetch_gate = cache
            .fetch_gate(&self.workspace_id)
            .map_err(WorkspaceClientError::Request)?;
        let _fetch_guard = fetch_gate.lock().map_err(|_| {
            WorkspaceClientError::Request(
                "Workspace Prompt projection fetch gate was poisoned".to_string(),
            )
        })?;
        if let Some(resolution) = cache
            .active(&self.workspace_id)
            .map_err(WorkspaceClientError::Request)?
        {
            return Ok(Some((*resolution).clone()));
        }
        let response = self.execute(WorkspaceRequest::get(format!(
            "/api/w/{}/config/projections/prompts",
            self.workspace_id
        )))?;
        if !(200..300).contains(&response.status) {
            return Err(WorkspaceClientError::Request(format!(
                "active Workspace Prompt projection request failed with HTTP {}: {}",
                response.status, response.body
            )));
        }
        let wire_projection: server_api::WorkspacePromptProjection =
            serde_json::from_str(&response.body).map_err(|error| {
                WorkspaceClientError::Request(format!(
                    "invalid active Workspace Prompt projection response: {error}"
                ))
            })?;
        if wire_projection.workspace_id != self.workspace_id {
            return Err(WorkspaceClientError::Request(format!(
                "active Workspace Prompt projection scope mismatch: expected {}, got {}",
                self.workspace_id, wire_projection.workspace_id
            )));
        }
        let projection: WorkspacePromptProjection =
            serde_json::from_value(serde_json::to_value(wire_projection).map_err(|error| {
                WorkspaceClientError::Request(format!(
                    "project active Workspace Prompt projection response: {error}"
                ))
            })?)
            .map_err(|error| {
                WorkspaceClientError::Request(format!(
                    "convert active Workspace Prompt projection response: {error}"
                ))
            })?;
        let resolution = cache
            .observe(projection)
            .map_err(WorkspaceClientError::Request)?;
        Ok(Some((*resolution).clone()))
    }

    fn execute_worker_remove(
        &self,
        target_runtime_id: &str,
        target_worker_id: &str,
        reason: &str,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.worker_remove
            .as_ref()
            .ok_or_else(|| {
                WorkspaceClientError::Unavailable(
                    "Runtime-owned WorkerRemove forwarding is unavailable".to_string(),
                )
            })?
            .execute_worker_remove(target_runtime_id, target_worker_id, reason)
            .map_err(|error| WorkspaceClientError::Request(error.to_string()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeWorkerMutationForwardError {
    #[error(transparent)]
    Auth(#[from] RuntimeAuthError),
    #[error("Worker mutation forwarding transport failed: {0}")]
    Transport(String),
    #[error("Worker mutation source authority does not match its forwarding transport")]
    AuthorityTransportMismatch,
    #[error("embedded Worker mutation dispatcher failed: {0}")]
    Embedded(String),
}

fn unix_now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "http-server")]
    use crate::auth::{
        RUNTIME_REQUEST_SOURCE_PROOF_HEADER, decode_runtime_request_source_claims,
        request_body_digest,
    };
    use crate::auth::{
        WorkerMutationSourceExpectation, decode_worker_mutation_source_claims,
        verify_worker_mutation_source_proof,
    };

    #[cfg(feature = "http-server")]
    fn binary_loopback(response: Vec<u8>) -> (String, std::thread::JoinHandle<(String, Vec<u8>)>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        (base_url, serve_loopback_once(listener, response))
    }

    #[cfg(feature = "http-server")]
    fn serve_loopback_once(
        listener: std::net::TcpListener,
        response: Vec<u8>,
    ) -> std::thread::JoinHandle<(String, Vec<u8>)> {
        use std::io::{Read, Write};
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
                assert!(head.len() < 16 * 1024, "request headers too large");
            }
            let head = String::from_utf8(head).unwrap();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            // Oversize-response tests may close the connection before all bytes are sent.
            let _ = stream.write_all(&response);
            (head, body)
        })
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn workspace_http_response_retains_actual_media_without_body_inference() {
        for (header, expected) in [
            (
                "Content-Type: application/problem+json\r\n",
                Some("application/problem+json"),
            ),
            ("Content-Type: text/plain\r\n", Some("text/plain")),
            ("", None),
            (
                "Content-Type: application/problem+json\r\nContent-Type: text/plain\r\n",
                None,
            ),
        ] {
            let body = r#"{"type":"urn:yoi:problem:runtime-control"}"#;
            let response = format!(
                "HTTP/1.1 403 Forbidden\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let (base_url, server) = binary_loopback(response.into_bytes());
            let client =
                RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a")
                    .with_request_timeout(Some(Duration::from_secs(5)));
            let received = client
                .execute(WorkspaceRequest::get("/api/w/workspace-a/test"))
                .unwrap();
            server.join().unwrap();
            assert_eq!(received.status, 403);
            assert_eq!(received.content_type.as_deref(), expected);
            assert_eq!(received.body, body);
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn generated_worker_control_keeps_validated_cause_and_rejects_mislabeled_problem() {
        use error_contract::{Budget, DecodeFailure};
        use protocol::control_failure::RuntimeControlCause as C;
        let problem = server_api::control_failure::control_problem(C::AuthorizationFailed).unwrap();
        let mut body: serde_json::Value = serde_json::from_slice(&problem.body).unwrap();
        body["detail"] = "PRIVATE_RECEIVED_TEXT".into();
        body["yoi_failure"]["explanation"] = "PRIVATE_RECEIVED_TEXT".into();
        let body = body.to_string();
        for (status, media, known) in [
            (403, "application/problem+json", true),
            (403, "text/plain", false),
            (409, "application/problem+json", false),
        ] {
            let response = format!(
                "HTTP/1.1 {status} Failure\r\nContent-Type: {media}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let (base_url, server) = binary_loopback(response.into_bytes());
            let client =
                RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a")
                    .with_request_timeout(Some(Duration::from_secs(5)));
            let received =
                client.execute_server_operation(WorkspaceServerOperation::WorkerControlStop {
                    runtime_id: "runtime-a".into(),
                    worker_id: "worker-a".into(),
                    request: server_api::RuntimeWorkerLifecycleRequest {
                        stop_intent: None,
                        reason: None,
                    },
                });
            server.join().unwrap();
            if known {
                let received = received.unwrap();
                assert_eq!(received.status, status);
                assert_eq!(received.content_type.as_deref(), Some(media));
                assert!(!received.body.contains("PRIVATE_RECEIVED_TEXT"));
                let DecodeFailure::Known(failure) =
                    error_contract::problem::decode_problem_details::<C>(
                        received.body.as_bytes(),
                        received.status,
                        received.content_type.as_deref().unwrap(),
                        &server_api::control_failure::ControlBoundary,
                        Budget::new(16384, 16384),
                    )
                else {
                    panic!("validated cause lost at the generated-to-Worker boundary")
                };
                assert_eq!(failure.facts().cause(), &C::AuthorizationFailed);
            } else {
                let error = received.unwrap_err();
                assert!(!error.to_string().contains("PRIVATE_RECEIVED_TEXT"));
            }
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn ticket_transport_never_follows_redirects_or_replays_writes() {
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let path = "/workspaces/workspace-a/tickets/T-1/case";
        for status in [303, 307, 308] {
            let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            trap.set_nonblocking(true).unwrap();
            let (url,server)=binary_loopback(format!("HTTP/1.1 {status} Redirect\r\nLocation: http://{}/different\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",trap.local_addr().unwrap()).into_bytes());
            let client =
                RuntimeOwnedWorkspaceClient::new("workspace-a", url, "runtime-a", "worker-a")
                    .with_runtime_request_source(&identity, "server-a");
            let reply = client
                .execute_with_timeout(
                    WorkspaceRequest::json(
                        WorkspaceRequestMethod::Post,
                        path.to_string(),
                        r#"{"operation_key":"original"}"#.to_owned(),
                    ),
                    Duration::from_secs(3),
                )
                .unwrap();
            assert_eq!(reply.status, status);
            let (head, body) = server.join().unwrap();
            assert!(head.starts_with(&format!("POST {path} HTTP/1.1")));
            assert_eq!(body, br#"{"operation_key":"original"}"#);
            assert_eq!(
                trap.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
        for path in [
            "/api/w/w/tickets/T-1/thread-events",
            "/api/w/w/ticket-tags",
            "/api/w/w/tickets/T-1/parent",
        ] {
            assert!(is_ticket_endpoint(path));
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn merge_request_mutation_requires_exact_method_and_route() {
        use WorkspaceRequestMethod::{Delete, Get, Patch, Post, Put};
        for (path, expected) in [
            ("/api/w/w/merge-requests/mr/complete", Some(Post)),
            ("/api/w/w/merge-requests/mr/comments", Some(Post)),
            ("/api/w/w/merge-requests/mr/worker", Some(Put)),
            ("/api/w/w/merge-requests/mr", None),
            ("/api/w/w/merge-requests/mr/reviews", None),
            ("/api/w/w/tickets/T-1/merge-request", None),
            ("/workspaces/w/merge-requests/mr/complete", None),
            ("/api/w/w/other/merge-requests/mr/complete", None),
            ("/api/w/w/merge-requests/mr/complete/extra", None),
            ("/api/w//merge-requests/mr/complete", None),
            ("/api/w/w/merge-requests//complete", None),
        ] {
            for method in [Get, Post, Put, Patch, Delete] {
                assert_eq!(
                    is_merge_request_mutation(method, path),
                    expected == Some(method),
                    "{method:?} {path}"
                );
            }
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn merge_request_complete_preserves_redirect_without_forwarding() {
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let path = "/api/w/workspace-a/merge-requests/mr-a/complete";
        let payload = r#"{"operation_id":"original"}"#;
        for status in [307, 308] {
            let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let trap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            trap.set_nonblocking(true).unwrap();
            let url = format!("http://{}", origin.local_addr().unwrap());
            let response = format!(
                "HTTP/1.1 {status} Redirect\r\nLocation: http://{}{path}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                trap.local_addr().unwrap()
            );
            let server = serve_loopback_once(origin.try_clone().unwrap(), response.into_bytes());
            let client =
                RuntimeOwnedWorkspaceClient::new("workspace-a", url, "runtime-a", "worker-a")
                    .with_runtime_request_source(&identity, "server-a")
                    .with_request_timeout(Some(Duration::from_secs(3)));
            let reply = client.execute(WorkspaceRequest::json(
                WorkspaceRequestMethod::Post,
                path,
                payload,
            ));
            assert!(
                matches!(trap.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "Complete redirect was followed for {status}"
            );
            assert_eq!(reply.unwrap().status, status);
            let (head, body) = server.join().unwrap();
            assert_eq!(
                head.lines().next().unwrap(),
                format!("POST {path} HTTP/1.1")
            );
            assert_eq!(body, payload.as_bytes());
            // The fixture closes the first connection. Any replay needs a second one.
            origin.set_nonblocking(true).unwrap();
            assert!(
                matches!(origin.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
                "original Complete request was replayed for {status}"
            );
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn ticket_transport_preserves_rejected_body_status_without_bytes() {
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        for typed in [false, true] {
            for (status, length) in [(409, 8388609), (404, 1), (503, 12)] {
                let mut wire=format!("HTTP/1.1 {status} Error\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n").into_bytes();
                wire.push(0xff);
                let (url, server) = binary_loopback(wire);
                let client =
                    RuntimeOwnedWorkspaceClient::new("workspace-a", url, "runtime-a", "worker-a")
                        .with_runtime_request_source(&identity, "server-a");
                let err = if typed {
                    client.execute_server_operation(
                        WorkspaceServerOperation::NotificationDiagnostics {
                            query: Default::default(),
                        },
                    )
                } else {
                    client.execute(WorkspaceRequest::json(
                        WorkspaceRequestMethod::Post,
                        "/workspaces/workspace-a/tickets/T-1/case".to_owned(),
                        "{}".to_owned(),
                    ))
                }
                .unwrap_err();
                server.join().unwrap();
                assert!(matches!(
                    (status, err),
                    (409, WorkspaceClientError::ResponseTooLarge { status: 409 })
                        | (
                            503,
                            WorkspaceClientError::ResponseInterrupted { status: 503 }
                        )
                        | (
                            404,
                            WorkspaceClientError::InvalidResponseEncoding { status: 404 }
                        )
                ));
            }
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn ticket_transport_signs_exact_read_subject_and_retains_media() {
        use crate::auth::{RuntimeRequestSourceExpectation, verify_runtime_request_source};
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let cases = vec![
            (
                WorkspaceServerOperation::TicketImplementationResultGet {
                    ticket_id: "T-1".into(),
                    result_id: "result:1/a+b".into(),
                },
                "GET",
                "/workspaces/workspace-a/tickets/T-1/implementation-results/result%3A1%2Fa%2Bb",
                serde_json::json!({}),
            ),
            (
                WorkspaceServerOperation::NotificationDiagnostics {
                    query: server_api::NotificationDiagnosticsQuery {
                        ticket: Some("T-1".into()),
                        source_event_id: Some("ticket-event:1".into()),
                        limit: Some(1),
                        ..Default::default()
                    },
                },
                "GET",
                "/api/w/workspace-a/notification-diagnostics?limit=1&source_event_id=ticket-event%3A1&ticket=T-1",
                serde_json::json!({"items":[],"next_cursor":null,"source_checks":[]}),
            ),
        ];
        for (operation, method, path, reply) in cases {
            let reply = reply.to_string();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply).into_bytes();
            let (url, server) = binary_loopback(response);
            let client =
                RuntimeOwnedWorkspaceClient::new("workspace-a", url, "runtime-a", "worker-a")
                    .with_runtime_request_source(&identity, "server-a");
            let result = client.execute_server_operation(operation).unwrap();
            assert_eq!(result.status, 200);
            let (head, body) = server.join().unwrap();
            assert!(
                head.starts_with(&format!("{method} {path} HTTP/1.1\r\n")),
                "unexpected request: {head}"
            );
            let token = head
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case(RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
                        .then(|| value.trim())
                })
                .unwrap();
            let digest = request_body_digest(&body);
            let expected = RuntimeRequestSourceExpectation {
                identity_id: "runtime-a",
                audience: "server-a",
                workspace_id: "workspace-a",
                worker_id: Some("worker-a"),
                permission: WORKSPACE_REQUEST_PERMISSION,
                method,
                path,
                body_digest: &digest,
                now_unix: unix_now_seconds() as i64,
            };
            verify_runtime_request_source(token, &identity.public_key, &expected).unwrap();
            assert!(body.is_empty());
            assert_eq!(result.content_type.as_deref(), Some("application/json"));
        }
        for (status, media) in [(200, "text/html"), (202, "application/json")] {
            let (url,server)=binary_loopback(format!("HTTP/1.1 {status} OK\r\nContent-Type: {media}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").into_bytes());
            let client =
                RuntimeOwnedWorkspaceClient::new("workspace-a", url, "runtime-a", "worker-a")
                    .with_runtime_request_source(&identity, "server-a");
            let reply = client
                .execute_server_operation(WorkspaceServerOperation::NotificationDiagnostics {
                    query: Default::default(),
                })
                .unwrap();
            server.join().unwrap();
            assert_eq!(reply.status, status);
            assert_eq!(reply.content_type.as_deref(), Some(media));
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn chat_worker_transport_preserves_request_and_signed_worker_source() {
        use crate::auth::{RuntimeRequestSourceExpectation, verify_runtime_request_source};
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let request = server_api::ChatWorkerRequest {
            operation: server_api::ChatWorkerOperation::Send {
                request: server_api::ChatSendMessageRequest {
                    conversation_id: "conversation-a".into(),
                    operation_id: "send-a".into(),
                    text: "explicit reply\ncontinued".into(),
                    reply_to: Some("message-a".into()),
                    work_ref: Some("work-a".into()),
                    expected_last_user_message_id: Some("user-message-1".into()),
                },
            },
        };
        let reply = serde_json::json!({"kind":"sent","message":{
            "id":"message-b","created_at":"2026-11-01T05:30:00.000Z","conversation_id":"conversation-a","sequence":2,
            "sender":{"kind":"subject","subject_id":"subject-a"},
            "text":"explicit reply\ncontinued","reply_to":"message-a","work_ref":"work-a",
            "operation_id":"send-a","last_user_message_id":"user-message-1"
        }})
        .to_string();
        let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply).into_bytes();
        let (url, server) = binary_loopback(response);
        let client = RuntimeOwnedWorkspaceClient::new("workspace-a", url, "runtime-a", "worker-a")
            .with_runtime_request_source(&identity, "server-a");
        let result = client
            .execute_server_operation(WorkspaceServerOperation::ChatWorker(request.clone()))
            .unwrap();
        assert_eq!(result.status, 200);
        let (head, body) = server.join().unwrap();
        let path = "/api/w/workspace-a/subjektiv/chat/worker";
        assert!(head.starts_with(&format!("POST {path} HTTP/1.1\r\n")));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::to_value(request).unwrap()
        );
        let proof = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case(RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
                    .then(|| value.trim())
            })
            .unwrap();
        let digest = request_body_digest(&body);
        verify_runtime_request_source(
            proof,
            &identity.public_key,
            &RuntimeRequestSourceExpectation {
                identity_id: "runtime-a",
                audience: "server-a",
                workspace_id: "workspace-a",
                worker_id: Some("worker-a"),
                permission: WORKSPACE_REQUEST_PERMISSION,
                method: "POST",
                path,
                body_digest: &digest,
                now_unix: unix_now_seconds() as i64,
            },
        )
        .unwrap();
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn subjektiv_host_signed_http_preserves_public_reason_and_observation() {
        use server_api::client_support::ClientFailure as F;
        use server_api::{
            ChatSendMessageRequest, ChatWorkerOperation, SubjektivMemoryBackendOperation,
            SubjektivMemoryQueryRequest,
        };
        use std::io::{Read, Write};
        use worker::subjektiv::{
            BackendSubjektivHost, SubjektivHostContext, SubjektivHostError as H,
        };

        fn reply(status: u16, media: &str, body: &str) -> Vec<u8> {
            format!("HTTP/1.1 {status} Fixture\r\nContent-Type: {media}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
        }
        fn conflict(code: &str) -> Vec<u8> {
            reply(
                409,
                "application/json",
                &serde_json::json!({
                    "error":"Conflict", "message":"private-canary", "diagnostics":[{
                        "code":code, "severity":"error", "message":"private-canary"
                    }]
                })
                .to_string(),
            )
        }
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let mut config = manifest::ResolvedSubjektivFeatureConfig::default();
        config.profile.enabled = true;
        config
            .bind_workspace_settings(manifest::SubjektivMemorySettingsSnapshot {
                workspace_id: "workspace-a".into(),
                language: "English".into(),
            })
            .unwrap();
        let context = SubjektivHostContext {
            worker_id: "worker-a".into(),
            session_id: "session-a".into(),
        };
        let destination = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        destination.set_nonblocking(true).unwrap();
        let redirect = |status| {
            format!("HTTP/1.1 {status} Fixture\r\nLocation: http://{}/sink\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", destination.local_addr().unwrap()).into_bytes()
        };
        let sent = |id| {
            serde_json::json!({"kind":"sent","message":{
            "id":"message-fixture","created_at":null,"conversation_id":"conversation-a","sequence":1,
            "sender":{"kind":"subject","subject_id":"subject-a"},"text":if id == "original" { "synthetic" } else { "private-canary" },
            "reply_to":null,"work_ref":null,"operation_id":id,"last_user_message_id":null
        }}).to_string()
        };
        let valid = sent("original");
        let no_media = |status, body: &str| {
            format!("HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
        };
        let forbidden = r#"{"error":"Forbidden","message":"private-canary"}"#;
        let mut bad_header = reply(200, "application/x-private-canary", &valid);
        let marker = bad_header.windows(3).position(|w| w == b"x-p").unwrap();
        bad_header[marker] = 0xff;
        for (conversation, wire, expected) in [
            (true, redirect(307), "redirect-307"),
            (true, redirect(308), "redirect-308"),
            (false, redirect(307), "redirect-307"),
            (false, redirect(308), "redirect-308"),
            (true, reply(200, "application/json; charset=utf-8", &valid), "success"),
            (true, reply(200, "application/x-private-canary", &valid), "invalid-media"),
            (true, no_media(200, &valid), "missing-media"),
            (true, reply(200, "application/json\r\nContent-Type: application/x-private-canary", &valid), "duplicate-media"),
            (true, reply(200, "application/json; charset=", &valid), "invalid-media"),
            (true, bad_header, "invalid-media"),
            (true, reply(200, "application/json", "private-canary"), "invalid-success"),
            (true, reply(200, "application/json", &sent("another-operation")), "mismatch"),
            (false, reply(200, "application/json", r#"{"result":"receipt_status","data":{"receipt_id":"private-canary","status":"staged"}}"#), "mismatch"),
            (true, conflict("chat_operation_conflict"), "chat_operation_conflict"),
            (true, conflict("chat_user_input_changed"), "chat_user_input_changed"),
            (false, conflict("stale_cursor"), "stale_cursor"),
            (false, conflict("change_conflict"), "wrong-operation-conflict"),
            (false, reply(200, "application/json", r#"{"result":"query","data":{"items":[],"has_more":false}}"#), "success"),
            (true, reply(403, "application/json", forbidden), "denied"),
            (false, reply(403, "application/json", r#"{"error":"Gateway Timeout","message":"private-canary","authorization":{"classification":"denied","reason":"host_authorization_denied","verification":"request_verified"}}"#), "unsupported"),
            (false, reply(403, "application/json", r#"{"error":"Forbidden","message":"private-canary","authorization":{"classification":"denied","reason":"host_authorization_denied","verification":"request_verified"}}"#), "unsupported"),
            (true, reply(403, "text/html", forbidden), "invalid-error-media"),
            (true, no_media(403, forbidden), "missing-error-media"),
            (true, reply(403, "application/json\r\nContent-Type: text/html", forbidden), "duplicate-error-media"),
            (true, reply(403, "application/json", "private-canary"), "invalid"),
            (true, reply(403, "application/json", r#"{"error":"Future reason","message":"private-canary"}"#), "unsupported"),
            (false, {
                    let mut bytes = b"HTTP/1.1 409 Fixture\r\nContent-Type: application/json\r\nContent-Length: 8388609\r\n\r\n".to_vec();
                    bytes.resize(bytes.len() + 8388609, b'x');
                    bytes
                }, "budget"),
            (false, b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4096\r\n\r\nprivate-canary".to_vec(), "interrupted"),
            (true, Vec::new(), "timeout"),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server_listener = listener.try_clone().unwrap();
            let server = std::thread::spawn(move || {
                // Two existing requests only: permission check, then one operation.
                let requests = [
                    reply(200, "application/json", r#"{"scope":{"kind":"subject","workspace_id":"workspace-a","subject_id":"subject-a"}}"#),
                    wire,
                ];
                requests.map(|response| {
                    let (mut stream, _) = server_listener.accept().unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                    stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        stream.read_exact(&mut byte).unwrap();
                        head.push(byte[0]);
                        assert!(head.len() < 16 * 1024);
                    }
                    let head = String::from_utf8(head).unwrap();
                    let bytes = head.lines().find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().unwrap())
                    }).unwrap();
                    let mut body = vec![0; bytes];
                    stream.read_exact(&mut body).unwrap();
                    if response.is_empty() {
                        // Fixture has accepted the original input. Withhold all headers;
                        // the client can observe only a timeout, never a saved result.
                        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
                    } else {
                        let _ = stream.write_all(&response);
                    }
                    (head.lines().next().unwrap().to_owned(), body)
                })
            });
            let client = RuntimeOwnedWorkspaceClient::new("workspace-a", url, "runtime-a", "worker-a")
                .with_runtime_request_source(&identity, "server-a")
                .with_request_timeout(Some(Duration::from_millis(if expected == "timeout" { 400 } else { 1500 })));
            let host = BackendSubjektivHost::from_resolved_config(&config, Arc::new(client)).unwrap().unwrap();
            let result = if conversation {
                host.chat(&context, ChatWorkerOperation::Send { request: ChatSendMessageRequest {
                    conversation_id: "conversation-a".into(), operation_id: "original".into(), text: "synthetic".into(),
                    reply_to: None, work_ref: None, expected_last_user_message_id: None,
                }}).map(|_| ())
            } else {
                host.memory(&context, SubjektivMemoryBackendOperation::Query(SubjektivMemoryQueryRequest {
                    query: None, kinds: None, states: None, limit: Some(1), cursor: Some("cursor-fixture".into()),
                })).map(|_| ())
            };
            match (expected, result) {
                ("success", Ok(())) => {},
                ("redirect-307", Err(H::OperationHttp(F::UnexpectedStatus { expected: 200, actual: 307 }))) => {},
                ("redirect-308", Err(H::OperationHttp(F::UnexpectedStatus { expected: 200, actual: 308 }))) => {},
                ("invalid-success", Err(error @ H::OperationHttp(F::Decode { status: 200, kind: server_api::client_support::DecodeKind::Success })))
                | ("missing-media", Err(error @ H::OperationHttp(F::MissingResponseHeader { status: 200, name: "content-type" })))
                | ("missing-error-media", Err(error @ H::OperationHttp(F::MissingResponseHeader { status: 403, name: "content-type" })))
                | ("duplicate-media", Err(error @ H::OperationHttp(F::DuplicateResponseHeader { status: 200, name: "content-type" })))
                | ("duplicate-error-media", Err(error @ H::OperationHttp(F::DuplicateResponseHeader { status: 403, name: "content-type" })))
                | ("invalid-media", Err(error @ H::OperationHttp(F::InvalidResponseHeader { status: 200, name: "content-type" })))
                | ("invalid-error-media", Err(error @ H::OperationHttp(F::InvalidResponseHeader { status: 403, name: "content-type" })))
                | ("invalid", Err(error @ H::OperationHttp(F::ErrorResponseDecode { status: 403 })))
                | ("wrong-operation-conflict", Err(error @ H::OperationHttp(F::UnsupportedErrorResponse { status: 409 })))
                | ("mismatch", Err(error @ H::OperationResponseMismatch)) => {
                    let tool = agen::tool::ToolError::from(error);
                    assert!(tool.to_string().contains("No outcome confirmed"));
                    assert!(!format!("{tool:?} {tool}").contains("private-canary"));
                },
                ("denied", Err(H::OperationResponse { status: 403, reason: "permission_denied" })) => {},
                ("unsupported", Err(H::OperationHttp(F::UnsupportedErrorResponse { status: 403 }))) => {},
                ("budget", Err(H::OperationHttp(F::ResponseTooLarge { status: 409, limit: 8388608 }))) => {},
                ("interrupted", Err(H::OperationHttp(F::BodyTransport { status: 200 }))) => {},
                ("timeout", Err(error @ H::OperationHttp(F::Timeout))) => {
                    assert!(error.to_string().contains("No outcome confirmed"));
                },
                (expected, Err(error @ H::Conflict { .. })) => {
                    assert!(matches!(&error, H::Conflict { code, .. } if code == expected));
                    assert!(!format!("{error:?} {error}").contains("private-canary"));
                },
                (expected, value) => panic!("unexpected result class for {expected}: {}", value.is_ok()),
            }
            let [preflight, operation] = server.join().unwrap();
            assert_eq!(preflight.0, "POST /api/w/workspace-a/authorization/bound-check HTTP/1.1");
            let path = if conversation { "chat/worker" } else { "memory" };
            assert_eq!(operation.0, format!("POST /api/w/workspace-a/subjektiv/{path} HTTP/1.1"));
            if conversation {
                assert_eq!(serde_json::from_slice::<serde_json::Value>(&operation.1).unwrap()["operation"]["request"]["operation_id"], "original");
            }
            assert_eq!(destination.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            listener.set_nonblocking(true).unwrap();
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn binary_roundtrip_signs_exact_query_method_worker_and_raw_body() {
        use crate::auth::{RuntimeRequestSourceExpectation, verify_runtime_request_source};
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        for (method, wire_method, body, reply) in [
            (
                WorkspaceRequestMethod::Get,
                "GET",
                None,
                vec![0, 255, 128, 13],
            ),
            (
                WorkspaceRequestMethod::Post,
                "POST",
                Some(vec![0, 255, 128, 13, 10]),
                vec![255, 0],
            ),
            (
                WorkspaceRequestMethod::Put,
                "PUT",
                Some(vec![255; 16 * 1024 * 1024]),
                vec![0],
            ),
        ] {
            let path = "/api/w/workspace-a/drive/entries/a/content?offset=0&limit=65536&name=a%2Fb";
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.len()
            )
            .into_bytes();
            response.extend_from_slice(&reply);
            let (base_url, server) = binary_loopback(response);
            let client =
                RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a")
                    .with_runtime_request_source(&identity, "server-a");
            let result = client
                .execute_binary_with_timeout(
                    WorkspaceBinaryRequest {
                        method,
                        path: path.into(),
                        body: body.clone(),
                        max_response_bytes: reply.len(),
                    },
                    Duration::from_secs(5),
                )
                .unwrap();
            assert_eq!(result.status, 200);
            assert_eq!(result.body, reply);
            let (head, received) = server.join().unwrap();
            assert_eq!(received, body.unwrap_or_default());
            assert!(head.starts_with(&format!("{wire_method} {path} HTTP/1.1\r\n")));
            let header = |name: &str| {
                head.lines().find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case(name).then(|| value.trim())
                })
            };
            assert_eq!(header("x-yoi-runtime-id"), Some("runtime-a"));
            assert_eq!(header("x-yoi-worker-id"), Some("worker-a"));
            assert_eq!(header("authorization"), None);
            if method != WorkspaceRequestMethod::Get {
                assert_eq!(header("content-type"), Some("application/octet-stream"));
            }
            let digest = request_body_digest(&received);
            let expected = RuntimeRequestSourceExpectation {
                identity_id: "runtime-a",
                audience: "server-a",
                workspace_id: "workspace-a",
                worker_id: Some("worker-a"),
                permission: WORKSPACE_REQUEST_PERMISSION,
                method: wire_method,
                path,
                body_digest: &digest,
                now_unix: unix_now_seconds() as i64,
            };
            let token = header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER).unwrap();
            verify_runtime_request_source(token, &identity.public_key, &expected).unwrap();
            let altered = RuntimeRequestSourceExpectation {
                body_digest: &request_body_digest(b"altered"),
                ..expected.clone()
            };
            assert!(verify_runtime_request_source(token, &identity.public_key, &altered).is_err());
            let altered = RuntimeRequestSourceExpectation {
                path: "/api/w/workspace-a/drive/entries/a/content?offset=1",
                ..expected
            };
            assert!(verify_runtime_request_source(token, &identity.public_key, &altered).is_err());
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn workspace_error_transports_preserve_only_single_valid_content_type_headers() {
        for (headers, expected) in [
            (
                &b"Content-Type: application/problem+json; charset=utf-8\r\n"[..],
                Some("application/problem+json; charset=utf-8"),
            ),
            (&b""[..], None),
            (
                &b"Content-Type: application/problem+json\r\nContent-Type: application/json\r\n"[..],
                None,
            ),
            (&b"Content-Type: application/\xff\r\n"[..], None),
        ] {
            for binary in [false, true] {
                let mut wire = b"HTTP/1.1 413 Payload Too Large\r\n".to_vec();
                wire.extend_from_slice(headers);
                wire.extend_from_slice(b"Content-Length: 2\r\nConnection: close\r\n\r\n{}");
                let (base_url, server) = binary_loopback(wire);
                let client = RuntimeOwnedWorkspaceClient::new(
                    "workspace-a",
                    base_url,
                    "runtime-a",
                    "worker-a",
                );
                let (status, media, body) = if binary {
                    let response = client
                        .execute_binary(WorkspaceBinaryRequest {
                            method: WorkspaceRequestMethod::Get,
                            path: "/api/test".into(),
                            body: None,
                            max_response_bytes: 64,
                        })
                        .unwrap();
                    (response.status, response.content_type, response.body)
                } else {
                    let response = client.execute(WorkspaceRequest::get("/api/test")).unwrap();
                    (
                        response.status,
                        response.content_type,
                        response.body.into_bytes(),
                    )
                };
                server.join().unwrap();
                assert_eq!(status, 413);
                assert_eq!(media.as_deref(), expected);
                assert_eq!(body, b"{}");
            }
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn binary_responses_enforce_declared_and_streamed_limits_with_fixed_errors() {
        for response in [
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nabcde".to_vec(),
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nab\r\n3\r\ncde\r\n0\r\n\r\n".to_vec(),
            b"HTTP/1.1 500 Error\r\nConnection: close\r\n\r\nabcde".to_vec(),
        ] {
            let (base_url, server) = binary_loopback(response);
            let client = RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a");
            let error = client.execute_binary(WorkspaceBinaryRequest {
                method: WorkspaceRequestMethod::Get,
                path: "/api/w/workspace-a/drive/entries/a/content?private=secret".into(),
                body: None, max_response_bytes: 4,
            }).unwrap_err();
            server.join().unwrap();
            assert_eq!(error.to_string(), "workspace request failed: Workspace binary response exceeded limit");
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn backend_job_receipt_preserves_response_failures_without_body_text() {
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let path = "/api/w/workspace-a/workers/self/backend-job-result";
        for (length, body) in [(2, "x".as_bytes()), (1, &[0xff][..]), (9000000, &[][..])] {
            let mut response =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
                    .into_bytes();
            response.extend_from_slice(body);
            let (url, server) = binary_loopback(response);
            let client =
                RuntimeOwnedWorkspaceClient::new("workspace-a", url, "runtime-a", "worker-a")
                    .with_runtime_request_source(&identity, "server-a");
            let err = client.execute(WorkspaceRequest::get(path)).unwrap_err();
            server.join().unwrap();
            assert!(matches!(
                (length, err),
                (2, WorkspaceClientError::ResponseInterrupted { status: 200 })
                    | (
                        1,
                        WorkspaceClientError::InvalidResponseEncoding { status: 200 }
                    )
                    | (
                        9000000,
                        WorkspaceClientError::ResponseTooLarge { status: 200 }
                    )
            ));
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn backend_job_redirect_never_forwards_submission_or_receipt_query() {
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let path = "/api/w/workspace-a/workers/self/backend-job-result";
        for request in [
            WorkspaceRequest::json(WorkspaceRequestMethod::Post, path, "{}"),
            WorkspaceRequest::get(path),
        ] {
            let (url, server) = binary_loopback(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
            let client =
                RuntimeOwnedWorkspaceClient::new("workspace-a", url, "runtime-a", "worker-a")
                    .with_runtime_request_source(&identity, "server-a");
            let result = client.execute(request).unwrap();
            server.join().unwrap();
            assert_eq!(result.status, 307);
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn binary_redirect_returns_status_without_forwarding_authentication() {
        let (base_url, server) = binary_loopback(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
        let client =
            RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a");
        let result = client
            .execute_binary(WorkspaceBinaryRequest {
                method: WorkspaceRequestMethod::Post,
                path: "/api/w/workspace-a/drive/upload".into(),
                body: Some(vec![0, 255]),
                max_response_bytes: 0,
            })
            .unwrap();
        server.join().unwrap();
        assert_eq!(result.status, 307);
        assert!(result.body.is_empty());
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn binary_invalid_or_normalized_targets_fail_with_fixed_errors_before_http() {
        let client = RuntimeOwnedWorkspaceClient::new(
            "workspace-a",
            "http://127.0.0.1:1",
            "runtime-a",
            "worker-a",
        );
        for path in [
            "https://example.com/secret",
            "//example.com/secret",
            "/a/../secret",
            "/a#secret",
            "/a\\secret",
            "/a b",
        ] {
            let error = client
                .execute_binary(WorkspaceBinaryRequest {
                    method: WorkspaceRequestMethod::Get,
                    path: path.into(),
                    body: None,
                    max_response_bytes: 4,
                })
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "workspace request failed: invalid Workspace binary request"
            );
        }
        let error = client
            .execute_binary_with_timeout(
                WorkspaceBinaryRequest {
                    method: WorkspaceRequestMethod::Post,
                    path: "/secret?private=value".into(),
                    body: Some(vec![255]),
                    max_response_bytes: 4,
                },
                Duration::from_secs(1),
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "workspace request failed: Workspace binary request failed"
        );
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn current_prompt_projection_uses_the_shared_runtime_cache_without_http() {
        let cache = Arc::new(WorkspacePromptProjectionCache::default());
        let catalog = worker::EffectivePromptCatalog::new(
            std::collections::BTreeMap::from([(
                "default".to_string(),
                "workspace prompt".to_string(),
            )]),
            "schema",
            "toolchain",
        )
        .unwrap();
        let projection = WorkspacePromptProjection::new(
            "workspace-a",
            "source-3",
            catalog.catalog_digest.clone(),
            catalog,
        )
        .unwrap();
        cache.observe(projection).unwrap();
        let client = RuntimeOwnedWorkspaceClient::new(
            "workspace-a",
            "http://127.0.0.1:1",
            "runtime-a",
            "worker-a",
        )
        .with_prompt_projection_cache(cache);

        let projection = client.current_prompt_projection().unwrap().unwrap();
        let second = client.current_prompt_projection().unwrap().unwrap();

        assert_eq!(projection.projection.source_digest, "source-3");
        assert!(Arc::ptr_eq(&projection.catalog, &second.catalog));
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn prompt_projection_cache_miss_fetches_content_identity() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let catalog = worker::EffectivePromptCatalog::new(
            std::collections::BTreeMap::from([("default".to_string(), "stale prompt".to_string())]),
            "schema",
            "toolchain",
        )
        .unwrap();
        let projection = WorkspacePromptProjection::new(
            "workspace-a",
            "source-3",
            catalog.catalog_digest.clone(),
            catalog,
        )
        .unwrap();
        let body = serde_json::to_string(&projection).unwrap();
        let cache = Arc::new(WorkspacePromptProjectionCache::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let client =
            RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a")
                .with_prompt_projection_cache(cache);

        let fetched = client.current_prompt_projection().unwrap().unwrap();
        server.join().unwrap();

        assert_eq!(fetched.projection.source_digest, "source-3");
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn concurrent_prompt_projection_miss_fetches_once_and_shares_catalog() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Barrier;

        let catalog = worker::EffectivePromptCatalog::new(
            std::collections::BTreeMap::from([(
                "default".to_string(),
                "shared prompt".to_string(),
            )]),
            "schema",
            "toolchain",
        )
        .unwrap();
        let projection = WorkspacePromptProjection::new(
            "workspace-a",
            "source-5",
            catalog.catalog_digest.clone(),
            catalog,
        )
        .unwrap();
        let body = serde_json::to_string(&projection).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let read = stream.read(&mut request).unwrap();
            let request = std::str::from_utf8(&request[..read]).unwrap();
            assert!(
                request.contains("GET /api/w/workspace-a/config/projections/prompts "),
                "unexpected Prompt projection request: {request}"
            );
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let cache = Arc::new(WorkspacePromptProjectionCache::default());
        let client =
            RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a")
                .with_prompt_projection_cache(cache);
        let barrier = Arc::new(Barrier::new(8));
        let threads = (0..8)
            .map(|_| {
                let client = client.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    client.current_prompt_projection().unwrap().unwrap()
                })
            })
            .collect::<Vec<_>>();
        let resolutions = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>();
        server.join().unwrap();

        let first = &resolutions[0].catalog;
        assert!(
            resolutions
                .iter()
                .all(|resolution| Arc::ptr_eq(first, &resolution.catalog))
        );
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn current_prompt_projection_rejects_cross_workspace_response() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let catalog = worker::EffectivePromptCatalog::new(
            std::collections::BTreeMap::from([(
                "default".to_string(),
                "foreign prompt".to_string(),
            )]),
            "schema",
            "toolchain",
        )
        .unwrap();
        let projection = WorkspacePromptProjection::new(
            "workspace-b",
            "source-4",
            catalog.catalog_digest.clone(),
            catalog,
        )
        .unwrap();
        let body = serde_json::to_string(&projection).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let client =
            RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a")
                .with_prompt_projection_cache(Arc::new(WorkspacePromptProjectionCache::default()));

        let error = client.current_prompt_projection().unwrap_err();
        server.join().unwrap();

        assert!(error.to_string().contains("scope mismatch"));
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn ordinary_workspace_forwarding_stamps_runtime_identity_and_signs_path_and_query() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(String::new()));
        let received_for_server = received.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 4096];
            let count = stream.read(&mut bytes).unwrap();
            *received_for_server.lock().unwrap() =
                String::from_utf8_lossy(&bytes[..count]).into_owned();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
        });

        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let client = RuntimeOwnedWorkspaceClient::new(
            "workspace-a",
            format!("http://{address}"),
            "runtime-a",
            "worker-a",
        )
        .with_runtime_request_source(&identity, "server-a");
        let response = client
            .execute(WorkspaceRequest::get(
                "/api/w/workspace-a/tickets/search?state=planning&limit=20",
            ))
            .unwrap();
        assert_eq!(response.status, 200);
        server.join().unwrap();
        let request = received.lock().unwrap().clone();
        let lowercase_request = request.to_ascii_lowercase();
        assert!(lowercase_request.contains("x-yoi-runtime-id: runtime-a"));
        assert!(lowercase_request.contains("x-yoi-worker-id: worker-a"));
        assert!(lowercase_request.contains("x-yoi-runtime-request-proof: yoi-runtime-request-v1."));
        assert!(!lowercase_request.contains("authorization:"));
        let token = request
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case(RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
                        .then(|| value.trim())
                })
            })
            .expect("runtime proof header");
        let claims = decode_runtime_request_source_claims(token).unwrap();
        assert_eq!(
            claims.path,
            "/api/w/workspace-a/tickets/search?state=planning&limit=20"
        );
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn workspace_worker_discovery_signs_dedicated_permission_and_encoded_query() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(String::new()));
        let received_for_server = received.clone();
        let body = serde_json::json!({
            "workers": [{
                "subject": {
                    "kind": "runtime_worker",
                    "runtime_id": "runtime-b",
                    "worker_id": "worker-b"
                },
                "resource_key": "W-2",
                "display_name": "coder two",
                "profile": "builtin:coder",
                "status": "idle"
            }],
            "next_cursor": "v1:1"
        })
        .to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 4096];
            let count = stream.read(&mut bytes).unwrap();
            *received_for_server.lock().unwrap() =
                String::from_utf8_lossy(&bytes[..count]).into_owned();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let client = RuntimeOwnedWorkspaceClient::new(
            "workspace-a",
            format!("http://{address}"),
            "runtime-a",
            "worker-a",
        )
        .with_runtime_request_source(&identity, "server-a");
        let page = client
            .list_workspace_workers(worker::WorkspaceWorkerDiscoveryRequest {
                cursor: Some("v1:0".to_string()),
                limit: 1,
                query: Some("coder two".to_string()),
            })
            .unwrap();
        assert_eq!(page.workers[0].resource_key, "W-2");
        server.join().unwrap();

        let request = received.lock().unwrap().clone();
        assert!(
            request.contains(
                "GET /api/w/workspace-a/worker-discovery/workers?cursor=v1%3A0&limit=1&query=coder+two "
            ),
            "unexpected discovery request: {request}"
        );
        let token = request
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case(RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
                        .then(|| value.trim())
                })
            })
            .unwrap();
        let claims = decode_runtime_request_source_claims(token).unwrap();
        assert_eq!(claims.permission, WORKSPACE_WORKER_DISCOVERY_PERMISSION);
        assert_eq!(
            claims.path,
            "/api/w/workspace-a/worker-discovery/workers?cursor=v1%3A0&limit=1&query=coder+two"
        );
    }

    #[test]
    fn remote_authority_stamps_and_signs_worker_remove_without_caller_claim_choices() {
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let authority = RuntimeWorkerMutationSourceAuthority::remote(&identity);
        let scope = RuntimeWorkspaceScope {
            workspace_id: "workspace-a".to_string(),
            server_id: "server-a".to_string(),
        };

        let RuntimeOwnedWorkerMutationProof::Remote(token) = authority
            .issue_worker_remove(&scope, "worker-source", "runtime-b", "worker-target")
            .unwrap()
        else {
            panic!("remote authority must produce a signed proof");
        };
        let claims = decode_worker_mutation_source_claims(&token).unwrap();
        let expected = WorkerMutationSourceExpectation {
            runtime_id: "runtime-a",
            audience: "server-a",
            workspace_id: "workspace-a",
            worker_id: Some("worker-source"),
            actor_kind: WorkerMutationActorKind::Worker,
            operation: WorkerMutationOperation::WorkerRemove,
            target_runtime_id: "runtime-b",
            target_worker_id: "worker-target",
            permission: WORKER_REMOVE_PERMISSION,
        };
        assert_eq!(
            verify_worker_mutation_source_proof(
                &identity.public_key,
                &token,
                &expected,
                claims.iat
            )
            .unwrap(),
            claims
        );
    }

    #[cfg(feature = "http-server")]
    #[tokio::test(flavor = "multi_thread")]
    async fn remote_forwarder_is_safe_in_async_runtime_and_stamps_signed_proof() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(String::new()));
        let received_for_server = received.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 8192];
            let count = stream.read(&mut bytes).unwrap();
            *received_for_server.lock().unwrap() =
                String::from_utf8_lossy(&bytes[..count]).into_owned();
            let body =
                r#"{"removed":true,"runtime_id":"runtime-target","worker_id":"worker-target"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        let scope = RuntimeWorkspaceScope::new("workspace-a", "server-a");
        let forwarder = RuntimeWorkerMutationForwarder::remote(
            &identity,
            scope,
            "worker-source",
            RuntimeWorkspaceRequestClient::new(
                "workspace-a",
                format!("http://{address}"),
                "runtime-a",
            )
            .with_runtime_request_source(&identity, "server-a"),
        );
        let response = forwarder
            .execute_worker_remove("runtime-target", "worker-target", "retire obsolete Worker")
            .unwrap();
        assert_eq!(response.status, 200);
        server.join().unwrap();

        let request = received.lock().unwrap().clone();
        assert!(request.starts_with("POST /api/w/workspace-a/workers/remove HTTP/1.1"));
        assert!(request.contains("\"target_runtime_id\":\"runtime-target\""));
        assert!(request.contains("\"target_worker_id\":\"worker-target\""));
        assert!(request.contains("\"reason\":\"retire obsolete Worker\""));
        let request_source_token = request
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case(RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
                        .then(|| value.trim())
                })
            })
            .expect("runtime request source proof header");
        let request_source_claims =
            decode_runtime_request_source_claims(request_source_token).unwrap();
        assert_eq!(request_source_claims.iss, "runtime-a");
        assert_eq!(request_source_claims.aud, "server-a");
        assert_eq!(request_source_claims.workspace_id, "workspace-a");
        assert_eq!(
            request_source_claims.worker_id.as_deref(),
            Some("worker-source")
        );
        assert_eq!(
            request_source_claims.permission,
            WORKSPACE_REQUEST_PERMISSION
        );
        assert_eq!(request_source_claims.method, "POST");
        assert_eq!(
            request_source_claims.path,
            "/api/w/workspace-a/workers/remove"
        );
        let request_body = request
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .expect("WorkerRemove request body");
        assert_eq!(
            request_source_claims.body_digest,
            request_body_digest(request_body.as_bytes())
        );
        let token = request
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case(crate::auth::WORKER_MUTATION_SOURCE_PROOF_HEADER)
                        .then(|| value.trim())
                })
            })
            .expect("proof header");
        let claims = decode_worker_mutation_source_claims(token).unwrap();
        let expected = WorkerMutationSourceExpectation {
            runtime_id: "runtime-a",
            audience: "server-a",
            workspace_id: "workspace-a",
            worker_id: Some("worker-source"),
            actor_kind: WorkerMutationActorKind::Worker,
            operation: WorkerMutationOperation::WorkerRemove,
            target_runtime_id: "runtime-target",
            target_worker_id: "worker-target",
            permission: WORKER_REMOVE_PERMISSION,
        };
        verify_worker_mutation_source_proof(&identity.public_key, token, &expected, claims.iat)
            .unwrap();
    }

    #[test]
    fn embedded_forwarder_delivers_in_process_proof_with_the_request() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct RecordingDispatcher {
            seen: Mutex<Option<(WorkerMutationSourceClaims, String, String, String)>>,
        }
        impl EmbeddedWorkerMutationDispatcher for RecordingDispatcher {
            fn execute_worker_remove(
                &self,
                proof: InProcessWorkerMutationProof,
                target_runtime_id: &str,
                target_worker_id: &str,
                reason: &str,
            ) -> Result<WorkspaceResponse, RuntimeWorkerMutationForwardError> {
                *self.seen.lock().unwrap() = Some((
                    proof.into_claims(),
                    target_runtime_id.to_string(),
                    target_worker_id.to_string(),
                    reason.to_string(),
                ));
                Ok(WorkspaceResponse {
                    content_type: None,
                    status: 202,
                    body: "accepted".to_string(),
                })
            }
        }

        let dispatcher = Arc::new(RecordingDispatcher::default());
        let scope = RuntimeWorkspaceScope::new("workspace-a", "server-a");
        let forwarder = RuntimeWorkerMutationForwarder::embedded(
            "runtime-embedded",
            scope,
            "worker-source",
            dispatcher.clone(),
        );
        let response = forwarder
            .execute_worker_remove("runtime-target", "worker-target", "retire obsolete Worker")
            .unwrap();
        assert_eq!(response.status, 202);
        let (claims, target_runtime_id, target_worker_id, reason) =
            dispatcher.seen.lock().unwrap().take().unwrap();
        assert_eq!(claims.iss, "runtime-embedded");
        assert_eq!(claims.worker_id, "worker-source");
        assert_eq!(claims.target_runtime_id, "runtime-target");
        assert_eq!(claims.target_worker_id, "worker-target");
        assert_eq!(target_runtime_id, "runtime-target");
        assert_eq!(target_worker_id, "worker-target");
        assert_eq!(reason, "retire obsolete Worker");
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn runtime_owned_workspace_client_returns_successful_response_without_request_timeout() {
        // Effective deadline clearing is exercised with a short inherited deadline in
        // workspace_request::tests::blocking_workspace_client_clears_initial_request_timeout.
        let (base_url, server) = binary_loopback(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}".to_vec(),
        );
        let client =
            RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a");
        assert_eq!(client.request_timeout, None);

        let response = client
            .execute(WorkspaceRequest::json(
                WorkspaceRequestMethod::Post,
                "/api/test",
                "{}",
            ))
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, r#"{"ok":true}"#);
        server.join().unwrap();
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn runtime_owned_workspace_client_honors_per_request_timeouts() {
        let (base_url, server) = delayed_workspace_response(Duration::from_millis(75));
        let client =
            RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a");

        let error = client
            .execute_with_timeout(
                WorkspaceRequest::json(WorkspaceRequestMethod::Post, "/api/test", "{}"),
                Duration::from_millis(20),
            )
            .unwrap_err();
        assert_eq!(client.request_timeout, None);
        let message = error.to_string();
        assert!(message.contains("POST /api/test"), "{message}");
        assert!(message.contains("timed out"), "{message}");
        server.join().unwrap();
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn runtime_owned_workspace_client_reports_request_timeouts() {
        let (base_url, server) = delayed_workspace_response(Duration::from_millis(75));
        let client =
            RuntimeOwnedWorkspaceClient::new("workspace-a", base_url, "runtime-a", "worker-a")
                .with_request_timeout(Some(Duration::from_millis(20)));

        let error = client
            .execute(WorkspaceRequest::json(
                WorkspaceRequestMethod::Post,
                "/api/test",
                "{}",
            ))
            .unwrap_err();
        assert!(matches!(error, WorkspaceClientError::Request(_)));
        let message = error.to_string();
        assert!(message.contains("POST /api/test"), "{message}");
        assert!(message.contains("timed out"), "{message}");
        server.join().unwrap();
    }

    #[cfg(feature = "http-server")]
    fn delayed_workspace_response(delay: Duration) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 8192];
            let _ = stream.read(&mut bytes);
            std::thread::sleep(delay);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
            );
        });
        (format!("http://{address}"), server)
    }

    #[test]
    fn embedded_authority_uses_the_same_claim_contract_without_a_credential() {
        let authority =
            RuntimeWorkerMutationSourceAuthority::embedded("runtime-embedded", "workspace-a");
        let scope = RuntimeWorkspaceScope {
            workspace_id: "workspace-a".to_string(),
            server_id: "server-unused-for-embedded".to_string(),
        };

        let RuntimeOwnedWorkerMutationProof::InProcess(proof) = authority
            .issue_worker_remove(&scope, "worker-source", "runtime-b", "worker-target")
            .unwrap()
        else {
            panic!("embedded authority must produce an in-process proof");
        };
        let claims = proof.claims();
        assert_eq!(claims.iss, "runtime-embedded");
        assert_eq!(claims.aud, "embedded:workspace-a");
        assert_eq!(claims.workspace_id, "workspace-a");
        assert_eq!(claims.worker_id, "worker-source");
        assert_eq!(claims.operation, WorkerMutationOperation::WorkerRemove);
        assert_eq!(claims.target_runtime_id, "runtime-b");
        assert_eq!(claims.target_worker_id, "worker-target");
        assert_eq!(claims.permission, WORKER_REMOVE_PERMISSION);
        assert!(!claims.jti.is_empty());
    }
}

#[cfg(all(test, feature = "http-server"))]
mod authorization_transport_tests {
    use super::*;
    use workdir::authorization::HostAuthorizationClassification as C;

    #[test]
    fn observation_target_preserves_timeout_and_decode_failures() {
        use api_macros::reqwest::ClientFailure;
        for (failure, expected) in [
            (ClientFailure::Timeout, C::OutcomeUnknown),
            (ClientFailure::Connect, C::Transport),
            (
                ClientFailure::ErrorResponseDecode { status: 403 },
                C::InvalidResponse,
            ),
            (
                ClientFailure::UnexpectedBody { status: 204 },
                C::InvalidResponse,
            ),
            (
                ClientFailure::BodyTimeout { status: 403 },
                C::OutcomeUnknown,
            ),
            (ClientFailure::BodyTransport { status: 403 }, C::Transport),
        ] {
            let result = observation_authorization_response(Err(failure.into()));
            assert!(
                matches!(result, Err(WorkspaceClientError::AuthorizationFailed(d)) if d.classification == expected)
            );
        }
    }

    #[test]
    fn authorization_transport_preserves_typed_uncertainty_without_source_text() {
        for (source, expected) in [
            (
                RuntimeWorkspaceRequestError::InvalidRequest("/private/path token-secret".into()),
                C::InvalidResponse,
            ),
            (
                RuntimeWorkspaceRequestError::Sign(RuntimeAuthError::InvalidTokenFormat),
                C::Unavailable,
            ),
            (
                RuntimeWorkspaceRequestError::ResponseTooLarge {
                    status: 409,
                    max_response_bytes: 123,
                },
                C::InvalidResponse,
            ),
            (
                RuntimeWorkspaceRequestError::Transport {
                    response_status: None,
                    message: "proof-secret /private/path".into(),
                    timeout: false,
                },
                C::Transport,
            ),
            (
                RuntimeWorkspaceRequestError::Transport {
                    response_status: None,
                    message: "proof-secret /private/path".into(),
                    timeout: true,
                },
                C::OutcomeUnknown,
            ),
        ] {
            let error = host_authorization_transport_error(source);
            assert!(!error.is_authorization_denial());
            let WorkspaceClientError::AuthorizationFailed(diagnostic) = error else {
                panic!("typed classification lost")
            };
            assert_eq!(diagnostic.classification, expected);
            let wire = serde_json::to_string(&diagnostic).unwrap();
            assert!(!wire.contains("secret"));
            assert!(!wire.contains("/private/path"));
        }
    }
}
