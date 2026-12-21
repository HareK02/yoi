//! Signed public caller -> WorkspaceApi -> canonical SQLite journal/link commit
//! -> production managed-Workdir Host -> typed Runtime boundary -> public result.
//!
//! Declare this module inside server::tests (the shared API/auth fixture owner).
//! Only execution-owner responses are substituted. In particular these tests do
//! not install ManagedWorkdirChangeHost or fabricate a successful service result.
//! Initial read-only connections are fixture input, not the result under test.
use super::*;
use crate::hosts::{self as host, WorkspaceWorkerRuntime};
use protocol::control_failure::RuntimeControlCause as Cause;
use runtime_api::{
    WorkerWorkdirAttachmentsOperationObservation, WorkerWorkdirAttachmentsOperationOutcome,
    WorkerWorkdirAttachmentsOperationReceipt, WorkerWorkdirAttachmentsOperationRequest,
};
use server_api::worker_workdirs::{
    ChangeCause, ChangeObservation, ChangeStage, ManagedWorkerWorkdirConnection as Connection,
    ManagedWorkerWorkdirDesired as Desired, ManagedWorkerWorkdirInspectRequest as Inspect,
    ManagedWorkerWorkdirInspection as Inspection, ManagedWorkerWorkdirMutationRequest as Mutation,
    ManagedWorkerWorkdirOperation as Operation,
    ManagedWorkerWorkdirOperationState as OperationState, ManagedWorkerWorkdirTarget as Target,
    ParentFailure, RuntimeCheckpoint, WorkdirEvidenceRequest,
};
use std::sync::Mutex;
use std::time::Duration;
use workdir::WorkdirSessionCapabilities as Caps;

const LIMIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct RuntimeState {
    reservations: Vec<(String, runtime_api::WorkerWorkdirRouteReservationRequest)>,
    receipts: Vec<(String, WorkerWorkdirAttachmentsOperationReceipt)>,
    calls: Vec<&'static str>,
    lose_apply_ack: bool,
    lose_reserve_ack: bool,
    disconnect: bool,
    attachments_unavailable: bool,
    on_apply: Option<Box<dyn FnOnce() + Send>>,
    application_failure: Option<host::RuntimeOperationStatus>,
    fail_settlement: bool,
}

/// The ordinary deterministic Runtime supplies Worker creation/lookup/Restore;
/// this extension models exact attachment receipts and lost acknowledgements.
/// Assertions at this boundary catch legacy replace/apply shortcuts and changed
/// child identities. No assertion here manufactures a Backend journal/link write.
#[derive(Clone, Default)]
struct ConnectionRuntime {
    inner: WorkdirlessFixtureRuntime,
    state: Arc<Mutex<RuntimeState>>,
    sources: Arc<Mutex<HashMap<String, workdir::LocalWorkdirSession>>>,
    journal: Option<Arc<crate::SqliteWorkspaceStore>>,
}

impl ConnectionRuntime {
    fn parent_state(&self, request: &WorkerWorkdirAttachmentsOperationRequest) -> OperationState {
        let (saved, state) = self.journal.as_ref().expect("real Backend journal").with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT runtime_request_json, state_json FROM managed_worker_workdir_operations WHERE workspace_id=?1 AND json_extract(runtime_request_json, '$.request_id')=?2",
                rusqlite::params![TEST_WORKSPACE_ID, request.request_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?)
        }).unwrap();
        assert_eq!(
            serde_json::from_str::<WorkerWorkdirAttachmentsOperationRequest>(&saved).unwrap(),
            *request
        );
        serde_json::from_str(&state).unwrap()
    }
    fn response(
        &self,
        worker: &str,
        status: host::RuntimeOperationStatus,
    ) -> host::RuntimeOperationResponse {
        host::RuntimeOperationResponse {
            status,
            cause: None,
            worker: self
                .inner
                .worker(worker)
                .into_worker(self.runtime_id(), worker)
                .ok(),
            diagnostics: vec![],
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.state.lock().unwrap().calls.clone()
    }

    fn count(&self, name: &str) -> usize {
        self.calls().iter().filter(|call| **call == name).count()
    }

    fn generation(&self, worker: &str) -> String {
        format!(
            "generation:{}",
            self.state
                .lock()
                .unwrap()
                .receipts
                .iter()
                .filter(|(id, _)| id == worker)
                .count()
        )
    }
}

