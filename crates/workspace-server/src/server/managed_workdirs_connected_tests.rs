//! Signed public caller -> production WorkspaceApi -> SQLite current-link CAS
//! -> typed Runtime boundary -> public result. Only Runtime execution is
//! substituted; the separate logical-provider suite runs the real callback and
//! provider path. These crate tests use an isolated database and temporary roots.
use super::*;
use crate::hosts::{self as host, WorkspaceWorkerRuntime};
use protocol::control_failure::RuntimeControlCause as Cause;
use runtime_api::{
    WorkerWorkdirAttachmentsOperationObservation, WorkerWorkdirAttachmentsOperationOutcome,
    WorkerWorkdirAttachmentsOperationReceipt, WorkerWorkdirAttachmentsOperationRequest,
    WorkerWorkdirRouteSettlementDisposition, WorkerWorkdirRouteSettlementRequest,
};
use server_api::worker_workdirs::{
    ChangeCause, ChangeObservation, ChangeStage, CurrentConnectionObservation,
    ManagedWorkerWorkdirConnection as Connection, ManagedWorkerWorkdirDesired as Desired,
    ManagedWorkerWorkdirInspectRequest as Inspect, ManagedWorkerWorkdirInspection as Inspection,
    ManagedWorkerWorkdirMutationRequest as Mutation, ManagedWorkerWorkdirOperation as Operation,
    ManagedWorkerWorkdirOperationState as OperationState, ManagedWorkerWorkdirTarget as Target,
    RuntimeCheckpoint, WorkdirEvidenceRequest,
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
    dispatched: Vec<WorkerWorkdirAttachmentsOperationRequest>,
    observed: Vec<WorkerWorkdirAttachmentsOperationRequest>,
    on_reserve: Option<ReserveHook>,
    on_refused_replace: Option<ReplaceHook>,
    lose_apply_ack: bool,
    delay_apply_until_cancel: bool,
    delayed_apply: Option<WorkerWorkdirAttachmentsOperationRequest>,
    refuse_after_callback: bool,
    skip_reservation_admission: bool,
    lose_reserve_ack: bool,
    operation_unavailable: bool,
    wrong_receipt: bool,
    attachments_unavailable: bool,
    on_apply: Option<Box<dyn FnOnce() + Send>>,
    application_failure: Option<host::RuntimeOperationStatus>,
    fail_settlement: bool,
}

type ReserveHook = Box<dyn FnOnce(&WorkerWorkdirAttachmentsOperationRequest) + Send>;
type ReplaceHook = Box<dyn FnOnce(&str, &[LogicalWorkdirAttachment]) + Send>;

/// The ordinary deterministic Runtime supplies Worker creation/lookup/Restore;
/// this extension models exact attachment receipts and lost acknowledgements.
/// Assertions at this boundary catch legacy replace/apply shortcuts and changed
/// child identities. No assertion here manufactures a Backend journal/link write.
#[derive(Clone, Default)]
struct ConnectionRuntime {
    inner: WorkdirlessFixtureRuntime,
    state: Arc<Mutex<RuntimeState>>,
    sources: Arc<Mutex<HashMap<String, workdir::LocalWorkdirSession>>>,
    store: Option<Arc<crate::SqliteWorkspaceStore>>,
}

