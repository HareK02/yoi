//! Attached checkout -> typed HTTP codec -> production Host adapter -> counted provider.
//! Only the remote authority decision/endpoint is substituted; no live Workspace is used.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use workdir::authorization::{
    HostAuthorizationClassification as C, HostAuthorizationFailure as F,
    HostAuthorizationReason as R, HostAuthorizationVerification as V,
};
use workdir::http::{WorkdirTransportError, WorkdirTransportErrorCode as Code};

#[derive(Debug)]
struct Authority(F);
impl WorkspaceClient for Authority {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace/test")
    }
    fn kind(&self) -> &str {
        "isolated-authority-fault"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn authorize_operation_scope(
        &self,
        _: &str,
        _: &server_api::authorization::PermissionResource,
    ) -> Result<Option<server_api::authorization::PermissionResource>, WorkspaceClientError> {
        Err(WorkspaceClientError::AuthorizationFailed(self.0))
    }
    fn execute(&self, _: WorkspaceRequest) -> Result<WorkspaceResponse, WorkspaceClientError> {
        panic!("authority decision only")
    }
}

#[derive(Debug)]
struct Provider {
    workdir: Workdir,
    calls: AtomicUsize,
}
#[async_trait]
impl WorkdirSession for Provider {
    fn workdir(&self) -> &Workdir {
        &self.workdir
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        WorkdirSessionCapabilities::ALL
    }
    async fn checkout_execute(
        &self,
        _: workdir::CheckoutRequest,
    ) -> Result<workdir::CheckoutResult, WorkdirError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(WorkdirError::OutcomeUnknown(
            "provider response lost".into(),
        ))
    }
    async fn stat(&self, _: StatRequest) -> Result<StatResult, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn read(&self, _: ReadRequest) -> Result<ReadResult, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn write(&self, _: WriteRequest) -> Result<WriteResult, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn edit(&self, _: EditRequest) -> Result<EditResult, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn list(&self, _: ListRequest) -> Result<ListResult, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn glob(&self, _: GlobRequest) -> Result<GlobResult, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn grep(&self, _: GrepRequest) -> Result<GrepResult, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn start_command(&self, _: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn command_status(&self, _: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn command_output(&self, _: CommandOutputRequest) -> Result<CommandOutput, WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn cancel_command(&self, _: CommandHandle) -> Result<(), WorkdirError> {
        panic!("unexpected provider operation")
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        Ok(())
    }
}

#[derive(Debug)]
struct Endpoint {
    session: WorkdirSessionHandle,
    calls: AtomicUsize,
    projected: bool,
}
impl WorkspaceClient for Endpoint {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace/test")
    }
    fn kind(&self) -> &str {
        "isolated-checkout-endpoint"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let request: workdir::workspace::WorkspaceWorkdirSessionOperationRequest =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let Operation::CheckoutExecute(checkout) = request.operation else {
            panic!("checkout expected")
        };
        let operation = workdir::failure::WorkdirFailureOperation::CheckoutExecute;
        let error =
            futures::executor::block_on(self.session.checkout_execute(checkout)).unwrap_err();
        let error = error.with_operation_ref(request.operation_ref.unwrap());
        let transport = WorkdirTransportError::from_workdir_error(&error);
        let code = transport.code;
        let legacy = server_api::WorkdirOperationApiError::provider(transport.clone());
        if self.projected {
            let details = workdir::failure::WorkdirFailureDetails {
                host_authorization: error.host_authorization(),
                operation_ref: error.operation_ref(),
                operation,
                classification: code,
                denial_reason: error.denial_reason(),
                failure_reason: error.failure_reason(),
            };
            let projected = error_contract::project_failure::<error_contract::Browser, _>(
                &error_contract::FailureFacts::new(details).unwrap(),
                &workdir::failure::WorkdirFailureVisibility {
                    can_view_cause: true,
                },
            )
            .unwrap();
            let error = server_api::WorkdirHttpApiError::projected(legacy, projected);
            Ok(WorkspaceResponse {
                status: code.http_status(),
                content_type: Some(error_contract::problem::PROBLEM_CONTENT_TYPE.into()),
                body: serde_json::to_string(&error).unwrap(),
            })
        } else {
            Ok(WorkspaceResponse {
                status: code.http_status(),
                content_type: Some("application/json".into()),
                body: serde_json::to_string(&transport).unwrap(),
            })
        }
    }
}

