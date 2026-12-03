//! Serialized requests through the production router, capability verifier, Runtime
//! and (with fs-store) aggregate persistence/reopen. Only execution is substituted.
//! These are not live Controller, network transport or actual late-ack tests.
use super::*;
use protocol::control_failure::RuntimeControlCause as Cause;
use protocol::{WorkerCommandDisposition as D, WorkerCommandKind as K, WorkerCommandResult as R};
#[cfg(feature = "fs-store")]
use runtime_api::WorkerCancelStage as S;
use runtime_api::{WorkerCancelOutcome as O, WorkerCancelRequest, WorkerCancelResult};
use std::sync::atomic::{AtomicUsize, Ordering};

const RESPONSE_LIMIT: usize = 16 * 1024;

struct CancelBackend {
    result: Mutex<WorkerExecutionResult>,
    calls: AtomicUsize,
}

impl CancelBackend {
    fn new(result: WorkerExecutionResult) -> Self {
        Self {
            result: Mutex::new(result),
            calls: AtomicUsize::new(0),
        }
    }
}

impl WorkerExecutionBackend for CancelBackend {
    fn backend_id(&self) -> &str {
        "cancel-operation-http"
    }

    fn spawn_worker(&self, request: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
        AcceptingBackend.spawn_worker(request)
    }

    fn dispatch_input(&self, worker_ref: &WorkerRef, input: WorkerInput) -> WorkerExecutionResult {
        AcceptingBackend.dispatch_input(worker_ref, input)
    }

    fn worker_snapshot(&self, _worker_ref: &WorkerRef) -> Option<protocol::Event> {
        Some(protocol::Event::WorkerState {
            snapshot: protocol::WorkerStateSnapshot::initial(),
        })
    }

    fn cancel_worker(&self, _worker_ref: &WorkerRef) -> WorkerExecutionResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.lock().unwrap().clone()
    }
}

fn acknowledged(disposition: D) -> R {
    R::Acknowledged {
        acknowledgement: protocol::WorkerCommandAcknowledgement {
            command_id: 71,
            command: K::Cancel,
            disposition,
            state: protocol::WorkerStateSnapshot::initial(),
        },
    }
}

fn accepted() -> WorkerExecutionResult {
    let mut result = WorkerExecutionResult::accepted(WorkerExecutionOperation::Cancel);
    result.command = Some(acknowledged(D::Accepted));
    result
}

fn create_cancel_worker(runtime: &Runtime) -> WorkerDetail {
    runtime.bind_runtime_identity("runtime-test").unwrap();
    let mut request = task_request("cancel operation HTTP");
    request.config_bundle = None;
    request.workspace_api = Some(WorkspaceApiRef {
        workspace_id: "workspace-a".into(),
        base_url: "https://backend.test".into(),
    });
    runtime
        .create_worker_scoped(
            &RuntimeWorkspaceScope::new("workspace-a", "https://backend.test"),
            request,
        )
        .unwrap()
}

fn cancel_request(worker: &WorkerDetail) -> WorkerCancelRequest {
    WorkerCancelRequest {
        request_id: "retained-cancel-http".into(),
        expected_observation_token: worker.restore_observation_token.clone().unwrap(),
        reason: Some("cancel this run".into()),
    }
}

#[cfg(feature = "fs-store")]
fn cancel_router(runtime: Runtime, trust: WorkspaceIssuerTrustRecord) -> Router {
    // No local token or injected auth extension: positive and negative requests
    // both use production Workspace capability verification and scoped methods.
    runtime_http_router_with_workspace_auth(runtime, None, workspace_test_auth(vec![trust]))
}

async fn cancel_http_request(
    app: Router,
    identity: &RuntimeIdentityMaterial,
    trust: &WorkspaceIssuerTrustRecord,
    worker_id: WorkerId,
    suffix: &str,
    request: &WorkerCancelRequest,
) -> Response {
    let path = format!("/v1/workers/{worker_id}/cancel/{suffix}");
    let body = serde_json::to_vec(request).unwrap();
    // Exact operation replay uses a fresh one-use capability, not a replayed JTI.
    let claims = signed_claims(trust, "POST", &path, &body);
    signed_request(app, identity, &claims, body, &trust.workspace_id).await
}

async fn cancel_response(
    app: Router,
    identity: &RuntimeIdentityMaterial,
    trust: &WorkspaceIssuerTrustRecord,
    worker_id: WorkerId,
    suffix: &str,
    request: &WorkerCancelRequest,
) -> WorkerCancelResult {
    let response = cancel_http_request(app, identity, trust, worker_id, suffix, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), RESPONSE_LIMIT)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn cancel_routes_distinguish_mutation_from_post_lookup_permissions() {
    for (suffix, permission) in [("operations", "workers:stop"), ("outcome", "workers:read")] {
        let path = format!("/v1/workers/worker-1/cancel/{suffix}");
        assert_eq!(
            required_runtime_permission(&Method::POST, &path),
            Some(permission)
        );
        assert_eq!(
            workspace_runtime_operation(&Method::POST, &path),
            permission
        );
        assert_eq!(
            worker_id_from_runtime_path(&path).as_deref(),
            Some("worker-1")
        );
    }
}

