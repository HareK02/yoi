//! Registered Tool factories, Host authorization client and real Local provider.
//! Only Host HTTP/transport outcomes are injected; the adapter, router, provider
//! dispatch, Tool projection and result serialization use production code.
use super::*;
use std::sync::atomic::AtomicUsize;
use workdir::authorization::{
    HostAuthorizationClassification as Class, HostAuthorizationFailure as Failure,
    HostAuthorizationReason as Reason, HostAuthorizationVerification as Verification,
};

#[derive(Debug)]
struct Host {
    response: crate::WorkspaceResponse,
    requests: AtomicUsize,
    transport: bool,
}
impl WorkspaceClient for Host {
    fn kind(&self) -> &str {
        "bound-test"
    }
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        assert!(request.path.ends_with("/authorization/check"));
        if self.transport {
            return Err(WorkspaceClientError::AuthorizationFailed(Failure::local(
                Class::Transport,
                Reason::Transport,
            )));
        }
        Ok(self.response.clone())
    }
}

#[derive(Debug)]
struct Provider {
    local: LocalWorkdirSession,
    reads: AtomicUsize,
    starts: AtomicUsize,
}
#[async_trait]
impl WorkdirSession for Provider {
    fn workdir(&self) -> &Workdir {
        self.local.workdir()
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.local.capabilities()
    }
    async fn stat(&self, r: StatRequest) -> Result<StatResult, WorkdirError> {
        self.local.stat(r).await
    }
    async fn read(&self, r: ReadRequest) -> Result<ReadResult, WorkdirError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.local.read(r).await
    }
    async fn write(&self, r: WriteRequest) -> Result<WriteResult, WorkdirError> {
        self.local.write(r).await
    }
    async fn edit(&self, r: EditRequest) -> Result<EditResult, WorkdirError> {
        self.local.edit(r).await
    }
    async fn list(&self, r: ListRequest) -> Result<ListResult, WorkdirError> {
        self.local.list(r).await
    }
    async fn glob(&self, r: GlobRequest) -> Result<GlobResult, WorkdirError> {
        self.local.glob(r).await
    }
    async fn grep(&self, r: GrepRequest) -> Result<GrepResult, WorkdirError> {
        self.local.grep(r).await
    }
    async fn start_command(&self, r: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.local.start_command(r).await
    }
    async fn command_status(&self, r: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        self.local.command_status(r).await
    }
    async fn command_output(&self, r: CommandOutputRequest) -> Result<CommandOutput, WorkdirError> {
        self.local.command_output(r).await
    }
    async fn cancel_command(&self, r: CommandHandle) -> Result<(), WorkdirError> {
        self.local.cancel_command(r).await
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        self.local.close().await
    }
}

fn setup(
    response: WorkspaceResponse,
    transport: bool,
) -> (TempDir, Arc<Host>, Arc<Provider>, WorkdirSessionHandle) {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("note"), "public content").unwrap();
    let host = Arc::new(Host {
        response,
        requests: AtomicUsize::new(0),
        transport,
    });
    let provider = Arc::new(Provider {
        local: LocalWorkdirSession::new(
            manifest::Scope::writable(root.path()).unwrap(),
            root.path().into(),
        )
        .with_command_host(workdir::CommandHost::unconfined())
        .unwrap(),
        reads: AtomicUsize::new(0),
        starts: AtomicUsize::new(0),
    });
    let session =
        authorized_workdir_session(provider.clone(), host.clone(), "attachment-id".into());
    (root, host, provider, session)
}

fn response(status: u16, diagnostic: Option<Failure>) -> WorkspaceResponse {
    let mut body = server_api::RepositoryApiError::new(
        status,
        "private-error",
        "/host/private token-secret proof-secret command-secret prompt-secret",
        vec![],
    );
    body.authorization = diagnostic;
    WorkspaceResponse {
        status,
        content_type: Some("application/json".into()),
        body: serde_json::to_string(&body).unwrap(),
    }
}

