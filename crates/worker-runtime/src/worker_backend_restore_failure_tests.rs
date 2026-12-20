// Integration coverage through EmbeddedRuntime -> real Profile factory -> real
// Worker/bootstrap, local Git Workdir provider, and allocation table. External
// model I/O is replaced for saved-input coverage; this is not product E2E.

#[test]
fn reconstruction_classifies_startup_sources_without_disclosing_private_text() {
    use protocol::session_failure::{SessionPrincipal, SessionRegistrationCause};
    let private = "PRIVATE-RESTORE-SOURCE-CREDENTIAL";
    let mut cases = vec![
        (
            WorkerError::WorkspacePromptProjection {
                message: private.into(),
            },
            "restored Workspace Prompt projection failed",
        ),
        (
            WorkerError::SessionRegistration {
                source: worker::subjektiv::SubjektivHostError::SessionRegistration {
                    cause: protocol::session_failure::SessionRegistrationCause::transport(),
                    source: Some(Box::new(std::io::Error::other(private))),
                },
            },
            "restored Session registration transport failed",
        ),
        (
            WorkerError::SessionRegistration {
                source: worker::subjektiv::SubjektivHostError::Unavailable(private.into()),
            },
            "restored Session registration outcome unknown",
        ),
    ];
    cases.extend(
        [
            (
                SessionRegistrationCause::denied(SessionPrincipal::Subject),
                "restored Session registration permission denied",
            ),
            (
                SessionRegistrationCause::attribution_missing(),
                "restored Session attribution missing",
            ),
            (
                SessionRegistrationCause::binding_mismatch(),
                "restored Session binding mismatch",
            ),
            (
                SessionRegistrationCause::outcome_unknown(),
                "restored Session registration outcome unknown",
            ),
            (
                SessionRegistrationCause::invalid_response(),
                "restored Session registration invalid response",
            ),
        ]
        .into_iter()
        .map(|(cause, expected)| {
            (
                WorkerError::SessionRegistration {
                    source: worker::subjektiv::SubjektivHostError::SessionRegistration {
                        cause,
                        source: Some(Box::new(std::io::Error::other(private))),
                    },
                },
                expected,
            )
        }),
    );
    for (source, expected) in cases {
        let source = WorkerError::RestoreActivationEffects {
            source: Box::new(source),
        };
        assert_eq!(restore_worker_cause(&source), expected);
        let failure =
            RuntimeRestoreFailure::from_worker(RuntimeRestoreStage::Reconstruction, source);
        let result = failure.execution_result(WorkerExecutionOperation::Restore);
        let message = result.message.as_deref().unwrap();
        assert!(message.contains(expected));
        assert!(!message.contains(private));
        assert!(!format!("{failure:?}").contains(private));
        assert!(std::error::Error::source(&failure).is_some());
    }
}

struct RestoreOpenCountingMaterializer {
    inner: RuntimeGitMaterializer,
    opens: Arc<AtomicUsize>,
}

impl WorkingDirectoryMaterializer for RestoreOpenCountingMaterializer {
    fn materialize(
        &self,
        worker_ref: &WorkerRef,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        self.inner.materialize(worker_ref, request)
    }

    fn create(
        &self,
        request: &WorkingDirectoryRequest,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        self.inner.create(request)
    }

    fn authorize_repository_access(
        &self,
        request: &WorkingDirectoryRepositoryAccessRequest,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        self.inner.authorize_repository_access(request)
    }

    fn observe_repository_ref(
        &self,
        request: &RepositoryRefObservationRequest,
    ) -> Result<RepositoryRefObservation, WorkingDirectoryDiagnostic> {
        self.inner.observe_repository_ref(request)
    }

    fn bind_working_directory(
        &self,
        id: &str,
        relative_cwd: Option<&str>,
    ) -> Result<WorkingDirectoryBinding, WorkingDirectoryDiagnostic> {
        self.opens.fetch_add(1, Ordering::SeqCst);
        self.inner.bind_working_directory(id, relative_cwd)
    }

    fn preflight_bind_working_directory(
        &self,
        id: &str,
        relative_cwd: Option<&str>,
    ) -> Result<(), WorkingDirectoryDiagnostic> {
        self.inner
            .preflight_bind_working_directory(id, relative_cwd)
    }

    fn list_working_directories(
        &self,
    ) -> Result<Vec<WorkingDirectoryStatus>, WorkingDirectoryDiagnostic> {
        self.inner.list_working_directories()
    }

    fn working_directory_status(
        &self,
        id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        self.inner.working_directory_status(id)
    }

    fn cleanup_working_directory(
        &self,
        id: &str,
    ) -> Result<WorkingDirectoryStatus, WorkingDirectoryDiagnostic> {
        self.inner.cleanup_working_directory(id)
    }

    fn cleanup(&self, binding: &WorkingDirectoryBinding) -> Result<(), WorkingDirectoryDiagnostic> {
        self.inner.cleanup(binding)
    }
}

// Substitute only initial creation: a new aggregate/Session is left pending
// before its first head, without ever materializing or rewinding a saved head.
// All Restore preflight, repair, retry, activation and Stop use the real backend.
struct PendingProfileSeedBackend {
    inner: Arc<WorkerRuntimeExecutionBackend>,
}

impl PendingProfileSeedBackend {
    fn seed_pending_head(&self, worker_ref: &WorkerRef) {
        let aggregate = self
            .inner
            .factory
            .worker_aggregate_dir(&worker_ref)
            .unwrap();
        let name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&worker_ref);
        self.inner
            .run_on_adapter_runtime(async move {
                assert!(
                    !aggregate.join("session").exists(),
                    "pending fixture requires a new Session aggregate"
                );
                let manifest = manifest::WorkerManifest::from_toml(&format!(
                    r#"
[worker]
name = "{name}"
pwd = "./"
[scope]
allow = []
[model]
scheme = "anthropic"
model_id = "test-model"
auth = {{ kind = "none" }}
[engine]
max_tokens = 100
"#
                ))
                .unwrap();
                let sessions = WorkerSessionStore::new(aggregate.join("session")).unwrap();
                let metadata = WorkerAggregateStore::new(&aggregate, &name).unwrap();
                assert!(metadata.read_by_name(&name).unwrap().is_none());
                let engine =
                    Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
                        MockClient::new(Vec::new()),
                    );
                let mut head = Worker::new(
                    manifest.clone(),
                    engine,
                    CombinedStore::new(sessions.clone(), metadata.clone()),
                    WorkerWorkspaceContext::unavailable(
                        None,
                        "initial creation interrupted before first head",
                    ),
                    WorkerFilesystemAuthority::None,
                    Scope::empty(),
                )
                .await
                .unwrap();
                head.enable_worker_metadata_write_through().unwrap();
                let mut saved = metadata.read_by_name(&name).unwrap().unwrap();
                let active = saved.active.as_ref().unwrap();
                assert!(active.segment_id.is_none());
                assert!(sessions.list_segments(active.session_id).unwrap().is_empty());
                saved.resolved_manifest_snapshot =
                    Some(manifest::write_persisted_worker_manifest_snapshot(&manifest).unwrap());
                metadata.write(&saved).unwrap();
                drop(head);
                Ok(())
            })
            .unwrap();
    }
}

struct ProfileFailureFixture {
    runtime: EmbeddedRuntime,
    backend: Arc<WorkerRuntimeExecutionBackend>,
    worker: crate::catalog::WorkerDetail,
    provider_opens: Arc<AtomicUsize>,
    seed_handle: Option<WorkerHandle>,
    root: tempfile::TempDir,
}

impl ProfileFailureFixture {
    fn new(timeout: Duration) -> Self {
        Self::with_saved_inputs(timeout, None)
    }

    fn with_saved_inputs(timeout: Duration, model: Option<MockClient>) -> Self {
        Self::with_seed(timeout, model, false)
    }

    fn with_pending_head(timeout: Duration) -> Self {
        Self::with_seed(timeout, None, true)
    }

