// Producer/consumer integration through persisted Runtime startup, the real Profile
// factory, Worker restoration and routed Workdir read. The loopback Workspace is
// deliberately denied, not an authority fixture. No live services or model I/O.
#[cfg(all(feature = "fs-store", feature = "ws-server"))]
mod offline_workdir {
    use super::*;
    use crate::fs_store::{
        FsRuntimeStoreOptions, PersistedWorkerExecution, PersistedWorkerExecutionState,
        PersistedWorkerRecord,
    };

    #[test]
    #[serial_test::serial(worker_allocation)]
    fn startup_logical_attachment_restore_never_fetches_workspace() {
        let fixture = Fixture::no_model();
        let options = FsRuntimeStoreOptions {
            root: fixture._root.path().join("offline-catalog"),
            runtime_id: "candidate-runtime".into(),
            display_name: None,
        };
        let producer = EmbeddedRuntime::with_fs_store(options.clone()).unwrap();
        let create = fixture.request.request.clone();
        let worker_ref = fixture.request.worker_ref.clone();
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        producer
            .test_runtime_store()
            .write_worker_record(&PersistedWorkerRecord {
                cancel_results: Default::default(),
                workdir_attachments_guard: Default::default(),
                restore_guard: Default::default(),
                worker_ref: worker_ref.clone(),
                worker_id: worker_ref.worker_id,
                profile: create.profile.clone(),
                display_name: None,
                profile_source: create.profile_source.reference(),
                config_bundle: create.config_bundle.clone(),
                created_at_ms: None,
                status: crate::catalog::WorkerStatus::Idle,
                last_finished_submission_request_id: None,
                execution_state: PersistedWorkerExecutionState::Runnable(
                    PersistedWorkerExecution {
                        request: create,
                        binding: Some(crate::fs_store::PersistedWorkerExecutionBinding {}),
                    },
                ),
                workspace_id: Some("workspace-saved-subjektiv".into()),
                workdir_attachments: Vec::new(),
                logical_workdir_attachments: vec![LogicalWorkdirAttachment {
                    alias: alias.clone(),
                    working_directory_id: "offline-workdir".into(),
                    capabilities: WorkdirSessionCapabilities::READ_ONLY,
                }],
            })
            .unwrap();
        drop(producer);
        let producer = EmbeddedRuntime::with_fs_store(options.clone()).unwrap();
        producer
            .list_workers_scoped(fixture.request.workspace_scope.as_ref().unwrap())
            .unwrap();
        drop(producer);
        let consumer =
            EmbeddedRuntime::with_fs_store_and_execution_backend(options, fixture.backend.clone())
                .unwrap();
        let calls = fixture.host.calls.lock().unwrap().clone();
        assert!(
            calls.is_empty(),
            "restore must not fetch a Workdir inventory or open a provider: {calls:?}; diagnostics={:?}",
            consumer.diagnostics().unwrap()
        );
        let session = fixture.backend.workers.lock().unwrap().get(&worker_ref)
            .expect("startup must publish a restored Controller even while the Workspace refuses requests")
            .handle.shared_state.fs_view().unwrap().session().clone();
        assert_eq!(session.workdir().id().as_str(), "offline-workdir");
        let _ = session.environment();
        assert!(fixture.host.calls.lock().unwrap().is_empty());
        fixture
            .backend
            .run_on_adapter_runtime(async move {
                assert!(
                    session
                        .read(workdir::ReadRequest {
                            path: workdir::WorkdirPath::new("README.md").unwrap(),
                            offset: 0,
                            limit: 10,
                            max_bytes: 1024,
                        })
                        .await
                        .is_err(),
                    "denied Workspace must not fall back to archived authority"
                );
                Ok(())
            })
            .unwrap();
        assert!(
            !fixture.host.calls.lock().unwrap().is_empty(),
            "first real operation must consult current authority"
        );
        consumer
            .stop_worker_scoped(
                fixture.request.workspace_scope.as_ref().unwrap(),
                &worker_ref,
                None,
            )
            .unwrap();
    }
}
