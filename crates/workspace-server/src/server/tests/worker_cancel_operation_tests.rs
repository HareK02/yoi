//! Cancellation integration tests: production ServerApi/gateway -> current SQLite
//! authority -> RuntimeRegistry. Only Runtime cancellation receipts are substituted;
//! Controller execution/termination is not asserted. Ordinary Server lib suite:
//! `cargo test -p yoi-workspace-server --lib worker_cancel_operation_tests`.
use super::*;
use crate::hosts::WorkspaceWorkerRuntime;
use protocol::control_failure::RuntimeControlCause as Cause;
use runtime_api::{WorkerCancelOutcome as Outcome, WorkerCancelStage as Stage};
use server_api::{ServerApi, WorkerCancelRequest, WorkerCancelResult};

#[derive(Clone, Debug)]
struct CancelCall {
    lookup_only: bool,
    worker_id: String,
    request: WorkerCancelRequest,
}

struct CancelState {
    calls: Vec<CancelCall>,
    receipts: HashMap<String, Outcome>,
    admissions: usize,
    outcome: Outcome,
    response_id_override: Option<String>,
}

impl Default for CancelState {
    fn default() -> Self {
        Self {
            calls: Vec::new(),
            receipts: HashMap::new(),
            admissions: 0,
            response_id_override: None,
            outcome: Outcome::Accepted {
                command: Some(protocol::WorkerCommandResult::Acknowledged {
                    acknowledgement: protocol::WorkerCommandAcknowledgement {
                        command_id: 1,
                        command: protocol::WorkerCommandKind::Cancel,
                        disposition: protocol::WorkerCommandDisposition::Accepted,
                        state: protocol::WorkerStateSnapshot::initial(),
                    },
                }),
            },
        }
    }
}

#[derive(Clone, Default)]
struct CancelRuntime {
    source: WorkdirlessFixtureRuntime,
    state: Arc<Mutex<CancelState>>,
}

impl CancelRuntime {
    fn result(
        &self,
        worker_id: &str,
        request: WorkerCancelRequest,
        lookup_only: bool,
    ) -> WorkerCancelResult {
        let mut state = self.state.lock().unwrap();
        state.calls.push(CancelCall {
            lookup_only,
            worker_id: worker_id.into(),
            request: request.clone(),
        });
        // Deliberately key only by the Runtime-facing ID: caller/target isolation
        // must be supplied by the production Backend, not hidden in this fake.
        let (replayed, outcome) = if let Some(outcome) = state.receipts.get(&request.request_id) {
            (true, outcome.clone())
        } else if lookup_only {
            (false, Outcome::NotFound)
        } else {
            let outcome = state.outcome.clone();
            state
                .receipts
                .insert(request.request_id.clone(), outcome.clone());
            state.admissions += 1;
            (false, outcome)
        };
        WorkerCancelResult {
            request_id: state
                .response_id_override
                .clone()
                .unwrap_or(request.request_id),
            replayed,
            outcome,
            recording_failure: None,
        }
    }
}

impl WorkspaceWorkerRuntime for CancelRuntime {
    fn runtime_id(&self) -> &str {
        self.source.runtime_id()
    }
    fn runtime_summary(&self, limit: usize) -> crate::hosts::InternalRuntimeSummary {
        self.source.runtime_summary(limit)
    }
    fn list_hosts(&self, limit: usize) -> crate::hosts::RuntimeList<InternalHostSummary> {
        self.source.list_hosts(limit)
    }
    fn list_workers(&self, limit: usize) -> crate::hosts::RuntimeList<InternalWorkerSummary> {
        self.source.list_workers(limit)
    }
    fn worker(&self, worker_id: &str) -> crate::hosts::WorkerLookupResult {
        self.source.worker(worker_id)
    }
    fn cancel_worker_operation(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerCancelRequest,
    ) -> std::result::Result<runtime_api::WorkerCancelResult, RuntimeDiagnostic> {
        Ok(self.result(worker_id, request, false))
    }
    fn worker_cancel_outcome(
        &self,
        worker_id: &str,
        request: runtime_api::WorkerCancelRequest,
    ) -> std::result::Result<runtime_api::WorkerCancelResult, RuntimeDiagnostic> {
        Ok(self.result(worker_id, request, true))
    }
}

