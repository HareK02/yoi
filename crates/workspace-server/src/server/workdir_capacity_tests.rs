//! Authenticated HTTP -> production Workspace registry/router -> selected provider.
//! Runtime lifecycle is a rejecting substitute; capacity uses a real Local provider.
//! External transport substitutes only the provider command channel with the same
//! dispatcher. All DB, membership, grant generation and result projections are real.
#![cfg(target_os = "linux")]
use super::*;
use crate::hosts::{self, WorkspaceWorkerRuntime};
use std::future::Future;
use std::pin::Pin;
use workdir::{FilesystemCapacityRequest, FilesystemCapacityResult, WorkdirError, WorkdirSession};

#[derive(Clone)]
struct CapacityRuntime {
    source: hosts::EmbeddedWorkerRuntime,
    root: PathBuf,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}
impl WorkspaceWorkerRuntime for CapacityRuntime {
    fn runtime_id(&self) -> &str {
        "capacity-runtime"
    }
    fn runtime_summary(&self, limit: usize) -> hosts::InternalRuntimeSummary {
        let mut s = self.source.runtime_summary(limit);
        s.runtime_id = self.runtime_id().into();
        s
    }
    fn list_hosts(&self, limit: usize) -> hosts::RuntimeList<hosts::InternalHostSummary> {
        self.source.list_hosts(limit)
    }
    fn list_workers(&self, limit: usize) -> hosts::RuntimeList<hosts::InternalWorkerSummary> {
        self.source.list_workers(limit)
    }
    fn worker(&self, id: &str) -> hosts::WorkerLookupResult {
        self.source.worker(id)
    }
    fn spawn_worker(
        &self,
        _: hosts::WorkerCreateBinding,
        _: hosts::WorkerSpawnRequest,
    ) -> hosts::WorkerSpawnResult {
        panic!("capacity cannot create Workers")
    }
    fn filesystem_capacity<'a>(
        &'a self,
        id: &'a str,
        request: FilesystemCapacityRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = std::result::Result<FilesystemCapacityResult, WorkdirError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let session = workdir::LocalWorkdirSession::materialized_bound(
                workdir::Workdir::new(id),
                self.root.clone(),
                self.root.clone(),
                manifest::SharedScope::new(manifest::Scope::writable(&self.root).unwrap()),
                workdir::WorkdirSessionCapabilities::READ_ONLY,
            );
            session.filesystem_capacity(request).await
        })
    }
}
fn url(id: &str) -> String {
    format!("/api/w/{TEST_WORKSPACE_ID}/working-directories/{id}/filesystem-capacity")
}