impl WorkspaceWorkerRuntime for ConnectionRuntime {
    fn runtime_id(&self) -> &str {
        self.inner.runtime_id()
    }
    fn runtime_summary(&self, limit: usize) -> host::InternalRuntimeSummary {
        self.inner.runtime_summary(limit)
    }
    fn list_hosts(&self, limit: usize) -> host::RuntimeList<InternalHostSummary> {
        self.inner.list_hosts(limit)
    }
    fn list_workers(&self, limit: usize) -> host::RuntimeList<InternalWorkerSummary> {
        self.inner.list_workers(limit)
    }
    fn worker(&self, worker: &str) -> host::WorkerLookupResult {
        self.inner.worker(worker)
    }
    fn working_directory(&self, id: &str) -> host::RuntimeWorkingDirectoryResult {
        self.inner.working_directory(id)
    }
    fn spawn_worker(
        &self,
        binding: WorkerCreateBinding,
        request: WorkerSpawnRequest,
    ) -> WorkerSpawnResult {
        self.inner.spawn_worker(binding, request)
    }
    fn send_input(&self, worker: &str, request: WorkerInputRequest) -> host::WorkerInputResult {
        self.inner.send_input(worker, request)
    }
    fn authorize_working_directory_repository_access(
        &self,
        request: worker_runtime::catalog::WorkingDirectoryRepositoryAccessRequest,
    ) -> std::result::Result<(), Error> {
        self.inner
            .authorize_working_directory_repository_access(request)
    }
    fn open_prepared_workdir_session<'a>(
        &'a self,
        binding: workdir::http::PreparedWorkdirSessionBinding,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<WorkdirSessionHandle, workdir::WorkdirError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            // Controlled provider boundary for journal/fencing tests. The separate
            // logical_provider_factory_tests exercises the real Runtime factory.
            let source = self
                .sources
                .lock()
                .unwrap()
                .get(&binding.working_directory_id)
                .cloned()
                .ok_or_else(|| {
                    workdir::WorkdirError::Unavailable("fixture provider missing".into())
                })?;
            Ok(Arc::new(source.with_source_policy(&binding.source_policy)?)
                as WorkdirSessionHandle)
        })
    }

    fn replace_worker_workspace_api(
        &self,
        worker: &str,
        api: WorkspaceApiRef,
    ) -> host::WorkerWorkspaceApiResult {
        self.inner.replace_worker_workspace_api(worker, api)
    }
    fn coordinate_worker_restore(
        &self,
        worker: &str,
        request: runtime_api::WorkerRestoreCoordinationRequest,
    ) -> std::result::Result<
        (
            Option<InternalWorkerRestoreResult>,
            Option<runtime_api::WorkerRestorePreparation>,
        ),
        RuntimeDiagnostic,
    > {
        self.inner.coordinate_worker_restore(worker, request)
    }
    fn restore_worker(
        &self,
        worker: &str,
        request: runtime_api::WorkerRestoreRequest,
    ) -> InternalWorkerRestoreResult {
        self.inner.restore_worker(worker, request)
    }
    fn stop_worker(&self, worker: &str, request: WorkerLifecycleRequest) -> WorkerLifecycleResult {
        self.inner.stop_worker(worker, request)
    }
    fn replace_worker_workdir_attachments(
        &self,
        worker: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> host::RuntimeOperationResponse {
        self.state.lock().unwrap().calls.push("legacy_replace");
        self.inner
            .replace_worker_workdir_attachments(worker, attachments)
    }
    fn observe_worker_workdir_attachments(
        &self,
        worker: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> host::RuntimeAttachmentObservation {
        {
            let mut state = self.state.lock().unwrap();
            state.calls.push("observe_attachments");
            if state.attachments_unavailable {
                return host::RuntimeAttachmentObservation {
                    result: None,
                    current_generation: None,
                    cause: Some(Cause::TransportFailed),
                };
            }
        }
        let mut current = self.inner.logical_attachments(worker);
        let mut attachments = attachments;
        current.sort_by(|a, b| a.alias.cmp(&b.alias));
        attachments.sort_by(|a, b| a.alias.cmp(&b.alias));
        host::RuntimeAttachmentObservation {
            result: Some(if current == attachments {
                runtime_api::WorkerWorkdirAttachmentsMatch::Matching
            } else {
                runtime_api::WorkerWorkdirAttachmentsMatch::Different
            }),
            current_generation: Some(self.generation(worker)),
            cause: None,
        }
    }

    fn observe_worker_workdir_route(
        &self,
        worker: &str,
        request: runtime_api::WorkerWorkdirRouteObservationRequest,
    ) -> host::RuntimeWorkerRouteObservation {
        self.state.lock().unwrap().calls.push("observe_route");
        host::RuntimeWorkerRouteObservation {
            observation: Some(runtime_api::WorkerWorkdirRouteObservation {
                worker_ref: runtime_api::WorkerRef {
                    worker_id: worker.parse().unwrap(),
                },
                alias: request.alias,
                route_generation: Some(1),
                runtime_owner: "fixture-controller-owner".into(),
            }),
            cause: None,
        }
    }

    fn reserve_worker_workdir_change(
        &self,
        worker: &str,
        request: runtime_api::WorkerWorkdirRouteReservationRequest,
    ) -> host::RuntimeOperationResponse {
        assert!(
            matches!(
                self.parent_state(&request.request),
                OperationState::Unknown { .. }
            ),
            "durable dispatch intent must precede live Runtime admission"
        );
        assert_eq!(request.expected_runtime_owner, "fixture-controller-owner");
        assert_eq!(request.expected_route_generation, Some(1));
        assert_eq!(request.request.expected_generation, self.generation(worker));
        let mut state = self.state.lock().unwrap();
        state.calls.push("reserve");
        assert!(
            !state.reservations.iter().any(|(id, saved)| id == worker
                && saved.request.request_id == request.request.request_id),
            "exact replay must not reserve/dispatch again"
        );
        state.reservations.push((worker.into(), request));
        let lost = std::mem::take(&mut state.lose_reserve_ack);
        drop(state);
        self.response(
            worker,
            if lost {
                host::RuntimeOperationStatus::Unknown
            } else {
                host::RuntimeOperationStatus::Accepted
            },
        )
    }

    fn apply_worker_workdir_attachments_operation(
        &self,
        _: &str,
        _: WorkerWorkdirAttachmentsOperationRequest,
    ) -> host::RuntimeAttachmentOperationResponse {
        panic!("managed mutation must use reserved Runtime admission, not generic apply")
    }

    fn apply_reserved_worker_workdir_change(
        &self,
        worker: &str,
        request: WorkerWorkdirAttachmentsOperationRequest,
    ) -> host::RuntimeAttachmentOperationResponse {
        let next_generation = format!(
            "generation:{}",
            self.state
                .lock()
                .unwrap()
                .receipts
                .iter()
                .filter(|(id, _)| id == worker)
                .count()
                + 1
        );
        let mut state = self.state.lock().unwrap();
        state.calls.push("apply");
        if let Some(status) = state.application_failure.take() {
            drop(state);
            let mut response = self.response(worker, status);
            response.cause =
                Some(protocol::control_failure::RuntimeControlCause::AuthorizationFailed);
            return host::RuntimeAttachmentOperationResponse {
                response,
                receipt: None,
            };
        }
        assert!(
            state
                .reservations
                .iter()
                .any(|(id, saved)| id == worker && saved.request == request)
        );
        assert!(
            !state
                .receipts
                .iter()
                .any(|(id, receipt)| id == worker
                    && receipt.request.request_id == request.request_id),
            "no double apply after uncertain acknowledgement"
        );
        let receipt = WorkerWorkdirAttachmentsOperationReceipt {
            worker_ref: runtime_api::WorkerRef {
                worker_id: worker.parse().unwrap(),
            },
            request: request.clone(),
            resulting_generation: next_generation,
        };
        state.receipts.push((worker.into(), receipt.clone()));
        let on_apply = state.on_apply.take();
        let lost = std::mem::take(&mut state.lose_apply_ack);
        drop(state);
        // This is the execution-owner effect, not a canonical Backend link write.
        self.inner.replace_worker_workdir_attachments(
            worker,
            request
                .logical_workdir_attachments
                .into_iter()
                .map(|item| LogicalWorkdirAttachment {
                    alias: item.alias,
                    working_directory_id: item.working_directory_id,
                    capabilities: item.capabilities,
                })
                .collect(),
        );
        if let Some(callback) = on_apply {
            callback();
        }
        host::RuntimeAttachmentOperationResponse {
            response: self.response(
                worker,
                if lost {
                    host::RuntimeOperationStatus::Unknown
                } else {
                    host::RuntimeOperationStatus::Accepted
                },
            ),
            receipt: (!lost).then_some(receipt),
        }
    }

    fn observe_worker_workdir_attachments_operation(
        &self,
        worker: &str,
        request: WorkerWorkdirAttachmentsOperationRequest,
    ) -> host::RuntimeAttachmentOperationObservation {
        let generation = self.generation(worker);
        let mut state = self.state.lock().unwrap();
        state.calls.push("observe_operation");
        if state.disconnect {
            return host::RuntimeAttachmentOperationObservation {
                observation: None,
                cause: Some(protocol::control_failure::RuntimeControlCause::TransportFailed),
            };
        }
        let result = state
            .receipts
            .iter()
            .find(|(id, receipt)| id == worker && receipt.request == request)
            .map(
                |(_, receipt)| WorkerWorkdirAttachmentsOperationOutcome::Receipt {
                    receipt: receipt.clone(),
                },
            )
            .unwrap_or(WorkerWorkdirAttachmentsOperationOutcome::Absent);
        host::RuntimeAttachmentOperationObservation {
            observation: Some(WorkerWorkdirAttachmentsOperationObservation {
                worker_ref: runtime_api::WorkerRef {
                    worker_id: worker.parse().unwrap(),
                },
                request,
                result,
                current_generation: Some(generation),
            }),
            cause: None,
        }
    }

    fn settle_reserved_worker_workdir_change(
        &self,
        worker: &str,
        request: WorkerWorkdirAttachmentsOperationRequest,
    ) -> host::RuntimeOperationResponse {
        assert!(
            matches!(self.parent_state(&request), OperationState::Settling { .. }),
            "canonical link/checkpoint commit must precede route settlement"
        );
        let mut state = self.state.lock().unwrap();
        state.calls.push("settle");
        if state.fail_settlement {
            drop(state);
            return self.response(worker, host::RuntimeOperationStatus::Unknown);
        }
        assert!(
            state
                .receipts
                .iter()
                .any(|(id, receipt)| id == worker && receipt.request == request)
        );
        let index = state
            .reservations
            .iter()
            .position(|(id, saved)| id == worker && saved.request == request)
            .expect("settlement releases this exact reservation");
        state.reservations.remove(index);
        drop(state);
        self.response(worker, host::RuntimeOperationStatus::Accepted)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    api: WorkspaceApi,
    runtime: ConnectionRuntime,
    identity: RuntimeIdentityMaterial,
    source: RuntimeWorkerRef,
    subject: String,
    child: RuntimeWorkerRef,
    ticket: String,
    main: String,
    docs: String,
}

impl Fixture {
    async fn new(writable: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        init_clean_git_workspace(dir.path());
        let mut api = test_api_with_docs_repository(dir.path()).await;
        register_test_runtime(&api, WorkdirlessFixtureRuntime::RUNTIME_ID).await;
        let runtime = ConnectionRuntime {
            journal: Some(api.config_store.clone()),
            ..Default::default()
        };
        api.runtime.register_or_replace(runtime.clone());
        let owner =
            seed_test_workspace_owner_token(api.store.as_ref(), "managed-connections-owner").await;
        let subject = open_subjektiv_store(&api)
            .unwrap()
            .create_subject(crate::subjektiv::SubjectRole::new("connection-manager").unwrap())
            .unwrap()
            .id;
        let child_assignment = test_operation_assignment(
            &api,
            if writable {
                &["filesystem.read", "filesystem.write"]
            } else {
                &["filesystem.read"]
            },
        );
        set_test_subject_policy_as_owner(
            &api,
            &subject,
            test_operation_assignment(
                &api,
                &[
                    "session.record",
                    "worker.create",
                    "worker.list",
                    "worker.observe",
                    "worker.workdir_connections",
                ],
            ),
            child_assignment.clone(),
        );
        // Production Subject Feature initialization binds the canonical singleton;
        // this is not seed_test_orchestrator_as_owner or a handcrafted control row.
        let creation_context = server_request_context(
            Some(test_owner_actor()),
            None,
            None,
            None,
            &HeaderMap::new(),
        );
        let Json(body) = create_workspace_worker_authenticated(
            api.clone(),
            HeaderMap::new(),
            CreateWorkspaceWorkerRequest {
                runtime_id: WorkdirlessFixtureRuntime::RUNTIME_ID.into(),
                display_name: "Connection manager body".into(),
                singleton_key: None,
                profile: Some("builtin:async-chat".into()),
                initial_submit: vec![],
                workdir_attachments: vec![],
                feature_connections:
                    crate::server::subjektiv_worker_initialization::subject_connection(
                        subject.clone(),
                    )
                    .unwrap(),
                control_operation_id: Some("connection-manager-body".into()),
                authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                    assignment: None,
                },
            },
            None,
            Some(&creation_context),
        )
        .await
        .unwrap();
        let source = RuntimeWorkerRef::new(body.runtime_id, body.worker_id);
        let identity = RuntimeIdentityMaterial::generate(&source.runtime_id).unwrap();
        configure_runtime_request_auth(&mut api, &identity, &source.runtime_id);
        let (status, spawned) = request(&api, runtime_source_request(&identity, Some(&source.worker_id), "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers"),
            serde_json::to_vec(&json!({"runtime_id":runtime.runtime_id(), "display_name":"Managed child", "profile":"builtin:coder",
                "initial_submit":[], "workdir_attachments":[], "feature_connections":[], "control_operation_id":"managed-child-spawn",
                "authorization":{"kind":"assignment","assignment":child_assignment}})).unwrap())).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "real signed Subject spawn: {spawned}"
        );
        let child = RuntimeWorkerRef::new(
            spawned["runtime_id"].as_str().unwrap(),
            spawned["worker_id"].as_str().unwrap(),
        );
        let control = api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &source, &child)
            .unwrap()
            .unwrap();
        assert!(
            control
                .permissions
                .iter()
                .any(|key| key == "workdir_connections"),
            "production persist_spawn_control must install the new right"
        );
        let main = "managed-main".to_string();
        let docs = "managed-docs".to_string();
        for (id, alias, repository) in [
            (&main, "checkout", test_repository_id(&api)),
            (&docs, "docs", test_repository_id_by_key(&api, "docs")),
        ] {
            runtime.inner.set_workdir_repository(id, &repository);
            let provider_root = dir.path().join("connection-provider").join(id);
            fs::create_dir_all(&provider_root).unwrap();
            fs::write(provider_root.join("README.md"), "owned provider fixture\n").unwrap();
            runtime.sources.lock().unwrap().insert(
                id.clone(),
                workdir::LocalWorkdirSession::external_read_write(
                    workdir::Workdir::new(id),
                    &provider_root,
                    workdir::BoundedReadLimits::EXTERNAL_DEFAULT,
                )
                .unwrap(),
            );
            api.store
                .upsert_workdir_registry(&WorkdirRegistryRecord {
                    workspace_id: TEST_WORKSPACE_ID.into(),
                    workdir_id: id.clone(),
                    display_name: None,
                    source: WorkdirRegistrySource::Repository {
                        runtime_id: runtime.runtime_id().into(),
                        repository_id: repository,
                    },
                    creation_selector: Some("develop".into()),
                    creation_ref: None,
                    creation_tree: None,
                    current_selector: Some("develop".into()),
                    current_ref: None,
                    current_tree: None,
                    observed_at_epoch_seconds: None,
                    materialization_status: "present".into(),
                    cleanliness: "clean".into(),
                    created_at: now_registry_timestamp(),
                    updated_at: now_registry_timestamp(),
                })
                .unwrap();
            api.store
                .attach_worker_workdir(&WorkerWorkdirLinkRecord {
                    workspace_id: TEST_WORKSPACE_ID.into(),
                    worker: child.clone(),
                    alias: alias.into(),
                    connection_id: String::new(),
                    workdir_id: id.clone(),
                    capabilities: Caps::READ_ONLY,
                    linked_at: now_registry_timestamp(),
                    unlinked_at: None,
                })
                .unwrap();
        }
        sync_runtime_worker_workdir_attachments(&api, &child).unwrap();
        let mut input =
            ticket::NewTicket::new("Connection change is independent of Ticket handling");
        input.workflow_state = Some(TicketState::Open);
        input.targets = vec![
            test_ticket_target("test-repository", "develop", TicketTargetAccess::ReadOnly),
            test_ticket_target("docs", "develop", TicketTargetAccess::ReadOnly),
        ];
        let ticket = browser_ticket_backend(&api)
            .unwrap()
            .create(input)
            .unwrap()
            .id;
        // Actual public Ticket-related Worker addition. Ticket participation is
        // evidence, not a new grant, and must not silently conclude the case.
        let before_links = api
            .store
            .list_worker_workdir_links(TEST_WORKSPACE_ID, &child)
            .unwrap();
        let before_calls = runtime.calls();
        let (status, added) = request(
            &api,
            owner_request(
                &owner,
                "POST",
                &format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{ticket}/related-workers"),
                json!({"operation_key":"ticket-worker-addition",
                "runtime_id":child.runtime_id,"worker_id":child.worker_id}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "Ticket Worker addition: {added}");
        assert_eq!(
            api.store
                .list_worker_workdir_links(TEST_WORKSPACE_ID, &child)
                .unwrap(),
            before_links
        );
        assert_eq!(
            runtime.calls(),
            before_calls,
            "participation cannot rebind or execute"
        );
        runtime.state.lock().unwrap().calls.clear();
        Self {
            _dir: dir,
            api,
            runtime,
            identity,
            source,
            subject,
            child,
            ticket,
            main,
            docs,
        }
    }

    async fn public(
        &self,
        caller: &RuntimeWorkerRef,
        suffix: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        request(
            &self.api,
            runtime_source_request(
                &self.identity,
                Some(&caller.worker_id),
                "POST",
                &format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workdir-connections/{suffix}"),
                serde_json::to_vec(&body).unwrap(),
            ),
        )
        .await
    }

    async fn source_proof(
        &self,
        caller: &RuntimeWorkerRef,
        child: WorkerWorkdirAttachmentsOperationRequest,
    ) -> (StatusCode, Value) {
        request(
            &self.api,
            worker_source_request(
                &self.identity,
                caller,
                "POST",
                &format!(
                    "/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-attachments/managed-source"
                ),
                serde_json::to_vec(
                    &server_api::worker_workdirs::ManagedWorkerWorkdirSourceRequest { child },
                )
                .unwrap(),
            ),
        )
        .await
    }

    async fn inspect(&self, alias: &str) -> Inspection {
        let (status, body) = self
            .public(
                &self.source,
                "inspect",
                serde_json::to_value(Inspect {
                    target: self.target(),
                    alias: alias.into(),
                })
                .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value(body).unwrap()
    }

    fn target(&self) -> Target {
        Target {
            runtime_id: self.child.runtime_id.clone(),
            worker_id: self.child.worker_id.clone(),
        }
    }

    async fn upgrade(&self, operation: &str) -> Mutation {
        Mutation {
            operation_id: operation.into(),
            target: self.target(),
            alias: "checkout".into(),
            expected_connection: self.inspect("checkout").await.connection,
            desired: Some(Desired {
                working_directory_id: self.main.clone(),
                capabilities: Caps::READ_ONLY.union(Caps::WRITE_ONLY),
            }),
        }
    }

    async fn change(&self, mutation: &Mutation) -> Operation {
        let (status, body) = self
            .public(
                &self.source,
                "change",
                serde_json::to_value(mutation).unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value(body).unwrap()
    }

    async fn status(&self, mutation: &Mutation) -> Option<Operation> {
        let (status, body) = self
            .public(
                &self.source,
                "status",
                serde_json::to_value(mutation).unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_value(body).unwrap()
    }

    fn ticket_snapshot(&self) -> Value {
        json!({"case": self.api.authority.ticket(&self.ticket).unwrap()})
    }

    fn current_link(&self, alias: &str) -> Connection {
        let link = self
            .api
            .store
            .list_worker_workdir_links(TEST_WORKSPACE_ID, &self.child)
            .unwrap()
            .into_iter()
            .find(|link| link.unlinked_at.is_none() && link.alias == alias)
            .unwrap();
        Connection {
            connection_id: link.connection_id,
            working_directory_id: link.workdir_id,
            capabilities: link.capabilities,
        }
    }
}

fn worker_source_request(
    identity: &RuntimeIdentityMaterial,
    worker: &RuntimeWorkerRef,
    method: &str,
    path: &str,
    body: Vec<u8>,
) -> Request<Body> {
    let mut request = runtime_source_request(identity, Some(&worker.worker_id), method, path, body);
    request
        .headers_mut()
        .insert("x-yoi-runtime-id", worker.runtime_id.parse().unwrap());
    request
        .headers_mut()
        .insert("x-yoi-worker-id", worker.worker_id.parse().unwrap());
    request
}

async fn request(api: &WorkspaceApi, request: Request<Body>) -> (StatusCode, Value) {
    let response = tokio::time::timeout(LIMIT, build_router(api.clone()).oneshot(request))
        .await
        .expect("finite signed public request")
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"text":String::from_utf8_lossy(&bytes)}));
    (status, body)
}