impl ConnectionRuntime {
    fn assert_no_history(&self) {
        let count = self
            .store
            .as_ref()
            .unwrap()
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT count(*) FROM managed_worker_workdir_operations",
                    [],
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .unwrap();
        assert_eq!(count, 0, "live mutation must never create a history row");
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
            // Controlled provider boundary for signed callback tests. The separate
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
        let on_refused_replace = {
            let mut state = self.state.lock().unwrap();
            state.calls.push("legacy_replace");
            state.on_refused_replace.take()
        };
        if let Some(hook) = on_refused_replace {
            hook(worker, &attachments);
            let mut response = self.response(worker, host::RuntimeOperationStatus::Rejected);
            response.cause = Some(Cause::PersistenceFailed);
            return response;
        }
        self.inner
            .replace_worker_workdir_attachments(worker, attachments)
    }
    fn observe_managed_worker_workdir_attachments(
        &self,
        worker: &str,
        attachments: Vec<LogicalWorkdirAttachment>,
    ) -> host::RuntimeAttachmentObservation {
        self.observe_worker_workdir_attachments(worker, attachments)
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
        self.assert_no_history();
        assert_eq!(request.expected_runtime_owner, "fixture-controller-owner");
        assert_eq!(request.expected_route_generation, Some(1));
        assert_eq!(request.request.expected_generation, self.generation(worker));
        let mut state = self.state.lock().unwrap();
        state.calls.push("reserve");
        assert!(
            state
                .dispatched
                .iter()
                .all(|saved| saved.request_id != request.request.request_id),
            "each dispatch must have a fresh Runtime nonce"
        );
        state.dispatched.push(request.request.clone());
        if !state.reservations.is_empty() {
            drop(state);
            let mut response = self.response(worker, host::RuntimeOperationStatus::Rejected);
            response.cause = Some(Cause::ExecutionRejected);
            return response;
        }
        let child = request.request.clone();
        let refuse = std::mem::take(&mut state.refuse_after_callback);
        let not_dispatched = std::mem::take(&mut state.skip_reservation_admission);
        if !refuse && !not_dispatched {
            state.reservations.push((worker.into(), request));
        }
        let on_reserve = state.on_reserve.take();
        let lost = std::mem::take(&mut state.lose_reserve_ack) || not_dispatched;
        drop(state);
        if let Some(callback) = on_reserve {
            callback(&child);
        }
        let mut response = self.response(
            worker,
            if refuse {
                host::RuntimeOperationStatus::Rejected
            } else if lost {
                host::RuntimeOperationStatus::Unknown
            } else {
                host::RuntimeOperationStatus::Accepted
            },
        );
        if lost {
            response.cause = Some(Cause::TransportFailed);
        }
        response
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
        self.assert_no_history();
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
        if std::mem::take(&mut state.delay_apply_until_cancel) {
            state.calls.push("apply");
            state.delayed_apply = Some(request);
            drop(state);
            let mut response = self.response(worker, host::RuntimeOperationStatus::Unknown);
            response.cause = Some(Cause::TransportFailed);
            return host::RuntimeAttachmentOperationResponse {
                response,
                receipt: None,
            };
        }
        let is_delayed = state.delayed_apply.as_ref() == Some(&request);
        if is_delayed {
            state.delayed_apply = None;
        }
        state.calls.push(if is_delayed {
            "execute_delayed_apply"
        } else {
            "apply"
        });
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
        if let Some(status) = state.application_failure.take() {
            if status == host::RuntimeOperationStatus::Rejected {
                state
                    .reservations
                    .retain(|(id, saved)| id != worker || saved.request != request);
            }
            drop(state);
            let mut response = self.response(worker, status);
            response.cause =
                Some(protocol::control_failure::RuntimeControlCause::AuthorizationFailed);
            return host::RuntimeAttachmentOperationResponse {
                response,
                receipt: None,
            };
        }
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
        let mut response = self.response(
            worker,
            if lost {
                host::RuntimeOperationStatus::Unknown
            } else {
                host::RuntimeOperationStatus::Accepted
            },
        );
        if lost {
            response.cause = Some(Cause::TransportFailed);
        }
        host::RuntimeAttachmentOperationResponse {
            response,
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
        state.observed.push(request.clone());
        if state.operation_unavailable {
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
                    receipt: if state.wrong_receipt {
                        let mut other = receipt.clone();
                        other.request.request_id.push_str("-other");
                        other
                    } else {
                        receipt.clone()
                    },
                },
            )
            .unwrap_or_else(|| {
                if state
                    .reservations
                    .iter()
                    .any(|(id, saved)| id == worker && saved.request == request)
                {
                    WorkerWorkdirAttachmentsOperationOutcome::ReservationPending
                } else {
                    WorkerWorkdirAttachmentsOperationOutcome::Absent
                }
            });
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
        settlement: WorkerWorkdirRouteSettlementRequest,
    ) -> host::RuntimeOperationResponse {
        self.assert_no_history();
        let WorkerWorkdirRouteSettlementRequest {
            request,
            disposition,
        } = settlement;
        let mut state = self.state.lock().unwrap();
        state.calls.push("settle");
        if disposition == WorkerWorkdirRouteSettlementDisposition::Unapplied
            && state.delayed_apply.as_ref() == Some(&request)
        {
            // Deterministic arbitration: the previously sent Apply obtains
            // the execution-owner lock before this cancellation. No new send.
            drop(state);
            assert!(
                self.apply_reserved_worker_workdir_change(worker, request.clone())
                    .receipt
                    .is_some()
            );
            state = self.state.lock().unwrap();
        }
        let applied = state
            .receipts
            .iter()
            .find(|(id, receipt)| id == worker && receipt.request == request)
            .map(|(_, receipt)| &receipt.resulting_generation);
        let matched = match &disposition {
            WorkerWorkdirRouteSettlementDisposition::Unapplied => applied.is_none(),
            WorkerWorkdirRouteSettlementDisposition::Applied {
                resulting_generation,
            } => applied == Some(resulting_generation),
        };
        if !matched {
            drop(state);
            return self.response(worker, host::RuntimeOperationStatus::Rejected);
        }
        let Some(index) = state
            .reservations
            .iter()
            .position(|(id, saved)| id == worker && saved.request == request)
        else {
            drop(state);
            return self.response(worker, host::RuntimeOperationStatus::Rejected);
        };
        if applied.is_some() {
            // Settlement of an applied route must follow canonical publication.
            let links = self
                .store
                .as_ref()
                .unwrap()
                .list_worker_workdir_links(
                    TEST_WORKSPACE_ID,
                    &RuntimeWorkerRef::new(self.runtime_id(), worker),
                )
                .unwrap();
            let actual = links
                .iter()
                .find(|link| link.alias == state.reservations[index].1.alias.as_str());
            let desired = request
                .logical_workdir_attachments
                .iter()
                .find(|item| item.alias == state.reservations[index].1.alias);
            assert_eq!(
                actual.map(|link| (&link.workdir_id, link.capabilities)),
                desired.map(|item| (&item.working_directory_id, item.capabilities))
            );
        }
        if state.fail_settlement {
            drop(state);
            return self.response(worker, host::RuntimeOperationStatus::Unknown);
        }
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
            store: Some(api.config_store.clone()),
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
        self.source_callback(caller, child, true).await
    }

