//! One representative signed Tool -> Host router/store -> Local provider path.
//! Worker creation is the existing Fixture substitute; request proof verification,
//! current Subject policy, adapter, registered Bash factory and Local execution
//! are real. The isolated DB executor alone is fault-injected.
use super::*;
use std::result::Result;
use std::sync::atomic::{AtomicUsize, Ordering};
use workdir::*;

#[derive(Debug)]
struct CountedLocal {
    local: LocalWorkdirSession,
    starts: AtomicUsize,
}
#[async_trait::async_trait]
impl WorkdirSession for CountedLocal {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signed_registered_bash_distinguishes_policy_denial_and_store_unavailability_before_dispatch()
 {
    let mut f = Fixture::new().await;
    owner_subject_policy(
        &f.api,
        &f.owner,
        &f.subject,
        key_assignment(&["bash.execute"]),
    )
    .await;
    let executor = crate::db_executor::DbExecutor::new(crate::db_executor::DbExecutorLimits {
        workers: std::num::NonZeroUsize::new(1).unwrap(),
        queued: std::num::NonZeroUsize::new(1).unwrap(),
    })
    .unwrap();
    f.api.store = Arc::new(
        SqliteWorkspaceStore::open_for_test(&f.api.config.database_path)
            .unwrap()
            .with_db_executor(executor.clone()),
    );
    let root = tempfile::tempdir().unwrap();
    let provider = Arc::new(CountedLocal {
        local: LocalWorkdirSession::new(
            manifest::Scope::writable(root.path()).unwrap(),
            root.path().into(),
        ),
        starts: AtomicUsize::new(0),
    });
    let client = f.client(&f.source);
    let session = worker::authorized_workdir::authorized_workdir_session(
        provider.clone(),
        client.clone(),
        "fixture-local-attachment".into(),
    );
    let (meta, tool) =
        tools::bash_tool(session.clone(), tools::bash_output::BashOutputView::new())();
    assert_eq!(meta.name, "Bash");
    let output = tool
        .execute(
            r#"{"command":"printf authorized", "cwd":".", "timeout":5}"#,
            Default::default(),
        )
        .await
        .unwrap();
    assert!(output.content.unwrap().contains("authorized"));
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);

    owner_subject_policy(&f.api, &f.owner, &f.subject, key_assignment(&[])).await;
    let denied = tool
        .execute(
            r#"{"command":"printf private-command-secret > denied", "cwd":".", "timeout":5}"#,
            Default::default(),
        )
        .await
        .unwrap_err();
    let agen::tool::ToolError::ExecutionFailure(denied) = denied else {
        panic!("expected typed policy failure")
    };
    let denied: Value = serde_json::from_str(denied.content.as_ref().unwrap()).unwrap();
    assert_eq!(denied["failure"]["details"]["classification"], "denied");
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
    assert!(!root.path().join("denied").exists());
    owner_subject_policy(
        &f.api,
        &f.owner,
        &f.subject,
        key_assignment(&["bash.execute"]),
    )
    .await;

    let (started, started_rx) = tokio::sync::oneshot::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let blocked = executor.clone();
    let blocker = tokio::spawn(async move {
        blocked
            .run(move || -> crate::Result<()> {
                let _ = started.send(());
                let _ = release_rx.recv_timeout(std::time::Duration::from_secs(20));
                Ok(())
            })
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), started_rx)
        .await
        .unwrap()
        .unwrap();
    let mut queued = Box::pin(executor.run(|| -> crate::Result<()> { Ok(()) }));
    assert!(futures::poll!(queued.as_mut()).is_pending());
    let before = client.authorization_requests.lock().unwrap().len();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tool.execute(
            r#"{"command":"printf private-command-secret > unavailable", "cwd":".", "timeout":5}"#,
            Default::default(),
        ),
    )
    .await;
    release.send(()).unwrap();
    blocker.await.unwrap().unwrap();
    queued.await.unwrap();
    let error = result
        .expect("authorization admission must fail without waiting for queued SQL")
        .unwrap_err();
    let agen::tool::ToolError::ExecutionFailure(output) = error else {
        panic!("expected typed unavailable failure: {error:?}")
    };
    let wire: Value = serde_json::from_str(output.content.as_ref().unwrap()).unwrap();
    assert_eq!(
        wire["failure"]["reason"],
        "runtime_trust_authority_unavailable"
    );
    assert_eq!(
        wire["failure"]["details"]["host_authorization"]["verification"],
        "unverified"
    );
    assert!(wire["failure"]["details"]["host_authorization"]["request_ref"].is_string());
    assert_eq!(wire["failure"]["details"]["classification"], "unavailable");
    assert_eq!(
        client.authorization_requests.lock().unwrap().len(),
        before + 1,
        "no automatic authorization retry"
    );
    assert_eq!(
        provider.starts.load(Ordering::SeqCst),
        1,
        "only the first, authorized operation reached the provider"
    );
    assert!(!root.path().join("unavailable").exists());
    let text = serde_json::to_string(&output).unwrap();
    for secret in [
        "private-command-secret",
        root.path().to_str().unwrap(),
        "db_capacity_exceeded",
    ] {
        assert!(!text.contains(secret));
    }
    session.close().await.unwrap();
    assert_eq!(
        client.authorization_requests.lock().unwrap().len(),
        before + 1,
        "close must not recover a start that authorization never dispatched"
    );
}
