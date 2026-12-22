mod workdir_disconnect_tests {
    // Real Runtime -> execution backend -> Controller -> router. Only factory
    // bootstrap and the model are fixtures; provider release is explicit here.
    use super::*;

    use runtime_api::{
        WorkerWorkdirAttachmentsOperationReceipt as Receipt,
        WorkerWorkdirAttachmentsOperationRequest as Request,
        WorkerWorkdirRouteSettlementDisposition as Disposition,
        WorkerWorkdirRouteSettlementRequest as Settlement,
    };

    fn applied(receipt: Receipt) -> Settlement {
        Settlement {
            request: receipt.request,
            disposition: Disposition::Applied {
                resulting_generation: receipt.resulting_generation,
            },
        }
    }

    fn unapplied(request: Request) -> Settlement {
        Settlement {
            request,
            disposition: Disposition::Unapplied,
        }
    }

    #[cfg(feature = "fs-store")]
    #[derive(Debug, Default)]
    struct AdmissionClient {
        active: AtomicBool,
        calls: Mutex<Vec<Request>>,
        authorized: Mutex<
            Option<(
                std::sync::mpsc::SyncSender<()>,
                std::sync::mpsc::Receiver<()>,
            )>,
        >,
    }

    #[cfg(feature = "fs-store")]
    impl WorkspaceClient for AdmissionClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("managed-workspace")
        }
        fn kind(&self) -> &str {
            "test-managed-admission"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: worker::WorkspaceRequest,
        ) -> Result<worker::WorkspaceResponse, worker::WorkspaceClientError> {
            assert!(
                request
                    .path
                    .ends_with("/workdir-attachments/managed-source")
            );
            let input: server_api::worker_workdirs::ManagedWorkerWorkdirSourceRequest =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            assert!(!input.prepare_source);
            self.calls.lock().unwrap().push(input.child);
            let admitted = self.active.load(Ordering::Acquire);
            if admitted && let Some((reached, resume)) = self.authorized.lock().unwrap().take() {
                reached.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(worker::WorkspaceResponse {
                status: if admitted { 200 } else { 409 },
                content_type: Some("application/json".into()),
                body: "null".into(),
            })
        }
    }

    struct DisconnectFactory {
        root: PathBuf,
        admission_client: Option<Arc<dyn WorkspaceClient>>,
        router: Arc<workdir::WorkdirSessionRouter>,
    }

    #[async_trait]
    impl RuntimeWorkerFactory for DisconnectFactory {
        async fn spawn_controller(
            &self,
            _: WorkerExecutionSpawnRequest,
        ) -> Result<RuntimeWorkerController, RuntimeRestoreFailure> {
            let manifest = WorkerManifest::from_toml("[worker]\nname='disconnect-test'\n[model]\nscheme='anthropic'\nmodel_id='test'\n[engine]\n[scope]\n").unwrap();
            let store = CombinedStore::new(
                FsStore::new(self.root.join("sessions")).unwrap(),
                FsWorkerStore::new(self.root.join("workers")).unwrap(),
            );
            let context = WorkerWorkspaceContext::no_workspace();
            let workspace_client = self
                .admission_client
                .clone()
                .unwrap_or_else(|| context.client_handle());
            let mut worker = Worker::new(
                manifest,
                Engine::<_, agen::state::Mutable, worker::SessionHistoryMetadata>::new_annotated(
                    MockClient::new(simple_text_events()),
                ),
                store,
                context,
                WorkerFilesystemAuthority::None,
                Scope::empty(),
            )
            .await
            .map_err(|e| e.to_string())?;
            worker.bind_workdir_sessions(self.router.clone());
            let started = worker::bootstrap::start_worker_controller(
                worker,
                WorkerBootstrapLayout::Direct {
                    runtime_base: self.root.join("runtime"),
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            Ok(RuntimeWorkerController {
                handle: started.handle,
                shutdown: Arc::new(tokio::sync::Mutex::new(Some(started.shutdown))),
                controller_task: started.controller_task,
                workspace_client,
                restore_streams: None,
                workdir_source_policy: None,
            })
        }

        async fn prepare_restore(
            &self,
            _: WorkerExecutionRestoreRequest,
        ) -> Result<Box<dyn RuntimeRestoreCandidate>, RuntimeRestoreFailure> {
            Err("restore not used by disconnect fixture".into())
        }
    }

    #[test]
    fn reserved_live_change_reaches_controller_and_retains_fence_until_exact_receipt_settlement() {
        assert_reserved_live_change("live-share");
    }

    #[test]
    fn reserved_live_change_reuses_alias_for_different_workdir_without_retaining_old_handles() {
        assert_reserved_live_change("replacement-share");
    }

    fn assert_reserved_live_change(replacement_workdir: &str) {
        use workdir::{WorkdirPath, WorkdirSessionCapabilities as Caps};
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        let router = Arc::new(workdir::WorkdirSessionRouter::new());
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        let live_policy = manifest::SharedScope::new(Scope::writable(root.path()).unwrap());
        let session = |workdir_id: &str, caps| -> workdir::WorkdirSessionHandle {
            Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                workdir::Workdir::new(workdir_id),
                root.path().to_owned(),
                root.path().to_owned(),
                live_policy.clone(),
                caps,
            ))
        };
        let old = router
            .attach(alias.clone(), session("live-share", Caps::READ_ONLY))
            .unwrap();
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(DisconnectFactory {
                admission_client: None,
                root: root.path().to_owned(),
                router: router.clone(),
            })
            .unwrap(),
        );
        #[cfg(feature = "fs-store")]
        let runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions::new(root.path().join("aggregate")),
            backend,
        )
        .unwrap();
        #[cfg(not(feature = "fs-store"))]
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut create = create_request("managed-live-change");
        create.workspace_api = Some(WorkspaceApiRef {
            workspace_id: "managed-workspace".into(),
            base_url: "http://workspace.invalid".into(),
        });
        let scope = crate::runtime::RuntimeWorkspaceScope::new("managed-workspace", "test-server");
        let detail = runtime.create_worker_scoped(&scope, create).unwrap();
        runtime
            .replace_worker_workdir_attachments(
                &detail.worker_ref,
                vec![crate::catalog::LogicalWorkdirAttachment {
                    alias: alias.clone(),
                    working_directory_id: "live-share".into(),
                    capabilities: Caps::READ_ONLY,
                }],
            )
            .unwrap();
        let generation = runtime
            .observe_worker_workdir_attachments_state(&detail.worker_ref, vec![])
            .unwrap()
            .current_generation
            .unwrap();
        let route_generation = runtime
            .worker_workdir_route_generation_scoped(&scope, &detail.worker_ref, &alias)
            .unwrap();
        let request = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "widen-live-route".into(),
            expected_generation: generation,
            logical_workdir_attachments: vec![runtime_api::LogicalWorkdirAttachment {
                alias: alias.clone(),
                working_directory_id: replacement_workdir.into(),
                capabilities: Caps::ALL,
            }],
        };
        let change = crate::execution::WorkerWorkdirRouteChange {
            request: request.clone(),
            alias: alias.clone(),
            expected_route_generation: route_generation,
            source: Some((
                session(replacement_workdir, Caps::ALL),
                WorkdirPath::new("nested").unwrap(),
            )),
        };
        runtime
            .reserve_worker_workdir_change_scoped(&scope, &detail.worker_ref, change.clone())
            .unwrap();
        runtime
            .reserve_worker_workdir_change_scoped(&scope, &detail.worker_ref, change.clone())
            .unwrap();
        let mut other = change;
        other.request.request_id = "overwrite-held-owner".into();
        assert!(
            runtime
                .reserve_worker_workdir_change_scoped(&scope, &detail.worker_ref, other)
                .is_err()
        );
        #[cfg(feature = "fs-store")]
        {
            use runtime_api::WorkerWorkdirAttachmentsMatch as Match;
            let old_set = vec![crate::catalog::LogicalWorkdirAttachment {
                alias: alias.clone(),
                working_directory_id: "live-share".into(),
                capabilities: Caps::READ_ONLY,
            }];
            // The in-process seam doesn't save a managed pending marker. Test
            // both the independent live capabilities after Apply and the
            // managed comparison against the still-canonical old set.
            runtime
                .test_runtime_store()
                .fail_next_worker_write(crate::fs_store::AtomicWriteFault::BeforeRename);
            assert!(
                runtime
                    .apply_reserved_worker_workdir_change_scoped(
                        &scope,
                        &detail.worker_ref,
                        request.clone()
                    )
                    .is_err()
            );
            assert_eq!(
                router
                    .resolve(Some("source"))
                    .unwrap()
                    .session
                    .capabilities(),
                Caps::ALL
            );
            let observed = runtime
                .observe_managed_worker_workdir_attachments_scoped(
                    &scope,
                    &detail.worker_ref,
                    old_set.clone(),
                )
                .unwrap();
            assert_eq!(observed.result, Match::Unconfirmed);
            assert_eq!(observed.current_generation, None);
            if replacement_workdir == "live-share" {
                assert_eq!(
                    runtime
                        .observe_worker_workdir_attachments_state_scoped(
                            &scope,
                            &detail.worker_ref,
                            old_set
                        )
                        .unwrap()
                        .result,
                    Match::Matching
                );
            }
        }
        let receipt = runtime
            .apply_reserved_worker_workdir_change_scoped(
                &scope,
                &detail.worker_ref,
                request.clone(),
            )
            .unwrap();
        assert_eq!(
            runtime
                .apply_reserved_worker_workdir_change_scoped(
                    &scope,
                    &detail.worker_ref,
                    request.clone()
                )
                .unwrap(),
            receipt
        );
        let current = router.resolve(Some("source")).unwrap();
        assert_ne!(Some(current.generation), route_generation);
        assert_eq!(current.session.workdir().id().as_str(), replacement_workdir);
        assert_eq!(current.session.capabilities(), Caps::ALL);
        assert_eq!(current.session.environment().cwd.as_str(), "nested");
        let write = || workdir::WriteRequest {
            path: WorkdirPath::new("marker").unwrap(),
            content: b"changed".to_vec(),
            expected_hash: None,
        };
        assert!(
            futures::executor::block_on(current.session.write(write())).is_err(),
            "receipt alone cannot drop the Host fence"
        );
        runtime
            .settle_worker_workdir_change_scoped(&scope, &detail.worker_ref, applied(receipt))
            .unwrap();
        futures::executor::block_on(current.session.write(write())).unwrap();
        assert!(futures::executor::block_on(old.write(write())).is_err());
        assert_eq!(
            std::fs::read(root.path().join("nested/marker")).unwrap(),
            b"changed"
        );
        // The replacement keeps the actual live provider policy, not its
        // environment projection. Widened connection capabilities cannot revive
        // access revoked after reservation/publication.
        live_policy.update(|_| Ok(Scope::empty())).unwrap();
        assert!(futures::executor::block_on(current.session.write(write())).is_err());
        assert_eq!(
            std::fs::read(root.path().join("nested/marker")).unwrap(),
            b"changed"
        );
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
    }

    #[cfg(feature = "fs-store")]
    #[test]
    fn source_bound_disconnect_checks_current_owner_and_route_and_reads_exact_apply_after_write_error()
     {
        use runtime_api::{
            WorkerWorkdirAttachmentsOperationOutcome as Outcome,
            WorkerWorkdirRouteReservationOutcome as Admission,
        };
        use workdir::WorkdirSessionCapabilities as Caps;

        let root = tempfile::tempdir().unwrap();
        let router = Arc::new(workdir::WorkdirSessionRouter::new());
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        let old = router
            .attach(
                alias.clone(),
                Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                    workdir::Workdir::new("old"),
                    root.path().to_path_buf(),
                    root.path().to_path_buf(),
                    manifest::SharedScope::new(Scope::writable(root.path()).unwrap()),
                    Caps::READ_ONLY,
                )),
            )
            .unwrap();
        let client = Arc::new(AdmissionClient::default());
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(DisconnectFactory {
                admission_client: Some(client.clone()),
                root: root.path().to_owned(),
                router: router.clone(),
            })
            .unwrap(),
        );
        let runtime = EmbeddedRuntime::with_fs_store_and_execution_backend(
            crate::fs_store::FsRuntimeStoreOptions::new(root.path().join("aggregate")),
            backend,
        )
        .unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let scope = crate::runtime::RuntimeWorkspaceScope::new("managed-workspace", "test-server");
        let mut create = create_request("source-bound-disconnect");
        create.workspace_api = Some(WorkspaceApiRef {
            workspace_id: "managed-workspace".into(),
            base_url: "http://workspace.invalid".into(),
        });
        let worker = runtime
            .create_worker_scoped(&scope, create)
            .unwrap()
            .worker_ref;
        runtime
            .replace_worker_workdir_attachments(
                &worker,
                vec![crate::catalog::LogicalWorkdirAttachment {
                    alias: alias.clone(),
                    working_directory_id: "old".into(),
                    capabilities: Caps::READ_ONLY,
                }],
            )
            .unwrap();
        let generation = runtime
            .observe_worker_workdir_attachments_state(&worker, vec![])
            .unwrap()
            .current_generation
            .unwrap();
        let live = runtime
            .observe_worker_workdir_route_scoped(&scope, &worker, &alias)
            .unwrap();
        let request = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "disconnect-once".into(),
            expected_generation: generation,
            logical_workdir_attachments: vec![],
        };
        let reservation = runtime_api::WorkerWorkdirRouteReservationRequest {
            request: request.clone(),
            alias,
            expected_runtime_owner: live.runtime_owner,
            expected_route_generation: live.route_generation,
        };
        let reserve =
            |input| runtime.reserve_source_bound_workdir_change_scoped(&scope, &worker, input);
        let observe = || {
            runtime.observe_worker_workdir_attachments_operation_scoped(
                &scope,
                &worker,
                request.clone(),
            )
        };
        let mut stale_owner = reservation.clone();
        stale_owner.expected_runtime_owner.push_str("-predecessor");
        assert!(reserve(stale_owner).is_err());
        let mut stale_route = reservation.clone();
        stale_route.expected_route_generation = None;
        assert!(reserve(stale_route).is_err());
        assert_eq!(observe().unwrap().result, Outcome::Absent);
        assert!(client.calls.lock().unwrap().is_empty());
        // Same owner and generations as the previous exact Absent read. A
        // delayed Reserve whose dispatch has gone away cannot acquire a lease.
        assert!(reserve(reservation.clone()).is_err());
        assert_eq!(*client.calls.lock().unwrap(), vec![request.clone()]);
        assert_eq!(observe().unwrap().result, Outcome::Absent);
        client.active.store(true, Ordering::Release);

        let store = runtime.test_runtime_store();
        store.fail_next_worker_write(crate::fs_store::AtomicWriteFault::BeforeRename);
        assert!(reserve(reservation.clone()).is_err());
        assert_eq!(observe().unwrap().result, Outcome::ReservationPending);
        runtime
            .settle_worker_workdir_change_scoped(&scope, &worker, unapplied(request.clone()))
            .unwrap();
        assert_eq!(observe().unwrap().result, Outcome::Absent);
        assert!(router.resolve(Some("source")).is_ok());

        let mut reservation = reservation;
        reservation.request.request_id = "next-disconnect".into();
        let request = reservation.request.clone();
        let observe = || {
            runtime.observe_worker_workdir_attachments_operation_scoped(
                &scope,
                &worker,
                request.clone(),
            )
        };
        // Inject the delay after the callback checks the active dispatch but
        // before Router admission. A read issued after dispatch retirement must
        // serialize with this in-flight reservation and see its real lease.
        let (reached, wait_reached) = std::sync::mpsc::sync_channel(0);
        let (resume, wait_resume) = std::sync::mpsc::sync_channel(0);
        *client.authorized.lock().unwrap() = Some((reached, wait_resume));
        std::thread::scope(|threads| {
            let reserve = &reserve;
            let input = reservation.clone();
            let in_flight = threads.spawn(move || reserve(input));
            wait_reached.recv_timeout(Duration::from_secs(5)).unwrap();
            client.active.store(false, Ordering::Release);
            let (read_started, wait_read_started) = std::sync::mpsc::sync_channel(0);
            let (read_done, wait_read_done) = std::sync::mpsc::channel();
            let observe = &observe;
            threads.spawn(move || {
                read_started.send(()).unwrap();
                read_done.send(observe()).unwrap();
            });
            wait_read_started
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let premature = wait_read_done.recv_timeout(Duration::from_millis(100));
            resume.send(()).unwrap();
            assert!(matches!(
                premature,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            assert_eq!(
                in_flight.join().unwrap().unwrap().outcome,
                Admission::Reserved
            );
            assert_eq!(
                wait_read_done
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap()
                    .result,
                Outcome::ReservationPending
            );
        });
        let calls = client.calls.lock().unwrap().len();
        assert_eq!(
            reserve(reservation.clone()).unwrap().outcome,
            Admission::Reserved
        );
        assert_eq!(
            client.calls.lock().unwrap().len(),
            calls,
            "existing lease does not reenter dispatch"
        );

        let old_set = vec![crate::catalog::LogicalWorkdirAttachment {
            alias: reservation.alias.clone(),
            working_directory_id: "old".into(),
            capabilities: Caps::READ_ONLY,
        }];
        let managed = |attachments| {
            runtime
                .observe_managed_worker_workdir_attachments_scoped(&scope, &worker, attachments)
                .unwrap()
        };
        use runtime_api::WorkerWorkdirAttachmentsMatch as Match;
        assert_eq!(managed(old_set.clone()).result, Match::Matching);
        store.fail_next_worker_write(crate::fs_store::AtomicWriteFault::BeforeRename);
        let apply = || {
            runtime.apply_reserved_worker_workdir_change_scoped(&scope, &worker, request.clone())
        };
        assert!(apply().is_err());
        assert_eq!(observe().unwrap().result, Outcome::Unconfirmed);
        assert_eq!(managed(old_set.clone()).result, Match::Unconfirmed);
        assert_eq!(managed(vec![]).current_generation, None);
        assert!(
            runtime
                .settle_worker_workdir_change_scoped(&scope, &worker, unapplied(request.clone()))
                .is_err()
        );
        store.fail_next_worker_write(crate::fs_store::AtomicWriteFault::AfterRename);
        assert!(apply().is_err());
        assert!(router.resolve(Some("source")).is_err());
        assert!(
            futures::executor::block_on(old.stat(workdir::StatRequest {
                path: workdir::WorkdirPath::root()
            }))
            .is_err()
        );
        store.fail_next_worker_reconcile_read();
        assert!(observe().is_err());
        let observed = observe().unwrap();
        let Outcome::Receipt { receipt } = observed.result else {
            panic!("exact live apply is unconfirmed")
        };
        assert_eq!(
            observed.current_generation,
            Some(receipt.resulting_generation.clone())
        );
        runtime
            .settle_worker_workdir_change_scoped(&scope, &worker, applied(receipt))
            .unwrap();
        assert_eq!(observe().unwrap().result, Outcome::Absent);
        assert!(
            reserve(reservation).is_err(),
            "delayed pre-apply generation cannot reacquire a route"
        );
        runtime.stop_worker(&worker, None).unwrap();
        runtime.delete_worker_scoped(&scope, &worker).unwrap();
    }

    #[test]
    fn prepared_sources_reach_controller_for_new_aliases_and_reattach_after_empty_set() {
        // Source injection is a real provider handle, never an environment
        // projection. Backend authority/proof is covered by the Server suite;
        // this case owns Runtime admission, Controller routing and provider use.
        use workdir::{WorkdirPath, WorkdirSessionCapabilities as Caps};
        let root = tempfile::tempdir().unwrap();
        for name in ["first", "second"] {
            std::fs::create_dir_all(root.path().join(name).join("nested")).unwrap();
        }
        let router = Arc::new(workdir::WorkdirSessionRouter::new());
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(DisconnectFactory {
                admission_client: None,
                root: root.path().to_owned(),
                router: router.clone(),
            })
            .unwrap(),
        );
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let scope = crate::runtime::RuntimeWorkspaceScope::new("managed-workspace", "test-server");
        let mut create = create_request("source-cycle");
        create.workspace_api = Some(WorkspaceApiRef {
            workspace_id: "managed-workspace".into(),
            base_url: "http://workspace.invalid".into(),
        });
        let detail = runtime.create_worker_scoped(&scope, create).unwrap();
        let mut plan: Vec<runtime_api::LogicalWorkdirAttachment> = vec![];
        let mut retained = vec![];
        for (index, (name, destination)) in [
            ("alpha", Some("first")),
            ("beta", Some("second")),
            ("alpha", None),
            ("beta", None),
            ("alpha", Some("second")),
        ]
        .into_iter()
        .enumerate()
        {
            let alias = WorkdirAttachmentAlias::new(name).unwrap();
            plan.retain(|item| item.alias != alias);
            let source = destination.map(|id| {
                let provider_root = root.path().join(id);
                // This fixture explicitly supplies the provider's actual policy
                // and cwd for each distinct Workdir. Neither is copied from the
                // previous alias's environment.
                let policy = manifest::SharedScope::new(Scope::writable(&provider_root).unwrap());
                let source: workdir::WorkdirSessionHandle =
                    Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                        workdir::Workdir::new(id),
                        provider_root.clone(),
                        provider_root,
                        policy,
                        Caps::READ_ONLY.union(Caps::WRITE_ONLY),
                    ));
                plan.push(runtime_api::LogicalWorkdirAttachment {
                    alias: alias.clone(),
                    working_directory_id: id.into(),
                    capabilities: source.capabilities(),
                });
                (source, WorkdirPath::new("nested").unwrap())
            });
            let generation = runtime
                .observe_worker_workdir_attachments_state(&detail.worker_ref, vec![])
                .unwrap()
                .current_generation
                .unwrap();
            let route_generation = runtime
                .worker_workdir_route_generation_scoped(&scope, &detail.worker_ref, &alias)
                .unwrap();
            let request = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
                request_id: format!("source-cycle-{index}"),
                expected_generation: generation,
                logical_workdir_attachments: plan.clone(),
            };
            runtime
                .reserve_worker_workdir_change_scoped(
                    &scope,
                    &detail.worker_ref,
                    crate::execution::WorkerWorkdirRouteChange {
                        request: request.clone(),
                        alias: alias.clone(),
                        expected_route_generation: route_generation,
                        source,
                    },
                )
                .unwrap();
            let receipt = runtime
                .apply_reserved_worker_workdir_change_scoped(
                    &scope,
                    &detail.worker_ref,
                    request.clone(),
                )
                .unwrap();
            runtime
                .settle_worker_workdir_change_scoped(&scope, &detail.worker_ref, applied(receipt))
                .unwrap();
            if let Some(id) = destination {
                let session = router.resolve(Some(name)).unwrap().session;
                assert_eq!(session.workdir().id().as_str(), id);
                assert_eq!(session.environment().cwd.as_str(), "nested");
                let marker = format!("marker-{index}");
                futures::executor::block_on(session.write(workdir::WriteRequest {
                    path: WorkdirPath::new(&marker).unwrap(),
                    content: name.as_bytes().to_vec(),
                    expected_hash: None,
                }))
                .unwrap();
                assert_eq!(
                    std::fs::read(root.path().join(id).join("nested").join(&marker)).unwrap(),
                    name.as_bytes()
                );
                retained.push((name, session));
            } else {
                assert!(router.resolve(Some(name)).is_err());
                for (_, old) in retained.iter().filter(|(old_alias, _)| *old_alias == name) {
                    assert!(
                        futures::executor::block_on(old.stat(workdir::StatRequest {
                            path: WorkdirPath::root()
                        }))
                        .is_err()
                    );
                }
            }
            if index == 3 {
                assert!(router.is_empty());
            }
        }
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
    }

    #[test]
    fn workdir_disconnect_validates_authority_before_live_effects() {
        let root = tempfile::tempdir().unwrap();
        let router = Arc::new(workdir::WorkdirSessionRouter::new());
        let alias = workdir::WorkdirAttachmentAlias::new("source").unwrap();
        router
            .attach(
                alias.clone(),
                Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                    workdir::Workdir::new("old-share"),
                    root.path().to_owned(),
                    root.path().to_owned(),
                    manifest::SharedScope::new(Scope::writable(root.path()).unwrap()),
                    workdir::WorkdirSessionCapabilities::ALL,
                )),
            )
            .unwrap();
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(DisconnectFactory {
                admission_client: None,
                root: root.path().to_owned(),
                router: router.clone(),
            })
            .unwrap(),
        );
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let detail = runtime
            .create_worker(create_request("no-workspace"))
            .unwrap();
        let observed = runtime
            .observe_worker_workdir_attachments_state(&detail.worker_ref, vec![])
            .unwrap();
        let invalid = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "invalid-removal".into(),
            expected_generation: observed.current_generation.unwrap(),
            logical_workdir_attachments: vec![runtime_api::LogicalWorkdirAttachment {
                alias: alias.clone(),
                working_directory_id: "new-share".into(),
                capabilities: workdir::WorkdirSessionCapabilities::ALL,
            }],
        };
        assert!(matches!(
            runtime.apply_worker_workdir_attachments_operation(&detail.worker_ref, invalid),
            Err(crate::error::RuntimeError::InvalidRequest(_))
        ));
        assert!(
            router.conforms_to(&[(alias, "old-share".into())]),
            "rejected request must not revoke the old connection"
        );
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
    }

    #[test]
    fn workdir_disconnect_checks_live_routes_and_fences_replayed_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let router = Arc::new(workdir::WorkdirSessionRouter::new());
        let alias = workdir::WorkdirAttachmentAlias::new("source").unwrap();
        let session = |id| -> workdir::WorkdirSessionHandle {
            Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                workdir::Workdir::new(id),
                root.path().to_owned(),
                root.path().to_owned(),
                manifest::SharedScope::new(Scope::writable(root.path()).unwrap()),
                workdir::WorkdirSessionCapabilities::ALL,
            ))
        };
        let old_source = session("old-share");
        router.attach(alias.clone(), old_source.clone()).unwrap();
        let backend = Arc::new(
            WorkerRuntimeExecutionBackend::new(DisconnectFactory {
                admission_client: None,
                root: root.path().to_owned(),
                router: router.clone(),
            })
            .unwrap(),
        );
        let runtime =
            EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend).unwrap();
        runtime.store_config_bundle(test_bundle()).unwrap();
        let mut request = create_request("disconnect");
        request.workspace_api = Some(WorkspaceApiRef {
            workspace_id: "disconnect-workspace".into(),
            base_url: "http://workspace.invalid".into(),
        });
        let scope =
            crate::runtime::RuntimeWorkspaceScope::new("disconnect-workspace", "test-server");
        let detail = runtime.create_worker_scoped(&scope, request).unwrap();
        // Saved logical set is already empty, while the live route is stale.
        let observed = runtime
            .observe_worker_workdir_attachments_state(&detail.worker_ref, vec![])
            .unwrap();
        assert_eq!(
            observed.result,
            runtime_api::WorkerWorkdirAttachmentsMatch::Different
        );
        assert!(
            router.session(&alias).is_some(),
            "read-only observation cannot detach"
        );
        futures::executor::block_on(old_source.close()).unwrap();
        let operation = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "terminal-share-cleanup".into(),
            expected_generation: observed.current_generation.unwrap(),
            logical_workdir_attachments: vec![],
        };
        let receipt = runtime
            .apply_worker_workdir_attachments_operation(&detail.worker_ref, operation.clone())
            .unwrap();
        assert!(
            runtime
                .apply_reserved_worker_workdir_change_scoped(
                    &scope,
                    &detail.worker_ref,
                    operation.clone()
                )
                .is_err(),
            "a legacy receipt cannot substitute for actual reserved Controller application"
        );
        assert!(router.is_empty());
        assert_eq!(
            runtime
                .observe_worker_workdir_attachments(&detail.worker_ref, vec![])
                .unwrap(),
            runtime_api::WorkerWorkdirAttachmentsMatch::Matching
        );
        router.attach(alias.clone(), session("new-share")).unwrap();
        let desired = vec![crate::catalog::LogicalWorkdirAttachment {
            alias: alias.clone(),
            working_directory_id: "new-share".into(),
            capabilities: workdir::WorkdirSessionCapabilities::ALL,
        }];
        runtime
            .replace_worker_workdir_attachments(&detail.worker_ref, desired.clone())
            .unwrap();
        assert_eq!(
            runtime
                .apply_worker_workdir_attachments_operation(&detail.worker_ref, operation.clone())
                .unwrap(),
            receipt
        );
        let stale = runtime_api::WorkerWorkdirAttachmentsOperationRequest {
            request_id: "stale-cleanup".into(),
            ..operation
        };
        assert!(matches!(
            runtime.apply_worker_workdir_attachments_operation(&detail.worker_ref, stale),
            Err(crate::error::RuntimeError::WorkdirAttachmentsGenerationStale { .. })
        ));
        assert_eq!(
            router.session(&alias).unwrap().workdir().id().as_str(),
            "new-share"
        );
        assert_eq!(
            runtime
                .observe_worker_workdir_attachments(&detail.worker_ref, desired)
                .unwrap(),
            runtime_api::WorkerWorkdirAttachmentsMatch::Matching
        );
        runtime.stop_worker(&detail.worker_ref, None).unwrap();
    }
}