fn owner_request(token: &str, method: &str, path: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn production_subject_spawn_ticket_addition_public_upgrade_and_exact_replay() {
    let f = Fixture::new(true).await;
    let before = f.ticket_snapshot();
    assert_eq!(
        f.api.authority.ticket(&f.ticket).unwrap().state,
        server_api::BrowserTicketState::Open
    );
    let sibling = f.inspect("docs").await;
    assert_eq!(
        sibling.connection.as_ref().unwrap().working_directory_id,
        f.docs
    );
    let absent = f.inspect("not-attached").await;
    assert!(absent.connection.is_none() && absent.environment.is_none());
    let mutation = f.upgrade("upgrade-after-ticket-addition").await;
    let original = mutation.expected_connection.as_ref().unwrap();
    assert_eq!(original.capabilities, Caps::READ_ONLY);
    assert!(
        f.inspect("checkout").await.environment.is_none(),
        "inspection does not open a provider or invent an unrestricted environment"
    );
    assert!(
        f.status(&mutation).await.is_none(),
        "no accepted parent record serializes as null"
    );
    assert_eq!(
        f.runtime.calls(),
        ["observe_attachments"; 4],
        "inspection is read-only"
    );
    let before_change = f.runtime.calls().len();
    let applied = f.change(&mutation).await;
    let OperationState::Applied {
        connection: Some(connection),
    } = &applied.state
    else {
        panic!("canonical Host did not finish: {applied:?}")
    };
    assert_ne!(connection.connection_id, original.connection_id);
    assert_eq!(
        connection.capabilities,
        Caps::READ_ONLY.union(Caps::WRITE_ONLY)
    );
    assert_eq!(f.current_link("checkout"), *connection);
    assert_eq!(
        f.inspect("checkout").await.connection.as_ref(),
        Some(connection)
    );
    assert_eq!(
        f.inspect("docs").await,
        sibling,
        "complete Runtime plan preserves sibling aliases"
    );
    assert_eq!(
        f.ticket_snapshot(),
        before,
        "connection mutation is not a case judgment"
    );
    assert_eq!(
        f.runtime.calls()[before_change..],
        [
            "observe_attachments",
            "observe_route",
            "reserve",
            "apply",
            "settle",
            "observe_attachments",
            "observe_attachments",
            "observe_attachments",
        ]
    );
    let calls_before_replay = f.runtime.calls();
    assert_eq!(f.change(&mutation).await, applied);
    let calls = f.runtime.calls();
    assert_eq!(
        &calls[calls_before_replay.len()..],
        &["observe_attachments"]
    );
    assert_eq!(
        f.status(&mutation).await,
        Some(Operation {
            current_connection: None,
            ..applied.clone()
        })
    );
    assert_eq!(
        f.runtime.calls(),
        calls,
        "Status does not dispatch or reread current links"
    );
    let (status, body) = f
        .public(
            &f.source,
            "evidence",
            json!({"target":f.target(), "change_operation_id":mutation.operation_id}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"target":f.target(),"removal":null,"change":{"change_operation_id":mutation.operation_id,"checkpoint":"applied_release_confirmed"}})
    );
    assert_eq!(
        f.runtime.calls(),
        calls,
        "a terminal reference read must not contact Runtime"
    );
    assert!(f.runtime.state.lock().unwrap().reservations.is_empty());
    let attachments = f.runtime.inner.logical_attachments(&f.child.worker_id);
    assert_eq!(attachments.len(), 2);
    assert_eq!(
        attachments
            .iter()
            .find(|item| item.alias.as_str() == "checkout")
            .unwrap()
            .capabilities,
        connection.capabilities
    );
}