#[tokio::test]
async fn cancel_conflicts_use_safe_typed_control_causes() {
    let worker_id = WorkerId::now_v7();
    for (error, expected_cause) in [
        (
            RuntimeError::CancelObservationStale { worker_id },
            Cause::CancelObservationStale,
        ),
        (
            RuntimeError::CancelRequestConflict { worker_id },
            Cause::CancelRequestConflict,
        ),
        (
            RuntimeError::CancelResultCapacity { worker_id },
            Cause::CancelResultCapacity,
        ),
    ] {
        assert_eq!(error.control_cause(), expected_cause);
        assert_eq!(status_for_runtime_error(&error), StatusCode::CONFLICT);
        assert_eq!(code_for_runtime_error(&error), expected_cause.reason());
        let response = RuntimeHttpRestError::runtime_control(error).into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(read_control_cause(response).await, expected_cause);
    }
}

#[tokio::test]
async fn cancel_signed_routes_reject_wrong_permissions_worker_body_and_workspace() {
    let backend = Arc::new(CancelBackend::new(accepted()));
    let runtime =
        Runtime::with_execution_backend(RuntimeOptions::default(), backend.clone()).unwrap();
    let worker = create_cancel_worker(&runtime);
    let second_worker = create_cancel_worker(&runtime);
    let worker_id = worker.worker_ref.worker_id;
    let request = cancel_request(&worker);
    let identity = RuntimeIdentityMaterial::generate("workspace-key").unwrap();
    let trust = workspace_trust(&identity);
    let mut other_trust = trust.clone();
    other_trust.workspace_id = "workspace-b".into();
    let app = runtime_http_router_with_workspace_auth(
        runtime,
        None,
        workspace_test_auth(vec![trust.clone(), other_trust.clone()]),
    );
    for (suffix, permission, wrong_permission) in [
        ("operations", "workers:stop", "workers:read"),
        ("outcome", "workers:read", "workers:stop"),
    ] {
        let path = format!("/v1/workers/{worker_id}/cancel/{suffix}");
        let body = serde_json::to_vec(&request).unwrap();
        for case in [
            "wrong_permission",
            "fallback_permission",
            "wrong_worker",
            "changed_body",
            "other_workspace",
            "unsigned",
        ] {
            let mut claims = signed_claims(&trust, "POST", &path, &body);
            // Do not derive this expectation from the classifier being tested.
            claims.operation = permission.into();
            let mut sent_body = body.clone();
            match case {
                "wrong_permission" => claims.operation = wrong_permission.into(),
                "fallback_permission" => claims.operation = "runtime:read".into(),
                "wrong_worker" => claims.worker_id = Some(WorkerId::now_v7().to_string()),
                "changed_body" => {
                    let mut changed = request.clone();
                    changed.reason = None;
                    sent_body = serde_json::to_vec(&changed).unwrap();
                }
                "other_workspace" => {
                    claims = signed_claims(&other_trust, "POST", &path, &body);
                    claims.operation = permission.into();
                }
                _ => {}
            }
            let response = if case == "unsigned" {
                app.clone()
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri(&path)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(sent_body))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            } else {
                signed_request(
                    app.clone(),
                    &identity,
                    &claims,
                    sent_body,
                    if case == "other_workspace" {
                        "workspace-b"
                    } else {
                        "workspace-a"
                    },
                )
                .await
            };
            assert_eq!(
                response.status(),
                if case == "other_workspace" {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::UNAUTHORIZED
                },
                "{suffix}: {case}"
            );
            let bytes = to_bytes(response.into_body(), RESPONSE_LIMIT)
                .await
                .unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("retained-cancel-http"));
            assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        }
    }
    // Read-only POST can positively look up an absent result without admission.
    let missing = cancel_response(
        app.clone(),
        &identity,
        &trust,
        worker_id,
        "outcome",
        &request,
    )
    .await;
    assert_eq!(missing.outcome, O::NotFound);
    assert!(!missing.replayed);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

    let mut stale = request.clone();
    stale.expected_observation_token = "stale-observation".into();
    let response = cancel_http_request(
        app.clone(),
        &identity,
        &trust,
        worker_id,
        "operations",
        &stale,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        read_control_cause(response).await,
        Cause::CancelObservationStale
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

    let first = cancel_response(
        app.clone(),
        &identity,
        &trust,
        worker_id,
        "operations",
        &request,
    )
    .await;
    assert_eq!(
        first.outcome,
        O::Accepted {
            command: Some(acknowledged(D::Accepted))
        }
    );
    assert!(!first.replayed);
    let query = cancel_response(
        app.clone(),
        &identity,
        &trust,
        worker_id,
        "outcome",
        &request,
    )
    .await;
    assert!(query.replayed);
    assert_eq!(query.outcome, first.outcome);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);

    let mut changed = request.clone();
    changed.reason = None;
    for suffix in ["operations", "outcome"] {
        let response =
            cancel_http_request(app.clone(), &identity, &trust, worker_id, suffix, &changed).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            read_control_cause(response).await,
            Cause::CancelRequestConflict
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    }
    // A valid read capability for another Worker cannot see the retained result.
    let other_worker = cancel_response(
        app.clone(),
        &identity,
        &trust,
        second_worker.worker_ref.worker_id,
        "outcome",
        &request,
    )
    .await;
    assert_eq!(other_worker.outcome, O::NotFound);
    assert!(!other_worker.replayed);
    let other_workspace =
        cancel_http_request(app, &identity, &other_trust, worker_id, "outcome", &request).await;
    assert_eq!(other_workspace.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        read_control_cause(other_workspace).await,
        Cause::WorkerMissing
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "fs-store")]
#[tokio::test]
async fn cancel_http_results_survive_reopen_without_redispatch_or_late_evidence_upgrade() {
    let mut rejected = WorkerExecutionResult::rejected(
        WorkerExecutionOperation::Cancel,
        "private-provider-diagnostic",
    );
    rejected.command = Some(acknowledged(D::InvalidState));
    let timeout_command = R::Unconfirmed {
        command: K::Cancel,
        command_id: Some(72),
        delivery: protocol::WorkerCommandDelivery::Enqueued,
        reason: protocol::WorkerCommandObservationFailure::TimedOut,
    };
    let mut timeout = WorkerExecutionResult::errored(
        WorkerExecutionOperation::Cancel,
        "private-provider-diagnostic",
    );
    timeout.command = Some(timeout_command.clone());
    let unavailable = WorkerExecutionResult::rejected(
        WorkerExecutionOperation::Cancel,
        "private-provider-diagnostic",
    )
    .with_control_cause(Cause::ExecutionUnavailable);
    for (configured, expected) in [
        (
            accepted(),
            O::Accepted {
                command: Some(acknowledged(D::Accepted)),
            },
        ),
        (
            rejected,
            O::Rejected {
                cause: Cause::CommandInvalidState,
                stage: S::ControllerAdmission,
                command: Some(acknowledged(D::InvalidState)),
            },
        ),
        (
            timeout,
            O::Unconfirmed {
                cause: Cause::CommandAcknowledgementTimedOut,
                stage: S::CommandObservation,
                command: Some(timeout_command),
            },
        ),
        (
            unavailable,
            O::Rejected {
                cause: Cause::ExecutionUnavailable,
                stage: S::ExecutionLookup,
                command: None,
            },
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let options =
            crate::FsRuntimeStoreOptions::new(temp.path()).with_runtime_id("runtime-test");
        let backend = Arc::new(CancelBackend::new(configured));
        let runtime =
            Runtime::with_fs_store_and_execution_backend(options.clone(), backend.clone()).unwrap();
        let worker = create_cancel_worker(&runtime);
        let worker_id = worker.worker_ref.worker_id;
        let request = cancel_request(&worker);
        let identity = RuntimeIdentityMaterial::generate("workspace-key").unwrap();
        let trust = workspace_trust(&identity);
        let app = cancel_router(runtime.clone(), trust.clone());
        let first = cancel_response(
            app.clone(),
            &identity,
            &trust,
            worker_id,
            "operations",
            &request,
        )
        .await;
        assert_eq!(first.request_id, request.request_id);
        assert!(!first.replayed);
        assert_eq!(first.outcome, expected);
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);

        let saved_bytes = std::fs::read(
            temp.path()
                .join("workers")
                .join(worker_id.to_string())
                .join("worker.json"),
        )
        .unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&saved_bytes).unwrap();
        let retained = &saved["cancel_results"][&request.request_id];
        assert_eq!(retained["request"], serde_json::to_value(&request).unwrap());
        assert_eq!(
            retained["outcome"],
            serde_json::to_value(&expected).unwrap()
        );
        assert!(!String::from_utf8_lossy(&saved_bytes).contains("private-provider-diagnostic"));

        // Model later backend evidence becoming available after a timeout. This
        // is not a real Controller late-ack delivery: neither replay nor query
        // is allowed to invoke the backend again or upgrade the retained result.
        *backend.result.lock().unwrap() = accepted();
        for suffix in ["outcome", "operations"] {
            let replay =
                cancel_response(app.clone(), &identity, &trust, worker_id, suffix, &request).await;
            assert!(replay.replayed);
            assert_eq!(replay.request_id, request.request_id);
            assert_eq!(replay.outcome, expected);
            assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        }
        drop(app);
        drop(runtime);

        let reopened_backend = Arc::new(CancelBackend::new(accepted()));
        let reopened =
            Runtime::with_fs_store_and_execution_backend(options, reopened_backend.clone())
                .unwrap();
        let app = cancel_router(reopened, trust.clone());
        for suffix in ["outcome", "operations"] {
            let replay =
                cancel_response(app.clone(), &identity, &trust, worker_id, suffix, &request).await;
            assert!(replay.replayed);
            assert_eq!(replay.request_id, request.request_id);
            assert_eq!(replay.outcome, expected);
            assert_eq!(reopened_backend.calls.load(Ordering::SeqCst), 0);
        }
    }
}
