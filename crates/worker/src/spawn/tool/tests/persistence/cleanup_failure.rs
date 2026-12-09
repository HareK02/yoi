//! Real owned commands and production scope cleanup; only provider transport failure is injected.
use super::*;
use workdir::*;

#[derive(Debug)]
struct CleanupFaultSession {
    inner: Arc<LocalWorkdirSession>,
    fail: Arc<std::sync::atomic::AtomicBool>,
    failed: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl WorkdirSession for CleanupFaultSession {
    fn workdir(&self) -> &Workdir {
        self.inner.workdir()
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.inner.capabilities()
    }
    fn environment(&self) -> WorkdirSessionEnvironment {
        self.inner.environment()
    }
    async fn authorize_scope_path(
        &self,
        r: WorkdirScopeAuthorizationRequest,
    ) -> Result<(), WorkdirError> {
        self.inner.authorize_scope_path(r).await
    }
    async fn scope_rules_overlap(
        &self,
        r: WorkdirScopeOverlapRequest,
    ) -> Result<bool, WorkdirError> {
        self.inner.scope_rules_overlap(r).await
    }
    async fn stat(&self, r: StatRequest) -> Result<StatResult, WorkdirError> {
        self.inner.stat(r).await
    }
    async fn read(&self, r: ReadRequest) -> Result<ReadResult, WorkdirError> {
        self.inner.read(r).await
    }
    async fn write(&self, r: WriteRequest) -> Result<WriteResult, WorkdirError> {
        self.inner.write(r).await
    }
    async fn edit(&self, r: EditRequest) -> Result<EditResult, WorkdirError> {
        self.inner.edit(r).await
    }
    async fn list(&self, r: ListRequest) -> Result<ListResult, WorkdirError> {
        self.inner.list(r).await
    }
    async fn glob(&self, r: GlobRequest) -> Result<GlobResult, WorkdirError> {
        self.inner.glob(r).await
    }
    async fn grep(&self, r: GrepRequest) -> Result<GrepResult, WorkdirError> {
        self.inner.grep(r).await
    }
    async fn start_command(&self, r: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        self.inner.start_command(r).await
    }
    async fn command_status(&self, r: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        self.inner.command_status(r).await
    }
    async fn command_output(&self, r: CommandOutputRequest) -> Result<CommandOutput, WorkdirError> {
        if self.fail.load(Ordering::SeqCst) {
            self.failed.notify_one();
            return Err(WorkdirError::Unavailable(
                "owned-command cleanup transport fault".into(),
            ));
        }
        self.inner.command_output(r).await
    }
    async fn cancel_command(&self, r: CommandHandle) -> Result<(), WorkdirError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(WorkdirError::Unavailable(
                "owned-command cleanup transport fault".into(),
            ));
        }
        self.inner.cancel_command(r).await
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        self.inner.close().await
    }
}