#[tokio::test]
async fn signed_evidence_conceals_operation_scope_and_control_grant_denials_as_missing() {
    let f = Fixture::new(true).await;
    let missing = Target {
        worker_id: Uuid::now_v7().to_string(),
        ..f.target()
    };
    let change = |target: Target| json!({"target":target,"change_operation_id":"change-ref"});
    let removal = |target: Target| json!({"target":target,"removal_operation_id":"removal-ref"});
    let evidence = |input| f.public(&f.source, "evidence", input);
    let restrict_connections_to =
        |allowed: &RuntimeWorkerRef| restrict_to(&f.api, &f.subject, allowed);

    // A real spawn grant alone cannot authorize a target outside the saved scope.
    restrict_connections_to(&f.source);
    let absent = evidence(change(missing.clone())).await;
    assert_eq!(absent.0, StatusCode::NOT_FOUND, "{absent:?}");
    assert_eq!(evidence(change(f.target())).await, absent);

    let concealed = evidence(removal(f.target())).await;
    assert_eq!(concealed.0, StatusCode::NOT_FOUND);
    assert_eq!(concealed, evidence(removal(missing.clone())).await);
    restrict_connections_to(&f.child);
    assert_eq!(
        evidence(change(f.target())).await,
        (
            StatusCode::OK,
            json!({"target":f.target(),"change":null,"removal":null})
        ),
    );
    // The second control check still requires worker.remove.
    let absent_removal = evidence(removal(missing.clone())).await;
    assert_eq!(
        absent_removal.0,
        StatusCode::NOT_FOUND,
        "{absent_removal:?}"
    );
    assert_eq!(evidence(removal(f.target())).await, absent_removal);

    let grant = f
        .api
        .store
        .get_active_worker_control_grant(TEST_WORKSPACE_ID, &f.source, &f.child)
        .unwrap()
        .unwrap();
    assert!(
        f.api
            .store
            .revoke_worker_control_grant(
                TEST_WORKSPACE_ID,
                &grant.grant_id,
                &now_registry_timestamp()
            )
            .unwrap()
    );
    f.api
        .store
        .create_worker_control_grant(&WorkerControlGrantRecord {
            grant_id: Uuid::now_v7().to_string(),
            operation_id: "observe-only".into(),
            permissions: vec!["observe".into()],
            ..grant
        })
        .unwrap();
    assert_eq!(evidence(change(missing)).await, absent);
    assert_eq!(evidence(change(f.target())).await, absent);
}

