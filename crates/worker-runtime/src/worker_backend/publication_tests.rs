// Integration boundary: real Runtime, Controller/router, Git materializer and
// bare Git provider. Only model inference is replaced by the existing MockFactory.
#[cfg(feature = "http-server")]
#[test]
fn publication_fences_live_workdir_and_requires_current_worker_on_each_execution() {
    use crate::catalog::{
        LogicalWorkdirAttachment, RepositoryMaterializationContext, RepositoryPublicationBinding,
        RepositoryPublicationOutcome, RepositoryPublicationRequest,
    };
    let runtime_base = tempfile::tempdir().unwrap();
    let repo = create_clean_repo();
    git(repo.path(), &["branch", "-M", "main"]);
    let remote = tempfile::tempdir().unwrap();
    git(
        remote.path(),
        &["clone", "--bare", repo.path().to_str().unwrap(), "."],
    );
    let store = tempfile::tempdir().unwrap();
    let backend = Arc::new(
        WorkerRuntimeExecutionBackend::new(MockFactory {
            client: MockClient::new(simple_text_events()),
            runtime_base: runtime_base.path().to_path_buf(),
            cwd: repo.path().to_path_buf(),
            store_dir: store.path().join("sessions"),
            worker_metadata_dir: store.path().join("workers"),
            observed_cwds: Arc::new(Mutex::new(Vec::new())),
            observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
        })
        .unwrap()
        .with_working_directory_materializer(RuntimeGitMaterializer::new(runtime_base.path())),
    );
    let runtime =
        EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
            .unwrap();
    runtime.bind_runtime_identity("runtime-test").unwrap();
    runtime.store_config_bundle(test_bundle()).unwrap();
    let alias = workdir::WorkdirAttachmentAlias::new("workdir").unwrap();
    let mut create = create_request("publication");
    create.workspace_api = Some(crate::catalog::WorkspaceApiRef {
        workspace_id: "publication-workspace".into(),
        base_url: "http://127.0.0.1:9".into(),
    });
    create.workdir_attachment_requests = vec![WorkingDirectoryAttachmentRequest {
        alias: alias.clone(),
        working_directory: working_directory_request(remote.path()),
    }];
    let detail = runtime
        .create_worker_scoped(
            &crate::runtime::RuntimeWorkspaceScope::new(
                "publication-workspace",
                "publication-test-issuer",
            ),
            create,
        )
        .unwrap();
    let id = detail.workdir_attachments[0]
        .working_directory
        .summary
        .working_directory_id
        .clone();
    runtime
        .replace_worker_workdir_attachments(
            &detail.worker_ref,
            vec![LogicalWorkdirAttachment {
                alias: alias.clone(),
                working_directory_id: id.clone(),
                capabilities: workdir::WorkdirSessionCapabilities::ALL,
            }],
        )
        .unwrap();
    let checkout = materialized_clone_root(runtime_base.path(), &id);
    let oid = |path: &std::path::Path| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(path)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    let before = oid(&checkout);
    fs::write(checkout.join("README.md"), "approved\n").unwrap();
    git(
        &checkout,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-am",
            "approved",
        ],
    );
    let source = oid(&checkout);
    let request = RepositoryPublicationRequest {
        binding: RepositoryPublicationBinding {
            workspace_id: "publication-workspace".into(),
            merge_request_id: "mr".into(),
            operation_id: "busy-publication".into(),
            repository_id: "repo-main".into(),
            repository_source_fingerprint: "sha256:test".into(),
            target: "refs/heads/main".into(),
            source: source.clone(),
            approval_event_id: "approval".into(),
            owner_operation_id: "owner".into(),
            worker: crate::identity::RuntimeWorkerRef::new(
                "runtime-test",
                detail.worker_ref.worker_id.to_string(),
            ),
            working_directory_id: id,
            connection_id: "connection".into(),
            alias: alias.clone(),
            target_before: before.clone(),
        },
        repository: working_directory_request(remote.path()).repository,
        materialization: RepositoryMaterializationContext {
            workspace_id: "publication-workspace".into(),
            runtime_id: "runtime-test".into(),
            operation_id: "busy-publication".into(),
            config_projection_digest: "current".into(),
            ssh: None,
        },
    };
    let handle = backend
        .workers
        .lock()
        .unwrap()
        .get(&detail.worker_ref)
        .unwrap()
        .handle
        .clone();
    // MockFactory's legacy bootstrap names its root locally. Install the actual
    // materialized attachment route, as the production factory does, so source
    // identity checks exercise the requested Workdir rather than that root.
    let session = backend
        .open_workdir_session(&request.binding.working_directory_id)
        .unwrap();
    let route_handle = handle.clone();
    let route_alias = alias.clone();
    backend
        .run_joined_on_adapter_runtime(async move {
            let generation = route_handle.workdir_route_generation(&route_alias);
            route_handle
                .reserve_workdir_change(
                    "publication-local-source",
                    route_alias,
                    generation,
                    Some((session, workdir::WorkdirPath::root())),
                )
                .await
                .map_err(|e| e.to_string())?;
            route_handle.apply_reserved_workdir_change("publication-local-source")?;
            route_handle.settle_reserved_workdir_change("publication-local-source", true)
        })
        .unwrap();
    let exclusion = backend
        .run_joined_on_adapter_runtime(async move {
            handle
                .reserve_workdir_publication(&alias)
                .await
                .map_err(|e| e.to_string())
        })
        .unwrap();
    let busy = runtime.publish_repository_source(request.clone()).unwrap();
    assert!(
        matches!(
            busy.outcome,
            RepositoryPublicationOutcome::NotPublished { .. }
        ),
        "{busy:?}"
    );
    assert_eq!(oid(remote.path()), before);
    drop(exclusion);
    // The caller explicitly requests execution again after the conflict is gone.
    let published = runtime.publish_repository_source(request.clone()).unwrap();
    assert!(
        matches!(
            published.outcome,
            RepositoryPublicationOutcome::Published { .. }
        ),
        "{published:?}"
    );
    assert_eq!(oid(remote.path()), source);
    runtime.stop_worker(&detail.worker_ref, None).unwrap();
    let stopped = runtime.publish_repository_source(request.clone()).unwrap();
    assert!(matches!(
        stopped.outcome,
        RepositoryPublicationOutcome::NotPublished { .. }
    ));
    assert_eq!(oid(remote.path()), source);
    runtime.delete_worker(&detail.worker_ref).unwrap();
    let deleted = runtime.publish_repository_source(request).unwrap();
    assert!(matches!(
        deleted.outcome,
        RepositoryPublicationOutcome::NotPublished { .. }
    ));
    assert!(!runtime_base.path().join(".publications").exists());
}