#[tokio::test]
async fn live_command_cleanup_failure_is_classified_and_explicit_retry_does_not_revive() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let fixture = PersistenceFixture::new();
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        fixture.sessions.detach(&alias).await.unwrap();
        let checkout = fixture.temp.path().join("checkout");
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let failed = Arc::new(tokio::sync::Notify::new());
        fixture
            .sessions
            .attach(
                alias,
                Arc::new(CleanupFaultSession {
                    inner: Arc::new(
                        LocalWorkdirSession::materialized_bound(
                            Workdir::new("original-checkout"),
                            checkout.clone(),
                            checkout.clone(),
                            SharedScope::new(Scope::writable(&checkout).unwrap()),
                            WorkdirSessionCapabilities::ALL,
                        )
                        .with_command_host(workdir::CommandHost::unconfined())
                        .unwrap(),
                    ),
                    fail: fail.clone(),
                    failed: failed.clone(),
                }),
            )
            .unwrap();
        let parent = fixture.open();
        let (events, mut received) = tokio::sync::broadcast::channel(512);
        parent
            .registry
            .attach_parent_protocol(events, "retained-parent-session".into());
        parent
            .spawn("live-owned-command-cleanup-fault", true)
            .await
            .unwrap();
        idle(&parent).await;
        let old = committed(&parent);
        let record = parent.registry.get_internal("child").unwrap();
        let session = record
            .workdir_tool_scope
            .session_router()
            .resolve(Some("checkout"))
            .unwrap()
            .session;
        let command = session
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                command: "printf started >> cleanup-marker; printf started; exec sleep 20".into(),
                cwd: FsPath::root(),
                timeout_secs: 25,
                transport_byte_budget: MAX_COMMAND_TRANSPORT_BYTES,
                tool_call_id: Some("owned-cleanup-command".into()),
            })
            .await
            .unwrap();
        let output = session
            .command_output(CommandOutputRequest {
                handle: command.clone(),
                cursor: 0,
                limit: MAX_COMMAND_READ_BYTES,
                wait: true,
            })
            .await
            .unwrap();
        assert!(output.next_cursor > 0);
        fail.store(true, Ordering::SeqCst);
        record
            .session
            .fail_compaction_for_test("real terminal before command cleanup transport fault")
            .await
            .unwrap();
        assert!(matches!(
            record.session.wait_for_turn_outcome().await,
            Some(crate::internal_worker::InternalWorkerTurnOutcome::Failed { .. })
        ));
        failed.notified().await;
        let unavailable = tokio::time::timeout(Duration::from_secs(2), async {
            let mut reason = None;
            loop {
                match received.recv().await.unwrap() {
                    protocol::Event::InternalWorker { worker, event }
                        if worker.session_id == old.session_id =>
                    {
                        if let protocol::Event::Error { message, .. } = event.as_ref() {
                            if message.contains("cleanup remains unconfirmed") {
                                reason = Some(message.clone());
                            }
                        }
                    }
                    protocol::Event::InternalWorkerObservationUnavailable { worker }
                        if worker.session_id == old.session_id =>
                    {
                        break reason;
                    }
                    _ => {}
                }
            }
        })
        .await;
        let reconnect = parent.registry.internal_worker_snapshots().pop().unwrap();
        let input_denied = record
            .session
            .send("must not revive while cleanup is unconfirmed")
            .await
            .is_err();
        let lease_inactive = !record.workdir_tool_scope.is_active();
        let tools = observation_tools(&parent);
        let target = json!({"kind":"sub_worker", "name":"child", "session_id":old.session_id});
        let listed = observation_call(&tools, "WorkerList", json!({}))
            .await
            .unwrap();
        let calls = fixture.calls();
        let scope_request = || {
            vec![(
                WorkdirAttachmentAlias::new("checkout").unwrap(),
                WorkdirToolScope {
                    cwd: FsPath::root(),
                    command: true,
                    rules: vec![WorkdirToolScopeRule {
                        target: FsPath::root(),
                        permission: WorkdirToolScopePermission::Write,
                        recursive: true,
                        symlink_policy: Default::default(),
                    }],
                },
            )]
        };
        let lease_fenced = fixture.broker.scope(scope_request()).await.is_err();
        let failed_retry = observation_call(&tools, "WorkerStop", json!({"target":target})).await;
        let retry_still_fenced = fixture.broker.scope(scope_request()).await.is_err();
        // Recover the provider first, even when a baseline assertion will fail,
        // so the regression never leaves its real bounded command behind.
        fail.store(false, Ordering::SeqCst);
        let retry = observation_call(&tools, "WorkerStop", json!({"target":target})).await;
        if retry.is_err() {
            parent
                .registry
                .close_internal_scope("child", &old.session_id)
                .await
                .unwrap();
        }
        assert!(input_denied && lease_inactive);
        assert!(lease_fenced && retry_still_fenced && failed_retry.is_err());
        let released = fixture.broker.scope(scope_request()).await.unwrap();
        released.close().await.unwrap();
        assert_eq!(
            std::fs::read(checkout.join("cleanup-marker")).unwrap(),
            b"started"
        );
        assert!(
            unavailable.is_ok(),
            "live cleanup returned error without unavailable publication"
        );
        let reason = unavailable.unwrap().expect("classified cleanup reason");
        assert!(reconnect.state.is_none());
        assert_eq!(reconnect.error.as_deref(), Some(reason.as_str()));
        assert_eq!(reconnect.worker.session_id, old.session_id);
        assert!(
            listed["sub_worker_restore_diagnostics"][0]["error"]
                .as_str()
                .unwrap()
                .contains("cleanup remains unconfirmed")
        );
        assert!(
            retry.is_ok(),
            "ordinary explicit WorkerStop must retry failed cleanup"
        );
        assert_eq!(fixture.calls(), calls);
        let retained = parent
            .registry
            .get_internal_observation("child", &old.session_id)
            .unwrap();
        assert!(retained.workdir_tool_scope.session_router().is_empty());
        assert!(
            retained
                .session
                .send("must not revive after cleanup retry")
                .await
                .is_err()
        );
        assert!(parent.registry.sub_worker_restore_diagnostics().is_empty());
        assert_eq!(fixture.child_directories(), vec![old.child_id.to_string()]);
        drop(retained);
        drop(tools);
        drop(session);
        drop(record);
        parent.shutdown().await;
    })
    .await
    .expect("owned-command cleanup regression must finish within a finite timeout");
}
