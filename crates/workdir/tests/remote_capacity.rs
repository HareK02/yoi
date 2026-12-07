#![cfg(all(feature = "http-client", target_os = "linux"))]
//! Production RemoteWorkdirSession -> loopback axum -> dispatch -> LocalWorkdirSession tests.
//! Only HTTP admission/routing is a fixture; capacity and scope enforcement stay production.
//! Run with `cargo test -p workdir --features http-client --test remote_capacity` on Linux.
//! No product processes or live services; isolated roots and servers have RAII cleanup.

use std::{future::Future, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, post},
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use workdir::{
    BoundedReadLimits, CheckedFilesystemCapacityRequest, FilesystemCapacityRequest,
    LocalWorkdirSession, ReadOnlyWorkdirSession, Workdir, WorkdirError, WorkdirFailureReason,
    WorkdirPath, WorkdirSession, WorkdirSessionCapabilities, WorkdirSessionHandle,
    WorkdirToolBroker, WorkdirToolScope, WorkdirToolScopePermission, WorkdirToolScopeRule,
    dispatch_workdir_session_operation,
    http::{
        OpenWorkdirSessionRequest, OpenWorkdirSessionResponse, RemoteWorkdirSession,
        WorkdirSessionId, WorkdirSessionOperation as Op, WorkdirSessionOperationRequest,
        WorkdirSessionOperationResult as Output, WorkdirTransportError,
        WorkdirTransportErrorCode as Code,
    },
};

const WORKDIR_ID: &str = "remote-capacity";
const SESSION_ID: &str = "capacity-session";

fn path(value: &str) -> WorkdirPath {
    WorkdirPath::new(value).unwrap()
}

fn request(value: &str) -> FilesystemCapacityRequest {
    FilesystemCapacityRequest { path: path(value) }
}

fn rule(value: &str) -> WorkdirToolScopeRule {
    WorkdirToolScopeRule {
        target: path(value),
        permission: WorkdirToolScopePermission::Read,
        recursive: true,
        symlink_policy: manifest::SymlinkPolicy::Resolved,
    }
}

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(15), future)
        .await
        .expect("capacity HTTP test timed out")
}

#[derive(Debug)]
struct Observation {
    operation: Op,
    result: Result<Output, WorkdirTransportError>,
}

#[derive(Clone, Copy)]
enum ReplyFault {
    None,
    SwapPair,
    WrongPath,
}

#[derive(Clone)]
struct ProviderState {
    source: WorkdirSessionHandle,
    observations: mpsc::UnboundedSender<Observation>,
    fault: ReplyFault,
}

async fn open(
    State(state): State<ProviderState>,
    Json(request): Json<OpenWorkdirSessionRequest>,
) -> Json<OpenWorkdirSessionResponse> {
    assert_eq!(request.session_id.as_str(), SESSION_ID);
    Json(OpenWorkdirSessionResponse {
        session_id: request.session_id,
        workdir_id: state.source.workdir().id().clone(),
        capabilities: state.source.capabilities(),
        environment: state.source.environment(),
    })
}

fn error_response(error: WorkdirTransportError) -> Response {
    (
        StatusCode::from_u16(error.code.http_status()).unwrap(),
        Json(error),
    )
        .into_response()
}

async fn operate(
    State(state): State<ProviderState>,
    Json(request): Json<WorkdirSessionOperationRequest>,
) -> Response {
    let operation = request.operation;
    let result = dispatch_workdir_session_operation(state.source.as_ref(), operation.clone())
        .await
        .map_err(|error| WorkdirTransportError::from_workdir_error(&error));
    if matches!(
        &operation,
        Op::FilesystemCapacity(_) | Op::CheckedFilesystemCapacity(_)
    ) {
        state
            .observations
            .send(Observation {
                operation,
                result: result.clone(),
            })
            .unwrap();
    }
    match result {
        Ok(result) => {
            // Inject only the wire pairing fault, after the real provider has succeeded.
            let result = match state.fault {
                ReplyFault::SwapPair => match result {
                    Output::FilesystemCapacity(value) => Output::CheckedFilesystemCapacity(value),
                    Output::CheckedFilesystemCapacity(value) => Output::FilesystemCapacity(value),
                    other => other,
                },
                ReplyFault::WrongPath => match result {
                    Output::FilesystemCapacity(mut value) => {
                        value.path = WorkdirPath::new_scoped("/private/provider/host").unwrap();
                        Output::FilesystemCapacity(value)
                    }
                    Output::CheckedFilesystemCapacity(mut value) => {
                        value.path = WorkdirPath::new_scoped("/private/provider/host").unwrap();
                        Output::CheckedFilesystemCapacity(value)
                    }
                    other => other,
                },
                ReplyFault::None => result,
            };
            Json(result).into_response()
        }
        Err(error) => error_response(error),
    }
}