#[cfg(feature = "http-server")]
mod managed_publication_routes {
    use super::*;
    use crate::catalog::{
        RepositoryMaterializationContext, RepositoryPublicationBinding,
        RepositoryPublicationOutcome, RepositoryPublicationRequest,
    };
    use workdir::WorkdirSession;

    // Boundary substitution, NOT Backend HTTP integration: MockFactory has no
    // live Workspace attachment inventory/open/operation service. The real
    // WorkspaceAttachedWorkdirSession pins its source through that service and
    // reports both attachment_connection_id and backend_owned_attachment_connection.
    // Substitute only those source observations here; operations still delegate
    // to a real materialized session. Publication, Git and the Controller's
    // reserve/apply/settle and exclusive-route handling are never substituted.
    #[derive(Debug)]
    struct BackendSourceView {
        inner: WorkdirSessionHandle,
        workdir: Workdir,
        connection: Option<&'static str>,
        backend_connection: Option<&'static str>,
    }

    macro_rules! backend_source_view {
        ($($name:ident($arg:ident: $input:ty) -> $output:ty;)*) => {
            #[async_trait]
            impl WorkdirSession for BackendSourceView {
                fn workdir(&self) -> &Workdir { &self.workdir }
                fn capabilities(&self) -> WorkdirSessionCapabilities {
                    self.inner.capabilities()
                }
                fn attachment_connection_id(&self) -> Option<&str> { self.connection }
                fn backend_owned_attachment_connection(&self) -> Option<&str> {
                    assert!(self.connection.is_some(), "publication must not open a deferred source");
                    self.backend_connection
                }
                fn environment(&self) -> workdir::WorkdirSessionEnvironment {
                    self.inner.environment()
                }
                fn command_snapshot(&self) -> Vec<workdir::CommandSnapshot> {
                    self.inner.command_snapshot()
                }
                $(async fn $name(&self, $arg: $input) -> Result<$output, workdir::WorkdirError> {
                    self.inner.$name($arg).await
                })*
                async fn close(&self) -> Result<(), workdir::WorkdirError> {
                    self.inner.close().await
                }
            }
        };
    }
    backend_source_view! {
        authorize_scope_path(request: workdir::WorkdirScopeAuthorizationRequest) -> ();
        scope_rules_overlap(request: workdir::WorkdirScopeOverlapRequest) -> bool;
        checkout_search(request: workdir::CheckoutSearchRequest) -> workdir::CheckoutSearchResult;
        checkout_observe(path: workdir::WorkdirPath) -> workdir::CheckoutObservation;
        checkout_execute(request: workdir::CheckoutRequest) -> workdir::CheckoutResult;
        filesystem_capacity(request: workdir::FilesystemCapacityRequest) -> workdir::FilesystemCapacityResult;
        checked_filesystem_capacity(request: workdir::CheckedFilesystemCapacityRequest) -> workdir::FilesystemCapacityResult;
        stat(request: workdir::StatRequest) -> workdir::StatResult;
        read(request: workdir::ReadRequest) -> workdir::ReadResult;
        read_bytes(request: workdir::ReadBytesRequest) -> workdir::ReadBytesResult;
        write(request: workdir::WriteRequest) -> workdir::WriteResult;
        edit(request: workdir::EditRequest) -> workdir::EditResult;
        list(request: workdir::ListRequest) -> workdir::ListResult;
        glob(request: workdir::GlobRequest) -> workdir::GlobResult;
        grep(request: workdir::GrepRequest) -> workdir::GrepResult;
        start_command(request: workdir::CommandRequest) -> workdir::CommandHandle;
        command_status(handle: workdir::CommandHandle) -> workdir::CommandStatus;
        command_output(request: workdir::CommandOutputRequest) -> workdir::CommandOutput;
        cancel_command(handle: workdir::CommandHandle) -> ();
    }