    async fn source_callback(
        &self,
        caller: &RuntimeWorkerRef,
        child: WorkerWorkdirAttachmentsOperationRequest,
        prepare_source: bool,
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
                    &server_api::worker_workdirs::ManagedWorkerWorkdirSourceRequest {
                        child,
                        prepare_source,
                    },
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
        self.runtime.assert_no_history();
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
async fn production_subject_upgrade_uses_current_link_cas_not_operation_history() {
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
        "no legacy record serializes as null"
    );
    assert_eq!(
        f.runtime.calls(),
        ["observe_attachments"; 4],
        "inspection is read-only"
    );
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
    assert_eq!(applied.failure, None);
    assert_eq!(
        applied.current_connection,
        confirmed(Some(connection.clone()))
    );
    assert_eq!(f.runtime.count("reserve"), 1);
    assert_eq!(f.runtime.count("apply"), 1);
    assert_eq!(f.runtime.count("settle"), 1);
    assert_eq!(f.runtime.count("legacy_replace"), 0);
    let (status, body) = f.public(&f.source, "change", json!(mutation)).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "same public ID is not a replay: {body}"
    );
    assert_eq!(
        f.runtime.count("reserve"),
        1,
        "stale link CAS must not dispatch"
    );
    assert!(f.status(&mutation).await.is_none());
    f.runtime.assert_no_history();
    let calls = f.runtime.calls();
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
        json!({"target":f.target(),"removal":null,"change":null})
    );
    assert_eq!(
        f.runtime.calls(),
        calls,
        "an absent legacy reference must not contact Runtime"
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

fn confirmed(connection: Option<Connection>) -> Option<CurrentConnectionObservation> {
    Some(CurrentConnectionObservation::Confirmed { connection })
}

#[tokio::test]
async fn lost_apply_ack_observes_exact_receipt_commits_and_reports_original_failure() {
    let f = Fixture::new(true).await;
    let before = f.ticket_snapshot();
    let mutation = f.upgrade("lost-runtime-ack").await;
    f.runtime.state.lock().unwrap().lose_apply_ack = true;
    let applied = f.change(&mutation).await;
    let failure = applied.failure.unwrap();
    assert_eq!(failure.stage, ChangeStage::Application);
    assert_eq!(failure.cause, ChangeCause::Control(Cause::TransportFailed));
    assert_eq!(
        failure.confirmed,
        Some(RuntimeCheckpoint::AppliedReleaseConfirmed)
    );
    let connection = f.current_link("checkout");
    assert_ne!(Some(&connection), mutation.expected_connection.as_ref());
    assert_eq!(
        applied.current_connection,
        confirmed(Some(connection.clone()))
    );
    assert_eq!(
        applied.state,
        OperationState::Applied {
            connection: Some(connection)
        }
    );
    assert!(f.status(&mutation).await.is_none());
    let state = f.runtime.state.lock().unwrap();
    assert_eq!(
        state.observed, state.dispatched,
        "query exact active child, without resending"
    );
    assert_eq!(state.dispatched.len(), 1);
    assert_eq!(state.receipts.len(), 1);
    assert!(state.reservations.is_empty());
    drop(state);
    assert_eq!(f.runtime.count("apply"), 1);
    assert_eq!(f.runtime.count("settle"), 1);
    assert_eq!(f.ticket_snapshot(), before);
}

#[tokio::test]
async fn delayed_apply_wins_cancel_without_releasing_until_canonical_commit() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("apply-before-cancel").await;
    f.runtime.state.lock().unwrap().delay_apply_until_cancel = true;
    let result = f.change(&mutation).await;
    let failure = result.failure.unwrap();
    assert_eq!(failure.cause, ChangeCause::Control(Cause::TransportFailed));
    assert_eq!(
        failure.confirmed,
        Some(RuntimeCheckpoint::AppliedReleaseConfirmed)
    );
    let link = f.current_link("checkout");
    assert_eq!(result.current_connection, confirmed(Some(link.clone())));
    assert_eq!(
        result.state,
        OperationState::Applied {
            connection: Some(link)
        }
    );
    let relevant = f
        .runtime
        .calls()
        .into_iter()
        .filter(|call| {
            matches!(
                *call,
                "apply" | "observe_operation" | "settle" | "execute_delayed_apply"
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        relevant,
        [
            "apply",
            "observe_operation",
            "settle",
            "execute_delayed_apply",
            "observe_operation",
            "settle"
        ]
    );
    assert!(f.runtime.state.lock().unwrap().reservations.is_empty());
}

#[tokio::test]
async fn delayed_disconnect_callback_after_absent_read_does_not_admit() {
    let f = Fixture::new(true).await;
    let mut mutation = f.upgrade("disconnect-admission-expired").await;
    mutation.desired = None;
    f.runtime.state.lock().unwrap().skip_reservation_admission = true;
    let first = f.change(&mutation).await;
    assert_eq!(
        first.failure.unwrap().cause,
        ChangeCause::Control(Cause::TransportFailed)
    );
    assert_eq!(
        first.current_connection,
        confirmed(mutation.expected_connection.clone())
    );
    let child = {
        let runtime = f.runtime.state.lock().unwrap();
        assert_eq!(runtime.observed, runtime.dispatched);
        runtime.dispatched[0].clone()
    };
    let (status, body) = f.source_callback(&f.child, child.clone(), false).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        f.runtime.generation(&f.child.worker_id),
        child.expected_generation
    );
    assert!(f.runtime.state.lock().unwrap().reservations.is_empty());
    let next = f.change(&mutation).await;
    assert_eq!(next.current_connection, confirmed(None));
    assert!(next.failure.is_none());
}

#[tokio::test]
async fn lost_reserve_ack_releases_observed_unapplied_admission_and_new_dispatch_uses_fresh_nonce()
{
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("lost-reservation-ack").await;
    f.runtime.state.lock().unwrap().lose_reserve_ack = true;
    let first = f.change(&mutation).await;
    assert!(
        matches!(first.state, OperationState::Unknown { .. }),
        "{first:?}"
    );
    let failure = first.failure.unwrap();
    assert_eq!(failure.stage, ChangeStage::Reservation);
    assert_eq!(failure.cause, ChangeCause::Control(Cause::TransportFailed));
    assert_eq!(
        first.current_connection,
        confirmed(mutation.expected_connection.clone())
    );
    assert_eq!(f.runtime.count("apply"), 0);
    assert_eq!(f.runtime.count("settle"), 1);
    {
        let state = f.runtime.state.lock().unwrap();
        assert_eq!(state.observed, state.dispatched);
        assert_eq!(state.dispatched.len(), 1);
        assert!(state.reservations.is_empty());
    }
    // A new explicit request with the same public label and still-valid link CAS
    // is ordinary dispatch, not a retry of the lost Runtime admission.
    let second = f.change(&mutation).await;
    assert!(
        matches!(second.state, OperationState::Applied { .. }),
        "{second:?}"
    );
    assert!(second.failure.is_none());
    assert_eq!(f.runtime.count("reserve"), 2);
    assert_eq!(f.runtime.count("apply"), 1);
    let state = f.runtime.state.lock().unwrap();
    let [first, second] = state.dispatched.as_slice() else {
        panic!("expected two dispatches")
    };
    assert_ne!(first.request_id, second.request_id);
    assert_eq!(first.expected_generation, second.expected_generation);
    assert_eq!(
        first.logical_workdir_attachments,
        second.logical_workdir_attachments
    );
}

#[tokio::test]
async fn lost_reserve_ack_with_failed_exact_read_is_unconfirmed_and_never_applies_or_releases() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("unconfirmed-reserve").await;
    {
        let mut state = f.runtime.state.lock().unwrap();
        state.lose_reserve_ack = true;
        state.operation_unavailable = true;
    }
    let result = f.change(&mutation).await;
    assert!(matches!(result.state, OperationState::Unknown { .. }));
    let failure = result.failure.unwrap();
    assert_eq!(failure.stage, ChangeStage::Reservation);
    assert_eq!(failure.cause, ChangeCause::Control(Cause::TransportFailed));
    assert_eq!(failure.confirmed, None);
    assert_eq!(
        result.current_connection,
        confirmed(mutation.expected_connection.clone())
    );
    assert_eq!(f.runtime.count("reserve"), 1);
    assert_eq!(f.runtime.count("apply"), 0);
    assert_eq!(f.runtime.count("settle"), 0);
    let state = f.runtime.state.lock().unwrap();
    assert_eq!(state.observed, state.dispatched);
    assert_eq!(state.reservations.len(), 1);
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
async fn another_subject_and_former_body_cannot_use_managed_workdir_routes() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("owner-only-operation").await;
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
            "former body must not regain managed Workdir authority: {status} {body}"
        );
    }
    assert_eq!(f.runtime.calls(), calls);
}