    fn with_seed(timeout: Duration, model: Option<MockClient>, pending_head: bool) -> Self {
        let root = restore_failure_tempdir();
        let repo = root.path().join("g");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        git(&repo, &["config", "user.name", "Yoi Test"]);
        fs::write(repo.join("README.md"), "clean\n").unwrap();
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "-m", "init"]);
        let store = root.path().join("s");
        let provider_opens = Arc::new(AtomicUsize::new(0));
        let mut factory =
            ProfileRuntimeWorkerFactory::new(root.path()).with_runtime_store_dir(&store);
        let queue_inputs = model.is_some();
        if let Some(model) = model {
            factory = factory.with_spawn_model_client_factory(move || Box::new(model.clone()));
        }
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(factory)
                .unwrap()
                .with_spawn_restore_timeout(timeout)
                .with_working_directory_materializer(RestoreOpenCountingMaterializer {
                    inner: RuntimeGitMaterializer::new(root.path().join("w")),
                    opens: provider_opens.clone(),
                }),
        );
        let mut runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions {
                root: store.clone(),
                runtime_id: "r".into(),
                display_name: None,
            },
            backend.clone(),
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("restore failure recovery");
        request.profile = ProfileSelector::Builtin("default".into());
        if !pending_head {
            request.workdir_attachment_requests = vec![WorkingDirectoryAttachmentRequest {
                alias: WorkdirAttachmentAlias::new("checkout").unwrap(),
                working_directory: working_directory_request(&repo),
            }];
        }
        let worker = if pending_head {
            use crate::fs_store::{
                PersistedWorkerExecution, PersistedWorkerExecutionState, PersistedWorkerRecord,
            };
            let worker_ref = WorkerRef::new(request.worker_id);
            PendingProfileSeedBackend {
                inner: backend.clone(),
            }
            .seed_pending_head(&worker_ref);
            // This catalog has never launched a Controller. Stopped is a restore
            // input fixture, not evidence of actual scope termination.
            runtime
                .test_runtime_store()
                .write_worker_record(&PersistedWorkerRecord {
                    cancel_results: Default::default(),
                    workdir_attachments_guard: crate::runtime::WorkdirAttachmentsGuard::default(),
                    restore_guard: crate::runtime::RestoreGuard::default(),
                    worker_ref: worker_ref.clone(),
                    worker_id: request.worker_id,
                    profile: request.profile.clone(),
                    display_name: None,
                    profile_source: request.profile_source.reference(),
                    config_bundle: request.config_bundle.clone(),
                    created_at_ms: None,
                    status: crate::catalog::WorkerStatus::Stopped,
                    last_finished_submission_request_id: None,
                    execution_state: PersistedWorkerExecutionState::Stopped(Some(
                        PersistedWorkerExecution {
                            request,
                            binding: None,
                        },
                    )),
                    workspace_id: None,
                    workdir_attachments: Vec::new(),
                    logical_workdir_attachments: Vec::new(),
                })
                .unwrap();
            drop(runtime);
            runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
                crate::fs_store::FsRuntimeStoreOptions::new(store).with_runtime_id("r"),
                backend.clone(),
            )
            .unwrap();
            assert!(
                runtime
                    .execution_termination(&worker_ref)
                    .unwrap()
                    .is_none()
            );
            assert!(backend.workers.lock().unwrap().is_empty());
            runtime.worker_detail(&worker_ref).unwrap()
        } else {
            runtime.create_worker(request).unwrap()
        };
        let seed_handle = queue_inputs.then(|| {
            backend.workers.lock().unwrap()[&worker.worker_ref]
                .handle
                .clone()
        });
        if let Some(handle) = seed_handle.clone() {
            backend.run_on_adapter_runtime(async move {
                async fn event(events: &mut tokio::sync::broadcast::Receiver<Event>, predicate: impl Fn(&Event) -> bool) {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        loop {
                            let next = events.recv().await.unwrap();
                            assert!(!matches!(next, Event::Error { .. } | Event::SubmissionRejected { .. } | Event::NotificationRejected { .. }), "{next:?}");
                            if predicate(&next) { break; }
                        }
                    }).await.expect("saved-input fixture acknowledgement");
                }
                let mut events = handle.subscribe();
                handle.send(Method::submit_text("revocation-seed", "hold for saved input setup")).await.unwrap();
                event(&mut events, |next| matches!(next, Event::TextDelta { .. })).await;
                // Keep the model hanging: Notify would resume a Paused
                // Controller and consume the notice before Stop preserves it.
                handle.send(Method::submit_text("revocation-saved-submit", "must stay queued")).await.unwrap();
                event(&mut events, |next| matches!(next, Event::SubmissionAccepted { submission_request_id, disposition: protocol::SubmissionDisposition::Queued, .. } if submission_request_id == "revocation-saved-submit")).await;
                handle.send(Method::Notify { notification_request_id: "revocation-saved-notice".into(), message: "must also stay queued".into() }).await.unwrap();
                event(&mut events, |next| matches!(next, Event::NotificationAccepted { notification_request_id } if notification_request_id == "revocation-saved-notice")).await;
                Ok(())
            }).unwrap();
        }
        if !pending_head {
            runtime.stop_worker(&worker.worker_ref, None).unwrap();
        }
        if let Some(handle) = seed_handle.as_ref() {
            let entries = handle.committed_entries();
            let checkpoint = entries
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    LogEntry::Extension {
                        domain, payload, ..
                    } if domain == "worker.pending_activations.v1" => Some(payload),
                    _ => None,
                })
                .expect("seed Controller must persist the saved input checkpoint");
            assert_eq!(checkpoint["pending"].as_array().unwrap().len(), 1);
            assert_eq!(
                checkpoint["pending"][0]["submission_request_id"],
                "revocation-saved-submit"
            );
            assert_eq!(
                checkpoint["pending_notifications"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                checkpoint["pending_notifications"][0]["notification_request_id"],
                "revocation-saved-notice"
            );
        }
        // Count restore provider access, not the initial create/stop setup.
        provider_opens.store(0, Ordering::SeqCst);
        Self {
            root,
            provider_opens,
            seed_handle,
            runtime,
            backend,
            worker,
        }
    }

    fn fail(&self, stage: RuntimeRestoreStage) {
        *self.backend.factory.restore_faults.fail_at.lock().unwrap() = Some(stage);
    }

    fn fail_binding_settlement(
        &self,
        fault: crate::fs_store::AtomicWriteFault,
    ) -> (
        runtime_api::WorkerRestoreRequest,
        Arc<PendingRuntimeRestore>,
    ) {
        struct ReleaseFactory(Arc<tokio::sync::Notify>);
        impl Drop for ReleaseFactory {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        self.fail(RuntimeRestoreStage::Binding);
        let faults = &self.backend.factory.restore_faults;
        let release = ReleaseFactory(Arc::new(tokio::sync::Notify::new()));
        let (entered_tx, entered) = mpsc::channel();
        *faults.factory_gate.lock().unwrap() = Some(release.0.clone());
        *faults.factory_entered.lock().unwrap() = Some(entered_tx);
        let worker_ref = &self.worker.worker_ref;
        let request = self.runtime.test_restore_request(worker_ref);
        let result = self
            .runtime
            .restore_worker_operation(worker_ref, request.clone())
            .unwrap();
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            result.state,
            server_api::WorkerRestoreState::ReconciliationRequired
        );
        let pending = self.backend.pending_restore(worker_ref).unwrap().unwrap();
        // Admission is durable, but the factory cannot reach Binding until release.
        self.runtime
            .test_runtime_store()
            .fail_next_worker_write(fault);
        drop(release);
        (request, pending)
    }

    fn pin_unclaimed_restore_upload(&self) -> (PathBuf, BTreeMap<PathBuf, Vec<u8>>) {
        let aggregate = self
            .backend
            .factory
            .worker_aggregate_dir(&self.worker.worker_ref)
            .unwrap();
        let name =
            ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&self.worker.worker_ref);
        let metadata = WorkerAggregateStore::open_read_only(&aggregate, name.clone()).unwrap();
        let session_id = metadata
            .read_by_name(&name)
            .unwrap()
            .unwrap()
            .active
            .unwrap()
            .session_id;
        let session = WorkerSessionStore::new(aggregate.join("session")).unwrap();
        let orphan = session
            .write_uploaded_file(
                session_id,
                "orphan.txt",
                "text/plain",
                b"restore effect evidence",
                session_store::UploadedFileLimits::default(),
            )
            .unwrap();
        session
            .pin_uploaded_file(session_id, &orphan, "uncommitted-restore-input")
            .unwrap();
        let artifacts = aggregate.join("session/artifacts/paste");
        let pinned = persisted_files(&artifacts);
        assert!(!pinned.is_empty());
        (artifacts, pinned)
    }

    fn assert_retained_restore_effects(
        &self,
        request: &runtime_api::WorkerRestoreRequest,
        pending: &Arc<PendingRuntimeRestore>,
        stage: RuntimeRestoreStage,
    ) {
        let retained = self
            .backend
            .pending_restore(&self.worker.worker_ref)
            .unwrap()
            .expect("resource cleanup must not remove the operation's effect owner");
        assert!(Arc::ptr_eq(pending, &retained));
        {
            let result = retained.result.lock().unwrap();
            let failure = result.as_ref().unwrap().as_ref().err().unwrap();
            assert_eq!(failure.stage, stage);
            assert_eq!(failure.cleanup, RuntimeRestoreCleanup::Confirmed);
            assert!(
                failure.durable_effects_possible,
                "resource cleanup cannot erase prior canonical effects: {failure:?}"
            );
        }
        let record: serde_json::Value = serde_json::from_slice(
            &fs::read(
                self.root
                    .path()
                    .join("s/workers")
                    .join(self.worker.worker_ref.worker_id.to_string())
                    .join("worker.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            record["restore_guard"]["active_request_id"],
            request.request_id
        );
        let operation = serde_json::to_value(pending.request.operation_id).unwrap();
        let owner = &record["restore_guard"]["owners"][&request.request_id];
        assert_eq!(owner["operation_id"], operation);
        assert!(
            owner["receipt"].is_null(),
            "false terminal receipt: {owner:?}"
        );
        assert_eq!(
            record["execution_state"]["state"],
            "reconciliation_required"
        );
        assert_eq!(
            record["execution_state"]["execution"]["operation"],
            "restore"
        );
        assert_eq!(
            record["execution_state"]["execution"]["intent"]["operation_id"],
            operation
        );
        assert!(
            self.backend
                .completed_restore_failures
                .lock()
                .unwrap()
                .is_empty()
        );
        assert!(self.backend.workers.lock().unwrap().is_empty());
        assert!(
            self.backend
                .factory
                .failed_restore_resources
                .lock()
                .unwrap()
                .is_empty(),
            "cleanup confirmed resources, not rollback of canonical effects"
        );
        assert!(
            self.backend
                .factory
                .observation_hub
                .get(&self.worker.worker_ref)
                .is_none()
        );
        if !pending.request.deferred_workdir_sessions.is_empty() {
            self.assert_closed_deferred_sessions(pending);
        }
        assert_eq!(self.provider_opens.load(Ordering::SeqCst), 0);
    }

    fn assert_released(&self) {
        assert_eq!(self.provider_opens.load(Ordering::SeqCst), 0);
        assert!(self.backend.pending_restores.lock().unwrap().is_empty());
        assert!(self.backend.workers.lock().unwrap().is_empty());
        assert!(
            self.backend
                .factory
                .failed_restore_resources
                .lock()
                .unwrap()
                .is_empty()
        );
        assert!(
            self.backend
                .factory
                .observation_hub
                .workers
                .lock()
                .unwrap()
                .is_empty()
        );
        let table = worker::runtime::worker_allocation::LockFileGuard::open(
            &worker::runtime::worker_allocation::default_allocation_path().unwrap(),
        )
        .unwrap();
        assert!(
            table
                .data()
                .find(&ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(
                    &self.worker.worker_ref
                ))
                .is_none()
        );
        let aggregate = self
            .backend
            .factory
            .worker_aggregate_dir(&self.worker.worker_ref)
            .unwrap();
        assert!(fs::read_dir(aggregate.join("runs")).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("restore-")
        }));
        assert_eq!(
            self.runtime
                .worker_detail(&self.worker.worker_ref)
                .unwrap()
                .status,
            crate::catalog::WorkerStatus::Stopped
        );
    }

    fn assert_closed_deferred_sessions(&self, pending: &PendingRuntimeRestore) {
        let sessions = pending.request.deferred_workdir_sessions.clone();
        assert!(!sessions.is_empty());
        self.backend
            .run_on_adapter_runtime(async move {
                for (alias, session) in sessions {
                    let read = session
                        .read(workdir::ReadRequest {
                            path: workdir::WorkdirPath::new("README.md").unwrap(),
                            offset: 0,
                            limit: 10,
                            max_bytes: 1024,
                        })
                        .await;
                    assert!(
                        matches!(read, Err(workdir::WorkdirError::SessionClosed)),
                        "raw deferred attachment {alias} remained usable: {read:?}"
                    );
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(self.provider_opens.load(Ordering::SeqCst), 0);
    }

    fn resume_same_operation(
        &self,
        request: runtime_api::WorkerRestoreRequest,
        operation_id: crate::execution::WorkerLifecycleOperationId,
    ) {
        let result = self
            .runtime
            .restore_worker_operation(&self.worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(
            result.state,
            server_api::WorkerRestoreState::Accepted,
            "{result:?}"
        );
        assert_eq!(
            self.backend.workers.lock().unwrap()[&self.worker.worker_ref].restore_operation_id,
            Some(operation_id)
        );
        let calls = self
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst);
        let replay = self
            .runtime
            .restore_worker_operation(&self.worker.worker_ref, request)
            .unwrap();
        assert_eq!(
            serde_json::to_value(replay).unwrap(),
            serde_json::to_value(result).unwrap()
        );
        assert_eq!(
            self.backend
                .factory
                .restore_faults
                .executions
                .load(Ordering::SeqCst),
            calls
        );
        self.runtime
            .stop_worker(&self.worker.worker_ref, None)
            .unwrap();
        assert!(
            self.backend
                .factory
                .observation_hub
                .get(&self.worker.worker_ref)
                .is_none()
        );
        assert!(self.backend.pending_restores.lock().unwrap().is_empty());
        assert!(self.backend.workers.lock().unwrap().is_empty());
        assert!(
            self.backend
                .factory
                .failed_restore_resources
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    fn fresh_restore_and_old_replay(
        &self,
        request: runtime_api::WorkerRestoreRequest,
        failed: crate::runtime::RuntimeWorkerRestoreResult,
    ) {
        let calls = self
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst);
        let replay = self
            .runtime
            .restore_worker_operation(&self.worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(
            serde_json::to_value(&replay).unwrap(),
            serde_json::to_value(&failed).unwrap()
        );
        assert_eq!(
            self.backend
                .factory
                .restore_faults
                .executions
                .load(Ordering::SeqCst),
            calls
        );
        let fresh = self.runtime.test_restore_request(&self.worker.worker_ref);
        assert_ne!(fresh.request_id, request.request_id);
        assert_ne!(
            fresh.expected_observation_token,
            request.expected_observation_token
        );
        let restored = self
            .runtime
            .restore_worker_operation(&self.worker.worker_ref, fresh)
            .unwrap();
        assert_eq!(
            restored.state,
            server_api::WorkerRestoreState::Accepted,
            "{restored:?}"
        );
        assert_eq!(
            self.backend
                .factory
                .restore_faults
                .executions
                .load(Ordering::SeqCst),
            calls + 1
        );
        assert_eq!(self.backend.workers.lock().unwrap().len(), 1);
        let replay = self
            .runtime
            .restore_worker_operation(&self.worker.worker_ref, request)
            .unwrap();
        assert_eq!(
            serde_json::to_value(&replay).unwrap(),
            serde_json::to_value(&failed).unwrap()
        );
        assert_eq!(
            self.backend
                .factory
                .restore_faults
                .executions
                .load(Ordering::SeqCst),
            calls + 1
        );
        // Restore/cleanup and old-request replay must not provider-open the
        // retained attachment, including after a new execution was accepted.
        assert_eq!(self.provider_opens.load(Ordering::SeqCst), 0);
        // Only tear down after the fresh explicit Restore has already succeeded.
        self.runtime
            .stop_worker(&self.worker.worker_ref, None)
            .unwrap();
        assert_eq!(self.provider_opens.load(Ordering::SeqCst), 0);
    }
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_v4_readiness_check_preserves_saved_restrictions_and_history() {
    for readiness_check in [true, false] {
        let fixture = ProfileFailureFixture::new(Duration::from_secs(5));
        let worker_ref = &fixture.worker.worker_ref;
        let aggregate = fixture
            .backend
            .factory
            .worker_aggregate_dir(worker_ref)
            .unwrap();
        let name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(worker_ref);
        let metadata_store = WorkerAggregateStore::new(&aggregate, &name).unwrap();
        let mut saved = metadata_store.read_by_name(&name).unwrap().unwrap();
        let mut expected = manifest::read_persisted_worker_manifest_snapshot(
            saved.resolved_manifest_snapshot.clone().unwrap(),
        )
        .unwrap();
        expected.feature.merge_request = manifest::MergeRequestFeatureConfig::default();
        expected.feature.filesystem_write.enabled = false;
        expected.feature.bash.enabled = false;
        expected.feature.sub_worker.enabled = false;
        expected.scope = serde_json::from_value(serde_json::json!({
            "allow": [{
                "target": fixture.root.path().join("g"),
                "permission": "read",
                "recursive": false,
                "symlink_policy": "resolved"
            }],
            "deny": [{
                "target": fixture.root.path().join("g/README.md"),
                "permission": "read"
            }]
        }))
        .unwrap();
        let mut snapshot = manifest::write_persisted_worker_manifest_snapshot(&expected).unwrap();
        snapshot["schema_version"] = serde_json::json!(4);
        snapshot["manifest"]["feature"]["merge_request"]["readiness_check"] =
            serde_json::json!(readiness_check);
        saved.resolved_manifest_snapshot = Some(snapshot);
        metadata_store.write(&saved).unwrap();

        let active = saved.active.as_ref().unwrap();
        let session_id = active.session_id;
        let segment_id = active.segment_id.unwrap();
        let sessions = WorkerSessionStore::new(aggregate.join("session")).unwrap();
        sessions
            .append(
                session_id,
                segment_id,
                &LogEntry::AnnotatedAssistantItem {
                    ts: 17,
                    entry: LoggedHistoryEntry {
                        item: LoggedItem::Message {
                            role: LoggedRole::Assistant,
                            content: vec![LoggedContentPart::Text {
                                text: "retained response before readiness migration".into(),
                            }],
                        },
                        metadata: LoggedSessionHistoryMetadata {
                            input_metadata: None,
                            entry_id: LoggedSessionHistoryEntryId::new(),
                            origin: LoggedSessionHistoryOrigin::LegacyUnknown,
                            derivation: None,
                        },
                    },
                },
            )
            .unwrap();
        let history_before = sessions.read_all_read_only(session_id, segment_id).unwrap();
        assert!(
            session_store::collect_state(&history_before)
                .system_prompt
                .is_some()
        );
        let history_before = serde_json::to_value(&history_before).unwrap();
        let history_before = history_before.as_array().unwrap();

        let request = fixture.runtime.test_restore_request(worker_ref);
        let restored = fixture
            .runtime
            .restore_worker_operation(worker_ref, request)
            .unwrap();
        assert_eq!(
            restored.state,
            server_api::WorkerRestoreState::Accepted,
            "v4 readiness_check={readiness_check}: {restored:?}"
        );
        let handle = fixture.backend.workers.lock().unwrap()[worker_ref]
            .handle
            .clone();
        assert_eq!(handle.shared_state.catalog_status(), WorkerStatus::Idle);
        let restored_history = serde_json::to_value(handle.committed_entries()).unwrap();
        assert!(
            restored_history
                .as_array()
                .unwrap()
                .starts_with(history_before)
        );
        fixture.runtime.stop_worker(worker_ref, None).unwrap();

        let restored_metadata = WorkerAggregateStore::open_read_only(&aggregate, &name)
            .unwrap()
            .read_by_name(&name)
            .unwrap()
            .unwrap();
        assert_eq!(restored_metadata.active, saved.active);
        let restored_manifest = manifest::read_persisted_worker_manifest_snapshot(
            restored_metadata.resolved_manifest_snapshot.unwrap(),
        )
        .unwrap();
        assert_eq!(restored_manifest.feature, expected.feature);
        assert_eq!(
            serde_json::to_value(&restored_manifest.scope).unwrap(),
            serde_json::to_value(&expected.scope).unwrap()
        );
        let restored_sessions =
            WorkerSessionStore::open_read_only(aggregate.join("session")).unwrap();
        let retained_history = serde_json::to_value(
            restored_sessions
                .read_all_read_only(session_id, segment_id)
                .unwrap(),
        )
        .unwrap();
        assert!(
            retained_history
                .as_array()
                .unwrap()
                .starts_with(history_before)
        );
        assert_eq!(fixture.provider_opens.load(Ordering::SeqCst), 0);
    }
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_prior_effects_survive_read_only_reprepare_failure() {
    for read_stage in [
        RuntimeRestoreStage::Metadata,
        RuntimeRestoreStage::Reconstruction,
    ] {
        let activation_stage = RuntimeRestoreStage::ActivationEffects;
        let fixture = ProfileFailureFixture::new(Duration::from_secs(5));
        let _pause = fixture.runtime.test_pause_restore_continuation();
        let (artifacts, pinned) = fixture.pin_unclaimed_restore_upload();
        fixture.fail(activation_stage);
        let request = fixture
            .runtime
            .test_restore_request(&fixture.worker.worker_ref);
        let first = fixture
            .runtime
            .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(
            first.state,
            server_api::WorkerRestoreState::ReconciliationRequired,
            "{activation_stage:?}: {first:?}"
        );
        let pending = fixture
            .backend
            .pending_restore(&fixture.worker.worker_ref)
            .unwrap()
            .unwrap();
        assert!(pending.activation_started.load(Ordering::SeqCst));
        fixture.assert_retained_restore_effects(&request, &pending, activation_stage);
        let effected = persisted_files(&artifacts);
        assert_ne!(
            effected, pinned,
            "activation must actually reconcile the orphan pin"
        );

        // The next attempt needs no repair, and fails before any new mutation.
        // Resource cleanup is confirmed, but the first attempt's pin change
        // was not rolled back. Repeated sends must retain the same owner.
        for _ in 0..2 {
            fixture.fail(read_stage);
            let replay = fixture
                .runtime
                .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
                .unwrap();
            assert_eq!(
                replay.state,
                server_api::WorkerRestoreState::ReconciliationRequired,
                "{activation_stage:?} then {read_stage:?}: {replay:?}"
            );
            fixture.assert_retained_restore_effects(&request, &pending, read_stage);
            assert!(pending.activation_started.load(Ordering::SeqCst));
            assert_eq!(persisted_files(&artifacts), effected);
        }
        fixture.resume_same_operation(request, pending.request.operation_id);
    }
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_prior_effects_from_pending_head_repair_survive_read_only_reprepare_failure() {
    let fixture = ProfileFailureFixture::with_pending_head(Duration::from_secs(5));
    let _pause = fixture.runtime.test_pause_restore_continuation();
    let aggregate = fixture
        .backend
        .factory
        .worker_aggregate_dir(&fixture.worker.worker_ref)
        .unwrap();
    let name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&fixture.worker.worker_ref);
    let metadata = WorkerAggregateStore::new(&aggregate, &name).unwrap();
    let initial = metadata.read_by_name(&name).unwrap().unwrap();
    let pending_session = initial.active.as_ref().unwrap().session_id;
    assert!(initial.active.as_ref().unwrap().segment_id.is_none());
    {
        let before = WorkerSessionStore::new(aggregate.join("session")).unwrap();
        assert!(before.list_sessions().unwrap().is_empty());
        assert!(before.list_segments(pending_session).unwrap().is_empty());
    }
    // The independent new Worker has never published a head. Its first segment
    // and active pointer must be created by production repair, not fixture
    // rewinding/deletion of a materialized Session.
    fixture.fail(RuntimeRestoreStage::Metadata);
    let request = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let first = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        first.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "{first:?}"
    );
    let pending = fixture
        .backend
        .pending_restore(&fixture.worker.worker_ref)
        .unwrap()
        .unwrap();
    assert!(!pending.activation_started.load(Ordering::SeqCst));
    assert!(pending.request.deferred_workdir_sessions.is_empty());
    fixture.assert_retained_restore_effects(&request, &pending, RuntimeRestoreStage::Metadata);
    let failure = pending
        .result
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .as_ref()
        .err()
        .unwrap()
        .clone();
    let repaired = WorkerAggregateStore::open_read_only(&aggregate, &name)
        .unwrap()
        .read_by_name(&name)
        .unwrap()
        .unwrap();
    eprintln!(
        "pending-head repair first={first:?} failure={failure:?} active={:?}",
        repaired.active
    );
    let active = repaired
        .active
        .as_ref()
        .expect("real repair must retain the pending Session's active pointer");
    assert_eq!(active.session_id, pending_session);
    // Store handles opened before the first Manifest retain session_id=None;
    // they cannot observe that another owner has since published this Session.
    // Reopen read-only to require the canonical Manifest as well as its logs.
    let session = WorkerSessionStore::open_read_only(aggregate.join("session"))
        .unwrap_or_else(|error| {
            panic!(
                "repair Manifest reread failed: {error}; first={first:?}; failure={failure:?}; active={active:?}"
            )
        });
    assert_eq!(session.list_sessions().unwrap(), vec![pending_session]);
    let segments = session.list_segments(pending_session).unwrap();
    assert_eq!(
        segments.len(),
        1,
        "real repair must commit exactly one seed; failure={failure:?}; active={active:?}"
    );
    assert_eq!(active.segment_id, Some(segments[0]));
    let entries = session
        .read_all_read_only(pending_session, segments[0])
        .unwrap();
    assert!(matches!(
        entries.first(),
        Some(LogEntry::AnnotatedSegmentStart { .. })
    ));
    assert!(
        session_store::collect_state(&entries)
            .system_prompt
            .is_some()
    );
    assert_ne!(
        repaired, initial,
        "repair must publish the first active head"
    );
    let repaired_session = persisted_files(&aggregate.join("session"));

    for _ in 0..2 {
        fixture
            .backend
            .wait_pending_restore(&pending, Duration::from_secs(5))
            .unwrap();
        fixture.fail(RuntimeRestoreStage::Reconstruction);
        // Drive one operation-owned reprepare before the public continuation
        // can autonomously retry a transient failure again in the same call.
        fixture
            .backend
            .retry_pending_restore_cleanup(&pending, true)
            .unwrap();
        fixture
            .backend
            .wait_pending_restore(&pending, Duration::from_secs(5))
            .unwrap();
        fixture.assert_retained_restore_effects(
            &request,
            &pending,
            RuntimeRestoreStage::Reconstruction,
        );
        let current_metadata = WorkerAggregateStore::open_read_only(&aggregate, &name).unwrap();
        assert_eq!(
            current_metadata.read_by_name(&name).unwrap().unwrap(),
            repaired
        );
        let current_session =
            WorkerSessionStore::open_read_only(aggregate.join("session")).unwrap();
        assert_eq!(
            current_session.list_sessions().unwrap(),
            vec![pending_session]
        );
        assert_eq!(
            current_session.list_segments(pending_session).unwrap(),
            segments
        );
        assert_eq!(
            persisted_files(&aggregate.join("session")),
            repaired_session
        );
    }
    fixture.resume_same_operation(request, pending.request.operation_id);
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_repaired_source_reprepares_fresh_deferred_scope_after_binding_failure() {
    let mut fixture = ProfileFailureFixture::with_pending_head(Duration::from_secs(5));
    let worker_ref = fixture.worker.worker_ref.clone();
    // Give the never-published pending head a real local attachment, without
    // creating a Controller or rewinding an already-materialized Session.
    let binding = fixture
        .backend
        .working_directory_materializer
        .as_ref()
        .unwrap()
        .create(&working_directory_request(&fixture.root.path().join("g")))
        .unwrap();
    let checkout = binding.root().to_path_buf();
    fs::write(checkout.join("outside.txt"), "outside narrowed policy\n").unwrap();
    let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
    let store = fixture.runtime.test_runtime_store();
    let mut record = store.read_worker_record(&worker_ref).unwrap();
    record.workdir_attachments = vec![WorkingDirectoryAttachmentStatus {
        alias: alias.clone(),
        working_directory: binding.status(),
    }];
    assert!(record.logical_workdir_attachments.is_empty());
    store.write_worker_record(&record).unwrap();
    drop(store);
    drop(fixture.runtime);
    fixture.runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
        crate::fs_store::FsRuntimeStoreOptions::new(fixture.root.path().join("s"))
            .with_runtime_id("r"),
        fixture.backend.clone(),
    )
    .unwrap();
    let _pause = fixture.runtime.test_pause_restore_continuation();
    let aggregate = fixture
        .backend
        .factory
        .worker_aggregate_dir(&worker_ref)
        .unwrap();
    let name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&worker_ref);
    let metadata = WorkerAggregateStore::new(&aggregate, &name).unwrap();
    let mut initial = metadata.read_by_name(&name).unwrap().unwrap();
    let pending_session = initial.active.as_ref().unwrap().session_id;
    assert!(initial.active.as_ref().unwrap().segment_id.is_none());
    let mut manifest = manifest::read_persisted_worker_manifest_snapshot(
        initial.resolved_manifest_snapshot.clone().unwrap(),
    )
    .unwrap();
    manifest.scope = serde_json::from_value(serde_json::json!({
        "allow": [{ "target": checkout, "permission": "read" }]
    }))
    .unwrap();
    initial.resolved_manifest_snapshot =
        Some(manifest::write_persisted_worker_manifest_snapshot(&manifest).unwrap());
    metadata.write(&initial).unwrap();

    // Feature is after prepare_unpublished_restore binds the scope cell and
    // deferred router. Repair must already have committed the first real head.
    fixture.fail(RuntimeRestoreStage::Feature);
    let request = fixture.runtime.test_restore_request(&worker_ref);
    let first = fixture
        .runtime
        .restore_worker_operation(&worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        first.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "{first:?}"
    );
    let pending = fixture
        .backend
        .pending_restore(&worker_ref)
        .unwrap()
        .unwrap();
    fixture.assert_retained_restore_effects(&request, &pending, RuntimeRestoreStage::Feature);
    assert!(!pending.activation_started.load(Ordering::SeqCst));
    assert!(pending.request.workdir_attachments.is_empty());
    assert!(pending.request.logical_workdir_attachments.is_empty());
    assert_eq!(pending.request.deferred_workdir_sessions.len(), 1);
    let old_session = pending.request.deferred_workdir_sessions[&alias].clone();
    let old_scope = pending
        .request
        .deferred_workdir_scope
        .get()
        .expect("post-binding failure must leave the first scope cell bound")
        .as_ref()
        .expect("saved policy must bind the reconstructed Worker's live scope")
        .clone();
    assert!(old_scope.load().is_readable(&checkout.join("outside.txt")));
    let mut repaired = metadata.read_by_name(&name).unwrap().unwrap();
    let active = repaired.active.as_ref().unwrap().clone();
    assert_eq!(active.session_id, pending_session);
    let segment = active
        .segment_id
        .expect("production repair must publish a head");
    let sessions = WorkerSessionStore::open_read_only(aggregate.join("session")).unwrap();
    assert_eq!(
        sessions.list_segments(pending_session).unwrap(),
        vec![segment]
    );
    assert!(
        session_store::collect_state(
            &sessions
                .read_all_read_only(pending_session, segment)
                .unwrap()
        )
        .system_prompt
        .is_some()
    );
    let repaired_session = persisted_files(&aggregate.join("session"));

    // The next genuine reconstruction gets a narrower Worker policy. Keeping
    // the old scope (even if its OnceLock error were ignored) must not pass.
    manifest.scope = serde_json::from_value(serde_json::json!({
        "allow": [{ "target": checkout.join("README.md"), "permission": "read" }]
    }))
    .unwrap();
    repaired.resolved_manifest_snapshot =
        Some(manifest::write_persisted_worker_manifest_snapshot(&manifest).unwrap());
    metadata.write(&repaired).unwrap();
    *fixture
        .backend
        .factory
        .restore_faults
        .fail_at
        .lock()
        .unwrap() = None;
    let release = Arc::new(tokio::sync::Notify::new());
    let (entered_tx, entered) = mpsc::channel();
    *fixture
        .backend
        .factory
        .restore_faults
        .prepared_gate
        .lock()
        .unwrap() = Some(release.clone());
    *fixture
        .backend
        .factory
        .restore_faults
        .prepared_entered
        .lock()
        .unwrap() = Some(entered_tx);
    fixture
        .backend
        .wait_pending_restore(&pending, Duration::from_secs(5))
        .unwrap();
    fixture
        .backend
        .retry_pending_restore_cleanup(&pending, true)
        .unwrap();
    let reached = entered.recv_timeout(Duration::from_secs(5));
    // Always release the existing hook, including on a regression, so failure
    // cannot strand an adapter task while unwinding the fixture.
    let new_router = reached.as_ref().ok().map(|_| {
        fixture
            .backend
            .factory
            .failed_restore_resources
            .lock()
            .unwrap()[&worker_ref]
            .sessions
            .last()
            .expect("new production candidate must own its deferred router")
            .clone()
    });
    release.notify_one();
    fixture
        .backend
        .wait_pending_restore(&pending, Duration::from_secs(5))
        .unwrap();
    reached.expect("same-operation reconstruction must bind a fresh scope cell");
    let new_session = new_router.unwrap().session(&alias).unwrap();
    assert!(!Arc::ptr_eq(&old_session, &new_session));
    assert!(Arc::ptr_eq(
        &pending,
        &fixture
            .backend
            .pending_restore(&worker_ref)
            .unwrap()
            .unwrap()
    ));
    assert_eq!(fixture.provider_opens.load(Ordering::SeqCst), 0);
    assert_eq!(metadata.read_by_name(&name).unwrap().unwrap(), repaired);
    assert_eq!(
        persisted_files(&aggregate.join("session")),
        repaired_session
    );
    let accepted = fixture
        .runtime
        .restore_worker_operation(&worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        accepted.state,
        server_api::WorkerRestoreState::Accepted,
        "{accepted:?}"
    );
    assert_eq!(
        fixture.backend.workers.lock().unwrap()[&worker_ref].restore_operation_id,
        Some(pending.request.operation_id)
    );
    let executions = || {
        fixture
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst)
    };
    assert_eq!(executions(), 2);
    let checked = new_session.clone();
    fixture
        .backend
        .run_on_adapter_runtime(async move {
            let read = |path: &str| workdir::ReadRequest {
                path: workdir::WorkdirPath::new(path).unwrap(),
                offset: 0,
                limit: 10,
                max_bytes: 1024,
            };
            assert!(matches!(
                old_session.read(read("README.md")).await,
                Err(workdir::WorkdirError::SessionClosed)
            ));
            checked
                .read(read("README.md"))
                .await
                .expect("fresh deferred session must open successfully");
            let denied = checked.read(read("outside.txt")).await.unwrap_err();
            assert_eq!(
                denied.denial_reason(),
                Some(workdir::WorkdirDenialReason::PathOutOfScope),
                "new session must use the reconstructed Worker's narrowed scope: {denied:?}"
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(fixture.provider_opens.load(Ordering::SeqCst), 1);
    assert!(old_scope.load().is_readable(&checkout.join("outside.txt")));
    let replay = fixture
        .runtime
        .restore_worker_operation(&worker_ref, request)
        .unwrap();
    assert_eq!(
        serde_json::to_value(replay).unwrap(),
        serde_json::to_value(accepted).unwrap()
    );
    assert_eq!(executions(), 2);
    let raw_replacement = pending.current_request().deferred_workdir_sessions[&alias].clone();
    fixture.runtime.stop_worker(&worker_ref, None).unwrap();
    fixture
        .backend
        .run_on_adapter_runtime(async move {
            let read = || workdir::ReadRequest {
                path: workdir::WorkdirPath::new("README.md").unwrap(), offset: 0, limit: 10, max_bytes: 1024,
            };
            assert!(matches!(raw_replacement.read(read()).await, Err(workdir::WorkdirError::SessionClosed)));
            let fenced = new_session.read(read()).await.unwrap_err();
            assert!(matches!(fenced.classification_source(), workdir::WorkdirError::Unavailable(message) if message == "Workdir attachment is detached"), "{fenced:?}");
            Ok(())
        })
        .unwrap();
    assert_eq!(
        metadata.read_by_name(&name).unwrap().unwrap().active,
        Some(active)
    );
    let sessions = WorkerSessionStore::open_read_only(aggregate.join("session")).unwrap();
    assert_eq!(
        sessions.list_segments(pending_session).unwrap(),
        vec![segment]
    );
    assert!(fixture.backend.pending_restores.lock().unwrap().is_empty());
    assert!(fixture.backend.workers.lock().unwrap().is_empty());
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_prior_effects_survive_rebuilt_candidate_pre_effect_activation_failure() {
    let fixture = ProfileFailureFixture::new(Duration::from_secs(5));
    let _pause = fixture.runtime.test_pause_restore_continuation();
    let (artifacts, pinned) = fixture.pin_unclaimed_restore_upload();
    fixture.fail(RuntimeRestoreStage::ActivationEffects);
    let request = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let first = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        first.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "{first:?}"
    );
    let pending = fixture
        .backend
        .pending_restore(&fixture.worker.worker_ref)
        .unwrap()
        .unwrap();
    fixture.assert_retained_restore_effects(
        &request,
        &pending,
        RuntimeRestoreStage::ActivationEffects,
    );
    let effected = persisted_files(&artifacts);
    assert_ne!(effected, pinned);

    let release = Arc::new(tokio::sync::Notify::new());
    let (entered_tx, entered) = mpsc::channel();
    *fixture
        .backend
        .factory
        .restore_faults
        .factory_gate
        .lock()
        .unwrap() = Some(release.clone());
    *fixture
        .backend
        .factory
        .restore_faults
        .factory_entered
        .lock()
        .unwrap() = Some(entered_tx);
    let runtime = fixture.runtime.clone();
    let worker_ref = fixture.worker.worker_ref.clone();
    let resend = request.clone();
    let retry = std::thread::spawn(move || runtime.restore_worker_operation(&worker_ref, resend));
    let reached = entered.recv_timeout(Duration::from_secs(5));
    // This gate is after real read-only reconstruction. Change only saved
    // metadata, so the rebuilt candidate's first activation revalidation fails
    // before allocation/pin/metadata/delegation mutation. No factory or repair
    // implementation is replaced by a fake.
    let aggregate = fixture
        .backend
        .factory
        .worker_aggregate_dir(&fixture.worker.worker_ref)
        .unwrap();
    let name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&fixture.worker.worker_ref);
    let metadata = WorkerAggregateStore::new(&aggregate, &name).unwrap();
    let mut changed = metadata.read_by_name(&name).unwrap().unwrap();
    changed.workspace_root = Some(fixture.root.path().join("changed-after-reconstruction"));
    metadata.write(&changed).unwrap();
    release.notify_one();
    let rebuilt = retry.join().unwrap().unwrap();
    reached.expect("same-operation retry must reach the real reconstructed candidate");
    assert_eq!(
        rebuilt.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "{rebuilt:?}"
    );
    assert_eq!(
        fixture
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst),
        2
    );
    assert!(pending.activation_started.load(Ordering::SeqCst));
    fixture.assert_retained_restore_effects(
        &request,
        &pending,
        RuntimeRestoreStage::Reconstruction,
    );
    assert_eq!(metadata.read_by_name(&name).unwrap().unwrap(), changed);
    assert_eq!(persisted_files(&artifacts), effected);

    fixture.fail(RuntimeRestoreStage::Metadata);
    let replay = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        replay.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "successful reconstruction must not erase the older effect: {replay:?}"
    );
    fixture.assert_retained_restore_effects(&request, &pending, RuntimeRestoreStage::Metadata);
    assert_eq!(metadata.read_by_name(&name).unwrap().unwrap(), changed);
    assert_eq!(persisted_files(&artifacts), effected);
    fixture.resume_same_operation(request, pending.request.operation_id);
}

#[test]
#[serial_test::serial(worker_allocation)]
fn registered_attachment_replace_fault_keeps_canonical_outcome_without_resend() {
    use crate::fs_store::AtomicWriteFault;
    use protocol::control_failure::RuntimeControlCause as C;
    for fault in [
        AtomicWriteFault::BeforeRename,
        AtomicWriteFault::AfterRename,
    ] {
        let fixture = ProfileFailureFixture::new(Duration::from_secs(2));
        let worker_ref = &fixture.worker.worker_ref;
        let store = fixture.runtime.test_runtime_store();
        let before = store.read_worker_record(worker_ref).unwrap();
        assert!(!before.logical_workdir_attachments.is_empty());
        assert!(!before.workdir_attachments.is_empty());
        let aggregate = fixture
            .backend
            .factory
            .worker_aggregate_dir(worker_ref)
            .unwrap();
        let session_before = persisted_files(&aggregate.join("session"));
        store.fail_next_worker_write(fault);
        let error = fixture
            .runtime
            .replace_worker_workdir_attachments(worker_ref, Vec::new())
            .unwrap_err();
        let renamed = matches!(fault, AtomicWriteFault::AfterRename);
        assert_eq!(
            error.control_cause(),
            if renamed {
                C::PersistenceOutcomeUnknown
            } else {
                C::PersistenceFailed
            }
        );
        // Memory restoration is not canonical rollback. An implicit retry would
        // consume the one-shot fault and erase this error and divergence.
        assert_eq!(
            fixture
                .runtime
                .worker_detail(worker_ref)
                .unwrap()
                .workdir_attachments,
            before.workdir_attachments
        );
        let canonical = store.read_worker_record(worker_ref).unwrap();
        if renamed {
            assert!(canonical.logical_workdir_attachments.is_empty());
            assert!(canonical.workdir_attachments.is_empty());
        } else {
            assert_eq!(
                canonical.logical_workdir_attachments,
                before.logical_workdir_attachments
            );
            assert_eq!(canonical.workdir_attachments, before.workdir_attachments);
        }
        assert_eq!(canonical.status, before.status);
        let canonical_path = fixture
            .root
            .path()
            .join("s/workers")
            .join(worker_ref.worker_id.to_string())
            .join("worker.json");
        let canonical_bytes = fs::read(&canonical_path).unwrap();
        fixture.runtime.worker_detail(worker_ref).unwrap();
        store.read_worker_record(worker_ref).unwrap();
        assert_eq!(fs::read(canonical_path).unwrap(), canonical_bytes);
        assert_eq!(persisted_files(&aggregate.join("session")), session_before);
        assert_eq!(fixture.provider_opens.load(Ordering::SeqCst), 0);
        assert!(fixture.backend.workers.lock().unwrap().is_empty());
    }
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_timeout_attachment_revocation_cannot_reactivate_old_candidate() {
    let model = MockClient::sequential(vec![MockResponse::Hang(
        simple_text_events().into_iter().take(2).collect(),
    )]);
    let fixture =
        ProfileFailureFixture::with_saved_inputs(Duration::from_secs(2), Some(model.clone()));
    let body_calls = model.call_count.load(Ordering::SeqCst);
    assert_eq!(body_calls, 1);
    let aggregate = fixture
        .backend
        .factory
        .worker_aggregate_dir(&fixture.worker.worker_ref)
        .unwrap();
    let session_before = persisted_files(&aggregate.join("session"));
    let metadata = WorkerAggregateStore::open_read_only(
        &aggregate,
        ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&fixture.worker.worker_ref),
    )
    .unwrap();
    let saved = metadata
        .read_by_name(&ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(
            &fixture.worker.worker_ref,
        ))
        .unwrap()
        .unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    let (entered_tx, entered) = mpsc::channel();
    *fixture
        .backend
        .factory
        .restore_faults
        .factory_gate
        .lock()
        .unwrap() = Some(release.clone());
    *fixture
        .backend
        .factory
        .restore_faults
        .factory_entered
        .lock()
        .unwrap() = Some(entered_tx);
    let request = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let first = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        first.state,
        server_api::WorkerRestoreState::ReconciliationRequired
    );
    let pending = fixture
        .backend
        .pending_restore(&fixture.worker.worker_ref)
        .unwrap()
        .unwrap();
    assert!(!pending.request.logical_workdir_attachments.is_empty());
    let updated = fixture
        .runtime
        .replace_worker_workdir_attachments(&fixture.worker.worker_ref, Vec::new())
        .unwrap();
    assert!(updated.workdir_attachments.is_empty());
    let authority = || -> serde_json::Value {
        serde_json::from_slice(
            &fs::read(
                fixture
                    .root
                    .path()
                    .join("s/workers")
                    .join(fixture.worker.worker_ref.worker_id.to_string())
                    .join("worker.json"),
            )
            .unwrap(),
        )
        .unwrap()
    };
    assert!(authority().get("logical_workdir_attachments").is_none());
    release.notify_one();
    let replay = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        replay.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "current attachment revocation must fence the old candidate: {replay:?}"
    );
    assert!(
        replay
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("current Worker authority differs"),
        "{replay:?}"
    );
    let record = authority();
    let owner = &record["restore_guard"]["owners"][&request.request_id];
    assert_eq!(
        owner["operation_id"],
        serde_json::to_value(pending.request.operation_id).unwrap()
    );
    assert!(owner["receipt"].is_null());
    assert!(fixture.backend.workers.lock().unwrap().is_empty());
    assert!(Arc::ptr_eq(
        &pending,
        &fixture
            .backend
            .pending_restore(&fixture.worker.worker_ref)
            .unwrap()
            .unwrap()
    ));
    assert_eq!(fixture.provider_opens.load(Ordering::SeqCst), 0);
    assert!(!pending.activation_started.load(Ordering::SeqCst));
    assert_eq!(model.call_count.load(Ordering::SeqCst), body_calls);
    assert_eq!(persisted_files(&aggregate.join("session")), session_before);
    assert_eq!(
        metadata.read_by_name(&saved.worker_name).unwrap().unwrap(),
        saved
    );
    let old = fixture.seed_handle.clone().unwrap();
    fixture
        .backend
        .run_on_adapter_runtime(async move {
            assert!(old.protocol_is_closed());
            let old_command = Method::Resume {
                command: protocol::WorkerCommandEnvelope::new(
                    old.shared_state.snapshot().last_command_id + 1,
                ),
            };
            assert!(
                old.send(old_command).await.is_err(),
                "old execution command must not enter the restore candidate"
            );
            Ok(())
        })
        .unwrap();
    assert!(authority().get("logical_workdir_attachments").is_none());
    let input = fixture.runtime.send_input(
        &fixture.worker.worker_ref,
        WorkerInput::user("must-not-enter-revoked-candidate"),
    );
    assert!(
        input.is_err(),
        "pending candidate must not admit fresh input: {input:?}"
    );
    // Stop owns cleanup of the original operation, never a newly rebound alias.
    fixture
        .runtime
        .stop_worker(&fixture.worker.worker_ref, None)
        .unwrap();
    fixture.assert_closed_deferred_sessions(&pending);
    assert_eq!(fixture.provider_opens.load(Ordering::SeqCst), 0);
    assert!(fixture.backend.pending_restores.lock().unwrap().is_empty());
    let old = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request)
        .unwrap();
    assert_ne!(old.state, server_api::WorkerRestoreState::Accepted);
    assert!(fixture.backend.workers.lock().unwrap().is_empty());
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_multistage_failure_cleans_then_fresh_restore_without_stop() {
    // Binding means runtime Worker/attachment-router binding, not eager provider
    // materialization. Provider access stays deferred through every boundary.
    for stage in [
        RuntimeRestoreStage::Reconstruction,
        RuntimeRestoreStage::Binding,
    ] {
        let fixture = ProfileFailureFixture::new(Duration::from_secs(5));
        fixture.fail(stage);
        let request = fixture
            .runtime
            .test_restore_request(&fixture.worker.worker_ref);
        let result = fixture
            .runtime
            .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(
            result.state,
            server_api::WorkerRestoreState::RolledBack,
            "{stage:?}: {result:?}"
        );
        let diagnostic = serde_json::to_string(&result).unwrap();
        assert!(
            diagnostic.contains("injected restore boundary failure"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains(&format!("{stage:?}")), "{diagnostic}");
        assert!(!diagnostic.contains(&fixture.root.path().to_string_lossy().to_string()));
        assert!(diagnostic.len() < 1024);
        fixture.assert_released();
        eprintln!(
            "restore-fault stage={stage:?} outcome=RolledBack pending=0 controllers=0 allocations=0"
        );
        fixture.fresh_restore_and_old_replay(request, result);
    }
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_cleanup_failure_retains_owner_and_cause_without_opening_deferred_provider() {
    let fixture = ProfileFailureFixture::new(Duration::from_secs(5));
    fixture.fail(RuntimeRestoreStage::ActivationEffects);
    fixture
        .backend
        .factory
        .restore_faults
        .cleanup_fail
        .store(true, Ordering::SeqCst);
    let request = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let failed = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        failed.state,
        server_api::WorkerRestoreState::ReconciliationRequired
    );
    let pending = fixture
        .backend
        .pending_restore(&fixture.worker.worker_ref)
        .unwrap()
        .unwrap();
    let message = pending
        .result
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .as_ref()
        .err()
        .unwrap()
        .to_string();
    assert!(
        message.contains("injected restore boundary failure"),
        "{message}"
    );
    assert!(message.contains("Workdir"), "{message}");
    {
        let retained = pending.result.lock().unwrap();
        let failure = retained.as_ref().unwrap().as_ref().err().unwrap();
        assert_eq!(failure.stage, RuntimeRestoreStage::ActivationEffects);
        assert_eq!(failure.resources, RuntimeRestoreResources::WorkerStartup);
        assert_eq!(
            failure.cleanup,
            RuntimeRestoreCleanup::Failed(RuntimeRestoreCleanupFailure::Workdir)
        );
        assert_eq!(
            failure.cleanup_failure,
            Some(RuntimeRestoreCleanupFailure::Workdir)
        );
    }
    let owned = fixture
        .backend
        .factory
        .failed_restore_resources
        .lock()
        .unwrap()
        .get(&fixture.worker.worker_ref)
        .cloned()
        .unwrap();
    assert_eq!(fixture.provider_opens.load(Ordering::SeqCst), 0);
    assert!(pending.request.workdir_attachments.is_empty());
    assert!(!pending.request.deferred_workdir_sessions.is_empty());
    assert_eq!(owned.operation_id, pending.request.operation_id);
    assert!(owned.allocation.is_some());
    // The private Controller has already closed its router before the later
    // factory cleanup fault. Keep the remaining cleanup owner, not live aliases.
    assert!(!owned.sessions.is_empty());
    assert!(
        owned
            .sessions
            .iter()
            .all(|sessions| sessions.aliases().is_empty())
    );
    // Raw deferred handles are closed by factory cleanup after this injected
    // fault is removed; do not open them while cleanup is still pending.
    let repeat = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        repeat.state,
        server_api::WorkerRestoreState::ReconciliationRequired
    );
    assert!(Arc::ptr_eq(
        &pending,
        &fixture
            .backend
            .pending_restore(&fixture.worker.worker_ref)
            .unwrap()
            .unwrap()
    ));
    assert_eq!(
        fixture
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst),
        1
    );
    assert_eq!(fixture.provider_opens.load(Ordering::SeqCst), 0);
    fixture
        .backend
        .factory
        .restore_faults
        .cleanup_fail
        .store(false, Ordering::SeqCst);
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "{result:?}"
    );
    assert!(
        serde_json::to_string(&result)
            .unwrap()
            .contains("injected restore boundary failure")
    );
    assert!(
        owned
            .sessions
            .iter()
            .all(|sessions| sessions.aliases().is_empty())
    );
    fixture.assert_closed_deferred_sessions(&pending);
    eprintln!(
        "restore-fault cleanup=Workdir owner-retained=true retry=same-operation outcome=ReconciliationRequired"
    );
    fixture.resume_same_operation(request, pending.request.operation_id);
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_failure_before_router_binding_closes_unattached_raw_sessions() {
    for stage in [
        RuntimeRestoreStage::Metadata,
        RuntimeRestoreStage::Reconstruction,
        RuntimeRestoreStage::Binding,
    ] {
        let fixture = ProfileFailureFixture::new(Duration::from_secs(5));
        fixture.fail(stage);
        fixture
            .backend
            .factory
            .restore_faults
            .cleanup_fail
            .store(true, Ordering::SeqCst);
        let request = fixture
            .runtime
            .test_restore_request(&fixture.worker.worker_ref);
        let failed = fixture
            .runtime
            .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(
            failed.state,
            server_api::WorkerRestoreState::ReconciliationRequired
        );
        let pending = fixture
            .backend
            .pending_restore(&fixture.worker.worker_ref)
            .unwrap()
            .unwrap();
        assert!(pending.request.workdir_attachments.is_empty());
        assert!(!pending.request.logical_workdir_attachments.is_empty());
        assert_eq!(fixture.provider_opens.load(Ordering::SeqCst), 0);
        fixture
            .backend
            .factory
            .restore_faults
            .cleanup_fail
            .store(false, Ordering::SeqCst);
        let rolled_back = fixture
            .runtime
            .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(
            rolled_back.state,
            server_api::WorkerRestoreState::RolledBack,
            "{stage:?}: {rolled_back:?}"
        );
        fixture.assert_released();
        fixture.assert_closed_deferred_sessions(&pending);
        fixture.fresh_restore_and_old_replay(request, rolled_back);
        // Retained old cleanup authority must not become the fresh execution's
        // same-alias connection, even after the new execution has stopped.
        fixture.assert_closed_deferred_sessions(&pending);
    }
}