    #[test]
    fn publication_managed_routes_require_exact_reserved_backend_source() {
        // Exercise a genuinely logical-only execution AND a matching local
        // materialization cache. The latter must not override a connected source.
        for with_local_attachment in [false, true] {
            let runtime_base = tempfile::tempdir().unwrap();
            let repo = create_clean_repo();
            git(repo.path(), &["branch", "-M", "main"]);
            let remote = tempfile::tempdir().unwrap();
            git(
                remote.path(),
                &["clone", "--bare", repo.path().to_str().unwrap(), "."],
            );
            let store = tempfile::tempdir().unwrap();
            let backend = Arc::new(
                WorkerRuntimeExecutionBackend::new(MockFactory {
                    client: MockClient::new(simple_text_events()),
                    runtime_base: runtime_base.path().to_path_buf(),
                    cwd: repo.path().to_path_buf(),
                    store_dir: store.path().join("sessions"),
                    worker_metadata_dir: store.path().join("workers"),
                    observed_cwds: Arc::new(Mutex::new(Vec::new())),
                    observed_workspace_clients: Arc::new(Mutex::new(Vec::new())),
                })
                .unwrap()
                .with_working_directory_materializer(RuntimeGitMaterializer::new(
                    runtime_base.path(),
                )),
            );
            let runtime =
                EmbeddedRuntime::with_execution_backend(RuntimeOptions::default(), backend.clone())
                    .unwrap();
            runtime.bind_runtime_identity("runtime-test").unwrap();
            runtime.store_config_bundle(test_bundle()).unwrap();
            let alias = WorkdirAttachmentAlias::new("managed").unwrap();
            let mut create = create_request("managed-publication");
            create.workspace_api = Some(WorkspaceApiRef {
                workspace_id: "publication-workspace".into(),
                base_url: "http://127.0.0.1:9".into(),
            });
            if with_local_attachment {
                create.workdir_attachment_requests = vec![WorkingDirectoryAttachmentRequest {
                    alias: alias.clone(),
                    working_directory: working_directory_request(remote.path()),
                }];
            }
            let detail = runtime
                .create_worker_scoped(
                    &crate::runtime::RuntimeWorkspaceScope::new(
                        "publication-workspace",
                        "publication-test-issuer",
                    ),
                    create,
                )
                .unwrap();
            let id = if with_local_attachment {
                detail.workdir_attachments[0]
                    .working_directory
                    .summary
                    .working_directory_id
                    .clone()
            } else {
                // Provider materialization exists independently of any local
                // Worker attachment; do not manufacture a local-cache match.
                runtime
                    .create_working_directory(working_directory_request(remote.path()))
                    .unwrap()
                    .summary
                    .working_directory_id
            };
            runtime
                .replace_worker_workdir_attachments(
                    &detail.worker_ref,
                    vec![LogicalWorkdirAttachment {
                        alias: alias.clone(),
                        working_directory_id: id.clone(),
                        capabilities: WorkdirSessionCapabilities::ALL,
                    }],
                )
                .unwrap();
            let handle = {
                let workers = backend.workers.lock().unwrap();
                let execution = workers.get(&detail.worker_ref).unwrap();
                assert_eq!(
                    execution.workdir_attachments.iter().any(|attachment| {
                        attachment.alias == alias
                            && attachment.working_directory.summary.working_directory_id == id
                    }),
                    with_local_attachment,
                );
                if !with_local_attachment {
                    assert!(execution.workdir_attachments.is_empty());
                }
                execution.handle.clone()
            };
            let checkout = materialized_clone_root(runtime_base.path(), &id);
            let oid = |path: &Path| {
                let output = Command::new("git")
                    .arg("-C")
                    .arg(path)
                    .args(["rev-parse", "HEAD"])
                    .output()
                    .unwrap();
                assert!(output.status.success());
                String::from_utf8(output.stdout).unwrap().trim().to_string()
            };
            let before = oid(&checkout);
            fs::write(checkout.join("README.md"), "managed approved\n").unwrap();
            git(
                &checkout,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-am",
                    "managed approved",
                ],
            );
            let source = oid(&checkout);
            assert_ne!(source, before);
            let request = RepositoryPublicationRequest {
                binding: RepositoryPublicationBinding {
                    workspace_id: "publication-workspace".into(),
                    merge_request_id: "mr-managed".into(),
                    operation_id: "managed-publication".into(),
                    repository_id: "repo-main".into(),
                    repository_source_fingerprint: "sha256:test".into(),
                    target: "refs/heads/main".into(),
                    source: source.clone(),
                    approval_event_id: "approval".into(),
                    owner_operation_id: "owner".into(),
                    worker: crate::identity::RuntimeWorkerRef::new(
                        "runtime-test",
                        detail.worker_ref.worker_id.to_string(),
                    ),
                    working_directory_id: id.clone(),
                    connection_id: "current-connection".into(),
                    alias: alias.clone(),
                    target_before: before.clone(),
                },
                repository: working_directory_request(remote.path()).repository,
                materialization: RepositoryMaterializationContext {
                    workspace_id: "publication-workspace".into(),
                    runtime_id: "runtime-test".into(),
                    operation_id: "managed-publication".into(),
                    config_projection_digest: "current".into(),
                    ssh: None,
                },
            };
            let install = |label: &'static str, session: WorkdirSessionHandle| {
                let handle = handle.clone();
                let alias = alias.clone();
                backend
                    .run_joined_on_adapter_runtime(async move {
                        let generation = handle.workdir_route_generation(&alias);
                        handle
                            .reserve_workdir_change(
                                label,
                                alias,
                                generation,
                                Some((session, workdir::WorkdirPath::root())),
                            )
                            .await
                            .map_err(|e| e.to_string())?;
                        handle.apply_reserved_workdir_change(label)?;
                        handle.settle_reserved_workdir_change(label, true)
                    })
                    .unwrap();
            };
            let view = |actual_id: &str, connection, backend_connection| -> WorkdirSessionHandle {
                Arc::new(BackendSourceView {
                    inner: backend.open_workdir_session(&id).unwrap(),
                    workdir: Workdir::new(actual_id),
                    connection,
                    backend_connection,
                })
            };
            let refused = |label, candidate: RepositoryPublicationRequest| {
                // Also check the direct error so an unrelated Runtime preflight
                // failure cannot masquerade as the reserved-source regression.
                let error = backend.publish_repository_source(&candidate).unwrap_err();
                assert_eq!(error.code, "repository_publication_unavailable", "{label}");
                assert_eq!(
                    error.message, "Publication reserved Workdir source mismatch",
                    "{label}"
                );
                let result = runtime.publish_repository_source(candidate).unwrap();
                assert!(
                    matches!(
                        result.outcome,
                        RepositoryPublicationOutcome::NotPublished { .. }
                    ),
                    "{label}, local cache={with_local_attachment}: {result:?}"
                );
                assert_eq!(oid(remote.path()), before, "{label}");
                assert_eq!(oid(&checkout), source, "{label}");
                assert!(
                    !runtime_base.path().join(".publications").exists(),
                    "{label}"
                );
            };