#[tokio::test]
async fn prepared_source_requires_exact_active_child_and_does_not_publish_the_link() {
    let f = Arc::new(Fixture::new(true).await);
    let before = f.ticket_snapshot();
    let mutation = f.upgrade("prepared-source-proof").await;
    let canonical = f.current_link("checkout");
    let (started, admitted) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    f.runtime.state.lock().unwrap().on_reserve = Some(Box::new(move |child| {
        started.send(child.clone()).unwrap();
        wait.recv_timeout(LIMIT)
            .expect("source assertions finish before reserve ACK");
    }));
    let changing = tokio::spawn({
        let f = f.clone();
        let mutation = mutation.clone();
        async move { f.change(&mutation).await }
    });
    let child = tokio::time::timeout(LIMIT, admitted)
        .await
        .unwrap()
        .unwrap();
    let mut changed = child.clone();
    changed.logical_workdir_attachments.clear();
    for (caller, request) in [(&f.source, child.clone()), (&f.child, changed)] {
        let (status, body) = f.source_proof(caller, request).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }
    let (status, body) = f.source_callback(&f.child, child.clone(), false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.is_null(),
        "validation-only must not open a Workdir session"
    );
    assert!(f.api.workdir_sessions.lock().unwrap().prepared.is_empty());
    let (status, body) = f.source_proof(&f.child, child.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let proof: server_api::worker_workdirs::ManagedWorkerWorkdirPreparedSource =
        serde_json::from_value(body).unwrap();
    assert_eq!(
        proof.connection,
        mutation.prepared_connection(&child.request_id).unwrap()
    );
    assert_eq!(proof.previous_connection.as_ref(), Some(&canonical));
    assert_eq!(
        f.current_link("checkout"),
        canonical,
        "callback does not publish the link"
    );
    assert_eq!(f.runtime.count("apply"), 0);
    f.runtime.assert_no_history();
    resume.send(()).unwrap();
    let applied = tokio::time::timeout(LIMIT, changing)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(applied.state, OperationState::Applied { .. }));
    assert_eq!(f.current_link("checkout"), proof.connection);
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
        request(&f.api, dispatch(canonical.connection_id)).await.0,
        StatusCode::CONFLICT,
        "old lifetime cannot reach the replacement provider"
    );
    assert_eq!(
        f.source_proof(&f.child, child).await.0,
        StatusCode::CONFLICT,
        "a completed dispatch cannot reopen its source"
    );
    assert_eq!(f.ticket_snapshot(), before);
}

