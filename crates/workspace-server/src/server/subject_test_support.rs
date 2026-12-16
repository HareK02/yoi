// Synchronous fixtures call the Subject owner domain with an authenticated owner
// context and the same native lifecycle/catalog guards as the HTTP adapter.
fn set_test_subject_policy_as_owner(
    api: &WorkspaceApi,
    subject: &str,
    execution: feature_permissions::PermissionAssignment,
    delegation: feature_permissions::PermissionAssignment,
) -> server_api::authorization::CurrentSubjectPolicy {
    use server_api::subject_policy::{
        SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation,
    };
    let context = server_request_context(
        Some(test_owner_actor()),
        None,
        None,
        None,
        &HeaderMap::new(),
    );
    let actor = subject_authorization::administration_actor(&context).unwrap();
    let native = open_subjektiv_store(api).unwrap();
    let identity = native.database_identity().unwrap();
    native
        .with_permission_authority_guard(&identity, |authority| {
            authority.require_subject(subject)?;
            let registry = api.permission_registry.read().unwrap();
            let (expected_change_id, _) = api
                .config_store
                .subject_permission_policy_state(api.workspace_id(), subject)
                .unwrap();
            let saved = api
                .config_store
                .mutate_subject_permission_policy(
                    api.workspace_id(),
                    &actor.account_id,
                    subject,
                    &SubjectPermissionPolicyMutation {
                        operation_id: Uuid::now_v7().to_string(),
                        expected_change_id,
                        action: SubjectPermissionPolicyAction::Replace {
                            execution,
                            delegation,
                        },
                    },
                    registry.host(),
                )
                .unwrap();
            Ok(saved
                .policy
                .expect("owner replacement installs a current policy"))
        })
        .unwrap()
}

fn test_operation_assignment(
    api: &WorkspaceApi,
    operations: &[&str],
) -> feature_permissions::PermissionAssignment {
    use feature_permissions::{NamespacePermissions, PermissionKey, PermissionReference};
    let catalog = api.permission_registry.read().unwrap().host().catalog();
    feature_permissions::PermissionAssignment {
        grants: operations
            .iter()
            .map(|operation| {
                let key = PermissionKey::parse(*operation).unwrap();
                let namespace = catalog
                    .namespaces
                    .iter()
                    .find(|namespace| {
                        namespace
                            .declaration
                            .permissions
                            .iter()
                            .any(|permission| permission.key == key)
                    })
                    .unwrap_or_else(|| panic!("undeclared fixture operation: {operation}"));
                PermissionReference::Namespace(NamespacePermissions {
                    namespace: namespace.namespace.clone(),
                    keys: vec![key],
                })
            })
            .collect(),
        ..Default::default()
    }
}

fn ensure_test_subject(api: &WorkspaceApi) -> String {
    let store = open_subjektiv_store(api).unwrap();
    if let Some(subject) = store
        .list_subjects(100)
        .unwrap()
        .items
        .into_iter()
        .find(|subject| subject.role.as_str() == "subject-fixture")
    {
        return subject.id;
    }
    let subject = store
        .create_subject_with_behavior(
            crate::subjektiv::SubjectRole::new("subject-fixture").unwrap(),
            "Distinguish delivery from processing.".into(),
        )
        .unwrap();
    set_test_subject_policy_as_owner(
        api,
        &subject.id,
        test_operation_assignment(
            api,
            &[
                "session.record",
                "journal.recording.request",
                "memory.query",
                "memory.read",
                "memory.changes.list",
                "journal.text.read",
                "journal.operation.list",
                "journal.entry.create",
            ],
        ),
        Default::default(),
    );
    subject.id
}

async fn create_test_subject_body(
    api: &WorkspaceApi,
    runtime_id: &str,
    subject_id: &str,
) -> RuntimeWorkerRef {
    let Json(created) = create_workspace_worker_as_owner(
        State(api.clone()),
        HeaderMap::new(),
        Json(CreateWorkspaceWorkerRequest {
            runtime_id: runtime_id.into(),
            display_name: "Fixture Subject".into(),
            singleton_key: None,
            profile: Some("builtin:companion".into()),
            initial_submit: vec![],
            workdir_attachments: vec![],
            feature_connections:
                crate::server::subjektiv_worker_initialization::subject_connection(
                    subject_id.into(),
                )
                .unwrap(),
            control_operation_id: Some(uuid::Uuid::now_v7().to_string()),
            authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: None,
            },
        }),
    )
    .await
    .unwrap();
    RuntimeWorkerRef::new(created.runtime_id, created.worker_id)
}

// Test-only Subject lifetime support. Session metadata and Host writer binding
// are real; the deterministic executor substitutes only the Controller protocol.
// Tests requiring real Controller release use the connected Runtime suites.
async fn subject_test_api_with_recording_backend(
    root: impl Into<PathBuf>,
) -> (WorkspaceApi, Arc<DeterministicExecutionBackend>) {
    let (api, execution) = test_api_with_recording_backend(root).await;
    execution
        .subject_release_enabled
        .store(true, std::sync::atomic::Ordering::SeqCst);
    (api, execution)
}

