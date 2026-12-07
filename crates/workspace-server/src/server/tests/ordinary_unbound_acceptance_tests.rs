//! Legacy registry persistence is fixture setup, not execution authority.
//! Real SQLite readers, installed QueryTicket, signed RouterClient and Host
//! authorization are connected; only response observation is added. No model or
//! Runtime execution is substituted for the protected operation.
use super::*;

// Observe the real signed transport response without replacing Host decisions.
#[derive(Debug)]
struct ObservedAuthorizationClient {
    inner: RouterClient,
    responses: Mutex<Vec<(String, u16, Value)>>,
}

impl WorkspaceClient for ObservedAuthorizationClient {
    fn workspace_id(&self) -> Option<&str> {
        self.inner.workspace_id()
    }
    fn kind(&self) -> &str {
        self.inner.kind()
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> std::result::Result<WorkspaceResponse, WorkspaceClientError> {
        let path = request.path.clone();
        let response = self.inner.execute(request)?;
        self.responses.lock().unwrap().push((
            path,
            response.status,
            serde_json::from_str(&response.body).unwrap(),
        ));
        Ok(response)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_unbound_query_tool_denies_at_host_without_ticket_list_or_default_rebinding() {
    use workdir::authorization::{
        HostAuthorizationClassification as Classification, HostAuthorizationReason as Reason,
        HostAuthorizationVerification as Verification,
    };

    let root = tempfile::tempdir().unwrap();
    let config = test_server_config(root.path());
    let store = Arc::new(SqliteWorkspaceStore::open_for_test(&config.database_path).unwrap());
    seed_test_registered_workspace(store.as_ref(), &config)
        .await
        .unwrap();
    let mut api = WorkspaceApi::new_for_test(config, store).await.unwrap();
    configure_worker_default(
        &api,
        "unbound-tool-nonempty-default",
        r#"{
        sets = [{ id = "ordinary-reader"; namespaces = [{ namespace = "ticket"; keys = ["ticket.query", "ticket.read"]; }]; }];
        worker_default = { sets = ["ordinary-reader"]; };
    }"#,
    );
    let worker = RuntimeWorkerRef::new("unbound-query-tool-runtime", Uuid::now_v7().to_string());
    let identity = Arc::new(RuntimeIdentityMaterial::generate(&worker.runtime_id).unwrap());
    configure_runtime_request_auth(&mut api, &identity, &worker.runtime_id);
    // Identity-only retained legacy data is not an execution grant or a Subject.
    let registry = WorkerRegistryRecord {
        workspace_id: TEST_WORKSPACE_ID.into(),
        worker: worker.clone(),
        display_name: "Legacy unbound query caller".into(),
        profile: Some("builtin:coder".into()),
        retention_state: "normal".into(),
        transcript_ref: None,
        session_ref: None,
        summary_ref: None,
        diagnostics_ref: None,
        created_at: TEST_CREATED_AT.into(),
        updated_at: TEST_CREATED_AT.into(),
    };
    api.store.upsert_worker_registry(&registry).unwrap();
    assert_eq!(
        api.store
            .get_worker_registry(TEST_WORKSPACE_ID, &worker)
            .unwrap(),
        Some(registry.clone())
    );
    let before = api.current_workspace_config().unwrap();
    let before_evaluation = crate::config_source::evaluate_workspace_config_state(
        &before,
        before.contract.schema_bundle.clone(),
    )
    .unwrap();
    let default = crate::policy_config::source(&before_evaluation)
        .unwrap()
        .worker_default;
    assert_eq!(
        default.sets,
        vec![feature_permissions::PermissionSetId::parse("ordinary-reader").unwrap()]
    );
    assert!(!default.assignment().grants.is_empty());

    // Reopen SQLite readers, then use them for the actual Host operation check.
    let reopened =
        Arc::new(SqliteWorkspaceStore::open_for_test(&api.config.database_path).unwrap());
    api.store = reopened.clone();
    api.config_store = reopened;
    let assert_saved_unbound = || {
        assert_eq!(
            api.store
                .get_worker_registry(TEST_WORKSPACE_ID, &worker)
                .unwrap(),
            Some(registry.clone())
        );
        assert!(
            api.config_store
                .core_worker_execution_grant(
                    TEST_WORKSPACE_ID,
                    &worker.runtime_id,
                    &worker.worker_id
                )
                .unwrap()
                .is_none()
        );
        assert!(
            api.store
                .retained_worker_singleton_lease(TEST_WORKSPACE_ID, &worker)
                .unwrap()
                .is_none()
        );
        assert!(
            open_subjektiv_store(&api)
                .unwrap()
                .worker_execution_grant(&worker.runtime_id, &worker.worker_id)
                .unwrap()
                .is_none()
        );
        assert!(
            api.store
                .worker_registry_projection(TEST_WORKSPACE_ID, &worker)
                .unwrap()
                .unwrap()
                .job
                .is_none()
        );
        let current = api.current_workspace_config().unwrap();
        assert_eq!(current, before);
        let evaluation = crate::config_source::evaluate_workspace_config_state(
            &current,
            current.contract.schema_bundle.clone(),
        )
        .unwrap();
        assert_eq!(
            crate::policy_config::source(&evaluation)
                .unwrap()
                .worker_default,
            default
        );
    };
    assert_saved_unbound();
    let client = Arc::new(ObservedAuthorizationClient {
        inner: RouterClient {
            api: api.clone(),
            identity,
            worker: worker.clone(),
            handle: tokio::runtime::Handle::current(),
            requests: Mutex::new(Vec::new()),
            authorization_requests: Mutex::new(Vec::new()),
        },
        responses: Mutex::new(Vec::new()),
    });
    let (host, installed) =
        ticket_worker_host(&root.path().join("installed-query-host"), client.clone()).await;
    assert!(installed);
    let tools = host.engine().tool_server_handle();
    tools.flush_pending();
    let (_, query) = tools
        .get_tool("QueryTicket")
        .expect("actual installed QueryTicket");
    assert!(
        client.inner.requests.lock().unwrap().is_empty(),
        "installation must not perform protected reads"
    );
    let outcome = query
        .execute(r#"{"limit":1}"#, ToolExecutionContext::direct())
        .await;

    // Persisted-state assertions are independent of the expected denial outcome.
    assert_saved_unbound();
    let requests = client.inner.requests.lock().unwrap();
    let responses = client.responses.lock().unwrap();
    eprintln!(
        "UNBOUND_QUERY_TOOL_OBSERVED requests={requests:?} responses={responses:?} error={:?}",
        outcome.as_ref().err().map(ToString::to_string)
    );
    assert!(
        outcome.is_err(),
        "an unbound caller must not obtain a collection"
    );
    assert_eq!(
        requests.as_slice(),
        &[("POST".to_owned(), authorization_path())],
        "no downstream ticket-list request is allowed"
    );
    let authorizations = client.inner.authorization_requests.lock().unwrap();
    assert_eq!(authorizations.len(), 1);
    assert_eq!(authorizations[0].operation, "ticket.query");
    assert_eq!(
        authorizations[0].resource,
        PermissionResource::Workspace {
            workspace_id: TEST_WORKSPACE_ID.into()
        }
    );
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].0, authorization_path());
    assert_eq!(responses[0].1, 403);
    let error: server_api::RepositoryApiError =
        serde_json::from_value(responses[0].2.clone()).unwrap();
    let denial = error.authorization.expect("typed real Host denial");
    assert_eq!(denial.classification, Classification::Denied);
    assert_eq!(denial.reason, Reason::HostDenied);
    assert_eq!(
        denial.verification,
        Verification::RequestVerified,
        "cryptographic source authentication must succeed before operation denial"
    );
    assert!(denial.request_ref.is_some());
    eprintln!(
        "UNBOUND_QUERY_TOOL_FACTS saved_identity_reopened=true core_grant=None subject_lease=None subject_grant=None job=None default=ordinary-reader unchanged_before_after=true host_status=403 classification=Denied verification=RequestVerified ticket_list_requests=0"
    );
}