#[tokio::test]
#[serial_test::serial(worker_allocation)]
async fn failed_restore_raw_cleanup_is_operation_bound_and_does_not_follow_reused_alias() {
    let root = restore_failure_tempdir();
    let factory = ProfileRuntimeWorkerFactory::new(root.path()).with_runtime_store_dir(root.path());
    let worker_ref = WorkerRef::new(WorkerId::now_v7());
    let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
    let opens = Arc::new(AtomicUsize::new(0));
    let raw = |opens: Arc<AtomicUsize>| {
        deferred_workdir::DeferredWorkdirSession::handle(
            "same-workdir",
            workdir::WorkdirSessionCapabilities::READ_ONLY,
            move || {
                opens.fetch_add(1, Ordering::SeqCst);
                Err("offline fixture".into())
            },
        )
    };
    let mut old = direct_restore_request(worker_ref.clone());
    old.deferred_workdir_sessions
        .insert(alias.clone(), raw(opens.clone()));
    let mut current = direct_restore_request(worker_ref.clone());
    current
        .deferred_workdir_sessions
        .insert(alias.clone(), raw(opens.clone()));
    factory.failed_restore_resources.lock().unwrap().insert(
        worker_ref.clone(),
        FailedRestoreResources {
            operation_id: current.operation_id,
            sessions: Vec::new(),
            candidate_workdir_cleanup: None,
            allocation: None,
            feature_tasks: None,
        },
    );
    assert_eq!(
        factory.cleanup_failed_restore(&old).await,
        Err(RuntimeRestoreCleanupFailure::Ownership)
    );
    assert_eq!(opens.load(Ordering::SeqCst), 0);
    assert_eq!(
        factory.failed_restore_resources.lock().unwrap()[&worker_ref].operation_id,
        current.operation_id
    );
    factory.cleanup_failed_restore(&current).await.unwrap();
    assert_eq!(opens.load(Ordering::SeqCst), 0);
    // Old raw ownership was not routed into, or closed with, the newer operation.
    let request = workdir::ReadRequest {
        path: workdir::WorkdirPath::new("README.md").unwrap(),
        offset: 0,
        limit: 10,
        max_bytes: 1024,
    };
    assert!(matches!(
        current.deferred_workdir_sessions[&alias]
            .read(request.clone())
            .await,
        Err(workdir::WorkdirError::SessionClosed)
    ));
    assert!(matches!(
        old.deferred_workdir_sessions[&alias]
            .read(request.clone())
            .await,
        Err(ref error) if matches!(error.classification_source(), workdir::WorkdirError::Unavailable(_))
    ));
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    factory.cleanup_failed_restore(&old).await.unwrap();
    assert!(matches!(
        old.deferred_workdir_sessions[&alias].read(request).await,
        Err(workdir::WorkdirError::SessionClosed)
    ));
    assert_eq!(opens.load(Ordering::SeqCst), 1);
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_cleanup_timeout_keeps_running_join_and_late_failure_reconciles_without_execution()
 {
    // Startup/materialization is setup, not the cleanup timeout under test.
    // The short wait below begins only after real cleanup acknowledges entry.
    let fixture = ProfileFailureFixture::new(Duration::from_secs(5));
    fixture.fail(RuntimeRestoreStage::ActivationEffects);
    let release = Arc::new(tokio::sync::Notify::new());
    let (entered_tx, entered) = mpsc::channel();
    *fixture
        .backend
        .factory
        .restore_faults
        .cleanup_gate
        .lock()
        .unwrap() = Some(release.clone());
    *fixture
        .backend
        .factory
        .restore_faults
        .cleanup_entered
        .lock()
        .unwrap() = Some(entered_tx);
    let request = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        fixture
            .backend
            .factory
            .restore_faults
            .cleanup_gate
            .lock()
            .unwrap()
            .is_none(),
        "cleanup entry must consume the gate before its acknowledgement"
    );
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::ReconciliationRequired
    );
    let pending = fixture
        .backend
        .pending_restore(&fixture.worker.worker_ref)
        .unwrap()
        .unwrap();
    assert!(
        pending
            .result
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .as_ref()
            .err()
            .unwrap()
            .to_string()
            .contains("injected restore boundary failure")
    );
    // Exercise the original short bound on the actual retained JoinHandle,
    // after preparation and activation have reached the blocked cleanup. A
    // setup timeout or an immediate refusal cannot satisfy this assertion.
    let started = std::time::Instant::now();
    let short_wait = fixture
        .backend
        .wait_pending_restore(&pending, Duration::from_millis(250));
    assert!(started.elapsed() >= Duration::from_millis(250));
    let message = short_wait.expect_err("blocked cleanup must exhaust the short waiter");
    assert!(
        message.contains("injected restore boundary failure"),
        "{message}"
    );
    assert!(
        message.contains("restore factory is still pending; cleanup is unproven"),
        "{message}"
    );
    assert!(pending.task.try_lock().unwrap().is_some());
    for _ in 0..2 {
        let result = fixture
            .runtime
            .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(
            result.state,
            server_api::WorkerRestoreState::ReconciliationRequired
        );
        assert!(Arc::ptr_eq(
            &pending,
            &fixture
                .backend
                .pending_restore(&fixture.worker.worker_ref)
                .unwrap()
                .unwrap()
        ));
    }
    assert_eq!(
        fixture
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst),
        1
    );
    release.notify_one();
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::Accepted,
        "{result:?}"
    );
    assert_eq!(fixture.backend.workers.lock().unwrap().len(), 1);
    eprintln!(
        "restore-fault cleanup=timeout retained-task=true late-completion=joined executions=1"
    );
    fixture.resume_same_operation(request, pending.request.operation_id);
}