// Current Subject fixtures select operation keys through the owner domain.
// Ticket/Workdir limits belong to their domain grants, not the shared config.
fn extend_test_subject_operations(api: &WorkspaceApi, subject: &str, operations: &[&str]) {
    let previous = api
        .config_store
        .current_subject_permission_policy(api.workspace_id(), subject)
        .unwrap()
        .expect("subject fixture has an explicit current policy");
    assert!(
        previous.legacy_constraints.is_none(),
        "legacy migration fixtures require their original scoped authority"
    );
    let mut execution = previous.execution.clone();
    for permission in test_operation_assignment(api, operations).grants {
        if !execution.grants.contains(&permission) {
            execution.grants.push(permission);
        }
    }
    if execution == previous.execution {
        return;
    }
    let saved = set_test_subject_policy_as_owner(
        api,
        subject,
        execution.clone(),
        previous.delegation.clone(),
    );
    assert_eq!(saved.execution, execution);
    assert_eq!(saved.delegation, previous.delegation);
}

fn bootstrap_test_subject_session(api: &WorkspaceApi, worker: &RuntimeWorkerRef) {
    use server_api::authorization::PermissionResource;
    use session_store::WorkerMetadataStore;
    assert_eq!(worker.runtime_id, EMBEDDED_WORKER_RUNTIME_ID);
    let lease = api
        .store
        .require_current_worker_singleton_owner(api.workspace_id(), worker)
        .unwrap()
        .unwrap();
    let subject = lease.key.strip_prefix(SUBJEKTIV_SINGLETON_PREFIX).unwrap();
    extend_test_subject_operations(
        api,
        subject,
        &["session.record", "journal.recording.request"],
    );
    let name = format!("worker-runtime-{}", worker.worker_id);
    let aggregate = session_store::worker_metadata::WorkerAggregateStore::new(
        api.config
            .embedded_runtime_store_root
            .join("workers")
            .join(&worker.worker_id),
        &name,
    )
    .unwrap();
    let metadata = aggregate.read_read_only().unwrap();
    let session = if let Some(active) = metadata.as_ref().and_then(|m| m.active.as_ref()) {
        active.session_id
    } else {
        let session = session_store::new_session_id();
        let mut metadata =
            metadata.unwrap_or_else(|| session_store::WorkerMetadata::new(&name, None));
        metadata.active = Some(session_store::WorkerActiveSegmentRef::pending_segment(
            session,
        ));
        aggregate
            .write(&metadata.with_workspace_id(api.workspace_id()))
            .unwrap();
        session
    };
    subject_authorization::authorize(
        api,
        worker,
        &server_api::authorization::OperationAuthorizationRequest {
            operation: "session.record".into(),
            resource: PermissionResource::Subject {
                workspace_id: api.workspace_id().into(),
                subject_id: subject.into(),
            },
        },
    )
    .unwrap();
    subjektiv_journal::bind_host_session(
        api,
        crate::subjektiv::SubjectSessionAttribution::new(
            subject,
            &worker.runtime_id,
            &worker.worker_id,
            session.to_string(),
        )
        .unwrap(),
    )
    .unwrap();
}

impl DeterministicExecutionBackend {
    fn release_subject_controller(
        &self,
        request: &runtime_api::SubjectReleaseRequest,
    ) -> std::result::Result<runtime_api::SubjectReleaseResponse, String> {
        use runtime_api::{SubjectReleaseAction as A, SubjectReleaseState as S};
        if !self
            .subject_release_enabled
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(
                "deterministic backend has no actual Subject Controller release support".into(),
            );
        }
        let worker = worker_runtime::identity::WorkerRef::new(request.worker_id);
        let execution = self
            .contexts
            .lock()
            .unwrap()
            .get(&worker)
            .cloned()
            .ok_or("Subject execution is absent; no disconnect proof")?;
        let mut saved = execution.subject_release.lock().unwrap();
        if let Some((prior, state)) = saved.as_ref() {
            if *state != S::Cancelled
                && (prior.binding_id != request.binding_id
                    || prior.operation_id != request.operation_id
                    || prior.workspace_id != request.workspace_id)
            {
                return Err("another Subject release owns this execution".into());
            }
        }
        let state = match request.action {
            A::Observe => panic!("observation must not reach the Controller"),
            A::Reserve => {
                if saved.as_ref().is_some_and(|(p, s)| {
                    p.operation_id == request.operation_id && *s == S::Cancelled
                }) {
                    return Err("cancelled Subject release cannot rearm".into());
                }
                if execution.state.lock().unwrap().state != protocol::WorkerState::Idle
                    || execution.method_rx.lock().unwrap().is_none()
                {
                    return Err("mock execution cannot reserve its live Idle receiver".into());
                }
                S::Reserved
            }
            A::Cancel => S::Cancelled,
            A::Disconnect => {
                if !saved.as_ref().is_some_and(|(p, s)| {
                    p.operation_id == request.operation_id
                        && p.binding_id == request.binding_id
                        && matches!(s, S::Reserved | S::Disconnected)
                }) {
                    return Err("Subject disconnect has no exact receiver reservation".into());
                }
                // Disconnect fences new mutations in dispatch; it is not Stop.
                // Keep the receiver alive for canonical Shutdown and scope drain.
                S::Disconnected
            }
        };
        *saved = Some((request.clone(), state));
        Ok(runtime_api::SubjectReleaseResponse {
            binding_id: request.binding_id.clone(),
            operation_id: request.operation_id.clone(),
            state,
            recording_scope: None,
        })
    }
}