#[tokio::test]
async fn reservation_refusal_closes_only_the_new_unpublished_source() {
    let f = Arc::new(Fixture::new(true).await);
    let mutation = f.upgrade("prepared-source-refused").await;
    let before = f.current_link("checkout");
    let (prepared_tx, started) = tokio::sync::oneshot::channel();
    let (continue_tx, wait) = std::sync::mpsc::channel();
    {
        let mut runtime = f.runtime.state.lock().unwrap();
        runtime.refuse_after_callback = true;
        runtime.on_reserve = Some(Box::new(move |child| {
            prepared_tx.send(child.clone()).unwrap();
            wait.recv_timeout(LIMIT).unwrap();
        }));
    }
    let changing = tokio::spawn({
        let f = f.clone();
        async move { f.change(&mutation).await }
    });
    let child = tokio::time::timeout(LIMIT, started).await.unwrap().unwrap();
    let (status, body) = f.source_proof(&f.child, child).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let proof: server_api::worker_workdirs::ManagedWorkerWorkdirPreparedSource =
        serde_json::from_value(body).unwrap();
    let key = (f.child.clone(), proof.connection.connection_id);
    assert!(
        f.api
            .workdir_sessions
            .lock()
            .unwrap()
            .prepared
            .contains_key(&key)
    );
    continue_tx.send(()).unwrap();
    let result = tokio::time::timeout(LIMIT, changing)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(result.state, OperationState::Failed { ref reason } if reason == "reservation_rejected")
    );
    let failure = result.failure.unwrap();
    assert_eq!(
        failure.confirmed,
        Some(RuntimeCheckpoint::ReservationRejected)
    );
    assert_eq!(
        failure.cause,
        ChangeCause::Control(Cause::ExecutionRejected)
    );
    assert_eq!(
        result.current_connection,
        Some(CurrentConnectionObservation::Confirmed {
            connection: Some(before.clone()),
        })
    );
    assert_eq!(f.current_link("checkout"), before);
    assert!(
        !f.api
            .workdir_sessions
            .lock()
            .unwrap()
            .prepared
            .contains_key(&key)
    );
    assert_eq!(f.runtime.count("apply"), 0);
}

async fn spawn_child(f: &Fixture, operation: &str, workdir: Option<&str>) -> (StatusCode, Value) {
    let attachments: Vec<_> = workdir
        .into_iter()
        .map(|id| json!({"alias":"checkout", "working_directory_id":id}))
        .collect();
    let assignment = test_operation_assignment(&f.api, &["filesystem.read", "filesystem.write"]);
    let body = json!({"runtime_id":f.runtime.runtime_id(), "display_name":"Competing child",
        "profile":"builtin:coder", "initial_submit":[], "workdir_attachments":attachments,
        "feature_connections":[], "control_operation_id":operation,
        "authorization":{"kind":"assignment","assignment":assignment}});
    request(
        &f.api,
        runtime_source_request(
            &f.identity,
            Some(&f.source.worker_id),
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers"),
            serde_json::to_vec(&body).unwrap(),
        ),
    )
    .await
}

#[tokio::test]
async fn workdir_destination_claim_excludes_other_worker_and_ordinary_spawn_through_commit() {
    let mut fixture = Fixture::new(true).await;
    // The fast API fixture seeds its primary store with a raw connection.
    // Use independent Host-managed handles for the canonical catalog as in production.
    fixture.api.store = Arc::new(
        SqliteWorkspaceStore::open(&fixture.api.config.database_path)
            .unwrap()
            .with_db_executor(fixture.api.store.db_executor()),
    );
    let f = Arc::new(fixture);
    let (status, child) = spawn_child(&f, "other-child", None).await;
    assert_eq!(status, StatusCode::OK, "{child}");
    let other = Target {
        runtime_id: child["runtime_id"].as_str().unwrap().into(),
        worker_id: child["worker_id"].as_str().unwrap().into(),
    };
    let detach = Mutation {
        operation_id: "free-destination".into(),
        target: f.target(),
        alias: "docs".into(),
        expected_connection: f.inspect("docs").await.connection,
        desired: None,
    };
    assert!(matches!(
        f.change(&detach).await.state,
        OperationState::Applied { connection: None }
    ));

    let a = Mutation {
        operation_id: "replace-to-free-destination".into(),
        target: f.target(),
        alias: "checkout".into(),
        expected_connection: f.inspect("checkout").await.connection,
        desired: Some(Desired {
            working_directory_id: f.docs.clone(),
            capabilities: Caps::READ_ONLY,
        }),
    };
    let mut b = Mutation {
        operation_id: "compete-for-destination".into(),
        target: other.clone(),
        alias: "checkout".into(),
        expected_connection: None,
        desired: a.desired.clone(),
    };
    let counts = (
        f.runtime.count("reserve"),
        f.runtime.count("apply"),
        f.runtime.count("settle"),
    );
    let (enter, held) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    f.runtime.state.lock().unwrap().on_apply = Some(Box::new(move || {
        enter.send(()).unwrap();
        wait.recv_timeout(LIMIT).unwrap();
    }));
    let winner = tokio::spawn({
        let f = f.clone();
        let a = a.clone();
        async move { f.change(&a).await }
    });
    tokio::time::timeout(LIMIT, held).await.unwrap().unwrap();
    assert_eq!(Some(f.current_link("checkout")), a.expected_connection);

    let refused = tokio::time::timeout(LIMIT, f.change(&b)).await.unwrap();
    assert!(
        matches!(refused.state, OperationState::Failed { ref reason } if reason == "connection_admission_refused")
    );
    assert_eq!(
        refused.failure.unwrap().cause,
        ChangeCause::Control(Cause::ExecutionRejected)
    );
    assert_eq!(
        refused.current_connection,
        Some(CurrentConnectionObservation::Confirmed { connection: None })
    );
    let direct = f.api.store.attach_worker_workdir(&WorkerWorkdirLinkRecord {
        workspace_id: TEST_WORKSPACE_ID.into(),
        worker: RuntimeWorkerRef::new(&other.runtime_id, &other.worker_id),
        alias: "checkout".into(),
        connection_id: String::new(),
        workdir_id: f.docs.clone(),
        capabilities: Caps::READ_ONLY,
        linked_at: now_registry_timestamp(),
        unlinked_at: None,
    });
    assert!(
        matches!(direct, Err(Error::WorkdirAttachmentConflict(ref detail))
        if detail.contains("busy changing its connection")),
        "{direct:?}"
    );
    let spawn_before = f.runtime.inner.spawn_requests().len();
    let (status, body) =
        tokio::time::timeout(LIMIT, spawn_child(&f, "spawn-during-apply", Some(&f.docs)))
            .await
            .unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body.to_string().contains("busy changing its connection"),
        "{body}"
    );
    assert_eq!(f.runtime.inner.spawn_requests().len(), spawn_before);
    assert_eq!(
        (
            f.runtime.count("reserve"),
            f.runtime.count("apply"),
            f.runtime.count("settle")
        ),
        (counts.0 + 1, counts.1 + 1, counts.2)
    );
    release.send(()).unwrap();
    let success = tokio::time::timeout(LIMIT, winner).await.unwrap().unwrap();
    let OperationState::Applied {
        connection: Some(winning_link),
    } = success.state
    else {
        panic!("{success:?}");
    };
    assert_eq!(winning_link.working_directory_id, f.docs);

    // The losing Worker owns no reservation; it can attach the Workdir released
    // by the winner, then disconnect without touching the winner's new link.
    b.operation_id = "loser-attaches-released-workdir".into();
    b.desired.as_mut().unwrap().working_directory_id = f.main.clone();
    let next = f.change(&b).await;
    let OperationState::Applied {
        connection: Some(link),
    } = next.state
    else {
        panic!("{next:?}");
    };
    b.operation_id = "loser-detaches-its-own-connection".into();
    b.expected_connection = Some(link);
    b.desired = None;
    assert!(matches!(
        f.change(&b).await.state,
        OperationState::Applied { connection: None }
    ));
    assert_eq!(f.inspect("checkout").await.connection, Some(winning_link));
    assert!(f.runtime.state.lock().unwrap().reservations.is_empty());
}

