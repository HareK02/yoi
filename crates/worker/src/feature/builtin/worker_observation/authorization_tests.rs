//! Installed control + observation Tools, real Workspace request adapters, synthetic
//! Host/Backend replies and a second provider that must never supply a fallback.
use super::*;
use crate::feature::builtin::manage_worker::manage_worker_feature;
use crate::feature::{FeatureRegistryBuilder, HookRegistryBuilder};
use crate::worker::{WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceResponse};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

#[derive(Debug, Default)]
struct Fixture {
    fail_operation: usize,
    operation_status: Option<u16>,
    host_ref: Option<OperationRef>,
    checks: AtomicUsize,
    target: u16,
    capture: u16,
    reads: AtomicUsize,
}

impl WorkspaceClient for Fixture {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn kind(&self) -> &str {
        "fixture"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        let (status, body) = if request.path.ends_with("/authorization/check") {
            if self.checks.fetch_add(1, SeqCst) + 1 == self.fail_operation {
                let mut response = crate::worker::test_host_authorization_response(
                    self.operation_status.unwrap_or(503),
                    String::new(),
                );
                let mut error: server_api::RepositoryApiError =
                    serde_json::from_str(&response.body).unwrap();
                error.authorization.as_mut().unwrap().request_ref = self.host_ref;
                response.body = serde_json::to_string(&error).unwrap();
                return Ok(response);
            }
            (200, r#"{"scope":null}"#.into())
        } else if request.path.ends_with("/permissions/observe") {
            (
                self.target,
                if self.target == 204 {
                    String::new()
                } else {
                    "private-body".into()
                },
            )
        } else {
            assert!(request.path.ends_with("/worker-observation/session"));
            assert!(
                OBSERVATION_DIAGNOSTIC.with(|diagnostic| diagnostic.reference.get().is_none()),
                "the successful authorization path must not prepare a diagnostic reference"
            );
            self.reads.fetch_add(1, SeqCst);
            (self.capture, serde_json::json!({"segment_id":"fixture", "session":session_store::public_snapshot::project_current_session_snapshot(&[])}).to_string())
        };
        Ok(WorkspaceResponse {
            status,
            body,
            content_type: Some("application/json".into()),
        })
    }
}

struct Other;
#[async_trait]
impl WorkerObservationProvider for Other {
    async fn list_worker_sessions(
        &self,
    ) -> Result<Vec<WorkerObservationSubject>, WorkerObservationError> {
        panic!("no discovery")
    }
    async fn capture_worker_session(
        &self,
        _: &WorkerObservationSubjectRef,
    ) -> Result<WorkerSessionCapture, WorkerObservationError> {
        panic!("crossed authorization boundary")
    }
}

fn overview(client: Arc<Fixture>) -> Arc<dyn Tool> {
    let mut tools = Vec::new();
    let providers = CompositeWorkerObservationProvider::new(vec![
        Arc::new(WorkspaceClientWorkerObservationProvider::new(
            client.clone(),
        )),
        Arc::new(Other),
    ]);
    let report = FeatureRegistryBuilder::new()
        .with_module(manage_worker_feature(client, None, false))
        .with_module(WorkerObservationFeature::new(Arc::new(providers)))
        .install_into_pending(&mut tools, &mut HookRegistryBuilder::default());
    assert!(!report.has_errors());
    tools
        .into_iter()
        .map(|tool| tool())
        .find(|(meta, _)| meta.name == "ViewSessionOverview")
        .unwrap()
        .1
}

const INPUT: &str = r#"{"target":{"kind":"runtime_worker","runtime_id":"private-runtime","worker_id":"private-worker"}}"#;

#[tokio::test]
async fn authorized_capture_does_not_prepare_a_diagnostic_reference() {
    let mut contexts = [
        ToolExecutionContext::direct(),
        ToolExecutionContext::direct(),
    ];
    contexts[1].logical_call_id = Some(crate::session_history::SessionHistoryEntryId::new().0);
    for context in contexts {
        let client = Arc::new(Fixture {
            target: 204,
            capture: 200,
            ..Default::default()
        });
        assert!(
            overview(client.clone())
                .execute(INPUT, context)
                .await
                .is_ok()
        );
        assert_eq!(client.reads.load(SeqCst), 1);
    }
}

#[tokio::test]
async fn missing_or_revoked_at_capture_never_tries_another_provider() {
    for capture in [403, 404] {
        let client = Arc::new(Fixture {
            target: 204,
            capture,
            ..Default::default()
        });
        let error = overview(client.clone())
            .execute(INPUT, agen::tool::ToolExecutionContext::direct())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not found or is not accessible"));
        assert_eq!(client.reads.load(SeqCst), 1);
    }
}

#[tokio::test]
async fn only_opaque_reference_links_indistinguishable_errors_to_authorization_stage() {
    use std::io::{Read, Seek};
    let mut log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(log.try_clone().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut public = None;
    let mut references = std::collections::HashSet::new();
    for (fail_operation, operation_status, target, stage, reason) in [
        (
            1,
            503,
            204,
            "control_operation",
            "host_authorization_unavailable",
        ),
        (
            2,
            503,
            204,
            "capture_operation",
            "host_authorization_unavailable",
        ),
        (
            2,
            403,
            204,
            "capture_operation",
            "host_authorization_denied",
        ),
        (0, 0, 403, "control_target", "inaccessible"),
        (0, 0, 404, "control_target", "inaccessible"),
        (0, 0, 503, "control_target", "dependency_failure"),
        (0, 0, 504, "control_target", "timeout"),
        (
            0,
            0,
            200,
            "control_target",
            "host_authorization_response_invalid",
        ),
    ] {
        let call_id = crate::session_history::SessionHistoryEntryId::new().0;
        for (logical_call_id, reused) in [
            (Some(call_id.clone()), true),
            (None, false),
            (Some("private-legacy-value".to_owned()), false),
        ] {
            let client = Arc::new(Fixture {
                target,
                fail_operation,
                operation_status: Some(operation_status),
                host_ref: Some(OperationRef::fresh()),
                capture: 200,
                ..Default::default()
            });
            // Even a UUID-shaped provider call ID cannot stand in for the
            // Host-bound logical identity supplied outside the Tool arguments.
            let provider_id = uuid::Uuid::now_v7().to_string();
            let mut context = ToolExecutionContext::new(&provider_id, "batch", 0);
            context.logical_call_id = logical_call_id;
            let error = overview(client.clone())
                .execute(INPUT, context)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(client.reads.load(SeqCst), 0);
            assert!(!error.contains("private-") && error.contains("re-query"));
            let (message, suffix) = error.split_once("(reference: ").unwrap();
            let reference = suffix.strip_suffix(')').unwrap();
            assert_eq!(reference == call_id, reused);
            assert_ne!(reference, provider_id);
            let uuid = uuid::Uuid::parse_str(reference).unwrap();
            assert_eq!(uuid.get_version_num(), 7);
            assert!(references.insert(uuid));
            assert_eq!(public.get_or_insert_with(|| message.to_owned()), message);
            log.rewind().unwrap();
            let mut events = String::new();
            log.read_to_string(&mut events).unwrap();
            let event = events
                .lines()
                .find(|event| event.contains(reference))
                .unwrap();
            assert!(!event.contains("private-"));
            if fail_operation != 0 {
                let host_ref = client.host_ref.unwrap().to_string();
                assert!(event.contains(&host_ref));
                assert!(!error.contains(&host_ref));
            }
            let fields = &serde_json::from_str::<serde_json::Value>(event).unwrap()["fields"];
            assert_eq!(fields["observation_ref"], reference);
            assert_eq!(fields["stage"], stage);
            assert_eq!(fields["reason"], reason);
        }
    }
}

#[tokio::test]
async fn failed_list_authorization_cannot_be_replaced_by_another_source() {
    let client = Arc::new(Fixture {
        fail_operation: 1,
        ..Default::default()
    });
    let composite = CompositeWorkerObservationProvider::new(vec![
        Arc::new(WorkspaceClientWorkerObservationProvider::new(client)),
        Arc::new(Other),
    ]);
    assert!(matches!(
        composite.list_worker_sessions().await,
        Err(WorkerObservationError::NotFound)
    ));
}