async fn close(State(state): State<ProviderState>) -> Response {
    match state.source.close().await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error_response(WorkdirTransportError::from_workdir_error(&error)),
    }
}

struct Provider {
    source: WorkdirSessionHandle,
    url: reqwest::Url,
    observations: mpsc::UnboundedReceiver<Observation>,
    task: JoinHandle<()>,
    _root: tempfile::TempDir,
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Provider {
    async fn new(fault: ReplyFault) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("project/nested/leaf")).unwrap();
        std::fs::create_dir(root.path().join("other")).unwrap();
        let source: WorkdirSessionHandle = Arc::new(
            LocalWorkdirSession::external_read_only(
                Workdir::new(WORKDIR_ID),
                root.path(),
                BoundedReadLimits::EXTERNAL_DEFAULT,
            )
            .unwrap(),
        );
        let (observations_tx, observations) = mpsc::unbounded_channel();
        let state = ProviderState {
            source: source.clone(),
            observations: observations_tx,
            fault,
        };
        let app = Router::new()
            .route(
                "/v1/working-directories/remote-capacity/sessions",
                post(open),
            )
            .route(
                "/v1/workdir-sessions/capacity-session/operations",
                post(operate),
            )
            .route("/v1/workdir-sessions/capacity-session", delete(close))
            .with_state(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            source,
            url,
            observations,
            task,
            _root: root,
        }
    }

    async fn remote(&self) -> RemoteWorkdirSession {
        RemoteWorkdirSession::open(
            reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap(),
            self.url.clone(),
            "fixture-token",
            self.source.workdir().id().clone(),
            OpenWorkdirSessionRequest {
                session_id: WorkdirSessionId::new(SESSION_ID).unwrap(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    async fn observed(&mut self) -> Observation {
        self.observations.recv().await.expect("provider stopped")
    }
}

#[tokio::test]
async fn capacity_http_forwards_normal_and_checked_requests_and_exact_provider_results() {
    bounded(async {
        let mut provider = Provider::new(ReplyFault::None).await;
        let remote = provider.remote().await;
        assert_eq!(remote.capabilities(), WorkdirSessionCapabilities::READ_ONLY);
        let normal = request("project/nested");
        let actual = remote.filesystem_capacity(normal.clone()).await.unwrap();
        let observed = provider.observed().await;
        assert_eq!(observed.operation, Op::FilesystemCapacity(normal));
        assert_eq!(actual.path, path("project/nested"));
        // Compare the same observation, not a second statvfs sample with changing free counts.
        assert_eq!(observed.result.unwrap(), Output::FilesystemCapacity(actual));

        let checked = CheckedFilesystemCapacityRequest {
            request: request("project/nested/leaf"),
            scope_layers: vec![vec![rule("project")], vec![rule("project/nested")]],
        };
        let actual = remote
            .checked_filesystem_capacity(checked.clone())
            .await
            .unwrap();
        let observed = provider.observed().await;
        assert_eq!(observed.operation, Op::CheckedFilesystemCapacity(checked));
        assert_eq!(actual.path, path("project/nested/leaf"));
        assert_eq!(
            observed.result.unwrap(),
            Output::CheckedFilesystemCapacity(actual)
        );
        remote.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn capacity_http_read_only_scoped_nested_cwd_rebases_once_and_preserves_counts() {
    bounded(async {
        let mut provider = Provider::new(ReplyFault::None).await;
        let remote: WorkdirSessionHandle = Arc::new(provider.remote().await);
        let readonly = Arc::new(ReadOnlyWorkdirSession::new(remote.clone()));
        let broker = WorkdirToolBroker::new(readonly);
        let lease = broker
            .scope(WorkdirToolScope {
                rules: vec![rule("project/nested")],
                cwd: path("project/nested"),
                command: false,
            })
            .await
            .unwrap();
        let stacked = WorkdirToolBroker::new(lease.tool_session());
        let actual = stacked.filesystem_capacity(request("leaf")).await.unwrap();
        assert_eq!(actual.path, path("leaf"));
        let observed = provider.observed().await;
        let Op::CheckedFilesystemCapacity(forwarded) = observed.operation else {
            panic!("scoped request must use provider-side checked capacity");
        };
        assert_eq!(forwarded.request.path, path("project/nested/leaf"));
        assert!(
            forwarded
                .scope_layers
                .contains(&vec![rule("project/nested")])
        );
        let Output::CheckedFilesystemCapacity(mut expected) = observed.result.unwrap() else {
            panic!("unexpected capacity result");
        };
        expected.path = path("leaf");
        assert_eq!(actual, expected);
        lease.close().await.unwrap();
        remote.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn capacity_http_rejects_normal_checked_result_pairing_in_both_directions() {
    bounded(async {
        let mut provider = Provider::new(ReplyFault::SwapPair).await;
        let remote = provider.remote().await;
        for checked in [false, true] {
            let error = if checked {
                remote
                    .checked_filesystem_capacity(CheckedFilesystemCapacityRequest::new(request(
                        "project",
                    )))
                    .await
                    .unwrap_err()
            } else {
                remote
                    .filesystem_capacity(request("project"))
                    .await
                    .unwrap_err()
            };
            assert!(
                provider.observed().await.result.is_ok(),
                "real capacity query must succeed before fault injection"
            );
            assert_eq!(
                error.failure_reason(),
                Some(WorkdirFailureReason::OperationResultMismatch)
            );
            assert_eq!(
                WorkdirTransportError::from_workdir_error(&error).code,
                Code::Unavailable
            );
        }
        remote.close().await.unwrap();
    })
    .await;
}

fn assert_forwarded_error(error: &WorkdirError, observed: Observation, code: Code) {
    let provider_error = observed.result.unwrap_err();
    let forwarded = WorkdirTransportError::from_workdir_error(error);
    assert_eq!(provider_error.code, code);
    assert_eq!(forwarded.code, code);
    assert_eq!(forwarded.denial_reason, provider_error.denial_reason);
    assert_eq!(forwarded.failure_reason, provider_error.failure_reason);
}

#[tokio::test]
async fn capacity_http_preserves_provider_scope_denial_and_missing_path_errors() {
    bounded(async {
        let mut provider = Provider::new(ReplyFault::None).await;
        let remote = provider.remote().await;
        let denied = CheckedFilesystemCapacityRequest {
            request: request("project/nested"),
            scope_layers: vec![vec![rule("project")], vec![rule("other")]],
        };
        let error = remote
            .checked_filesystem_capacity(denied.clone())
            .await
            .unwrap_err();
        let observed = provider.observed().await;
        assert_eq!(observed.operation, Op::CheckedFilesystemCapacity(denied));
        assert!(error.denial_reason().is_some());
        assert_forwarded_error(&error, observed, Code::OutOfScope);
        for checked in [false, true] {
            let error = if checked {
                remote
                    .checked_filesystem_capacity(CheckedFilesystemCapacityRequest {
                        request: request("project/missing"),
                        scope_layers: vec![vec![rule("project")]],
                    })
                    .await
                    .unwrap_err()
            } else {
                remote
                    .filesystem_capacity(request("project/missing"))
                    .await
                    .unwrap_err()
            };
            assert_forwarded_error(&error, provider.observed().await, Code::NotFound);
        }
        remote.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn capacity_http_preserves_closed_provider_reason_for_both_operations() {
    bounded(async {
        let mut provider = Provider::new(ReplyFault::None).await;
        let remote = provider.remote().await;
        // Close only the provider, leaving the client open so both errors cross HTTP.
        provider.source.close().await.unwrap();
        for checked in [false, true] {
            let error = if checked {
                remote
                    .checked_filesystem_capacity(CheckedFilesystemCapacityRequest::new(request(
                        "project",
                    )))
                    .await
                    .unwrap_err()
            } else {
                remote
                    .filesystem_capacity(request("project"))
                    .await
                    .unwrap_err()
            };
            assert_eq!(
                error.failure_reason(),
                Some(WorkdirFailureReason::SessionClosed)
            );
            assert_forwarded_error(&error, provider.observed().await, Code::Unavailable);
        }
        remote.close().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn capacity_http_rejects_wrong_result_targets_without_disclosing_provider_paths() {
    bounded(async {
        let mut provider = Provider::new(ReplyFault::WrongPath).await;
        let remote = provider.remote().await;
        for checked in [false, true] {
            let error = if checked {
                remote
                    .checked_filesystem_capacity(CheckedFilesystemCapacityRequest::new(request(
                        "project",
                    )))
                    .await
                    .unwrap_err()
            } else {
                remote
                    .filesystem_capacity(request("project"))
                    .await
                    .unwrap_err()
            };
            assert!(provider.observed().await.result.is_ok());
            assert_eq!(
                error.failure_reason(),
                Some(WorkdirFailureReason::OperationResultMismatch)
            );
            assert!(!error.to_string().contains("/private/provider/host"));
            assert!(
                !serde_json::to_string(&WorkdirTransportError::from_workdir_error(&error))
                    .unwrap()
                    .contains("/private/provider/host")
            );
        }
        remote.close().await.unwrap();
    })
    .await;
}