#[tokio::test]
async fn ordinary_self_detach_holds_admission_through_refused_sync_and_restore() {
    let mut fixture = Fixture::new(true).await;
    let path = &fixture.api.config.database_path;
    // Use independent Host-managed handles for the catalog and SQL observations.
    fixture.api.store = Arc::new(
        SqliteWorkspaceStore::open(path)
            .unwrap()
            .with_db_executor(fixture.api.store.db_executor()),
    );
    let observer = SqliteWorkspaceStore::open(path).unwrap();
    let f = Arc::new(fixture);
    let (status, body) = spawn_child(&f, "self-detach-competitor", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let other = RuntimeWorkerRef::new(
        body["runtime_id"].as_str().unwrap(),
        body["worker_id"].as_str().unwrap(),
    );
    assert!(matches!(
        f.change(&Mutation {
            operation_id: "free-competitor-starting-workdir".into(),
            target: f.target(),
            alias: "docs".into(),
            expected_connection: f.inspect("docs").await.connection,
            desired: None,
        })
        .await
        .state,
        OperationState::Applied { connection: None }
    ));
    let mut compete = Mutation {
        operation_id: "attach-competitor-starting-workdir".into(),
        target: Target {
            runtime_id: other.runtime_id.clone(),
            worker_id: other.worker_id.clone(),
        },
        alias: "checkout".into(),
        expected_connection: None,
        desired: Some(Desired {
            working_directory_id: f.docs.clone(),
            capabilities: Caps::READ_ONLY,
        }),
    };
    let starting = f.change(&compete).await;
    let OperationState::Applied {
        connection: Some(other_original),
    } = starting.state
    else {
        panic!("{starting:?}");
    };
    compete.operation_id = "compete-during-ordinary-detach".into();
    compete.expected_connection = Some(other_original);
    compete.desired.as_mut().unwrap().working_directory_id = f.main.clone();

    let original = observer
        .latest_workdir_worker_link(TEST_WORKSPACE_ID, &f.main)
        .unwrap()
        .unwrap();
    assert_eq!(original.worker, f.child);
    assert!(original.unlinked_at.is_none());
    let owner_runtime = f.runtime.inner.logical_attachments(&f.child.worker_id);
    let other_runtime = f.runtime.inner.logical_attachments(&other.worker_id);
    let other_links = observer
        .list_worker_workdir_links(TEST_WORKSPACE_ID, &other)
        .unwrap();
    let detach_request = |f: &Fixture, link: &WorkerWorkdirLinkRecord| {
        runtime_source_request(
            &f.identity,
            Some(&f.child.worker_id),
            "DELETE",
            &format!(
                "/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-attachments/{}?expected_connection_id={}",
                link.alias, link.connection_id,
            ),
            Vec::new(),
        )
    };
    let dispatch_counts = || ["reserve", "apply", "settle"].map(|name| f.runtime.count(name));
    let assert_no_reservations = || {
        assert!(f.runtime.state.lock().unwrap().reservations.is_empty());
        let reservations = observer
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT count(*) FROM worker_workdir_attachment_reservations",
                    [],
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .unwrap();
        assert_eq!(reservations, 0);
    };
    let before = dispatch_counts();
    let replaces = f.runtime.count("legacy_replace");
    let (enter, held) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let owner_id = f.child.worker_id.clone();
    f.runtime.state.lock().unwrap().on_refused_replace =
        Some(Box::new(move |worker, attachments| {
            assert_eq!(worker, owner_id);
            assert!(attachments.is_empty());
            enter.send(()).unwrap();
            wait.recv_timeout(LIMIT).unwrap();
        }));
    let detach = tokio::spawn({
        let f = f.clone();
        let req = detach_request(&f, &original);
        async move { request(&f.api, req).await }
    });
    tokio::time::timeout(LIMIT, held).await.unwrap().unwrap();
    let mut unlinked = observer
        .latest_workdir_worker_link(TEST_WORKSPACE_ID, &f.main)
        .unwrap()
        .unwrap();
    assert!(
        unlinked.unlinked_at.take().is_some(),
        "SQL unlink precedes sync"
    );
    assert_eq!(unlinked, original);
    assert_eq!(
        f.runtime.inner.logical_attachments(&f.child.worker_id),
        owner_runtime
    );

    let refused = f.change(&compete).await;
    assert!(
        matches!(refused.state, OperationState::Failed { ref reason } if reason == "connection_admission_refused"),
        "{refused:?}"
    );
    let failure = refused.failure.unwrap();
    assert_eq!(failure.stage, ChangeStage::ResourceRecheck);
    assert_eq!(
        failure.cause,
        ChangeCause::Control(Cause::ExecutionRejected)
    );
    assert_eq!(
        refused.current_connection,
        confirmed(compete.expected_connection.clone())
    );
    assert_eq!(
        dispatch_counts(),
        before,
        "loser never reaches Reserve or Apply"
    );
    assert_no_reservations();

    release.send(()).unwrap();
    let (status, body) = tokio::time::timeout(LIMIT, detach).await.unwrap().unwrap();
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["detail"], Cause::PersistenceFailed.explanation());
    assert_eq!(f.runtime.count("legacy_replace"), replaces + 1);
    assert_eq!(
        observer
            .list_workdir_worker_links(TEST_WORKSPACE_ID, &f.main)
            .unwrap(),
        vec![original.clone()],
        "compensation restores the exact old lifetime"
    );
    assert_eq!(
        observer
            .list_worker_workdir_links(TEST_WORKSPACE_ID, &other)
            .unwrap(),
        other_links
    );
    assert_eq!(
        f.runtime.inner.logical_attachments(&f.child.worker_id),
        owner_runtime
    );
    assert_eq!(
        f.runtime.inner.logical_attachments(&other.worker_id),
        other_runtime
    );
    assert_no_reservations();

    let (status, body) = request(&f.api, detach_request(&f, &original)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["attached"], false);
    compete.operation_id = "attach-after-successful-ordinary-detach".into();
    let successor = f.change(&compete).await;
    let OperationState::Applied {
        connection: Some(link),
    } = successor.state
    else {
        panic!("{successor:?}");
    };
    assert_eq!(link.working_directory_id, f.main);
    assert_ne!(link.connection_id, original.connection_id);
    let successor_runtime = f.runtime.inner.logical_attachments(&other.worker_id);
    assert_eq!(successor_runtime.len(), 1);
    assert_eq!(successor_runtime[0].working_directory_id, f.main);

    // The fixture has no retention Runtime, but can exercise real catalog deletion.
    WorkerRemovalService::new(&f.api)
        .commit_catalog_removal(&f.child)
        .unwrap();
    assert!(
        observer
            .get_worker_registry(TEST_WORKSPACE_ID, &f.child)
            .unwrap()
            .is_none()
    );
    let links = observer
        .list_workdir_worker_links(TEST_WORKSPACE_ID, &f.main)
        .unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].worker, other);
    assert_eq!(links[0].connection_id, link.connection_id);
    assert_eq!(
        f.runtime.inner.logical_attachments(&other.worker_id),
        successor_runtime
    );
    assert_no_reservations();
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
async fn legacy_status_is_read_only_and_evidence_distinguishes_receipt_from_read_failure() {
    use sha2::{Digest, Sha256};

    let f = Fixture::new(true).await;
    let mutation = f.upgrade("legacy-change").await;
    let saved = Operation {
        workspace_id: TEST_WORKSPACE_ID.into(),
        request: mutation.clone(),
        state: OperationState::Unknown {
            reason: "application_unknown".into(),
        },
        failure: None,
        runtime_observation: None,
        current_connection: None,
    };
    // A historical row encoded exactly as the old writer encoded it. No
    // Change/Apply is used to produce historical Status/Evidence input.
    let source = serde_json::to_string(&("subject", TEST_WORKSPACE_ID, &f.subject)).unwrap();
    let encoded =
        serde_json::to_vec(&(TEST_WORKSPACE_ID, &source, &mutation.operation_id)).unwrap();
    let digest = Sha256::digest(encoded)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let child = WorkerWorkdirAttachmentsOperationRequest {
        request_id: format!("managed-workdir:{digest}"),
        expected_generation: "generation:0".into(),
        logical_workdir_attachments: vec![runtime_api::LogicalWorkdirAttachment {
            alias: workdir::WorkdirAttachmentAlias::new(mutation.alias.clone()).unwrap(),
            working_directory_id: f.main.clone(),
            capabilities: mutation.desired.as_ref().unwrap().capabilities,
        }],
    };
    f.api.config_store.with_conn(|conn| {
        conn.execute(
            "INSERT INTO managed_worker_workdir_operations
                (workspace_id, operation_id, source_namespace, request_json, runtime_request_json, state_json)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![TEST_WORKSPACE_ID, mutation.operation_id, source,
                serde_json::to_string(&mutation).unwrap(), serde_json::to_string(&child).unwrap(),
                serde_json::to_string(&saved.state).unwrap()],
        )?;
        Ok(())
    }).unwrap();
    f.runtime.state.lock().unwrap().receipts.push((
        f.child.worker_id.clone(),
        WorkerWorkdirAttachmentsOperationReceipt {
            worker_ref: runtime_api::WorkerRef {
                worker_id: f.child.worker_id.parse().unwrap(),
            },
            request: child.clone(),
            resulting_generation: "generation:1".into(),
        },
    ));
    let before = f.runtime.calls();
    assert_eq!(f.status(&mutation).await, Some(saved.clone()));
    assert_eq!(
        f.runtime.calls(),
        before,
        "legacy Status does not consult Runtime"
    );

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
    for unavailable in [false, true] {
        f.runtime.state.lock().unwrap().operation_unavailable = unavailable;
        let (status, body) = f
            .public(
                &f.source,
                "evidence",
                json!({"target":mutation.target,"change_operation_id":mutation.operation_id}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let change = &body["change"];
        assert_eq!(change["checkpoint"], "application_unknown", "{body}");
        let observation: ChangeObservation =
            serde_json::from_value(change["runtime_observation"].clone()).unwrap();
        assert_eq!(
            observation,
            if unavailable {
                ChangeObservation::Unavailable {
                    cause: Cause::TransportFailed,
                }
            } else {
                ChangeObservation::Confirmed {
                    checkpoint: RuntimeCheckpoint::AppliedReleaseUnconfirmed,
                }
            }
        );
        assert!(!body.to_string().contains("generation"));
    }
    assert_eq!(f.status(&mutation).await, Some(saved));
    assert_eq!(
        f.runtime.state.lock().unwrap().observed,
        [child.clone(), child]
    );
    assert_eq!(f.runtime.count("reserve"), 0);
    assert_eq!(f.runtime.count("apply"), 0);
    assert_eq!(f.runtime.count("settle"), 0);
    assert_eq!(
        Some(f.current_link("checkout")),
        mutation.expected_connection
    );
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
async fn signed_loss_of_control_during_apply_conceals_live_result() {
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
    assert!(f.status(&mutation).await.is_none());
    assert_eq!(
        Some(f.current_link("checkout")),
        mutation.expected_connection
    );
    assert_eq!(f.runtime.count("apply"), 1);
    assert_eq!(f.runtime.count("settle"), 0);
    f.runtime.assert_no_history();
}

#[tokio::test]
async fn lost_apply_ack_without_a_valid_exact_receipt_never_commits_or_releases() {
    for wrong_receipt in [false, true] {
        let f = Fixture::new(true).await;
        let mutation = f.upgrade("unconfirmed-apply").await;
        {
            let mut state = f.runtime.state.lock().unwrap();
            state.lose_apply_ack = true;
            state.wrong_receipt = wrong_receipt;
            state.operation_unavailable = !wrong_receipt;
        }
        let result = f.change(&mutation).await;
        assert!(matches!(result.state, OperationState::Unknown { .. }));
        let failure = result.failure.unwrap();
        assert_eq!(failure.stage, ChangeStage::Application);
        assert_eq!(failure.cause, ChangeCause::Control(Cause::TransportFailed));
        assert_eq!(
            result.current_connection,
            Some(CurrentConnectionObservation::Unconfirmed {
                cause: Cause::ExecutionRejected,
            }),
            "the old catalog link disagrees with current Runtime, not confirmed absent"
        );
        assert_eq!(
            Some(f.current_link("checkout")),
            mutation.expected_connection
        );
        assert_eq!(f.runtime.count("reserve"), 1);
        assert_eq!(f.runtime.count("apply"), 1);
        assert_eq!(f.runtime.count("settle"), 0);
        let state = f.runtime.state.lock().unwrap();
        assert_eq!(state.observed, state.dispatched);
        assert_eq!(state.reservations.len(), 1);
    }
}

#[tokio::test]
async fn successful_dispatch_and_failed_current_read_are_reported_separately() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("current-read-unavailable").await;
    let state = f.runtime.state.clone();
    f.runtime.state.lock().unwrap().on_apply = Some(Box::new(move || {
        state.lock().unwrap().attachments_unavailable = true;
    }));
    let result = f.change(&mutation).await;
    let link = f.current_link("checkout");
    assert_eq!(
        result.state,
        OperationState::Applied {
            connection: Some(link.clone())
        }
    );
    assert!(
        result.failure.is_none(),
        "current read did not fail dispatch"
    );
    assert_eq!(
        result.current_connection,
        Some(CurrentConnectionObservation::Unconfirmed {
            cause: Cause::TransportFailed,
        })
    );
    f.runtime.state.lock().unwrap().attachments_unavailable = false;
    assert_eq!(f.inspect("checkout").await.connection, Some(link));
    assert_eq!(f.runtime.count("reserve"), 1);
    assert_eq!(f.runtime.count("apply"), 1);
    assert_eq!(f.runtime.count("settle"), 1);
    assert_eq!(f.runtime.count("observe_operation"), 0);
}

#[tokio::test]
async fn application_rejection_preserves_cause_and_confirms_unchanged_current_link() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("apply-rejected").await;
    f.runtime.state.lock().unwrap().application_failure =
        Some(host::RuntimeOperationStatus::Rejected);
    let result = f.change(&mutation).await;
    assert!(matches!(result.state, OperationState::Failed { .. }));
    let failure = result.failure.unwrap();
    assert_eq!(failure.stage, ChangeStage::Application);
    assert_eq!(
        failure.cause,
        ChangeCause::Control(Cause::AuthorizationFailed)
    );
    assert_eq!(
        result.current_connection,
        confirmed(mutation.expected_connection.clone())
    );
    assert_eq!(f.runtime.count("apply"), 1);
    assert!(f.runtime.state.lock().unwrap().receipts.is_empty());
}

#[tokio::test]
async fn settlement_failure_reports_committed_link_without_saving_a_pending_operation() {
    let f = Fixture::new(true).await;
    let mutation = f.upgrade("settle-unavailable").await;
    f.runtime.state.lock().unwrap().fail_settlement = true;
    let result = f.change(&mutation).await;
    let link = f.current_link("checkout");
    assert_eq!(
        result.state,
        OperationState::Settling {
            connection: Some(link.clone())
        }
    );
    assert_eq!(result.current_connection, confirmed(Some(link)));
    let failure = result.failure.unwrap();
    assert_eq!(failure.stage, ChangeStage::Settlement);
    assert_eq!(
        failure.confirmed,
        Some(RuntimeCheckpoint::AppliedReleaseUnconfirmed)
    );
    assert!(f.status(&mutation).await.is_none());
    assert_eq!(f.runtime.count("apply"), 1);
    assert_eq!(f.runtime.count("settle"), 1);
    assert_eq!(f.runtime.state.lock().unwrap().reservations.len(), 1);
}