#[cfg(unix)]
#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_publication_failure_retains_committed_candidate_until_cleanup() {
    let fixture = ProfileFailureFixture::new(Duration::from_secs(5));
    fixture
        .backend
        .factory
        .restore_faults
        .publication_obstructed
        .store(true, Ordering::SeqCst);
    let request = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "{result:?}"
    );
    let diagnostic = serde_json::to_string(&result).unwrap();
    assert!(diagnostic.contains("publication failed"), "{diagnostic}");
    assert!(diagnostic.contains("io=Some(Other)"), "{diagnostic}");
    // Fail at the in-process publication boundary after activation effects.
    let pending = fixture
        .backend
        .pending_restore(&fixture.worker.worker_ref)
        .unwrap()
        .unwrap();
    let operation_id = pending.request.operation_id;
    let run_dir = fixture
        .backend
        .factory
        .worker_restore_run_dir(&fixture.worker.worker_ref, operation_id)
        .unwrap();
    assert!(!diagnostic.contains(&fixture.root.path().to_string_lossy().to_string()));
    assert!(!run_dir.join("worker.sock").exists());
    assert!(fixture.backend.workers.lock().unwrap().is_empty());
    assert!(pending.owns_prepared_candidate());
    assert!(
        pending
            .result
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .can_retry_publication()
    );
    assert!(
        fixture
            .backend
            .factory
            .failed_restore_resources
            .lock()
            .unwrap()[&fixture.worker.worker_ref]
            .allocation
            .is_some()
    );
    let durable: serde_json::Value = serde_json::from_slice(
        &fs::read(
            fixture
                .root
                .path()
                .join("s/workers")
                .join(fixture.worker.worker_ref.worker_id.to_string())
                .join("worker.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        durable["execution_state"]["execution"]["intent"]["commit"],
        "committed"
    );
    assert!(durable["restore_guard"]["owners"][&request.request_id]["receipt"].is_null());
    assert!(
        fixture
            .backend
            .completed_restore_failures
            .lock()
            .unwrap()
            .is_empty()
    );
    // Explicit cleanup settles the retained owner without reconstructing it.
    drop(pending);
    fixture
        .runtime
        .stop_worker(&fixture.worker.worker_ref, None)
        .unwrap();
    fixture.assert_released();
    assert!(!run_dir.exists());
    assert_eq!(
        fixture
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst),
        1
    );
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_read_only_refusal_replays_and_fresh_observation_can_restore() {
    let fixture = ProfileFailureFixture::new(Duration::from_secs(5));
    let aggregate = fixture
        .backend
        .factory
        .worker_aggregate_dir(&fixture.worker.worker_ref)
        .unwrap();
    fs::rename(aggregate.join("session"), aggregate.join("saved-session")).unwrap();
    let before = persisted_files(&aggregate);
    let request = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::Rejected,
        "{result:?}"
    );
    let mut after = persisted_files(&aggregate);
    let mut before = before;
    // The Runtime rejection receipt is expected to commit; source authority is not.
    before.remove(Path::new("worker.json"));
    after.remove(Path::new("worker.json"));
    assert_eq!(after, before);
    assert_eq!(
        fixture
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst),
        0
    );
    fs::rename(aggregate.join("saved-session"), aggregate.join("session")).unwrap();
    // Creation's stopped observation entry is weak; querying it evicts it.
    assert!(
        fixture
            .backend
            .factory
            .observation_hub
            .get(&fixture.worker.worker_ref)
            .is_none()
    );
    fixture.assert_released();
    fixture.fresh_restore_and_old_replay(request, result);
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_real_artifact_cleanup_failure_retains_same_owner_and_cause() {
    let fixture = ProfileFailureFixture::new(Duration::from_secs(2));
    fixture.fail(RuntimeRestoreStage::Binding);
    let release = Arc::new(tokio::sync::Notify::new());
    let (entered_tx, entered) = mpsc::channel();
    *fixture
        .backend
        .factory
        .restore_faults
        .factory_gate
        .lock()
        .unwrap() = Some(release.clone());
    *fixture
        .backend
        .factory
        .restore_faults
        .factory_entered
        .lock()
        .unwrap() = Some(entered_tx);
    let request = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::ReconciliationRequired
    );
    let pending = fixture
        .backend
        .pending_restore(&fixture.worker.worker_ref)
        .unwrap()
        .unwrap();
    let run = fixture
        .backend
        .factory
        .worker_restore_run_dir(&fixture.worker.worker_ref, pending.request.operation_id)
        .unwrap();
    fs::write(&run, "invalid disposable run artifact").unwrap();
    release.notify_one();
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::ReconciliationRequired,
        "{result:?}"
    );
    let cause = pending
        .result
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .as_ref()
        .err()
        .unwrap()
        .clone();
    assert_eq!(cause.stage, RuntimeRestoreStage::Binding);
    assert_eq!(
        cause.cleanup_failure,
        Some(RuntimeRestoreCleanupFailure::Artifacts)
    );
    assert!(
        fixture
            .backend
            .factory
            .failed_restore_resources
            .lock()
            .unwrap()
            .contains_key(&fixture.worker.worker_ref)
    );
    assert!(fixture.backend.workers.lock().unwrap().is_empty());
    assert_eq!(
        fixture
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst),
        1
    );
    fs::remove_file(&run).unwrap();
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
        .unwrap();
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::RolledBack,
        "{result:?}"
    );
    assert!(result.message.as_ref().unwrap().contains("Artifacts"));
    fixture.assert_released();
    eprintln!(
        "restore-fault cleanup=real-artifact-failure late-factory=true owner=retained original-cause=preserved"
    );
    fixture.fresh_restore_and_old_replay(request, result);
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_stop_race_joins_late_factory_failure_without_second_controller() {
    let fixture = ProfileFailureFixture::new(Duration::from_secs(2));
    fixture.fail(RuntimeRestoreStage::Binding);
    let release = Arc::new(tokio::sync::Notify::new());
    let (entered_tx, entered) = mpsc::channel();
    *fixture
        .backend
        .factory
        .restore_faults
        .factory_gate
        .lock()
        .unwrap() = Some(release.clone());
    *fixture
        .backend
        .factory
        .restore_faults
        .factory_entered
        .lock()
        .unwrap() = Some(entered_tx);
    let request = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, request)
        .unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::ReconciliationRequired
    );
    let pending = fixture
        .backend
        .pending_restore(&fixture.worker.worker_ref)
        .unwrap()
        .unwrap();
    assert!(pending.result.lock().unwrap().is_none());
    let runtime = fixture.runtime.clone();
    let worker_ref = fixture.worker.worker_ref.clone();
    let (started_tx, started) = mpsc::channel();
    let stopping = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        runtime.stop_worker(&worker_ref, None)
    });
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    // The factory still owns the allocation and cannot attest stopped yet.
    assert!(
        !pending
            .task
            .try_lock()
            .map(|task| task.as_ref().is_some_and(|task| task.is_finished()))
            .unwrap_or(false)
    );
    release.notify_one();
    stopping.join().unwrap().unwrap();
    fixture.assert_released();
    assert_eq!(
        fixture
            .backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst),
        1
    );
    let fresh = fixture
        .runtime
        .test_restore_request(&fixture.worker.worker_ref);
    let result = fixture
        .runtime
        .restore_worker_operation(&fixture.worker.worker_ref, fresh)
        .unwrap();
    assert_eq!(
        result.state,
        server_api::WorkerRestoreState::Accepted,
        "{result:?}"
    );
    assert_eq!(fixture.backend.workers.lock().unwrap().len(), 1);
    fixture
        .runtime
        .stop_worker(&fixture.worker.worker_ref, None)
        .unwrap();
    eprintln!("restore-fault race=Stop late-factory=joined controllers-at-most=1");
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_failure_settlement_write_retry_preserves_completed_cause_without_execution() {
    for fault in [
        crate::fs_store::AtomicWriteFault::BeforeRename,
        crate::fs_store::AtomicWriteFault::AfterRename,
    ] {
        let fixture = ProfileFailureFixture::new(Duration::from_secs(2));
        // This test owns the first settlement attempt and its explicit retry.
        // Otherwise the autonomous continuation can consume the injected write
        // failure and finish the rollback before this caller sees it.
        let pause = fixture.runtime.test_pause_restore_continuation();
        let (request, pending) = fixture.fail_binding_settlement(fault);
        let operation_id = pending.request.operation_id;
        drop(pending);
        let result = fixture
            .runtime
            .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(
            result.state,
            server_api::WorkerRestoreState::ReconciliationRequired,
            "{result:?}"
        );
        assert_eq!(
            result.reason_code.as_deref(),
            Some("worker_restore_rollback_commit_failed")
        );
        assert!(
            fixture
                .backend
                .pending_restore(&fixture.worker.worker_ref)
                .unwrap()
                .is_none()
        );
        assert!(
            fixture
                .backend
                .factory
                .failed_restore_resources
                .lock()
                .unwrap()
                .is_empty()
        );
        let saved = fixture
            .backend
            .completed_restore_failure(operation_id, &fixture.worker.worker_ref)
            .unwrap();
        assert!(
            matches!(saved, WorkerExecutionSpawnResult::RolledBack(ref failure)
            if failure.message.as_ref().unwrap().contains("injected restore boundary failure"))
        );
        let result = fixture
            .runtime
            .restore_worker_operation(&fixture.worker.worker_ref, request.clone())
            .unwrap();
        assert_eq!(
            result.state,
            server_api::WorkerRestoreState::RolledBack,
            "{result:?}"
        );
        assert!(
            result
                .message
                .as_ref()
                .unwrap()
                .contains("injected restore boundary failure")
        );
        assert_eq!(
            fixture
                .backend
                .factory
                .restore_faults
                .executions
                .load(Ordering::SeqCst),
            1
        );
        fixture.assert_released();
        eprintln!(
            "restore-fault settlement={fault:?} completed-cause=retained replay-executions=1"
        );
        drop(pause);
        fixture.fresh_restore_and_old_replay(request, result);
    }
}