struct CancelFixture {
    api: WorkspaceApi,
    runtime: CancelRuntime,
    identity: RuntimeIdentityMaterial,
    callers: Vec<RuntimeWorkerRef>,
    targets: Vec<RuntimeWorkerRef>,
    _dir: tempfile::TempDir,
}

impl CancelFixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut api = test_api(dir.path()).await;
        register_test_runtime(&api, WorkdirlessFixtureRuntime::RUNTIME_ID).await;
        let runtime = CancelRuntime::default();
        api.runtime.register_or_replace(runtime.source.clone());
        let mut callers = Vec::new();
        for name in ["cancel-caller-a", "cancel-caller-b"] {
            let Json(created) = create_workspace_worker_as_owner(
                State(api.clone()),
                HeaderMap::new(),
                Json(CreateWorkspaceWorkerRequest {
                    runtime_id: runtime.runtime_id().into(),
                    display_name: name.into(),
                    singleton_key: None,
                    profile: Some("builtin:companion".into()),
                    initial_submit: vec![],
                    workdir_attachments: vec![],
                    feature_connections: Default::default(),
                    control_operation_id: Some(Uuid::now_v7().to_string()),
                    authorization: test_worker_operation_authorization(&[(
                        "worker",
                        &["worker.cancel", "worker.observe"],
                    )]),
                }),
            )
            .await
            .unwrap();
            callers.push(RuntimeWorkerRef::new(created.runtime_id, created.worker_id));
        }
        let targets = ["cancel-target-a", "cancel-target-b"]
            .into_iter()
            .map(|id| {
                seed_worker_source_member(&api, runtime.runtime_id(), id);
                RuntimeWorkerRef::new(runtime.runtime_id(), id)
            })
            .collect();
        let identity = RuntimeIdentityMaterial::generate(runtime.runtime_id()).unwrap();
        configure_runtime_request_auth(&mut api, &identity, runtime.runtime_id());
        api.runtime.register_or_replace(runtime.clone());
        Self {
            api,
            runtime,
            identity,
            callers,
            targets,
            _dir: dir,
        }
    }

    fn grant(&self, caller: usize, target: usize, permissions: &[&str]) -> String {
        let grant_id = Uuid::now_v7().to_string();
        self.api
            .store
            .create_worker_control_grant(&WorkerControlGrantRecord {
                workspace_id: TEST_WORKSPACE_ID.into(),
                grant_id: grant_id.clone(),
                controller: self.callers[caller].clone(),
                subject: self.targets[target].clone(),
                relation: "peer".into(),
                origin: "cancel-operation-test".into(),
                permissions: permissions.iter().map(|value| (*value).into()).collect(),
                operation_id: grant_id.clone(),
                created_at: now_registry_timestamp(),
                revoked_at: None,
            })
            .unwrap();
        grant_id
    }

    fn service(&self) -> ServerApiContractService {
        ServerApiContractService::Workspace(self.api.clone())
    }

    fn context(&self, caller: usize) -> server_api::ServerRequestContext {
        server_api::ServerRequestContext {
            actor: None,
            worker_source: None,
            runtime_source: Some(server_api::ServerRuntimeSource {
                runtime_id: self.callers[caller].runtime_id.clone(),
                authentication_binding_id: "binding-test".into(),
                worker_id: Some(self.callers[caller].worker_id.clone()),
            }),
            origin: None,
            transport_headers: Vec::new(),
        }
    }

    async fn cancel(
        &self,
        caller: usize,
        target: usize,
        request: WorkerCancelRequest,
    ) -> WorkerCancelResult {
        let target = &self.targets[target];
        self.service()
            .runtime_worker_cancel(
                self.context(caller),
                TEST_WORKSPACE_ID.into(),
                target.runtime_id.clone(),
                target.worker_id.clone(),
                request,
            )
            .await
            .unwrap()
    }

    async fn query(
        &self,
        caller: usize,
        target: usize,
        request: WorkerCancelRequest,
    ) -> WorkerCancelResult {
        let target = &self.targets[target];
        self.service()
            .runtime_worker_cancel_outcome(
                self.context(caller),
                TEST_WORKSPACE_ID.into(),
                target.runtime_id.clone(),
                target.worker_id.clone(),
                request,
            )
            .await
            .unwrap()
    }

    async fn signed_post(
        &self,
        caller: usize,
        path: &str,
        request: &WorkerCancelRequest,
    ) -> (StatusCode, Value) {
        let request = runtime_source_request(
            &self.identity,
            Some(&self.callers[caller].worker_id),
            "POST",
            path,
            serde_json::to_vec(request).unwrap(),
        );
        self.http(request).await
    }

    async fn http(&self, request: Request<Body>) -> (StatusCode, Value) {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let response = build_router(self.api.clone())
                .oneshot(request)
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        })
        .await
        .expect("cancel gateway did not complete")
    }
}

