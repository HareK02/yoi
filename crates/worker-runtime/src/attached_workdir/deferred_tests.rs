//! First-use admission, retry, current ceilings and connection/close lifetime of restored proxies.
//! The endpoint uses a real local provider; signed domain policy is covered by Server suites.
use super::*;

#[derive(Debug)]
struct CountingEndpoint {
    inner: Arc<LocalEndpoint>,
    calls: AtomicUsize,
}
impl WorkspaceClient for CountingEndpoint {
    fn workspace_id(&self) -> Option<&str> {
        self.inner.workspace_id()
    }
    fn is_available(&self) -> bool {
        true
    }
    fn kind(&self) -> &str {
        "deferred-endpoint"
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.execute(request)
    }
}
fn read_request() -> ReadRequest {
    ReadRequest {
        path: WorkdirPath::new("file.txt").unwrap(),
        offset: 0,
        limit: 10,
        max_bytes: 1024,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_proxy_retries_then_pins_source_and_current_ceiling_without_metadata_fetches() {
    let root = tempfile::tempdir().unwrap();
    let inner = endpoint(root.path());
    let client = Arc::new(CountingEndpoint {
        inner: inner.clone(),
        calls: AtomicUsize::new(0),
    });
    let session = WorkspaceAttachmentOpener::new(client.clone()).deferred(opening_request(&inner));
    *inner.current.lock().unwrap() = None;
    assert_eq!(session.workdir().id().as_str(), "workdir");
    let environment = session.environment();
    assert!(environment.scope.is_none());
    assert!(!environment.restrictions.is_empty());
    assert_eq!(session.attachment_connection_id(), None);
    assert_eq!(client.calls.load(Ordering::SeqCst), 0);
    assert!(session.read(read_request()).await.is_err());
    assert_eq!(client.calls.load(Ordering::SeqCst), 1);
    // Failed admission has not cached a fake success or a provider session.
    *inner.current.lock().unwrap() =
        Some(("first-connection", WorkdirSessionCapabilities::READ_ONLY));
    assert_eq!(
        session.read(read_request()).await.unwrap().bytes,
        b"provider cwd marker\n"
    );
    assert_eq!(session.attachment_connection_id(), Some("first-connection"));
    assert_eq!(
        session.backend_owned_attachment_connection(),
        Some("first-connection")
    );
    assert_eq!(session.environment().cwd.as_str(), "nested");
    assert_eq!(
        session.capabilities(),
        WorkdirSessionCapabilities::READ_ONLY
    );
    assert_eq!(client.calls.load(Ordering::SeqCst), 4);
    // Detach/reattach of the same alias and Workdir cannot silently rebind this handle.
    *inner.current.lock().unwrap() = Some(("second-connection", WorkdirSessionCapabilities::ALL));
    let error = session.read(read_request()).await.unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::Conflict(_)
    ));
    assert_eq!(client.calls.load(Ordering::SeqCst), 5);
    assert_eq!(inner.operations.load(Ordering::SeqCst), 1);
    session.close().await.unwrap();
    let error = session.read(read_request()).await.unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::SessionClosed
    ));
    assert_eq!(client.calls.load(Ordering::SeqCst), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unused_restored_proxy_can_be_managed_but_close_never_connects() {
    let root = tempfile::tempdir().unwrap();
    let inner = endpoint(root.path());
    let client = Arc::new(CountingEndpoint {
        inner: inner.clone(),
        calls: AtomicUsize::new(0),
    });
    let opener = WorkspaceAttachmentOpener::new(client.clone());
    let session = opener.deferred(opening_request(&inner));
    // Management is an actual operation, unlike passive metadata reconstruction.
    assert_eq!(
        session.backend_owned_attachment_connection(),
        Some("first-connection")
    );
    assert_eq!(client.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        session.capabilities(),
        WorkdirSessionCapabilities::READ_ONLY
    );
    let unopened = opener.deferred(opening_request(&inner));
    unopened.close().await.unwrap();
    assert!(unopened.backend_owned_attachment_connection().is_none());
    let error = unopened.read(read_request()).await.unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::SessionClosed
    ));
    assert_eq!(client.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_source_keeps_empty_capabilities_instead_of_restoring_saved_all() {
    let root = tempfile::tempdir().unwrap();
    let inner = endpoint(root.path());
    *inner.current.lock().unwrap() = Some(("first-connection", WorkdirSessionCapabilities::EMPTY));
    let session = WorkspaceAttachmentOpener::new(inner.clone()).deferred(opening_request(&inner));
    assert_eq!(
        session.backend_owned_attachment_connection(),
        Some("first-connection")
    );
    assert_eq!(session.capabilities(), WorkdirSessionCapabilities::EMPTY);
    assert_eq!(
        session.environment().capabilities,
        WorkdirSessionCapabilities::EMPTY
    );
    assert!(
        session
            .checkout_observe(WorkdirPath::new("file.txt").unwrap())
            .await
            .is_ok()
    );
    let request = workdir::CheckoutRequest {
        target: WorkdirPath::new("file.txt").unwrap(),
        validator: Vec::new(),
        operation: workdir::CheckoutOperation::Read {
            offset: 0,
            limit: 10,
            max_bytes: 1024,
        },
    };
    // Capability-sensitive checkout dispatch rejects before reaching the provider.
    assert!(session.checkout_execute(request).await.is_err());
}