#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_failure_settlement_write_autonomous_retry_preserves_binding_receipt() {
    use crate::fs_store::AtomicWriteFault;
    use protocol::control_failure::RuntimeControlCause as C;
    use protocol::startup_failure::{
        RuntimeStartupCause, RuntimeStartupReason, StartupCleanup, StartupStage,
    };
    use server_api::WorkerRestoreState;

    for (fault, expected) in [
        (AtomicWriteFault::BeforeRename, C::PersistenceFailed),
        (AtomicWriteFault::AfterRename, C::PersistenceOutcomeUnknown),
    ] {
        let fixture = ProfileFailureFixture::new(Duration::from_secs(2));
        let runtime = &fixture.runtime;
        let worker_ref = &fixture.worker.worker_ref;
        let attempts = runtime.test_observe_restore_attempts();
        let (request, pending) = fixture.fail_binding_settlement(fault);
        let operation = pending.request.operation_id;
        // Neither drive recovery with a replay nor infer fault consumption from
        // eventual rollback. Observe this operation's own failed settlement.
        runtime.test_wait_restore_continuation(worker_ref, operation, Duration::from_secs(10));
        let (observed, failed) = attempts.try_recv().expect("autonomous settlement attempt");
        assert_eq!(observed, operation);
        assert_eq!(failed.state, WorkerRestoreState::ReconciliationRequired);
        assert_eq!(failed.control, Some(expected), "{fault:?}: {failed:?}");
        assert_eq!(
            failed.reason_code.as_deref(),
            Some("worker_restore_rollback_commit_failed")
        );
        let startup = failed.startup.as_ref().expect("retained startup failure");
        assert_eq!(
            startup.resources.unwrap().cleanup,
            StartupCleanup::Confirmed
        );
        let cause = startup
            .primary
            .project_for::<error_contract::InternalTransfer, RuntimeStartupCause>(&())
            .unwrap();
        assert_eq!(cause.details().stage, StartupStage::Binding);
        assert_eq!(cause.details().reason, RuntimeStartupReason::StartupFailed);

        let store = runtime.test_runtime_store();
        let record = store.read_worker_record(worker_ref).unwrap();
        let guard = serde_json::to_value(&record.restore_guard).unwrap();
        assert!(guard["active_request_id"].is_null());
        let owner = &guard["owners"][&request.request_id];
        assert_eq!(
            owner["operation_id"],
            serde_json::to_value(operation).unwrap()
        );
        assert_eq!(owner["request"], serde_json::to_value(&request).unwrap());
        let receipt: crate::runtime::RuntimeWorkerRestoreResult =
            serde_json::from_value(owner["receipt"].clone()).unwrap();
        assert_eq!(receipt.state, WorkerRestoreState::RolledBack);
        assert_eq!(receipt.control, Some(C::ExecutionFailed));
        assert_eq!(
            receipt.reason_code.as_deref(),
            Some("worker_restore_rolled_back")
        );
        assert_eq!(receipt.startup, failed.startup);
        assert!(
            receipt
                .message
                .as_deref()
                .unwrap()
                .contains("injected restore boundary failure")
        );
        let executions = &fixture.backend.factory.restore_faults.executions;
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        fixture.assert_released();
        fixture.assert_closed_deferred_sessions(&pending);

        let replay = runtime
            .restore_worker_operation(worker_ref, request.clone())
            .unwrap();
        assert_eq!(replay, receipt);
        // A matching request ID alone must not disclose the historical receipt.
        let mut changed = request.clone();
        changed.expected_observation_token = runtime
            .test_restore_request(worker_ref)
            .expected_observation_token;
        assert_ne!(
            changed.expected_observation_token,
            request.expected_observation_token
        );
        let conflict = runtime
            .restore_worker_operation(worker_ref, changed)
            .unwrap_err();
        assert_eq!(conflict.control_cause(), C::RestoreObservationConflict);
        let after = store.read_worker_record(worker_ref).unwrap();
        assert_eq!(serde_json::to_value(&after.restore_guard).unwrap(), guard);
        assert_eq!(executions.load(Ordering::SeqCst), 1);
        fixture.assert_released();
        fixture.fresh_restore_and_old_replay(request, receipt);
    }
}