            install(
                "stale-binding",
                view(&id, Some("current-connection"), Some("current-connection")),
            );
            let mut stale = request.clone();
            stale.binding.connection_id = "stale-connection".into();
            refused("stale-binding", stale);
            let mut empty = request.clone();
            empty.binding.connection_id.clear();
            refused("empty-binding", empty);

            install(
                "wrong-route-id",
                view(
                    "another-workdir",
                    Some("current-connection"),
                    Some("current-connection"),
                ),
            );
            refused("wrong-route-id", request.clone());
            install("nonbackend", view(&id, Some("current-connection"), None));
            refused("nonbackend", request.clone());
            install(
                "wrong-backend-marker",
                view(&id, Some("current-connection"), Some("another-connection")),
            );
            refused("wrong-backend-marker", request.clone());
            install(
                "authority-wrapper",
                Arc::new(workdir::ReadOnlyWorkdirSession::new(view(
                    &id,
                    Some("current-connection"),
                    Some("current-connection"),
                ))),
            );
            refused("authority-wrapper", request.clone());
            if !with_local_attachment {
                // Passive identity is absent: publication must neither open the
                // deferred source (the marker panics) nor invent a local match.
                install("unopened", view(&id, None, Some("current-connection")));
                refused("unopened", request.clone());
            }

            install(
                "exact-source",
                view(&id, Some("current-connection"), Some("current-connection")),
            );
            let exclusion = {
                let handle = handle.clone();
                let alias = alias.clone();
                backend
                    .run_joined_on_adapter_runtime(async move {
                        handle
                            .reserve_workdir_publication(&alias)
                            .await
                            .map_err(|e| e.to_string())
                    })
                    .unwrap()
            };
            let busy = runtime.publish_repository_source(request.clone()).unwrap();
            assert!(matches!(
                busy.outcome,
                RepositoryPublicationOutcome::NotPublished { .. }
            ));
            assert_eq!(oid(remote.path()), before);
            drop(exclusion);
            let published = runtime.publish_repository_source(request).unwrap();
            assert!(
                matches!(
                    published.outcome,
                    RepositoryPublicationOutcome::Published { .. }
                ),
                "local cache={with_local_attachment}: {published:?}"
            );
            assert_eq!(oid(remote.path()), source);
            runtime.stop_worker(&detail.worker_ref, None).unwrap();
            runtime.delete_worker(&detail.worker_ref).unwrap();
        }
    }
}
