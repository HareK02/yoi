//! Real Session read service + importer Feature + authorization wrapper + scoped
//! local provider. Only the Host transport decision is controlled: these do not
//! claim signed Backend HTTP coverage or external-editor transaction guarantees.
use super::*;
use crate::feature::{FeatureRegistryBuilder, builtin::attachment_import::AttachmentImportFeature};
use server_api::authorization::PermissionResource;
use std::sync::atomic::AtomicU8;

#[derive(Debug)]
struct ImportAuthority(AtomicU8);
impl WorkspaceClient for ImportAuthority {
    fn workspace_id(&self) -> Option<&str> { Some("workspace-test") }
    fn kind(&self) -> &str { "test-authority-transport" }
    fn is_available(&self) -> bool { true }
    fn authorize_attachment_read(&self) -> Result<(), WorkspaceClientError> {
        if self.0.load(Ordering::SeqCst) & 1 == 0 { Ok(()) } else { Err(rejection()) }
    }
    fn authorize_operation_scope(&self, operation: &str, resource: &PermissionResource) -> Result<Option<PermissionResource>, WorkspaceClientError> {
        let allowed = PermissionResource::Workdir { working_directory_id: "import-output".into(), path: "allowed".into(), recursive:true };
        if operation == "filesystem.write" && self.0.load(Ordering::SeqCst) & 2 == 0 && allowed.covers(resource) {
            Ok(Some(allowed))
        } else { Err(rejection()) }
    }
    fn execute(&self, _: WorkspaceRequest) -> Result<WorkspaceResponse, WorkspaceClientError> { unreachable!() }
}
fn rejection() -> WorkspaceClientError {
    use workdir::authorization::{HostAuthorizationClassification as C, HostAuthorizationFailure as F, HostAuthorizationReason as R};
    WorkspaceClientError::AuthorizationFailed(F::local(C::Denied, R::HostDenied))
}
fn routed_output(root: &tempfile::TempDir, authority: Arc<ImportAuthority>) -> Arc<workdir::WorkdirSessionRouter> {
    let session = crate::authorized_workdir::authorized_workdir_session(
        Arc::new(workdir::LocalWorkdirSession::new(manifest::Scope::writable(root.path()).unwrap(), root.path().to_path_buf())),
        authority, "import-output".into());
    let router = Arc::new(workdir::WorkdirSessionRouter::new());
    router.attach(workdir::WorkdirAttachmentAlias::new("destination").unwrap(), session).unwrap();
    router
}
fn installed_import(worker: &Worker<NoopClient, session_store::FsStore>, router: Arc<workdir::WorkdirSessionRouter>) -> Arc<dyn agen::tool::Tool> {
    let mut tools = vec![];
    let report = FeatureRegistryBuilder::new()
        .with_module(AttachmentImportFeature {router})
        .with_module(AttachmentInvocationFeature {reader:worker.attachment_reader()})
        .install_into_pending(&mut tools, &mut crate::hook::HookRegistryBuilder::default());
    assert!(!report.has_errors(), "{}", report.error_message());
    tools.into_iter().find_map(|definition| { let (meta, tool) = definition(); (meta.name == "ImportAttachment").then_some(tool) }).unwrap()
}
fn args(id: &str, path: &str) -> String {
    serde_json::json!({"artifact_id":id, "target_workdir":"destination", "file_path":path}).to_string()
}

#[tokio::test]
async fn import_feature_requires_the_declared_original_service() {
    let mut tools = vec![];
    let report = FeatureRegistryBuilder::new()
        .with_module(AttachmentImportFeature {router:Arc::new(workdir::WorkdirSessionRouter::new())})
        .install_into_pending(&mut tools, &mut crate::hook::HookRegistryBuilder::default());
    assert!(report.has_errors());
    assert!(report.error_message().contains("session-attachment-read"));
    assert!(tools.is_empty());
}

#[tokio::test]
async fn import_rechecks_both_authorities_and_provider_resolved_scope() {
    let (_session_dir, mut worker) = rewind_test_worker().await;
    let file = commit_attachment(&worker, "input.txt");
    let authority = Arc::new(ImportAuthority(AtomicU8::new(0)));
    worker.workspace_context = WorkerWorkspaceContext::with_client(Some(WorkspaceId::new("workspace-test").unwrap()), authority.clone());
    let destination = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(destination.path().join("allowed")).unwrap();
    std::fs::create_dir(destination.path().join("forbidden")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(destination.path().join("forbidden"), destination.path().join("allowed/alias")).unwrap();
    let tool = installed_import(&worker, routed_output(&destination, authority.clone()));
    tool.execute(&args(&file.artifact_id, "allowed/copied.txt"), Default::default()).await.unwrap();
    assert_eq!(std::fs::read(destination.path().join("allowed/copied.txt")).unwrap(), "雪と原本".as_bytes());
    for path in ["forbidden/direct", "allowed/alias/escape"] {
        assert!(tool.execute(&args(&file.artifact_id, path), Default::default()).await.is_err());
    }
    assert_eq!(std::fs::read_dir(destination.path().join("forbidden")).unwrap().count(), 0);
    for (state, path) in [(1, "allowed/read-revoked"), (2, "allowed/write-revoked")] {
        authority.0.store(state, Ordering::SeqCst);
        assert!(tool.execute(&args(&file.artifact_id, path), Default::default()).await.is_err());
        assert!(!destination.path().join(path).exists());
    }
    authority.0.store(0, Ordering::SeqCst);
    assert_eq!(worker.attachment_reader().read(&file.artifact_id).unwrap().bytes, "雪と原本".as_bytes());
}

#[tokio::test]
async fn import_rejects_foreign_unbound_missing_and_corrupt_originals_before_mutation() {
    let (root, worker) = rewind_test_worker().await;
    let authority = Arc::new(ImportAuthority(AtomicU8::new(0)));
    let destination = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(destination.path().join("allowed")).unwrap();
    let tool = installed_import(&worker, routed_output(&destination, authority));
    let unbound = worker.store.write_uploaded_file(worker.session_id(), "pending", "text/plain", b"pending", session_store::UploadedFileLimits::default()).unwrap();
    let foreign = worker.store.write_uploaded_file(session_store::new_session_id(), "foreign", "text/plain", b"foreign", session_store::UploadedFileLimits::default()).unwrap();
    for id in [&unbound.artifact_id, &foreign.artifact_id] {
        let err = tool.execute(&args(id, "allowed/output"), Default::default()).await.unwrap_err();
        assert!(err.to_string().contains("not referenced"), "{err}");
    }
    for corrupt in [false, true] {
        let file = commit_attachment(&worker, "removed.txt");
        let path = root.path().join("sessions").join(worker.session_id().to_string()).join("artifacts/paste").join(format!("{}.file.json", file.artifact_id));
        if corrupt { std::fs::write(path, b"not JSON").unwrap(); } else { std::fs::remove_file(path).unwrap(); }
        let err = tool.execute(&args(&file.artifact_id, "allowed/output"), Default::default()).await.unwrap_err();
        assert!(err.to_string().contains(if corrupt {"integrity"} else {"missing"}), "{err}");
    }
    assert_eq!(std::fs::read_dir(destination.path().join("allowed")).unwrap().count(), 0);
}