#[tokio::test]
async fn authenticated_capacity_routes_registered_provider_without_touching_occupied_worker_or_links()
 {
    let workspace = tempfile::tempdir().unwrap();
    init_clean_git_workspace(workspace.path());
    let api = test_api(workspace.path()).await;
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    api.runtime.register(CapacityRuntime {
        source: hosts::EmbeddedWorkerRuntime::new_memory(TEST_WORKSPACE_ID),
        root: root.path().into(),
        calls: calls.clone(),
    });
    seed_cleanup_workdir_for_runtime(
        &api,
        "capacity-workdir",
        "capacity-runtime",
        "present",
        "unknown",
    );
    let occupant = seed_cleanup_worker(&api, 93, "pinned");
    seed_cleanup_link(&api, &occupant, "capacity-workdir");
    let before = api
        .store
        .list_workdir_worker_links(TEST_WORKSPACE_ID, "capacity-workdir")
        .unwrap();
    let token = seed_test_workspace_owner_token(api.store.as_ref(), "capacity-reader").await;
    let app = build_router(api.clone());
    request_json(
        app.clone(),
        "GET",
        &url("capacity-workdir"),
        None,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let response = request_json_authenticated(
        app.clone(),
        "GET",
        &url("capacity-workdir"),
        None,
        &token,
        StatusCode::OK,
    )
    .await;
    let result: server_api::WorkingDirectoryFilesystemCapacityResponse =
        serde_json::from_value(response.clone()).unwrap();
    assert_eq!(result.workspace_id, TEST_WORKSPACE_ID);
    assert_eq!(result.working_directory_id, "capacity-workdir");
    assert_eq!(response["capacity"]["path"], "");
    assert!(result.capacity.total_bytes.get() > 0);
    assert!(!response.to_string().contains(root.path().to_str().unwrap()));
    assert_eq!(
        api.store
            .list_workdir_worker_links(TEST_WORKSPACE_ID, "capacity-workdir")
            .unwrap(),
        before
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let failure = request_json_authenticated(
        app.clone(),
        "GET",
        &url("missing"),
        None,
        &token,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(failure["yoi_failure"]["domain"], "workdir");
    assert_eq!(
        failure["yoi_failure"]["details"]["operation"],
        "filesystem_capacity"
    );
    assert_eq!(
        failure["yoi_failure"]["details"]["classification"],
        "not_found"
    );
    let outsider = seed_test_api_token(api.store.as_ref(), "capacity-outsider");
    request_json_authenticated(
        app,
        "GET",
        &url("capacity-workdir"),
        None,
        &outsider,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn capacity_old_provider_unsupported_does_not_fail_inventory() {
    let workspace = tempfile::tempdir().unwrap();
    init_clean_git_workspace(workspace.path());
    let api = test_api(workspace.path()).await;
    seed_cleanup_workdir_for_runtime(
        &api,
        "unsupported-capacity",
        EMBEDDED_WORKER_RUNTIME_ID,
        "present",
        "unknown",
    );
    let token = seed_test_workspace_owner_token(api.store.as_ref(), "capacity-old").await;
    let app = build_router(api);
    let response = request_json_authenticated(
        app.clone(),
        "GET",
        &url("unsupported-capacity"),
        None,
        &token,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        response["yoi_failure"]["details"]["classification"],
        "unsupported"
    );
    request_json_authenticated(
        app,
        "GET",
        &format!("/api/w/{TEST_WORKSPACE_ID}/working-directories"),
        None,
        &token,
        StatusCode::OK,
    )
    .await;
}

#[tokio::test]
async fn external_capacity_uses_current_generation_and_revocation_does_not_cleanup_or_evict() {
    let workspace = tempfile::tempdir().unwrap();
    init_clean_git_workspace(workspace.path());
    let api = test_api(workspace.path()).await;
    let id = "external-capacity";
    seed_cleanup_workdir(&api, id, "present", "unknown");
    let mut record = api
        .store
        .get_workdir_registry(TEST_WORKSPACE_ID, id)
        .unwrap()
        .unwrap();
    let grant = ExternalWorkdirGrantRecord {
        grant_id: "capacity-grant".into(),
        workspace_id: TEST_WORKSPACE_ID.into(),
        workdir_id: id.into(),
        provider_instance_id: "capacity-instance".into(),
        display_name: "External".into(),
        permissions: "read_only".into(),
        created_by: test_owner_actor().account_id,
        created_at: now_registry_timestamp(),
        expires_at: None,
        session_credential_digest: None,
        reconnect_deadline_at: None,
        generation: 1,
        status: "online".into(),
        updated_at: now_registry_timestamp(),
    };
    record.source = WorkdirRegistrySource::ExternalGrant {
        grant_id: grant.grant_id.clone(),
    };
    api.store
        .delete_workdir_registry(TEST_WORKSPACE_ID, id)
        .unwrap();
    api.store
        .create_external_workdir_grant(&grant, &record)
        .unwrap();
    let (sender, mut commands) = tokio::sync::mpsc::channel(4);
    api.external_workdir_providers
        .lock()
        .unwrap()
        .connections
        .insert(
            grant.grant_id.clone(),
            Arc::new(ExternalProviderConnection {
                grant_id: grant.grant_id.clone(),
                workdir_id: id.into(),
                provider_instance_id: grant.provider_instance_id.clone(),
                generation: 1,
                expires_at: None,
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
                access_fenced: std::sync::atomic::AtomicBool::new(false),
                admission: Arc::new(tokio::sync::Semaphore::new(4)),
                shutdown_confirmed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                sender,
            }),
        );
    let root = tempfile::tempdir().unwrap();
    let local = workdir::LocalWorkdirSession::external_read_only(
        workdir::Workdir::new(id),
        root.path(),
        workdir::BoundedReadLimits::EXTERNAL_DEFAULT,
    )
    .unwrap();
    let serving = tokio::spawn(async move {
        let ExternalProviderCommand::Operation {
            operation,
            response,
            ..
        } = commands.recv().await.unwrap()
        else {
            panic!("only a capacity operation is expected")
        };
        assert!(matches!(
            &operation,
            WorkdirSessionOperation::FilesystemCapacity(_)
        ));
        let result = workdir::dispatch_workdir_session_operation(&local, operation).await;
        response
            .send(result.map_err(|error| WorkdirTransportError::from_workdir_error(&error)))
            .unwrap();
        commands
    });
    let token = seed_test_workspace_owner_token(api.store.as_ref(), "capacity-external").await;
    let app = build_router(api.clone());
    let response =
        request_json_authenticated(app.clone(), "GET", &url(id), None, &token, StatusCode::OK)
            .await;
    assert!(response["capacity"]["total_bytes"].is_string());
    let mut commands = serving.await.unwrap();
    assert!(
        api.store
            .update_external_workdir_grant_state(
                TEST_WORKSPACE_ID,
                &grant.grant_id,
                &grant.provider_instance_id,
                1,
                "revoked",
                &now_registry_timestamp()
            )
            .unwrap()
    );
    let after_revoke = api
        .store
        .get_workdir_registry(TEST_WORKSPACE_ID, id)
        .unwrap();
    let refusal =
        request_json_authenticated(app, "GET", &url(id), None, &token, StatusCode::FORBIDDEN).await;
    assert_eq!(
        refusal["yoi_failure"]["details"]["classification"],
        "denied"
    );
    assert!(
        commands.try_recv().is_err(),
        "read must not initiate revoke cleanup or a new provider operation"
    );
    assert_eq!(
        api.store
            .get_workdir_registry(TEST_WORKSPACE_ID, id)
            .unwrap(),
        after_revoke
    );
}

#[tokio::test]
async fn external_capacity_rejects_wrong_target_before_scoped_path_rewrite() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let (sender, mut commands) = tokio::sync::mpsc::channel(4);
        let connection = Arc::new(ExternalProviderConnection {
            grant_id: "grant".into(),
            workdir_id: "workdir".into(),
            provider_instance_id: "instance".into(),
            generation: 1,
            expires_at: None,
            capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            access_fenced: std::sync::atomic::AtomicBool::new(false),
            admission: Arc::new(tokio::sync::Semaphore::new(4)),
            shutdown_confirmed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            sender,
        });
        let serving = tokio::spawn(async move {
            for _ in 0..3 {
                let ExternalProviderCommand::Operation {
                    operation,
                    response,
                    ..
                } = commands.recv().await.unwrap()
                else {
                    panic!("capacity only")
                };
                let value = workdir::FilesystemCapacityResult {
                    path: workdir::WorkdirPath::new("other").unwrap(),
                    observed_at_epoch_millis: 1,
                    total_bytes: 10.into(),
                    free_bytes: 5.into(),
                    available_bytes: 4.into(),
                    inodes: None,
                };
                let result = match operation {
                    WorkdirSessionOperation::FilesystemCapacity(_) => {
                        WorkdirSessionOperationResult::FilesystemCapacity(value)
                    }
                    WorkdirSessionOperation::CheckedFilesystemCapacity(_) => {
                        WorkdirSessionOperationResult::CheckedFilesystemCapacity(value)
                    }
                    _ => panic!("capacity only"),
                };
                response.send(Ok(result)).unwrap();
            }
        });
        let session = Arc::new(ExternalProviderWorkdirSession::new(connection, None));
        let request = FilesystemCapacityRequest {
            path: workdir::WorkdirPath::root(),
        };
        let normal = session
            .filesystem_capacity(request.clone())
            .await
            .unwrap_err();
        let checked = session
            .checked_filesystem_capacity(workdir::CheckedFilesystemCapacityRequest::new(
                request.clone(),
            ))
            .await
            .unwrap_err();
        let broker = workdir::WorkdirToolBroker::at_cwd(
            session,
            workdir::WorkdirPath::new("allowed").unwrap(),
        )
        .unwrap();
        let scoped = broker
            .tool_session()
            .filesystem_capacity(request)
            .await
            .unwrap_err();
        for error in [normal, checked, scoped] {
            assert_eq!(
                error.failure_reason(),
                Some(workdir::WorkdirFailureReason::OperationResultMismatch)
            );
        }
        serving.await.unwrap();
    })
    .await
    .expect("bounded External target fault");
}