#[tokio::test]
async fn inspect_rechecks_runtime_before_reporting_an_absent_alias() {
    let f = Fixture::new(true).await;
    let request = json!({"target": f.target(), "alias": "missing"});
    f.runtime.state.lock().unwrap().attachments_unavailable = true;
    let (status, body) = f.public(&f.source, "inspect", request.clone()).await;
    assert!(!status.is_success(), "{status}: {body}");
    assert!(body.get("connection").is_none(), "{body}");
    f.runtime.state.lock().unwrap().attachments_unavailable = false;
    let (status, body) = f.public(&f.source, "inspect", request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.get("connection"), Some(&serde_json::Value::Null));
    assert_eq!(f.runtime.count("observe_attachments"), 2);
    assert_eq!(f.runtime.count("reserve"), 0);
    assert_eq!(f.runtime.count("apply"), 0);
}

#[tokio::test]
async fn lost_runtime_apply_ack_status_is_pure_and_exact_retry_observes_without_double_dispatch() {
    let f = Fixture::new(true).await;
    let before = f.ticket_snapshot();
    let mutation = f.upgrade("lost-runtime-ack").await;
    f.runtime.state.lock().unwrap().lose_apply_ack = true;
    let unknown = f.change(&mutation).await;
    assert!(matches!(unknown.state, OperationState::Unknown { .. }));
    assert!(matches!(
        unknown.current_connection,
        Some(server_api::worker_workdirs::CurrentConnectionObservation::Unconfirmed { .. })
    ));
    assert_eq!(
        f.current_link("checkout"),
        *mutation.expected_connection.as_ref().unwrap(),
        "unconfirmed Runtime effect must not be projected as canonical success"
    );
    assert_eq!(f.runtime.count("reserve"), 1);
    assert_eq!(f.runtime.count("apply"), 1);
    assert_eq!(f.runtime.count("settle"), 0);
    assert!(matches!(
        restore_logical_workdir_attachments(&f.api, &f.child)
            .unwrap_err()
            .error,
        Error::WorkdirAttachmentConflict(_)
    ));
    assert!(matches!(
        prepare_runtime_worker_workdir_attachments(&f.api, &f.child)
            .unwrap_err()
            .error,
        Error::WorkdirAttachmentConflict(_)
    ));
    let link = f
        .api
        .store
        .list_worker_workdir_links(TEST_WORKSPACE_ID, &f.child)
        .unwrap()
        .into_iter()
        .find(|link| link.alias == "checkout")
        .unwrap();
    let guard = Arc::new(
        current_worker_session_lock(&f.api, &f.child)
            .lock_owned()
            .await,
    );
    assert!(matches!(
        open_current_worker_workdir_session_locked(&f.api, &f.child, &link, &guard)
            .await
            .unwrap_err(),
        Error::WorkdirAttachmentConflict(_)
    ));
    drop(guard);
    let calls = f.runtime.calls();
    assert_eq!(
        f.status(&mutation).await,
        Some(Operation {
            failure: None,
            current_connection: None,
            ..unknown
        })
    );
    assert_eq!(
        f.runtime.calls(),
        calls,
        "status must not reconcile an unknown outcome"
    );
    let applied = f.change(&mutation).await;
    assert!(
        matches!(applied.state, OperationState::Applied { .. }),
        "{applied:?}"
    );
    assert_eq!(f.runtime.count("observe_operation"), 1);
    assert_eq!(f.runtime.count("reserve"), 1);
    assert_eq!(f.runtime.count("apply"), 1);
    assert_eq!(f.runtime.count("settle"), 1);
    assert_eq!(f.ticket_snapshot(), before);
    let calls = f.runtime.calls();
    let mut changed_input = mutation.clone();
    changed_input.desired = None;
    for route in ["status", "change"] {
        let (status, _) = f
            .public(
                &f.source,
                route,
                serde_json::to_value(&changed_input).unwrap(),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "operation identity cannot be reused with changed input"
        );
    }
    let mut stale = mutation;
    stale.operation_id = "new-operation-stale-connection".into();
    let (status, _) = f
        .public(&f.source, "change", serde_json::to_value(&stale).unwrap())
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        f.status(&stale).await.is_none(),
        "stale CAS is not an accepted operation"
    );
    assert_eq!(f.runtime.calls(), calls);
}