fn cancel_request(id: &str) -> WorkerCancelRequest {
    WorkerCancelRequest {
        request_id: id.into(),
        expected_observation_token: "observed-cancel-generation".into(),
        reason: Some("cancel operation fixture".into()),
    }
}

#[tokio::test]
async fn cancel_alias_and_outcome_share_private_identity_and_restore_public_id_without_query_effects()
 {
    let f = CancelFixture::new().await;
    f.grant(0, 0, &["cancel", "observe"]);
    let target = &f.targets[0];
    let request = cancel_request("public-cancel-roundtrip");
    let first = f.cancel(0, 0, request.clone()).await;
    assert_eq!(first.request_id, request.request_id);
    assert!(!first.replayed);
    assert!(matches!(first.outcome, Outcome::Accepted { .. }));
    let replay = f
        .service()
        .runtime_worker_cancel_alias(
            f.context(0),
            target.runtime_id.clone(),
            target.worker_id.clone(),
            request.clone(),
        )
        .await
        .unwrap();
    assert_eq!(replay.request_id, request.request_id);
    assert!(replay.replayed);
    assert_eq!(replay.outcome, first.outcome);

    let before = f
        .api
        .store
        .get_worker_registry(TEST_WORKSPACE_ID, target)
        .unwrap();
    let workers = f.runtime.source.workers.lock().unwrap().clone();
    let receipts = f.runtime.state.lock().unwrap().receipts.clone();
    let found = f.query(0, 0, request.clone()).await;
    assert_eq!(found, replay);
    let missing_request = cancel_request("never-submitted");
    let missing = f.query(0, 0, missing_request.clone()).await;
    assert_eq!(missing.request_id, missing_request.request_id);
    assert!(!missing.replayed);
    assert_eq!(missing.outcome, Outcome::NotFound);
    assert_eq!(
        f.api
            .store
            .get_worker_registry(TEST_WORKSPACE_ID, target)
            .unwrap(),
        before
    );
    assert_eq!(*f.runtime.source.workers.lock().unwrap(), workers);
    let state = f.runtime.state.lock().unwrap();
    assert_eq!(state.receipts, receipts);
    assert_eq!(state.admissions, 1);
    assert_eq!(
        state
            .calls
            .iter()
            .map(|call| call.lookup_only)
            .collect::<Vec<_>>(),
        [false, false, true, true]
    );
    let private = &state.calls[0].request.request_id;
    assert_ne!(private, &request.request_id);
    for call in &state.calls[..3] {
        assert_eq!(&call.request.request_id, private);
        assert_eq!(
            call.request.expected_observation_token,
            request.expected_observation_token
        );
        assert_eq!(call.request.reason, request.reason);
        assert_eq!(call.worker_id, target.worker_id);
    }
}

#[tokio::test]
async fn cancel_receipts_are_isolated_between_authorized_callers_and_targets() {
    let f = CancelFixture::new().await;
    for (caller, target) in [(0, 0), (1, 0), (0, 1)] {
        f.grant(caller, target, &["cancel", "observe"]);
    }
    let request = cancel_request("same-public-request");
    f.cancel(0, 0, request.clone()).await;
    for (caller, target) in [(1, 0), (0, 1)] {
        let hidden = f.query(caller, target, request.clone()).await;
        assert_eq!(hidden.request_id, request.request_id);
        assert_eq!(hidden.outcome, Outcome::NotFound);
        assert!(!hidden.replayed);
        let independent = f.cancel(caller, target, request.clone()).await;
        assert!(
            !independent.replayed,
            "another caller/target must not consume the first receipt"
        );
        assert_eq!(independent.request_id, request.request_id);
    }
    assert!(f.query(0, 0, request).await.replayed);
    let state = f.runtime.state.lock().unwrap();
    assert_eq!(state.admissions, 3);
    let ids = state
        .receipts
        .keys()
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), 3);
    assert!(state.calls[1].lookup_only);
    assert_eq!(
        state.calls[1].request.request_id,
        state.calls[2].request.request_id
    );
    assert_ne!(
        state.calls[0].request.request_id,
        state.calls[1].request.request_id
    );
    assert_ne!(
        state.calls[0].request.request_id,
        state.calls[3].request.request_id
    );
}