#[tokio::test]
async fn host_failure_matrix_retains_reason_verification_and_never_dispatches_or_retries() {
    let cases = [
        (
            Class::Denied,
            Reason::HostDenied,
            Verification::Unverified,
            403,
        ),
        (
            Class::Unavailable,
            Reason::RuntimeTrustAuthorityUnavailable,
            Verification::Unverified,
            503,
        ),
        (
            Class::Unavailable,
            Reason::ReplayAuthorityUnavailable,
            Verification::RequestVerified,
            503,
        ),
        (
            Class::Denied,
            Reason::Replay,
            Verification::RequestVerified,
            401,
        ),
        (
            Class::OutcomeUnknown,
            Reason::OutcomeUnknown,
            Verification::Unverified,
            0,
        ),
    ];
    for (classification, reason, verification, status) in cases {
        let diagnostic = Failure {
            classification,
            reason,
            verification,
            request_ref: Some(workdir::diagnostic::OperationRef::fresh()),
        };
        let (_root, host, provider, session) = setup(response(status, Some(diagnostic)), false);
        // An injected typed client unknown result, not an invalid HTTP status.
        let session = if status == 0 {
            let client = Arc::new(UnknownHost);
            authorized_workdir_session(provider.clone(), client, "attachment-id".into())
        } else {
            session
        };
        let (meta, tool) =
            tools::bash_tool(session.clone(), tools::bash_output::BashOutputView::new())();
        assert_eq!(meta.name, "Bash");
        let error = tool
            .execute(
                r#"{"command":"printf command-secret", "cwd":".", "timeout":5}"#,
                Default::default(),
            )
            .await
            .unwrap_err();
        let agen::tool::ToolError::ExecutionFailure(output) = error else {
            panic!("expected structured failure: {error:?}")
        };
        let content = output.content.as_ref().unwrap();
        let wire: serde_json::Value = serde_json::from_str(content).unwrap();
        assert_eq!(wire["failure"]["reason"], reason.as_str());
        assert_eq!(
            wire["failure"]["details"]["host_authorization"]["verification"],
            verification.as_str()
        );
        if status != 0 {
            assert_eq!(
                wire["failure"]["details"]["host_authorization"]["request_ref"],
                diagnostic.request_ref.unwrap().to_string()
            );
            assert_eq!(
                host.requests.load(Ordering::SeqCst),
                1,
                "authorization unavailability must not enter command-start replay"
            );
        }
        assert!(wire["failure"]["details"]["operation_ref"].is_string());
        // The same published Tool result can be saved/reloaded without dropping facts.
        let saved = serde_json::to_string(&output).unwrap();
        let restored: agen::tool::ToolOutput = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.content, output.content);
        for secret in [
            "/host/private",
            "token-secret",
            "proof-secret",
            "command-secret",
            "prompt-secret",
        ] {
            assert!(!saved.contains(secret), "{saved}");
        }
        assert_eq!(provider.starts.load(Ordering::SeqCst), 0);
        let (_, read_tool) = tools::read_tool(session.clone(), tools::Tracker::new())();
        let error = read_tool
            .execute(r#"{"file_path":"note"}"#, Default::default())
            .await
            .unwrap_err();
        let agen::tool::ToolError::ExecutionFailure(read) = error else {
            panic!("expected typed Read failure: {error:?}")
        };
        let read: serde_json::Value = serde_json::from_str(read.content.as_ref().unwrap()).unwrap();
        assert_eq!(read["failure"]["reason"], reason.as_str());
        assert_eq!(provider.reads.load(Ordering::SeqCst), 0);
        session.close().await.unwrap();
    }
}

#[derive(Debug)]
struct UnknownHost;
impl WorkspaceClient for UnknownHost {
    fn kind(&self) -> &str {
        "bound-test"
    }
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(&self, _: WorkspaceRequest) -> Result<WorkspaceResponse, WorkspaceClientError> {
        Err(WorkspaceClientError::AuthorizationFailed(Failure::local(
            Class::OutcomeUnknown,
            Reason::OutcomeUnknown,
        )))
    }
}

#[tokio::test]
async fn unrecognized_transport_and_invalid_responses_fail_closed_without_inventing_denial() {
    for case in [
        "transport",
        "malformed",
        "oversized",
        "wrong-class",
        "unknown-reason",
        "wrong-media",
        "generic-503",
        "malformed-401",
        "malformed-403",
        "wrong-media-401",
        "wrong-media-403",
        "generic-401",
        "generic-403",
    ] {
        let mut r = response(
            503,
            Some(Failure {
                classification: Class::Unavailable,
                reason: Reason::RuntimeTrustAuthorityUnavailable,
                verification: Verification::Unverified,
                request_ref: Some(workdir::diagnostic::OperationRef::fresh()),
            }),
        );
        let expected = match case {
            "transport" => Reason::Transport,
            "malformed" => {
                r.status = 200;
                r.body = "invalid-json /host/private token-secret".into();
                Reason::ResponseInvalid
            }
            "oversized" => {
                r.body = "x".repeat(17 * 1024);
                Reason::ResponseInvalid
            }
            "wrong-class" => {
                r.status = 403;
                Reason::ResponseInvalid
            }
            "unknown-reason" => {
                r.body = r.body.replace(
                    "runtime_trust_authority_unavailable",
                    "private-secret-reason",
                );
                Reason::ResponseInvalid
            }
            "wrong-media" | "wrong-media-401" | "wrong-media-403" => {
                r.status = if case.ends_with("401") {
                    401
                } else if case.ends_with("403") {
                    403
                } else {
                    503
                };
                r.content_type = Some("text/plain".into());
                Reason::ResponseInvalid
            }
            "malformed-401" | "malformed-403" => {
                r.status = if case.ends_with("401") { 401 } else { 403 };
                r.body = "invalid-json /host/private token-secret".into();
                Reason::ResponseInvalid
            }
            _ => {
                let status = if case.ends_with("401") {
                    401
                } else if case.ends_with("403") {
                    403
                } else {
                    503
                };
                r = response(status, None);
                Reason::Rejected
            }
        };
        let (_root, host, provider, session) = setup(r, case == "transport");
        let error = session
            .start_command(command("printf command-secret"))
            .await
            .unwrap_err();
        assert_eq!(
            error.host_authorization().unwrap().reason,
            expected,
            "{case}"
        );
        assert!(!matches!(
            error.classification_source(),
            WorkdirError::Denied(_)
        ));
        assert_eq!(provider.starts.load(Ordering::SeqCst), 0);
        assert_eq!(host.requests.load(Ordering::SeqCst), 1);
        assert!(!format!("{error:?}").contains("secret"));
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn valid_authorization_alone_reaches_real_provider_with_existing_checks() {
    let (_root, host, provider, session) = setup(
        WorkspaceResponse {
            status: 200,
            content_type: Some("application/json".into()),
            body: "{}".into(),
        },
        false,
    );
    let (_, tool) = tools::bash_tool(session.clone(), tools::bash_output::BashOutputView::new())();
    let output = tool
        .execute(
            r#"{"command":"printf authorized", "cwd":".", "timeout":5}"#,
            Default::default(),
        )
        .await
        .unwrap();
    assert!(output.content.unwrap().contains("authorized"));
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
    assert!(host.requests.load(Ordering::SeqCst) >= 1);
    session.close().await.unwrap();
}
