//! Registered WorkdirAttach -> shared lifecycle -> production Host opener -> supply failure ->
//! conditional compensation. Only the Workspace endpoint is substituted. These cases verify the
//! caller's lifetime pinning and result classification; the Server suite owns atomic DB admission.
use super::*;

#[derive(Clone, Copy, Debug)]
enum SupplyFailure {
    Denied,
    Backend,
    InvalidResponse,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Replacement {
    None,
    BeforeAuthorization,
    BeforeDelete,
}

#[derive(Debug)]
struct FailingSupplyEndpoint {
    inner: Arc<LocalEndpoint>,
    failure: SupplyFailure,
    replacement: Replacement,
    attaches: AtomicUsize,
    inventory_reads: AtomicUsize,
    detach_checks: AtomicUsize,
    delete_targets: Mutex<Vec<String>>,
}

impl FailingSupplyEndpoint {
    fn replace_connection(&self) {
        *self.inner.current.lock().unwrap() = Some((
            "replacement-connection",
            WorkdirSessionCapabilities::READ_ONLY,
        ));
    }
}

impl WorkspaceClient for FailingSupplyEndpoint {
    fn workspace_id(&self) -> Option<&str> {
        self.inner.workspace_id()
    }
    fn kind(&self) -> &str {
        "failing-supply-endpoint"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if request.method == WorkspaceRequestMethod::Post
            && request.path.ends_with("/workdir-attachments")
        {
            self.attaches.fetch_add(1, Ordering::SeqCst);
        }
        if request.path.ends_with("/authorization/bound-check") {
            let input: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            if input["operation"] == "workdir.detach" {
                self.detach_checks.fetch_add(1, Ordering::SeqCst);
            }
        }
        if request.method == WorkspaceRequestMethod::Get
            && request.path.contains("/workdir-attachments?")
        {
            self.inventory_reads.fetch_add(1, Ordering::SeqCst);
            if self.replacement == Replacement::BeforeAuthorization {
                self.replace_connection();
            }
            return match self.failure {
                SupplyFailure::Unavailable => Err(WorkspaceClientError::Unavailable(
                    "secret-provider-prose".into(),
                )),
                SupplyFailure::InvalidResponse => Ok(WorkspaceResponse {
                    status: 200,
                    content_type: Some("application/json".into()),
                    body: "secret-provider-prose".into(),
                }),
                SupplyFailure::Denied | SupplyFailure::Backend => Ok(WorkspaceResponse {
                    status: if matches!(self.failure, SupplyFailure::Denied) {
                        403
                    } else {
                        500
                    },
                    content_type: Some("application/json".into()),
                    body: json!({"error":"inventory_failed", "message":"secret-provider-prose"})
                        .to_string(),
                }),
            };
        }
        if request.method == WorkspaceRequestMethod::Delete {
            assert!(request.path.contains("/workdir-attachments/checkout?"));
            self.delete_targets
                .lock()
                .unwrap()
                .push(request.path.clone());
            if self.replacement == Replacement::BeforeDelete {
                self.replace_connection();
            }
            // Model the same expected-connection condition enforced by the Server's lifecycle
            // lock. An unconditional DELETE would remove a replacement and fail the state check.
            let expected = request
                .path
                .split_once("?expected_connection_id=")
                .map(|(_, value)| value);
            let mut current = self.inner.current.lock().unwrap();
            if current
                .as_ref()
                .is_some_and(|(connection, _)| Some(*connection) == expected)
            {
                let (connection, _) = current.take().unwrap();
                return Ok(response(json!({
                    "workspace_id":"workspace/test", "alias":"checkout", "working_directory_id":"workdir",
                    "connection_id":connection, "capabilities":WorkdirSessionCapabilities::EMPTY,
                    "attached":false, "already_attached":false,
                })));
            }
            return Ok(WorkspaceResponse {
                status: 409,
                content_type: Some("application/json".into()),
                body:
                    json!({"error":"workdir_attachment_conflict", "message":"connection changed"})
                        .to_string(),
            });
        }
        self.inner.execute(request)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_host_supply_compensates_only_the_new_attachment_and_keeps_primary_classification() {
    // Classification is local to the opening failure; race placement changes only the
    // compensation outcome. Existing attachments must not be compensated by a repeated Attach.
    for (failure, replacement, existing, classification, attachment_state) in [
        (
            SupplyFailure::Denied,
            Replacement::None,
            false,
            "denied",
            "rolled_back",
        ),
        (
            SupplyFailure::Backend,
            Replacement::None,
            false,
            "transport",
            "rolled_back",
        ),
        (
            SupplyFailure::InvalidResponse,
            Replacement::None,
            false,
            "transport",
            "rolled_back",
        ),
        (
            SupplyFailure::Unavailable,
            Replacement::None,
            false,
            "unavailable",
            "rolled_back",
        ),
        (
            SupplyFailure::Backend,
            Replacement::BeforeAuthorization,
            false,
            "transport",
            "rollback_unconfirmed",
        ),
        (
            SupplyFailure::Backend,
            Replacement::BeforeDelete,
            false,
            "transport",
            "rollback_unconfirmed",
        ),
        (
            SupplyFailure::Backend,
            Replacement::None,
            true,
            "transport",
            "existing_preserved",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let inner = endpoint(root.path());
        if !existing {
            *inner.current.lock().unwrap() = None;
        }
        let client = Arc::new(FailingSupplyEndpoint {
            inner: inner.clone(),
            failure,
            replacement,
            attaches: AtomicUsize::new(0),
            inventory_reads: AtomicUsize::new(0),
            detach_checks: AtomicUsize::new(0),
            delete_targets: Mutex::new(Vec::new()),
        });
        let router = Arc::new(
            WorkdirSessionRouter::new()
                .with_attachment_opener(WorkspaceAttachmentOpener::new(client.clone())),
        );
        let worker = registered_worker(root.path(), client.clone(), router.clone()).await;
        let error = worker
            .engine()
            .tool_server_handle()
            .call_tool(
                "WorkdirAttach",
                r#"{"alias":"checkout","working_directory_id":"workdir"}"#,
                ToolExecutionContext::default(),
            )
            .await
            .unwrap_err();
        let agen::tool_server::ToolServerError::ExecutionResult(output) = error else {
            panic!("expected retained primary failure: {error:?}");
        };
        let report: serde_json::Value =
            serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(
            report["result"]["backend_attachment"], attachment_state,
            "{failure:?}/{replacement:?}"
        );
        assert_eq!(
            report["failure"]["details"]["classification"],
            classification
        );
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("secret-provider-prose")
        );
        assert!(output.summary.contains("do not automatically repeat"));
        assert!(
            router.aliases().is_empty(),
            "supply failure cannot publish a local route"
        );
        assert_eq!(inner.operations.load(Ordering::SeqCst), 0);
        assert_eq!(
            client.attaches.load(Ordering::SeqCst),
            1,
            "failure must not resend Attach"
        );
        assert_eq!(client.inventory_reads.load(Ordering::SeqCst), 1);
        let deletes = client.delete_targets.lock().unwrap();
        if existing || replacement == Replacement::BeforeAuthorization {
            assert!(deletes.is_empty());
        } else {
            assert_eq!(
                deletes.as_slice(),
                &[
                    "/api/w/workspace%2Ftest/workers/self/workdir-attachments/checkout?expected_connection_id=first-connection"
                ]
            );
        }
        assert_eq!(
            client.detach_checks.load(Ordering::SeqCst),
            usize::from(!existing)
        );
        let current = inner.current.lock().unwrap();
        assert_eq!(
            current.map(|(connection, _)| connection),
            if replacement != Replacement::None {
                Some("replacement-connection")
            } else if existing {
                Some("first-connection")
            } else {
                None
            }
        );
    }
}