#[tokio::test]
async fn cancel_and_outcome_require_their_own_current_permissions() {
    let f = CancelFixture::new().await;
    f.grant(0, 0, &["observe"]);
    f.grant(0, 1, &["cancel"]);
    let target = &f.targets[0];
    assert!(
        f.service()
            .runtime_worker_cancel(
                f.context(0),
                TEST_WORKSPACE_ID.into(),
                target.runtime_id.clone(),
                target.worker_id.clone(),
                cancel_request("observe-is-not-cancel"),
            )
            .await
            .is_err()
    );
    assert!(f.runtime.state.lock().unwrap().calls.is_empty());
    assert_eq!(
        f.query(0, 0, cancel_request("read-only-query"))
            .await
            .outcome,
        Outcome::NotFound
    );
    f.cancel(0, 1, cancel_request("cancel-is-not-observe"))
        .await;
    let before = f.runtime.state.lock().unwrap().calls.len();
    let target = &f.targets[1];
    assert!(
        f.service()
            .runtime_worker_cancel_outcome(
                f.context(0),
                TEST_WORKSPACE_ID.into(),
                target.runtime_id.clone(),
                target.worker_id.clone(),
                cancel_request("cancel-is-not-observe"),
            )
            .await
            .is_err()
    );
    assert_eq!(f.runtime.state.lock().unwrap().calls.len(), before);
}

#[tokio::test]
async fn revoked_cancel_grant_blocks_alias_scoped_query_and_retained_handle_before_runtime_dispatch()
 {
    let f = CancelFixture::new().await;
    let grant = f.grant(0, 0, &["cancel", "observe"]);
    let target = &f.targets[0];
    let handle = WorkspaceWorker::resolve(&f.api, &target.runtime_id, &target.worker_id).unwrap();
    let context = WorkerOperationContext::WorkerControl {
        controller: f.callers[0].clone(),
    };
    let request = cancel_request("revoked-receipt");
    f.cancel(0, 0, request.clone()).await;
    assert!(f.query(0, 0, request.clone()).await.replayed);
    f.api
        .store
        .revoke_worker_control_grant(TEST_WORKSPACE_ID, &grant, &now_registry_timestamp())
        .unwrap();
    let before = f.runtime.state.lock().unwrap().calls.len();
    assert!(
        f.service()
            .runtime_worker_cancel_alias(
                f.context(0),
                target.runtime_id.clone(),
                target.worker_id.clone(),
                request.clone(),
            )
            .await
            .is_err()
    );
    assert!(
        f.service()
            .runtime_worker_cancel(
                f.context(0),
                TEST_WORKSPACE_ID.into(),
                target.runtime_id.clone(),
                target.worker_id.clone(),
                request.clone(),
            )
            .await
            .is_err()
    );
    assert!(
        f.service()
            .runtime_worker_cancel_outcome(
                f.context(0),
                TEST_WORKSPACE_ID.into(),
                target.runtime_id.clone(),
                target.worker_id.clone(),
                request.clone(),
            )
            .await
            .is_err()
    );
    for lookup_only in [false, true] {
        assert!(
            handle
                .cancel_operation(&context, request.clone(), lookup_only)
                .await
                .is_err()
        );
    }
    assert_eq!(f.runtime.state.lock().unwrap().calls.len(), before);
    assert_eq!(f.runtime.state.lock().unwrap().admissions, 1);
}

