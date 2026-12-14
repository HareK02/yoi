// Production bootstrap, Controller registration, immutable manifest storage and
// restore. Model and Workspace transport are fixtures; no live external policy
// outcome is claimed. All cases have no Workdir attachment or delegation grant.
use super::*;

fn bootstrap(
    temp: &tempfile::TempDir,
    manifest: WorkerManifest,
    store: BodyPublicationStore,
    client: Option<Arc<FeatureAdmissionClient>>,
) -> crate::WorkerBootstrap<BodyPublicationStore> {
    let context = client.map_or_else(WorkerWorkspaceContext::no_workspace, |client| {
        WorkerWorkspaceContext::with_client(
            Some(WorkspaceId::new("feature-restore-workspace").unwrap()),
            client,
        )
    });
    crate::WorkerBootstrap::new(
        manifest,
        store,
        PromptCatalogSource::builtins_only(),
        context,
        WorkerFilesystemAuthority::None,
        crate::WorkerBootstrapLayout::RuntimeManagedRun {
            run_dir: temp
                .path()
                .join("runtime/runs")
                .join(uuid::Uuid::now_v7().to_string()),
        },
    )
    .with_model_client(NoopClient)
}

fn assert_publication(
    controller: &crate::BootstrappedWorker,
    sub_worker: bool,
    mode: manifest::WorkerMode,
) {
    let names = controller.handle.shared_state.greeting().tools;
    if mode == manifest::WorkerMode::Tools {
        for tool in ["Read", "Write", "Edit", "Glob", "Grep", "Bash"] {
            assert!(
                names.iter().any(|name| name == tool),
                "empty attachment must retain {tool}: {names:?}"
            );
        }
        assert!(names.iter().all(|name| !name.contains("Objective")));
        assert_eq!(
            names
                .iter()
                .filter(|name| name.as_str() == "SubWorkerSpawn")
                .count(),
            usize::from(sub_worker)
        );
    } else {
        assert_eq!(names, ["Inspect", "Invoke", "Tree"]);
    }
}

#[tokio::test]
async fn ordinary_subject_profile_exposes_coordination_without_execution_or_policy_grants() {
    let temp = tempfile::tempdir().unwrap();
    let _sandbox = worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
    let resolved = manifest::ProfileResolver::new()
        .with_workspace_base(temp.path())
        .resolve(
            &manifest::ProfileSelector::source_named(
                manifest::ProfileRegistrySource::Builtin,
                "async-chat",
            ),
            manifest::ProfileResolveOptions::with_worker_name("chat-composition"),
        )
        .unwrap();
    let mut manifest = resolved.manifest;
    assert!(manifest.scope.allow.is_empty());
    assert!(manifest.delegation_scope.allow.is_empty());
    assert!(!manifest.feature.flow.enabled);
    assert!(!manifest.feature.filesystem.enabled);
    assert!(!manifest.feature.bash.enabled);
    // Workdir operation authorization remains Host-owned, independently of publication.
    // This case isolates registration restrictions from independently tested
    // Subject startup Memory/Journal authorization and chat Host requirements.
    manifest.feature.subjektiv.profile.enabled = false;
    // A frozen legacy composition bit cannot republish the retired spawn Tool.
    manifest.feature.orchestration.enabled = true;
    let (_, store) = feature_restore_fixture(&temp);
    let client = Arc::new(FeatureAdmissionClient::default());
    let controller = bootstrap(&temp, manifest, store, Some(client.clone()))
        .prepare()
        .await
        .unwrap()
        .start()
        .await
        .unwrap();
    let names = controller.handle.shared_state.greeting().tools;
    assert!(names.iter().all(|name| !name.contains("Objective")));
    // Read can consume Session attachments without filesystem or command grants.
    assert!(names.iter().any(|name| name == "Read"));
    for forbidden in [
        "Write",
        "Edit",
        "Glob",
        "Grep",
        "Bash",
        "ViewImage",
        "SubWorkerSpawn",
        "WebFetch",
        "WebSearch",
        "JobRun",
        "OpenMergeRequest",
        "SubmitMergeRequestReview",
        "TicketQueue",
        "TicketMarkReady",
        "TicketIntakeReady",
        "SpawnTicketWorker",
        "TicketOrchestratorAssign",
        "TicketAssignmentAnswer",
    ] {
        assert!(
            !names.iter().any(|name| name == forbidden),
            "chat body exposed {forbidden}: {names:?}"
        );
    }
    for required in [
        "WorkerSpawn",
        "WorkerSendInput",
        "WorkerNotify",
        "WorkerCancel",
        "WorkerStop",
        "WorkerRestore",
        "WorkerRemove",
        "WorkerList",
        "ListWorkspaceWorkers",
        "ViewSessionOverview",
        "SearchSessionEntries",
        "ReadSessionEntry",
        "QueryTicket",
        "ShowTicket",
        "TicketCreate",
        "TicketEditItem",
        "TicketEditPost",
        "TicketComment",
        "TicketCaseUpdate",
        "TicketRelationRecord",
        "TicketRelationRemove",
        "TicketDependencyCheck",
        "TicketOrchestratorClear",
        "TicketParentSet",
        "TicketChildrenQuery",
        "TicketTagsSet",
        "WorkspaceTagList",
        "WorkspaceTagCreate",
        "WorkspaceTagRename",
        "WorkspaceTagDelete",
        "TicketRelatedWorkerAdd",
        "TicketRelatedWorkersQuery",
        "TicketAssignmentTrackingQuery",
        "TicketAssignmentTrackingHistory",
        "TicketAssignmentTrackingUpdate",
        "TicketAssignmentsQuery",
        "TicketAssignmentDiagnostics",
        "TicketImplementationResult",
        "TicketImplementationResultQuery",
        "WorkspaceIdentitySearch",
        "NotificationDiagnostics",
        "ShowMergeRequest",
        "WorkdirList",
        "WorkdirCreate",
        "WorkdirDelete",
    ] {
        assert!(
            names.iter().any(|name| name == required),
            "chat body lacks {required}: {names:?}"
        );
    }
    assert!(
        client.requests.lock().unwrap().is_empty(),
        "Profile activation must not issue authority or read protected content"
    );
    stop_body_publication_controller(controller).await;
}