#[tokio::test]
async fn lost_reservation_ack_never_authorizes_apply_or_a_second_reservation() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("lost-reservation-ack").await;
    f.runtime.state.lock().unwrap().lose_reserve_ack = true;
    let first = f.change(&mutation).await;
    assert!(
        matches!(first.state, OperationState::Unknown { .. }),
        "{first:?}"
    );
    assert_eq!(
        first.current_connection,
        Some(
            server_api::worker_workdirs::CurrentConnectionObservation::Confirmed {
                connection: mutation.expected_connection.clone(),
            },
        )
    );
    let calls = f.runtime.calls();
    assert_eq!(
        f.status(&mutation).await,
        Some(Operation {
            failure: None,
            current_connection: None,
            ..first
        })
    );
    assert_eq!(f.runtime.calls(), calls);
    let retried = f.change(&mutation).await;
    assert!(matches!(retried.state, OperationState::Unknown { .. }));
    assert_eq!(f.runtime.count("reserve"), 1);
    assert_eq!(f.runtime.count("apply"), 0);
    assert_eq!(f.runtime.count("observe_operation"), 1);
    assert_eq!(f.runtime.count("settle"), 0);
    assert_eq!(
        f.current_link("checkout"),
        *mutation.expected_connection.as_ref().unwrap()
    );
}

#[tokio::test]
async fn denied_resource_ceiling_does_not_accept_or_dispatch_despite_ticket_participation_and_control()
 {
    let f = Fixture::new(false).await;
    let before = f.ticket_snapshot();
    let mutation = f.upgrade("ungranted-write").await;
    let (status, body) = f
        .public(
            &f.source,
            "change",
            serde_json::to_value(&mutation).unwrap(),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "control is not filesystem authority: {body}"
    );
    assert!(f.status(&mutation).await.is_none());
    assert_eq!(
        f.current_link("checkout"),
        *mutation.expected_connection.as_ref().unwrap()
    );
    let mut missing = mutation.clone();
    missing.operation_id = "unregistered-resource".into();
    missing.desired.as_mut().unwrap().working_directory_id = "not-registered".into();
    let (status, body) = f
        .public(&f.source, "change", serde_json::to_value(&missing).unwrap())
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(f.status(&missing).await.is_none());
    assert_eq!(f.runtime.count("reserve"), 0);
    assert_eq!(f.runtime.count("apply"), 0);
    assert_eq!(f.runtime.count("settle"), 0);
    assert_eq!(f.ticket_snapshot(), before);
}

#[tokio::test]
async fn another_subject_cannot_inspect_change_or_read_status_and_former_body_cannot_replay() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("owner-only-operation").await;
    let saved = f.change(&mutation).await;
    assert!(matches!(saved.state, OperationState::Applied { .. }));
    let other_subject = open_subjektiv_store(&f.api)
        .unwrap()
        .create_subject(crate::subjektiv::SubjectRole::new("unrelated-manager").unwrap())
        .unwrap()
        .id;
    set_test_subject_policy_as_owner(
        &f.api,
        &other_subject,
        test_operation_assignment(
            &f.api,
            &[
                "session.record",
                "worker.list",
                "worker.observe",
                "worker.workdir_connections",
            ],
        ),
        Default::default(),
    );
    let context = server_request_context(
        Some(test_owner_actor()),
        None,
        None,
        None,
        &HeaderMap::new(),
    );
    let Json(other) = create_workspace_worker_authenticated(
        f.api.clone(),
        HeaderMap::new(),
        CreateWorkspaceWorkerRequest {
            runtime_id: f.source.runtime_id.clone(),
            display_name: "Unrelated Subject body".into(),
            singleton_key: None,
            profile: Some("builtin:async-chat".into()),
            initial_submit: vec![],
            workdir_attachments: vec![],
            feature_connections:
                crate::server::subjektiv_worker_initialization::subject_connection(other_subject)
                    .unwrap(),
            control_operation_id: Some("other-manager-body".into()),
            authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: None,
            },
        },
        None,
        Some(&context),
    )
    .await
    .unwrap();
    let other = RuntimeWorkerRef::new(other.runtime_id, other.worker_id);
    let calls = f.runtime.calls();
    for (route, input) in [
        ("inspect", json!({"target":f.target(), "alias":"checkout"})),
        ("status", serde_json::to_value(&mutation).unwrap()),
        (
            "evidence",
            json!({"target":f.target(),"change_operation_id":mutation.operation_id}),
        ),
        ("change", serde_json::to_value(&mutation).unwrap()),
    ] {
        let (status, body) = f.public(&other, route, input).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "unrelated current Subject has operation keys but no target control; target is concealed: {body}"
        );
    }
    assert_eq!(f.runtime.calls(), calls);
    // Component setup of a released body, not a claim to exercise Journal release.
    // Registry deletion alone deliberately does not release Subject ownership.
    let lease = f
        .api
        .store
        .current_worker_singleton_owner(
            TEST_WORKSPACE_ID,
            &crate::subjektiv::subject_worker_singleton_key(&f.subject).unwrap(),
        )
        .unwrap()
        .unwrap();
    let (binding, operation) = ("fixture-released-binding", "fixture-former-body");
    f.api
        .config_store
        .reserve_subject_release(TEST_WORKSPACE_ID, &lease, binding, operation)
        .unwrap();
    f.api
        .config_store
        .confirm_subject_release_proof(TEST_WORKSPACE_ID, &lease, binding, operation, false)
        .unwrap();
    f.api
        .config_store
        .release_subject_singleton(TEST_WORKSPACE_ID, &lease, binding, operation)
        .unwrap();
    // Retained request/control evidence must not restore the removed source's rights.
    f.api
        .store
        .delete_worker_registry(TEST_WORKSPACE_ID, &f.source)
        .unwrap();
    assert!(
        f.api
            .store
            .current_worker_singleton_owner(
                TEST_WORKSPACE_ID,
                &crate::subjektiv::subject_worker_singleton_key(&f.subject).unwrap()
            )
            .unwrap()
            .is_none()
    );
    for route in ["status", "change"] {
        let (status, body) = f
            .public(&f.source, route, serde_json::to_value(&mutation).unwrap())
            .await;
        assert!(
            matches!(
                status,
                StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::UNAUTHORIZED
            ),
            "former body must not read/replay historical success: {status} {body}"
        );
    }
    assert_eq!(f.runtime.calls(), calls);
}