#[tokio::test]
async fn cancel_and_outcome_reject_foreign_workspace_scope_before_runtime_dispatch() {
    let f = CancelFixture::new().await;
    f.grant(0, 0, &["cancel", "observe"]);
    let mut other = f
        .api
        .store
        .get_workspace(TEST_WORKSPACE_ID)
        .await
        .unwrap()
        .unwrap();
    other.workspace_id = "other-workspace".into();
    f.api.store.upsert_workspace(&other).await.unwrap();
    let target = &f.targets[0];
    let request = cancel_request("foreign-workspace");
    assert!(
        f.service()
            .runtime_worker_cancel(
                f.context(0),
                other.workspace_id.clone(),
                target.runtime_id.clone(),
                target.worker_id.clone(),
                request.clone(),
            )
            .await
            .is_err()
    );
    assert!(
        f.service()
            .runtime_worker_cancel_outcome(
                f.context(0),
                other.workspace_id,
                target.runtime_id.clone(),
                target.worker_id.clone(),
                request.clone(),
            )
            .await
            .is_err()
    );
    let path = format!(
        "/api/w/other-workspace/worker-control/workers/{}/{}/cancel",
        target.runtime_id, target.worker_id
    );
    let (status, body) = f.signed_post(0, &path, &request).await;
    assert!(status.is_client_error(), "{status}: {body}");
    assert!(f.runtime.state.lock().unwrap().calls.is_empty());
}

#[tokio::test]
async fn signed_cancel_gateway_rechecks_grants_and_does_not_trust_identity_headers() {
    let f = CancelFixture::new().await;
    let grant = f.grant(0, 0, &["cancel", "observe"]);
    let target = &f.targets[0];
    let path = format!(
        "/api/w/{TEST_WORKSPACE_ID}/worker-control/workers/{}/{}/cancel",
        target.runtime_id, target.worker_id
    );
    let request = cancel_request("signed-gateway");
    let forged = Request::builder()
        .method("POST")
        .uri(&path)
        .header(CONTENT_TYPE, "application/json")
        .header("x-yoi-runtime-id", &f.callers[0].runtime_id)
        .header("x-yoi-worker-id", &f.callers[0].worker_id)
        .body(Body::from(serde_json::to_vec(&request).unwrap()))
        .unwrap();
    let (status, body) = f.http(forged).await;
    assert!(
        matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN),
        "{status}: {body}"
    );
    assert!(f.runtime.state.lock().unwrap().calls.is_empty());
    let (status, body) = f.signed_post(0, &path, &request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let accepted: WorkerCancelResult = serde_json::from_value(body).unwrap();
    assert_eq!(accepted.request_id, request.request_id);
    assert!(!accepted.replayed);
    assert!(matches!(accepted.outcome, Outcome::Accepted { .. }));
    // The generic query shares the signed worker-control caller's receipt.
    assert_eq!(
        f.query(0, 0, request.clone()).await.outcome,
        accepted.outcome
    );
    f.api
        .store
        .revoke_worker_control_grant(TEST_WORKSPACE_ID, &grant, &now_registry_timestamp())
        .unwrap();
    let before = f.runtime.state.lock().unwrap().calls.len();
    let (status, body) = f.signed_post(0, &path, &request).await;
    assert!(
        matches!(status, StatusCode::NOT_FOUND | StatusCode::FORBIDDEN),
        "{status}: {body}"
    );
    assert_eq!(f.runtime.state.lock().unwrap().calls.len(), before);
}

#[tokio::test]
async fn cancel_reply_cannot_be_reattributed_to_an_unrelated_request() {
    let f = CancelFixture::new().await;
    f.grant(0, 0, &["cancel", "observe"]);
    f.runtime.state.lock().unwrap().response_id_override = Some("unrelated-operation".into());
    let target = &f.targets[0];
    let error = f
        .service()
        .runtime_worker_cancel(
            f.context(0),
            TEST_WORKSPACE_ID.into(),
            target.runtime_id.clone(),
            target.worker_id.clone(),
            cancel_request("caller-request"),
        )
        .await
        .unwrap_err();
    assert_eq!(error.control_cause(), Some(Cause::InvalidResponse));
    assert_eq!(f.runtime.state.lock().unwrap().admissions, 1);
    assert_eq!(f.runtime.state.lock().unwrap().calls.len(), 1);
}