#[tokio::test]
async fn sub_worker_saved_composition_survives_create_and_restore_matrix() {
    for mode in [manifest::WorkerMode::Tools, manifest::WorkerMode::Wip] {
        for workspace in [false, true] {
            for sub_worker in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let _sandbox = worker_allocation::test_util::RuntimeDirSandbox::new(temp.path());
                let (mut manifest, store) = feature_restore_fixture(&temp);
                manifest.worker.mode = mode;
                manifest.feature.ticket.enabled = false;
                manifest.feature.workdir_catalog.enabled = false;
                manifest.feature.sub_worker.enabled = sub_worker;
                let client = Arc::new(FeatureAdmissionClient::default());
                *client.response_status.lock().unwrap() = Some(403);
                let prepared = bootstrap(
                    &temp,
                    manifest.clone(),
                    store.clone(),
                    workspace.then(|| client.clone()),
                )
                .prepare()
                .await
                .unwrap();
                assert!(
                    prepared
                        .worker()
                        .workdir_sessions()
                        .only_session()
                        .is_none()
                );
                assert!(
                    prepared
                        .worker()
                        .manifest()
                        .delegation_scope
                        .allow
                        .is_empty()
                );
                let controller = prepared.start().await.unwrap();
                assert_publication(&controller, sub_worker, mode);
                stop_body_publication_controller(controller).await;
                let mut fallback = manifest.clone();
                fallback.feature.sub_worker.enabled = !sub_worker;
                fallback.worker.mode = if mode == manifest::WorkerMode::Tools {
                    manifest::WorkerMode::Wip
                } else {
                    manifest::WorkerMode::Tools
                };
                let restored = bootstrap(
                    &temp,
                    fallback,
                    store.clone(),
                    workspace.then(|| client.clone()),
                )
                .prepare_restored(&manifest.worker.name)
                .await
                .unwrap();
                assert_eq!(restored.worker().manifest().feature, manifest.feature);
                assert_eq!(restored.worker().manifest().worker.mode, mode);
                let controller = restored.start().await.unwrap();
                assert_publication(&controller, sub_worker, mode);
                stop_body_publication_controller(controller).await;
                assert!(
                    client.requests.lock().unwrap().is_empty(),
                    "composition never requests Feature activation or protected data"
                );
            }
        }
    }
}