// Preflight accepts the real retained Profile source, but reconstruction
// discovers that its committed segment has no system prompt. No fault checkpoint
// supplies this Err.
#[test]
#[serial_test::serial(worker_allocation)]
fn profile_restore_missing_committed_system_prompt_rolls_back_and_replays_classified_cause() {
    let root = restore_failure_tempdir();
    let runtime_store = root.path().join("s");
    let worker_ref = WorkerRef::new(WorkerId::now_v7());
    let (session_id, segment_id, _) = write_retained_profile_worker(&runtime_store, &worker_ref);
    let worker_name = ProfileRuntimeWorkerFactory::runtime_worker_name_for_ref(&worker_ref);
    let aggregate_dir = runtime_store
        .join("workers")
        .join(worker_ref.worker_id.to_string());
    let metadata_store = WorkerAggregateStore::new(&aggregate_dir, &worker_name).unwrap();
    let mut metadata = metadata_store.read_by_name(&worker_name).unwrap().unwrap();
    let manifest = WorkerManifest::from_toml(
        r#"
        [worker]
        name = "r"
        [scope]
        allow = []
        [model]
        scheme = "anthropic"
        model_id = "test"
        auth = { kind = "none" }
        [engine]
        instruction = "default"
        max_tokens = 100
        "#,
    )
    .unwrap();
    let mut manifest = manifest;
    manifest.worker.name = worker_name.clone();
    metadata.resolved_manifest_snapshot =
        Some(manifest::write_persisted_worker_manifest_snapshot(&manifest).unwrap());
    metadata_store.write(&metadata).unwrap();
    let session_store = WorkerSessionStore::new(aggregate_dir.join("session")).unwrap();
    let entries_before = session_store.read_all(session_id, segment_id).unwrap();
    assert!(
        session_store::collect_state(&entries_before)
            .system_prompt
            .is_none()
    );

    let backend = WorkerRuntimeExecutionBackend::new(
        ProfileRuntimeWorkerFactory::new(root.path().join("p"))
            .with_runtime_store_dir(&runtime_store),
    )
    .unwrap();
    let request = direct_restore_request(worker_ref.clone());
    backend.preflight_restore(&request).unwrap();
    let first = match backend.restore_worker(request.clone()) {
        WorkerExecutionSpawnResult::RolledBack(result) => result,
        other => panic!("missing committed prompt must finish rollback: {other:?}"),
    };
    let diagnostic = first.message.as_deref().unwrap();
    assert!(
        diagnostic.contains("saved segment system prompt missing"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("Reconstruction"), "{diagnostic}");
    assert!(diagnostic.contains("Confirmed"), "{diagnostic}");
    assert!(diagnostic.len() < 512, "{diagnostic}");
    for private in [
        root.path().to_string_lossy().into_owned(),
        session_id.to_string(),
        segment_id.to_string(),
        "retained response".into(),
    ] {
        assert!(!diagnostic.contains(&private), "{diagnostic}");
    }
    // A completed Err is not evidence of zero resources. Require the owner to
    // attest cleanup, and independently check its allocation/artifact authority.
    {
        let completed = backend.completed_restore_failures.lock().unwrap();
        let (operation_id, failure) = completed.get(&worker_ref).unwrap();
        assert_eq!(*operation_id, request.operation_id);
        assert_eq!(failure.stage, RuntimeRestoreStage::Reconstruction);
        assert_eq!(failure.resources, RuntimeRestoreResources::WorkerStartup);
        assert_eq!(failure.cleanup, RuntimeRestoreCleanup::Confirmed);
        assert_eq!(failure.cleanup_failure, None);
    }
    assert!(backend.pending_restore(&worker_ref).unwrap().is_none());
    assert!(backend.workers.lock().unwrap().is_empty());
    assert!(
        backend
            .factory
            .failed_restore_resources
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        backend
            .factory
            .observation_hub
            .workers
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        !backend
            .factory
            .worker_restore_run_dir(&worker_ref, request.operation_id)
            .unwrap()
            .exists()
    );
    {
        let table = worker::runtime::worker_allocation::LockFileGuard::open(
            &worker::runtime::worker_allocation::default_allocation_path().unwrap(),
        )
        .unwrap();
        assert!(table.data().find(&worker_name).is_none());
        assert!(table.data().find("r").is_none());
    }
    for replay in [
        backend.reconcile_restore(request.clone()),
        backend.restore_worker(request),
    ] {
        let WorkerExecutionSpawnResult::RolledBack(result) = replay else {
            panic!("same request must replay confirmed failure: {replay:?}");
        };
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            serde_json::to_value(&first).unwrap()
        );
    }
    assert_eq!(
        backend
            .factory
            .restore_faults
            .executions
            .load(Ordering::SeqCst),
        1
    );
    assert!(backend.pending_restore(&worker_ref).unwrap().is_none());
    assert_eq!(
        metadata_store.read_by_name(&worker_name).unwrap().unwrap(),
        metadata
    );
    assert_eq!(
        serde_json::to_value(session_store.read_all(session_id, segment_id).unwrap()).unwrap(),
        serde_json::to_value(entries_before).unwrap()
    );
}