#[tokio::test]
async fn attached_checked_mutations_keep_host_failure_but_not_provider_response_loss() {
    for projected in [false, true] {
        for operation in [
            workdir::CheckoutOperation::Write {
                content: b"secret-content".to_vec(),
                expected_hash: [0; 32],
            },
            workdir::CheckoutOperation::Edit {
                old_string: "old".into(),
                new_string: "new".into(),
                replace_all: false,
                expected_hash: [0; 32],
            },
            workdir::CheckoutOperation::Create {
                path: workdir::WorkdirPath::new("new.txt").unwrap(),
                content: b"secret-content".to_vec(),
            },
        ] {
            let diagnostic = F {
                classification: C::Unavailable,
                reason: R::DatabaseAuthorityUnavailable,
                verification: V::RequestVerified,
                request_ref: Some(workdir::diagnostic::OperationRef::fresh()),
            };
            let provider = Arc::new(Provider {
                workdir: Workdir::new("isolated"),
                calls: AtomicUsize::new(0),
            });
            let authorized = worker::authorized_workdir::authorized_workdir_session(
                provider.clone(),
                Arc::new(Authority(diagnostic)),
                "fixture-workdir".into(),
            );
            let endpoint = Arc::new(Endpoint {
                session: authorized,
                calls: AtomicUsize::new(0),
                projected,
            });
            let attached = WorkspaceAttachedWorkdirSession::handle(endpoint.clone(), "checkout");
            let request = workdir::CheckoutRequest {
                target: workdir::WorkdirPath::new("file.txt").unwrap(),
                validator: vec![1],
                operation,
            };
            let reference = workdir::diagnostic::OperationRef::fresh();
            let error =
                workdir::diagnostic::scope(reference, attached.checkout_execute(request.clone()))
                    .await
                    .unwrap_err();
            assert!(
                matches!(error.classification_source(), WorkdirError::Unavailable(_)),
                "projected={projected}: {error:?}"
            );
            assert_eq!(error.host_authorization(), Some(diagnostic));
            assert_eq!(error.failure_reason(), Some(diagnostic.failure_reason()));
            assert_eq!(error.operation_ref(), Some(reference));
            let public =
                serde_json::to_string(&WorkdirTransportError::from_workdir_error(&error)).unwrap();
            assert!(public.contains(&diagnostic.request_ref.unwrap().to_string()));
            assert!(!public.contains("secret-content"));
            assert_eq!(
                provider.calls.load(Ordering::SeqCst),
                0,
                "Host failed before provider dispatch"
            );
            assert_eq!(
                endpoint.calls.load(Ordering::SeqCst),
                1,
                "no implicit retry"
            );

            let endpoint = Arc::new(Endpoint {
                session: provider.clone(),
                calls: AtomicUsize::new(0),
                projected,
            });
            let attached = WorkspaceAttachedWorkdirSession::handle(endpoint.clone(), "checkout");
            let error = attached.checkout_execute(request).await.unwrap_err();
            assert!(matches!(
                error.classification_source(),
                WorkdirError::OutcomeUnknown(_)
            ));
            assert_eq!(error.host_authorization(), None);
            assert_eq!(
                provider.calls.load(Ordering::SeqCst),
                1,
                "genuine provider dispatch"
            );
            assert_eq!(
                endpoint.calls.load(Ordering::SeqCst),
                1,
                "response loss is not retried"
            );
        }
    }
}

#[tokio::test]
async fn attached_checked_mutation_unclassified_unavailable_stays_unknown() {
    let client = Arc::new(RecordingWorkspaceClient::new(vec![error_response(
        503,
        Code::Unavailable,
        "unclassified unavailable",
    )]));
    let attached = WorkspaceAttachedWorkdirSession::handle(client.clone(), "checkout");
    let error = attached
        .checkout_execute(workdir::CheckoutRequest {
            target: workdir::WorkdirPath::new("file.txt").unwrap(),
            validator: vec![1],
            operation: workdir::CheckoutOperation::Create {
                path: workdir::WorkdirPath::new("new.txt").unwrap(),
                content: vec![],
            },
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error.classification_source(),
        WorkdirError::OutcomeUnknown(_)
    ));
    assert_eq!(client.requests().len(), 1);
}