#[tokio::test]
async fn prepared_source_requires_exact_pending_child_and_is_inert_until_connection_commit() {
    let f = Fixture::new(true).await;
    let before = f.ticket_snapshot();
    let mutation = f.upgrade("prepared-source-proof").await;
    f.runtime.state.lock().unwrap().lose_apply_ack = true;
    let pending = f.change(&mutation).await;
    assert!(matches!(pending.state, OperationState::Unknown { .. }));
    let child = f.runtime.state.lock().unwrap().receipts[0]
        .1
        .request
        .clone();
    let canonical = f.current_link("checkout");
    let (status, body) = f.source_proof(&f.child, child.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let proof: server_api::worker_workdirs::ManagedWorkerWorkdirPreparedSource =
        serde_json::from_value(body).unwrap();
    assert_eq!(
        proof.connection,
        mutation.prepared_connection(&child.request_id).unwrap()
    );
    assert_ne!(proof.connection.connection_id, canonical.connection_id);
    assert_eq!(
        f.current_link("checkout"),
        canonical,
        "proof does not publish a connection"
    );
    let calls = f.runtime.calls();
    let mut changed = child.clone();
    changed.logical_workdir_attachments.clear();
    for (caller, request) in [(&f.source, child.clone()), (&f.child, changed)] {
        let (status, _) = f.source_proof(caller, request).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }
    let dispatch = |connection: String| {
        worker_source_request(
            &f.identity,
            &f.child,
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-session/operations"),
            serde_json::to_vec(&server_api::CurrentWorkerWorkdirOperationRequest {
                operation_ref: None,
                target_workdir: "checkout".into(),
                expected_connection_id: connection,
                operation: WorkdirSessionOperation::Stat(workdir::StatRequest {
                    path: workdir::WorkdirPath::new("README.md").unwrap(),
                }),
            })
            .unwrap(),
        )
    };
    assert_eq!(
        request(&f.api, dispatch(proof.connection.connection_id.clone()))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.runtime.calls(),
        calls,
        "prospective handle cannot reach the provider"
    );
    let applied = f.change(&mutation).await;
    assert!(matches!(applied.state, OperationState::Applied { .. }));
    assert_eq!(f.current_link("checkout"), proof.connection);
    assert_eq!(
        request(&f.api, dispatch(canonical.connection_id)).await.0,
        StatusCode::CONFLICT,
        "old connection must not reach replacement provider"
    );
    assert_eq!(
        f.source_proof(&f.child, child).await.0,
        StatusCode::CONFLICT,
        "terminal operation cannot reacquire a different live source"
    );
    assert_eq!(f.ticket_snapshot(), before);
}

#[tokio::test]
async fn retired_worker_assignment_cannot_create_a_new_compound_resource_intent() {
    let f = Fixture::new(true).await;
    let before = f.ticket_snapshot();
    let link = f.current_link("checkout");
    let calls = f.runtime.calls();
    let (status, body) = request(&f.api, worker_source_request(
        &f.identity, &f.source, "PUT",
        &format!("/api/w/{TEST_WORKSPACE_ID}/tickets/{}/assignments/worker", f.ticket),
        serde_json::to_vec(&json!({
            "operation_id":"retired-compound-intent", "expected_assignment_id":null,
            "principal":{"kind":"worker","runtime_id":f.child.runtime_id,"worker_id":f.child.worker_id},
            "workdir_bindings":[]
        })).unwrap(),
    )).await;
    // The removed operation is not routed. PUT reaches the GET-only SPA
    // fallback, which refuses it without reading or disclosing Ticket state.
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{body}");
    assert_eq!(body, json!({"text":""}));
    assert_eq!(f.ticket_snapshot(), before);
    assert_eq!(f.current_link("checkout"), link);
    assert_eq!(f.runtime.calls(), calls);
}

#[tokio::test]
async fn signed_change_evidence_distinguishes_lost_apply_from_current_read_failure() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("lost-apply").await;
    f.runtime.state.lock().unwrap().lose_apply_ack = true;
    let unknown = f.change(&mutation).await;
    let failure = unknown.failure.unwrap();
    assert_eq!(
        failure.stage,
        server_api::worker_workdirs::ChangeStage::Application
    );
    assert_eq!(
        failure.confirmed,
        Some(server_api::worker_workdirs::RuntimeCheckpoint::Reserved)
    );
    let query = json!({"target":mutation.target,"change_operation_id":mutation.operation_id});
    let mut offline = f.api.clone();
    offline.runtime = Arc::new(RuntimeRegistry::new(vec![]));
    let evidence = managed_workdirs::read_evidence(
        &offline,
        &WorkerOperationContext::WorkerControl {
            controller: f.source.clone(),
        },
        WorkdirEvidenceRequest::Change {
            target: f.target(),
            change_operation_id: mutation.operation_id.clone(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        evidence.change.unwrap().runtime_observation,
        Some(ChangeObservation::Unavailable {
            cause: Cause::RuntimeMissing
        })
    );
    for disconnect in [false, true] {
        f.runtime.state.lock().unwrap().disconnect = disconnect;
        let (status, body) = f.public(&f.source, "evidence", query.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let change = &body["change"];
        assert_eq!(change["checkpoint"], "application_unknown", "{body}");
        assert!(change.get("failure").is_none());
        let observed = &change["runtime_observation"];
        if disconnect {
            assert_eq!(observed["cause"], "transport_failed");
        } else {
            assert_eq!(observed["checkpoint"], "applied_release_unconfirmed");
        }
        assert!(!body.to_string().contains("generation"));
    }
    assert_eq!(
        f.status(&mutation).await,
        Some(Operation {
            failure: None,
            current_connection: None,
            ..unknown
        })
    );
    assert_eq!(f.runtime.count("reserve"), 1);
    assert_eq!(f.runtime.count("apply"), 1);
    assert_eq!(f.runtime.count("settle"), 0);
}

fn restrict_to(api: &WorkspaceApi, subject: &str, allowed: &RuntimeWorkerRef) {
    use server_api::authorization::{PermissionResource, ScopedPermission};
    let policy = seed_test_subject_legacy_constraints(
        api,
        subject,
        vec![ScopedPermission {
            operation: "worker.workdir_connections".into(),
            resource: PermissionResource::Worker {
                runtime_id: allowed.runtime_id.clone(),
                worker_id: allowed.worker_id.clone(),
            },
        }],
        vec![],
    );
    set_test_subject_policy_as_owner(api, subject, policy.execution, policy.delegation);
}

#[tokio::test]
async fn signed_loss_of_control_during_apply_conceals_receipt_until_reauthorized() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("revoke-before-ack").await;
    let (api, subject, source) = (f.api.clone(), f.subject.clone(), f.source.clone());
    f.runtime.state.lock().unwrap().on_apply =
        Some(Box::new(move || restrict_to(&api, &subject, &source)));
    let (status, body) = f
        .public(
            &f.source,
            "change",
            serde_json::to_value(&mutation).unwrap(),
        )
        .await;
    assert!(!status.is_success(), "{body}");
    assert!(
        !body.to_string().contains("revoke-before-ack")
            && body.get("failure").is_none()
            && body.get("state").is_none()
    );
    restrict_to(&f.api, &f.subject, &f.child);
    let saved = f.status(&mutation).await.unwrap();
    assert!(saved.failure.is_none());
    let (status, body) = f
        .public(
            &f.source,
            "evidence",
            json!({"target":mutation.target,"change_operation_id":mutation.operation_id}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["change"]["runtime_observation"]["checkpoint"],
        "applied_release_unconfirmed"
    );
    assert_eq!(f.runtime.count("apply"), 1);
    assert_eq!(f.runtime.count("settle"), 0);
}

#[tokio::test]
async fn exact_retry_without_runtime_keeps_applied_checkpoint() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("failed-settle").await;
    // Count writes, not just the final state: a second failure-only update
    // would be invisible after decoding the parent.
    f.api.config_store.with_conn(|conn| {
        conn.execute_batch("CREATE TABLE change_writes(stage TEXT); CREATE TRIGGER count_changes AFTER UPDATE ON managed_worker_workdir_operations BEGIN INSERT INTO change_writes VALUES (json_extract(NEW.state_json,'$.state')); END;")?;
        Ok(())
    }).unwrap();
    f.runtime.state.lock().unwrap().fail_settlement = true;
    let mut saved = f.change(&mutation).await;
    assert_eq!(
        saved.failure.take().unwrap().stage,
        server_api::worker_workdirs::ChangeStage::Settlement
    );
    let calls = f.runtime.calls();
    let (status, body) = f
        .public(
            &f.source,
            "evidence",
            json!({"target":mutation.target,"change_operation_id":mutation.operation_id}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["change"]["checkpoint"], "applied_release_unconfirmed");
    assert!(body["change"].get("runtime_observation").is_none());
    let mut offline = f.api.clone();
    offline.runtime = Arc::new(RuntimeRegistry::new(vec![]));
    let mut observed = managed_workdirs::mutate_managed_worker_workdir(
        offline,
        WorkerOperationContext::WorkerControl {
            controller: f.source.clone(),
        },
        f.api.config_store.clone(),
        mutation.clone(),
    )
    .await
    .unwrap();
    assert!(matches!(
        observed.runtime_observation.take(),
        Some(ChangeObservation::Unavailable {
            cause: Cause::RuntimeMissing
        })
    ));
    assert!(matches!(
        observed.current_connection.take(),
        Some(
            server_api::worker_workdirs::CurrentConnectionObservation::Unconfirmed {
                cause: Cause::RuntimeMissing,
            },
        )
    ));
    saved.current_connection = None;
    assert_eq!(observed, saved);
    assert_eq!(f.status(&mutation).await, Some(saved));
    assert_eq!(calls, f.runtime.calls());
    f.api
        .config_store
        .with_conn(|conn| {
            let writes: String = conn.query_row(
                "SELECT group_concat(stage) FROM (SELECT stage FROM change_writes ORDER BY rowid)",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(writes, "unknown,settling");
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn failed_rejection_commit_keeps_typed_application_refusal_distinct_from_uncertainty() {
    use server_api::worker_workdirs::RuntimeCheckpoint::*;
    for (outcome, checkpoint) in [
        (host::RuntimeOperationStatus::Rejected, ApplicationRejected),
        (host::RuntimeOperationStatus::Unknown, Reserved),
    ] {
        let f = Fixture::new(true).await;
        let mutation = f.upgrade("reject-commit").await;
        f.runtime.state.lock().unwrap().application_failure = Some(outcome);
        f.api.config_store.with_conn(|conn|{conn.execute_batch("CREATE TRIGGER fail_attempt BEFORE UPDATE OF state_json ON managed_worker_workdir_operations WHEN json_extract(OLD.state_json,'$.state')='unknown' BEGIN SELECT RAISE(ABORT,'private-write-error'); END;")?;Ok(())}).unwrap();
        let response = f.change(&mutation).await;
        assert!(!json!(response).to_string().contains("private-write-error"));
        let attempt = response.failure.unwrap();
        assert_eq!(attempt.confirmed, Some(checkpoint));
        assert_eq!(
            attempt.cause,
            if checkpoint == ApplicationRejected {
                ChangeCause::Parent {
                    parent: ParentFailure::StoreError,
                    rejection: Some(Cause::AuthorizationFailed),
                }
            } else {
                ChangeCause::Control(Cause::AuthorizationFailed)
            }
        );
        assert!(matches!(
            restore_logical_workdir_attachments(&f.api, &f.child)
                .unwrap_err()
                .error,
            Error::WorkdirAttachmentConflict(_)
        ));
        let saved = f.status(&mutation).await.unwrap();
        assert!(matches!(saved.state, OperationState::Unknown { .. }));
        assert_eq!(saved.state, response.state);
        assert!(saved.failure.is_none());
        assert_eq!(f.runtime.count("settle"), 0);
    }
}

#[tokio::test]
async fn parent_write_errors_keep_runtime_proof_and_last_link_checkpoint_fenced() {
    for (state, stage, proof) in [
        (
            "settling",
            ChangeStage::LinkCommit,
            RuntimeCheckpoint::AppliedReleaseUnconfirmed,
        ),
        (
            "applied",
            ChangeStage::ReleaseCommit,
            RuntimeCheckpoint::AppliedReleaseConfirmed,
        ),
    ] {
        let f = Fixture::new(true).await;
        let mutation = f.upgrade("commit-error").await;
        f.api.config_store.with_conn(|conn| {
            conn.execute_batch(&format!("CREATE TRIGGER fail_commit BEFORE UPDATE OF state_json
                ON managed_worker_workdir_operations WHEN json_extract(NEW.state_json,'$.state')='{state}'
                BEGIN SELECT RAISE(ABORT,'private-commit-error'); END;"))?;
            Ok(())
        }).unwrap();
        let (status, body) = f.public(&f.source, "change", json!(mutation)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.to_string().contains("private-commit-error"));
        let mut response: Operation = serde_json::from_value(body).unwrap();
        let failure = response.failure.take().unwrap();
        assert_eq!(failure.stage, stage);
        assert_eq!(failure.confirmed, Some(proof));
        assert_eq!(
            failure.cause,
            ChangeCause::Parent {
                parent: ParentFailure::StoreError,
                rejection: None
            }
        );
        assert_eq!(f.status(&mutation).await.as_ref(), Some(&response));
        let link = f.current_link("checkout");
        if stage == ChangeStage::LinkCommit {
            assert!(matches!(response.state, OperationState::Unknown { .. }));
            assert_eq!(Some(link), mutation.expected_connection);
            assert_eq!(f.runtime.count("settle"), 0);
        } else {
            assert_eq!(
                response.state,
                OperationState::Settling {
                    connection: Some(link)
                }
            );
            assert_eq!(f.runtime.count("settle"), 1);
        }
        assert!(matches!(
            restore_logical_workdir_attachments(&f.api, &f.child)
                .unwrap_err()
                .error,
            Error::WorkdirAttachmentConflict(_)
        ));
    }
}

#[tokio::test]
async fn stale_parent_during_rejection_is_a_commit_conflict_not_an_execution_failure() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("stale-rejection").await;
    f.runtime.state.lock().unwrap().application_failure =
        Some(host::RuntimeOperationStatus::Rejected);
    // Simulate a competing journal writer after the dispatch-intent CAS.
    f.api.config_store.with_conn(|conn| {
        conn.execute_batch("CREATE TRIGGER advance_parent AFTER UPDATE OF state_json
            ON managed_worker_workdir_operations WHEN json_extract(OLD.state_json,'$.state')='accepted'
            BEGIN UPDATE managed_worker_workdir_operations
            SET state_json=json_set(NEW.state_json,'$.reason','competing_writer')
            WHERE operation_id=NEW.operation_id; END;")?;
        Ok(())
    }).unwrap();
    let failure = f.change(&mutation).await.failure.unwrap();
    assert_eq!(
        failure.confirmed,
        Some(RuntimeCheckpoint::ApplicationRejected)
    );
    assert_eq!(
        failure.cause,
        ChangeCause::Parent {
            parent: ParentFailure::Conflict,
            rejection: Some(Cause::AuthorizationFailed)
        }
    );
    assert_eq!(
        f.status(&mutation).await.unwrap().state,
        OperationState::Unknown {
            reason: "competing_writer".into()
        }
    );
    assert_eq!(f.runtime.count("settle"), 0);
}
