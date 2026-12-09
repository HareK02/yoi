//! One representative signed Tool -> Host router/store -> Local provider path.
//! Worker creation is the existing Fixture substitute; request proof verification,
//! current Subject policy, adapter, registered Bash factory and Local execution
//! are real. The isolated DB executor alone is fault-injected in the signed case.
//! The in-process case uses the production BoundOperationClient and corrupts only
//! its fixture authority table to prove typed storage failure across that binding.
use super::*;
use std::result::Result;
use std::sync::atomic::{AtomicUsize, Ordering};
use workdir::*;

#[derive(Clone, Default)]
struct BoundLog(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for BoundLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn signed_registered_bash_retains_authority_failure_after_successful_proof_verification() {
    use tracing::instrument::WithSubscriber;

    let f = Fixture::new().await;
    owner_subject_policy(
        &f.api,
        &f.owner,
        &f.subject,
        key_assignment(&["bash.execute"]),
    )
    .await;
    let root = tempfile::tempdir().unwrap();
    let provider = Arc::new(CountedLocal {
        local: LocalWorkdirSession::new(
            manifest::Scope::writable(root.path()).unwrap(),
            root.path().into(),
        ),
        starts: AtomicUsize::new(0),
        reads: AtomicUsize::new(0),
    });
    let client = f.client(&f.source);
    let session = worker::authorized_workdir::authorized_workdir_session(
        provider.clone(),
        client.clone(),
        "signed-local-attachment".into(),
    );
    let (_, tool) = tools::bash_tool(session.clone(), tools::bash_output::BashOutputView::new())();
    // Proof trust/JTI/catalog/singleton checks remain intact. Only the policy
    // table queried later by the domain handler is unavailable in this isolated DB.
    f.api
        .config_store
        .with_conn(|conn| {
            conn.execute_batch(
                "ALTER TABLE workspace_configuration_policies RENAME TO private_authority_secret",
            )?;
            Ok(())
        })
        .unwrap();
    let error = tool
        .execute(
            r#"{"command":"printf private-command-secret > forbidden", "cwd":".", "timeout":5}"#,
            Default::default(),
        )
        .await
        .unwrap_err();
    let agen::tool::ToolError::ExecutionFailure(output) = error else {
        panic!("expected typed post-proof failure: {error:?}")
    };
    let wire: Value = serde_json::from_str(output.content.as_ref().unwrap()).unwrap();
    assert_eq!(wire["failure"]["reason"], "host_authorization_unavailable");
    assert_eq!(wire["failure"]["details"]["classification"], "unavailable");
    assert_eq!(
        wire["failure"]["details"]["host_authorization"]["verification"],
        "request_verified"
    );
    assert!(wire["failure"]["details"]["host_authorization"]["request_ref"].is_string());
    assert_eq!(provider.starts.load(Ordering::SeqCst), 0);
    assert_eq!(
        client.authorization_requests.lock().unwrap().len(),
        1,
        "no hidden authorization retry"
    );
    assert!(!root.path().join("forbidden").exists());
    let public = serde_json::to_string(&output).unwrap();
    for secret in [
        "private-command-secret",
        "private_authority_secret",
        "sqlite_unavailable",
        root.path().to_str().unwrap(),
    ] {
        assert!(!public.contains(secret));
    }
    // Both HTTP authorization methods preserve the same closed diagnostic and
    // independently correlated private log after their executor returns.
    for (suffix, body) in [
        (
            "check",
            json!({"operation":"bash.execute","resource":{"kind":"workdir","working_directory_id":"signed-local-attachment","path":".","recursive":true}}),
        ),
        (
            "bound-check",
            json!({"operation":"bash.execute","target":{"kind":"subject"}}),
        ),
    ] {
        let path = format!("/api/w/{TEST_WORKSPACE_ID}/authorization/{suffix}");
        let request = runtime_source_request(
            &f.identity,
            Some(&f.source.worker_id),
            "POST",
            &path,
            serde_json::to_vec(&body).unwrap(),
        );
        let log = BoundLog::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .json()
            .flatten_event(true)
            .with_writer(move || writer.clone())
            .finish();
        let (status, body) = response(&f.api, request).with_subscriber(subscriber).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{suffix}: {body}");
        let diagnostic = &body["authorization"];
        assert_eq!(diagnostic["classification"], "unavailable");
        assert_eq!(diagnostic["verification"], "request_verified");
        let reference = diagnostic["request_ref"].as_str().unwrap();
        let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let event = logs
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|event| event["event"] == "host_operation_authorization_failed")
            .unwrap();
        assert!(event["request_ref"].as_str().unwrap().contains(reference));
        assert_eq!(event["private_cause"], "sqlite_unavailable");
        let public = body.to_string();
        for secret in [
            "private_authority_secret",
            "sqlite_unavailable",
            root.path().to_str().unwrap(),
        ] {
            assert!(!public.contains(secret));
        }
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn bound_registered_tools_preserve_denial_and_authority_failure_before_provider_dispatch() {
    // This current-thread runtime also polls Bash's spawned startup owner.
    // Keep its thread-local subscriber active across those task boundaries.

    let f = Fixture::new().await;
    owner_subject_policy(
        &f.api,
        &f.owner,
        &f.subject,
        key_assignment(&["bash.execute", "filesystem.read"]),
    )
    .await;
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("note"), "authorized read").unwrap();
    let provider = Arc::new(CountedLocal {
        local: LocalWorkdirSession::new(
            manifest::Scope::writable(root.path()).unwrap(),
            root.path().into(),
        )
        .with_command_host(workdir::CommandHost::unconfined())
        .unwrap(),
        starts: AtomicUsize::new(0),
        reads: AtomicUsize::new(0),
    });
    let session = worker::authorized_workdir::authorized_workdir_session(
        provider.clone(),
        subject_authorization::bind_operation_client(&f.api, &f.source),
        "bound-local-attachment".into(),
    );
    let (_, bash) = tools::bash_tool(session.clone(), tools::bash_output::BashOutputView::new())();
    let (_, read) = tools::read_tool(session.clone(), tools::Tracker::new())();
    assert!(
        bash.execute(
            r#"{"command":"printf authorized", "cwd":".", "timeout":5}"#,
            Default::default()
        )
        .await
        .unwrap()
        .content
        .unwrap()
        .contains("authorized")
    );
    assert!(
        read.execute(r#"{"file_path":"note"}"#, Default::default())
            .await
            .unwrap()
            .content
            .unwrap()
            .contains("authorized read")
    );
    let initial_starts = provider.starts.load(Ordering::SeqCst);
    let initial_reads = provider.reads.load(Ordering::SeqCst);
    assert_eq!(initial_starts, 1);
    assert_eq!(initial_reads, 1);

    for (case, classification, reason) in [
        ("revoked", "denied", "host_authorization_denied"),
        ("storage", "unavailable", "host_authorization_unavailable"),
    ] {
        owner_subject_policy(
            &f.api,
            &f.owner,
            &f.subject,
            key_assignment(if case == "revoked" {
                &[]
            } else {
                &["bash.execute", "filesystem.read"]
            }),
        )
        .await;
        if case == "storage" {
            f.api
                .config_store
                .with_conn(|conn| {
                    conn.execute_batch(
                        "ALTER TABLE subject_deletion_workers RENAME TO private_authority_secret",
                    )?;
                    Ok(())
                })
                .unwrap();
        }
        let log = BoundLog::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .json()
            .flatten_event(true)
            .with_writer(move || writer.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let results = async {
            let bash = bash.execute(r#"{"command":"printf private-command-secret > forbidden", "cwd":".", "timeout":5}"#, Default::default()).await.unwrap_err();
            let read = read.execute(r#"{"file_path":"note"}"#, Default::default()).await.unwrap_err();
            [bash, read]
        }.await;
        drop(guard);
        let logs = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let events: Vec<Value> = logs
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["event"] == "host_operation_authorization_failed")
            .collect();
        assert_eq!(
            events.len(),
            2,
            "one Host failure per operation, no automatic retry: {logs}"
        );
        for error in results {
            let agen::tool::ToolError::ExecutionFailure(output) = error else {
                panic!("expected typed bound failure: {error:?}")
            };
            let wire: Value = serde_json::from_str(output.content.as_ref().unwrap()).unwrap();
            assert_eq!(wire["failure"]["reason"], reason);
            assert_eq!(wire["failure"]["details"]["classification"], classification);
            let host = &wire["failure"]["details"]["host_authorization"];
            assert_eq!(host["verification"], "unverified");
            let reference = host["request_ref"].as_str().unwrap();
            let event = events
                .iter()
                .find(|event| {
                    event["request_ref"]
                        .as_str()
                        .is_some_and(|value| value.contains(reference))
                })
                .unwrap();
            assert_eq!(
                event["private_cause"],
                if case == "storage" {
                    "sqlite_unavailable"
                } else {
                    "permission_denied"
                }
            );
            let text = serde_json::to_string(&output).unwrap();
            for secret in [
                "private-command-secret",
                "private_authority_secret",
                "sqlite_unavailable",
                root.path().to_str().unwrap(),
            ] {
                assert!(
                    !text.contains(secret),
                    "public bound failure exposed private source"
                );
            }
        }
        assert_eq!(provider.starts.load(Ordering::SeqCst), initial_starts);
        assert_eq!(provider.reads.load(Ordering::SeqCst), initial_reads);
        assert!(!root.path().join("forbidden").exists());
        if case == "storage" {
            f.api
                .config_store
                .with_conn(|conn| {
                    conn.execute_batch(
                        "ALTER TABLE private_authority_secret RENAME TO subject_deletion_workers",
                    )?;
                    Ok(())
                })
                .unwrap();
        }
    }
    session.close().await.unwrap();
}

#[derive(Debug)]
struct CountedLocal {
    local: LocalWorkdirSession,
    starts: AtomicUsize,
    reads: AtomicUsize,
}
#[async_trait::async_trait]
impl WorkdirSession for CountedLocal {
    fn workdir(&self) -> &Workdir {
        self.local.workdir()
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.local.capabilities()
    }
    fn environment(&self) -> WorkdirSessionEnvironment {
        self.local.environment()
    }
    async fn authorize_scope_path(
        &self,
        r: WorkdirScopeAuthorizationRequest,
    ) -> Result<(), WorkdirError> {
        self.local.authorize_scope_path(r).await
    }
    async fn scope_rules_overlap(
        &self,
        r: WorkdirScopeOverlapRequest,
    ) -> Result<bool, WorkdirError> {
        self.local.scope_rules_overlap(r).await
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
        )
        .with_command_host(workdir::CommandHost::unconfined())
        .unwrap(),
        starts: AtomicUsize::new(0),
        reads: AtomicUsize::new(0),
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
    assert_eq!(
        denied["failure"]["details"]["host_authorization"]["verification"],
        "request_verified"
    );
    assert!(denied["failure"]["details"]["host_authorization"]["request_ref"].is_string());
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