#[tokio::test]
async fn cancel_rejects_incoherent_typed_runtime_results_without_retrying() {
    let f = CancelFixture::new().await;
    f.grant(0, 0, &["cancel", "observe"]);
    let target = &f.targets[0];
    for (index, outcome) in [
        Outcome::NotFound,
        Outcome::Accepted { command: None },
        Outcome::Rejected {
            cause: Cause::ResultUnavailable,
            stage: Stage::Admission,
            command: None,
        },
    ]
    .into_iter()
    .enumerate()
    {
        f.runtime.state.lock().unwrap().outcome = outcome;
        let error = f
            .service()
            .runtime_worker_cancel(
                f.context(0),
                TEST_WORKSPACE_ID.into(),
                target.runtime_id.clone(),
                target.worker_id.clone(),
                cancel_request(&format!("malformed-{index}")),
            )
            .await
            .unwrap_err();
        assert_eq!(error.control_cause(), Some(Cause::InvalidResponse));
        assert_eq!(f.runtime.state.lock().unwrap().admissions, index + 1);
        assert_eq!(f.runtime.state.lock().unwrap().calls.len(), index + 1);
    }
}

#[tokio::test]
async fn cancel_gateway_preserves_rejection_command_evidence_and_unconfirmed_outcomes() {
    let f = CancelFixture::new().await;
    f.grant(0, 0, &["cancel", "observe"]);
    let rejected = protocol::WorkerCommandResult::Acknowledged {
        acknowledgement: protocol::WorkerCommandAcknowledgement {
            command_id: 73,
            command: protocol::WorkerCommandKind::Cancel,
            disposition: protocol::WorkerCommandDisposition::InvalidState,
            state: protocol::WorkerStateSnapshot::initial(),
        },
    };
    let unconfirmed = protocol::WorkerCommandResult::Unconfirmed {
        command: protocol::WorkerCommandKind::Cancel,
        command_id: Some(74),
        delivery: protocol::WorkerCommandDelivery::Enqueued,
        reason: protocol::WorkerCommandObservationFailure::TimedOut,
    };
    let accepted = protocol::WorkerCommandResult::Acknowledged {
        acknowledgement: protocol::WorkerCommandAcknowledgement {
            command_id: 75,
            command: protocol::WorkerCommandKind::Cancel,
            disposition: protocol::WorkerCommandDisposition::Accepted,
            state: protocol::WorkerStateSnapshot::initial(),
        },
    };
    let cases = [
        Outcome::AlreadyStopped,
        Outcome::Accepted {
            command: Some(accepted),
        },
        Outcome::Rejected {
            cause: Cause::ExecutionUnavailable,
            stage: Stage::ExecutionLookup,
            command: None,
        },
        Outcome::Rejected {
            cause: Cause::CommandInvalidState,
            stage: Stage::ControllerAdmission,
            command: Some(rejected),
        },
        Outcome::Unconfirmed {
            cause: Cause::TransportFailed,
            stage: Stage::CommandObservation,
            command: None,
        },
        Outcome::Unconfirmed {
            cause: Cause::CommandAcknowledgementTimedOut,
            stage: Stage::CommandObservation,
            command: Some(unconfirmed),
        },
    ];
    let target = &f.targets[0];
    let path = format!(
        "/api/w/{TEST_WORKSPACE_ID}/runtimes/{}/workers/{}/cancel",
        target.runtime_id, target.worker_id
    );
    let query_path = format!("{path}/outcome");
    for (index, outcome) in cases.into_iter().enumerate() {
        f.runtime.state.lock().unwrap().outcome = outcome.clone();
        let request = cancel_request(&format!("evidence-{index}"));
        let (status, body) = f.signed_post(0, &path, &request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let result: WorkerCancelResult = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(result.request_id, request.request_id);
        assert!(!result.replayed);
        assert_eq!(result.outcome, outcome);
        let expected_state = match &outcome {
            Outcome::AlreadyStopped => "already_stopped",
            Outcome::Accepted { .. } => "accepted",
            Outcome::Rejected { .. } => "rejected",
            Outcome::Unconfirmed { .. } => "unconfirmed",
            Outcome::NotFound => unreachable!("the table contains only observed results"),
        };
        assert_eq!(body["outcome"]["state"], expected_state);
        let admissions = f.runtime.state.lock().unwrap().admissions;
        let (status, body) = f.signed_post(0, &query_path, &request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let queried: WorkerCancelResult = serde_json::from_value(body).unwrap();
        assert_eq!(queried.request_id, request.request_id);
        assert!(queried.replayed);
        assert_eq!(queried.outcome, outcome);
        assert_eq!(f.runtime.state.lock().unwrap().admissions, admissions);
    }
}
