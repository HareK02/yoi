//! Real child stores, ordinary Spawn/WorkerList/control and published parent
//! snapshots. Only model transport is scripted; damaged files are fault inputs,
//! not replacement registries or Sessions.
use super::*;

#[tokio::test]
async fn live_terminal_read_failure_is_unavailable_until_safe_owner_reopen() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let old = {
            let parent = fixture.open();
            let (events, mut received) = tokio::sync::broadcast::channel(512);
            parent
                .registry
                .attach_parent_protocol(events, "retained-parent-session".into());
            parent
                .spawn("live-freeze-read-failure", true)
                .await
                .unwrap();
            idle(&parent).await;
            let old = committed(&parent);
            let record = parent.registry.get_internal("child").unwrap();
            let metadata = fixture
                .namespace()
                .join("children")
                .join(old.child_id.to_string())
                .join("metadata.json");
            let held = metadata.with_extension("fault-held");
            std::fs::rename(&metadata, &held).unwrap();
            std::fs::create_dir(&metadata).unwrap();
            record
                .session
                .fail_compaction_for_test("terminal before retained read failure")
                .await
                .unwrap();
            assert!(matches!(
                record.session.wait_for_turn_outcome().await,
                Some(crate::internal_worker::InternalWorkerTurnOutcome::Failed { .. })
            ));
            let mut terminal = false;
            let mut reason = None;
            loop {
                match received.recv().await.unwrap() {
                    protocol::Event::InternalWorker { worker, event }
                        if worker.session_id == old.session_id =>
                    {
                        match event.as_ref() {
                            protocol::Event::Shutdown => terminal = true,
                            protocol::Event::Error { message, .. }
                                if message.contains("retained history is unavailable") =>
                            {
                                reason = Some(message.clone())
                            }
                            _ => {}
                        }
                    }
                    protocol::Event::InternalWorkerObservationUnavailable { worker }
                        if worker.session_id == old.session_id =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
            assert!(terminal);
            let reconnect = parent.registry.internal_worker_snapshots().pop().unwrap();
            assert!(reconnect.state.is_none());
            assert_eq!(reconnect.status, protocol::WorkerStatus::Stopped);
            assert!(reconnect.in_flight.blocks.is_empty());
            assert_eq!(reconnect.error, reason);
            assert!(reconnect.error.is_some());
            assert_eq!(reconnect.worker.session_id, old.session_id);
            assert!(!record.workdir_tool_scope.is_active());
            assert!(record.session.send("must remain disabled").await.is_err());
            let tools = observation_tools(&parent);
            let list = observation_call(&tools, "WorkerList", json!({}))
                .await
                .unwrap();
            assert_eq!(
                list["sub_worker_restore_diagnostics"][0]["child_id"],
                old.child_id.to_string()
            );
            assert!(
                list["sub_worker_restore_diagnostics"][0]["error"]
                    .as_str()
                    .unwrap()
                    .contains("execution remains disabled")
            );
            let target = json!({"kind":"sub_worker","name":"child","session_id":old.session_id});
            assert!(
                observation_call(
                    &tools,
                    "WorkerSendInput",
                    json!({"target":target,"content":"must not revive"})
                )
                .await
                .is_err()
            );
            assert!(
                parent
                    .spawn("replacement-during-freeze-fault", true)
                    .await
                    .is_err()
            );
            let calls = fixture.calls();
            std::fs::remove_dir(&metadata).unwrap();
            std::fs::rename(&held, &metadata).unwrap();
            parent.tool.restore_children().await.unwrap();
            assert!(
                parent.registry.internal_worker_snapshots()[0]
                    .state
                    .is_none()
            );
            assert_eq!(fixture.calls(), calls);
            drop(tools);
            drop(record);
            parent.shutdown().await;
            old
        };
        for _ in 0..2 {
            let parent = fixture.open();
            parent.tool.restore_children().await.unwrap();
            let record = parent.registry.get_internal("child").unwrap();
            assert_eq!(record.session.session_id_string(), old.session_id);
            assert_eq!(record.session.status(), InternalWorkerSessionStatus::Failed);
            assert!(record.workdir_tool_scope.session_router().is_empty());
            assert!(
                record
                    .session
                    .send("must not replay after repair")
                    .await
                    .is_err()
            );
            assert!(parent.registry.sub_worker_restore_diagnostics().is_empty());
            let now = committed(&parent);
            assert_eq!(now.inputs, old.inputs);
            assert_eq!(now.child_id, old.child_id);
            assert_eq!(fixture.child_directories(), vec![old.child_id.to_string()]);
            drop(record);
            parent.shutdown().await;
        }
    })
    .await
    .expect("live terminal read failure must publish within the finite test timeout");
}

#[derive(Clone, Copy, Debug)]
enum Damage {
    MissingMetadata,
    CorruptMetadata,
    MissingManifest,
    CorruptManifest,
    MissingLog,
    CorruptLog,
}

impl Damage {
    fn path(self, fixture: &PersistenceFixture, old: &CommittedChild) -> PathBuf {
        let root = fixture
            .namespace()
            .join("children")
            .join(old.child_id.to_string());
        match self {
            Self::MissingMetadata | Self::CorruptMetadata => root.join("metadata.json"),
            Self::MissingManifest | Self::CorruptManifest => root.join("session/session.json"),
            Self::MissingLog | Self::CorruptLog => root
                .join("session/segments")
                .join(format!("{}.jsonl", old.segment_id)),
        }
    }

    fn inject(self, path: &Path) {
        assert!(path.is_file());
        match self {
            Self::MissingMetadata | Self::MissingManifest | Self::MissingLog => {
                std::fs::remove_file(path).unwrap()
            }
            _ => std::fs::write(path, b"damaged saved material\n").unwrap(),
        }
    }
}

async fn spawn_healthy(parent: &ParentGeneration) -> (uuid::Uuid, String) {
    parent
        .tool
        .execute(
            &json!({"name":"healthy", "task":"healthy initial input", "profile":"inherit",
            "scope":[{"target_workdir":"checkout", "target":".", "permission":"read"}]})
            .to_string(),
            agen::tool::ToolExecutionContext::direct().with_logical_call_id("healthy-spawn"),
        )
        .await
        .unwrap();
    let record = parent.registry.get_internal("healthy").unwrap();
    assert_eq!(
        record.session.wait_until_idle().await,
        InternalWorkerSessionStatus::Idle
    );
    let id = parent.persistence.get("healthy").unwrap().unwrap().id;
    (id, record.session.session_id_string())
}

async fn assert_public_diagnostic(
    parent: &ParentGeneration,
    old: &CommittedChild,
    metadata: bool,
) -> Value {
    let tools = observation_tools(parent);
    let listed = observation_call(&tools, "WorkerList", json!({}))
        .await
        .unwrap();
    let diagnostics = listed["sub_worker_restore_diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1);
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic["child_id"], old.child_id.to_string());
    assert_eq!(diagnostic["name"], "child");
    let reason = diagnostic["error"].as_str().unwrap();
    assert!(reason.contains(if metadata {
        "metadata"
    } else {
        "Session or history"
    }));
    assert!(reason.contains("execution and history are unavailable"));
    assert!(diagnostic.get("session_id").is_none());
    assert!(diagnostic.get("target").is_none());
    assert!(!diagnostic.to_string().contains(FIRST_INPUT));
    assert!(parent.registry.get_internal("child").is_none());
    assert!(
        parent
            .registry
            .get_internal_observation("child", &old.session_id)
            .is_none()
    );
    assert!(
        !listed["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["target"]["session_id"] == old.session_id)
    );
    // A diagnostic identity cannot be used to read or control an old Session.
    let target = json!({"kind":"sub_worker", "name":"child", "session_id":old.session_id});
    for (name, input) in [
        ("ViewSessionOverview", json!({"target":target})),
        (
            "WorkerSendInput",
            json!({"target":target,"content":"must not execute"}),
        ),
        ("WorkerStop", json!({"target":target})),
    ] {
        assert!(
            observation_call(&tools, name, input).await.is_err(),
            "{name}"
        );
    }
    let subjects = SpawnedSubWorkerObservationProvider::new(parent.registry.clone())
        .list_worker_sessions()
        .await
        .unwrap();
    assert!(
        !subjects
            .iter()
            .any(|subject| subject.display_name == "child")
    );
    let unrelated =
        observation_tools_for_registry(SpawnedWorkerRegistry::new_for_internal_services());
    let hidden = observation_call(&unrelated, "WorkerList", json!({}))
        .await
        .unwrap();
    assert_eq!(hidden["sub_worker_restore_diagnostics"], json!([]));
    diagnostic.clone()
}

async fn assert_shared_parent_snapshot(
    fixture: &PersistenceFixture,
    parent: &ParentGeneration,
    expected: &Value,
) {
    // A real parent Worker and its normal Internal snapshot/published registry
    // path carry the diagnostic. The damaged child is never made into a Session.
    let store = EphemeralSessionStore::default();
    let mut manifest = parent_manifest(&fixture.root, None);
    manifest.worker.name = "diagnostic-parent".into();
    let worker = Worker::<Box<dyn LlmClient>, _>::from_internal_manifest_with_context(
        manifest,
        store.clone(),
        PromptCatalogSource::builtins_only(),
        crate::worker::WorkerWorkspaceContext::local_filesystem(None),
        WorkerFilesystemAuthority::None,
        Some(Box::new(fixture.model.clone())),
    )
    .await
    .unwrap();
    let source = crate::internal_worker::prepare_internal_worker_session(
        worker,
        store,
        InternalWorkerVisibility::ParentClient,
        Some(parent.registry.clone()),
        None,
        None,
    )
    .await
    .unwrap();
    let registry = SpawnedWorkerRegistry::new_for_internal_services();
    let record = crate::spawn::registry::InternalSpawnedWorkerRecord::new(
        "diagnostic-parent".into(),
        Vec::new(),
        Arc::new(workdir::WorkdirScopeLeaseSet::empty()),
        Vec::new(),
        source,
        parent.registry.clone(),
        None,
    );
    registry
        .reserve_internal_name("diagnostic-parent".into())
        .unwrap()
        .commit(record)
        .await
        .unwrap();
    let snapshot = registry.internal_worker_snapshots().pop().unwrap();
    let wire = serde_json::to_value(snapshot).unwrap();
    assert_eq!(wire["sub_worker_restore_diagnostics"], json!([expected]));
    assert!(
        !wire["internal_workers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|child| child["worker"]["session_id"] == expected["child_id"])
    );
    registry.shutdown_internal().await.unwrap();
}

#[tokio::test]
async fn unreadable_known_child_is_reported_without_session_or_authority_and_healthy_sibling_continues()
 {
    tokio::time::timeout(Duration::from_secs(40), async {
        for damage in [
            Damage::MissingMetadata,
            Damage::CorruptMetadata,
            Damage::MissingManifest,
            Damage::CorruptManifest,
            Damage::MissingLog,
            Damage::CorruptLog,
        ] {
            let fixture = PersistenceFixture::new();
            let (old, healthy) = {
                let parent = fixture.open();
                parent.spawn("damaged-spawn", false).await.unwrap();
                idle(&parent).await;
                let old = committed(&parent);
                let healthy = spawn_healthy(&parent).await;
                parent.shutdown().await;
                (old, healthy)
            };
            let path = damage.path(&fixture, &old);
            damage.inject(&path);
            let damaged_bytes = std::fs::read(&path).ok();
            let directories = fixture.child_directories();
            for generation in 0..2 {
                let parent = fixture.open();
                parent.tool.restore_children().await.unwrap();
                let diagnostic = assert_public_diagnostic(
                    &parent,
                    &old,
                    matches!(damage, Damage::MissingMetadata | Damage::CorruptMetadata),
                )
                .await;
                parent.tool.restore_children().await.unwrap();
                assert_eq!(
                    assert_public_diagnostic(
                        &parent,
                        &old,
                        matches!(damage, Damage::MissingMetadata | Damage::CorruptMetadata)
                    )
                    .await,
                    diagnostic
                );
                assert_eq!(parent.persistence.rows().unwrap().len(), 2);
                assert_eq!(
                    parent.persistence.get("child").unwrap().unwrap().id,
                    old.child_id
                );
                assert!(parent.spawn("damaged-spawn", false).await.is_err());
                assert!(parent.spawn("replacement-attempt", false).await.is_err());
                let record = parent.registry.get_internal("healthy").unwrap();
                assert_eq!(record.durable_id, Some(healthy.0));
                assert_eq!(record.session.session_id_string(), healthy.1);
                assert_eq!(record.session.status(), InternalWorkerSessionStatus::Idle);
                let tools = observation_tools(&parent);
                observation_call(
                    &tools,
                    "WorkerSendInput",
                    json!({
                        "target":{"kind":"sub_worker","name":"healthy","session_id":healthy.1},
                        "content":format!("healthy continuation {generation}")
                    }),
                )
                .await
                .unwrap();
                drop(tools);
                assert_eq!(
                    record.session.wait_until_idle().await,
                    InternalWorkerSessionStatus::Idle
                );
                drop(record);
                assert_eq!(
                    fixture.calls(),
                    3 + generation,
                    "only healthy explicit input executes"
                );
                assert_eq!(fixture.child_directories(), directories);
                assert_eq!(std::fs::read(&path).ok(), damaged_bytes, "{damage:?}");
                assert_shared_parent_snapshot(&fixture, &parent, &diagnostic).await;
                assert_eq!(fixture.calls(), 3 + generation);
                parent.shutdown().await;
                assert_eq!(std::fs::read(&path).ok(), damaged_bytes);
            }
        }
    })
    .await
    .expect("unavailable-child recovery is bounded without polling");
}

#[tokio::test]
async fn repaired_saved_child_clears_diagnostic_and_reuses_original_session_without_execution() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let old = {
            let parent = fixture.open();
            parent.spawn("repairable-spawn", false).await.unwrap();
            idle(&parent).await;
            let old = committed(&parent);
            parent.shutdown().await;
            old
        };
        let path = Damage::CorruptMetadata.path(&fixture, &old);
        let original = std::fs::read(&path).unwrap();
        Damage::CorruptMetadata.inject(&path);
        let parent = fixture.open();
        parent.tool.restore_children().await.unwrap();
        assert_public_diagnostic(&parent, &old, true).await;
        // Explicit external repair is a test input, never a restore fallback.
        std::fs::write(&path, original).unwrap();
        parent.tool.restore_children().await.unwrap();
        idle(&parent).await;
        assert_eq!(committed(&parent), old);
        assert!(parent.registry.sub_worker_restore_diagnostics().is_empty());
        let tools = observation_tools(&parent);
        let listed = observation_call(&tools, "WorkerList", json!({}))
            .await
            .unwrap();
        assert_eq!(listed["sub_worker_restore_diagnostics"], json!([]));
        assert_eq!(listed["items"][0]["target"]["session_id"], old.session_id);
        drop(tools);
        assert_eq!(fixture.calls(), 1);
        parent.shutdown().await;
    })
    .await
    .expect("explicit repair must not replay execution");
}

#[tokio::test]
async fn unreadable_stopped_child_diagnostic_cannot_redirect_to_same_name_replacement() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let old = {
            let parent = fixture.open();
            parent.spawn("old-stopped-spawn", false).await.unwrap();
            idle(&parent).await;
            let old = committed(&parent);
            parent.registry.remove_internal("child").await.unwrap();
            parent.shutdown().await;
            old
        };
        let path = Damage::CorruptMetadata.path(&fixture, &old);
        Damage::CorruptMetadata.inject(&path);
        let damaged_bytes = std::fs::read(&path).unwrap();
        let parent = fixture.open();
        parent.tool.restore_children().await.unwrap();
        assert_public_diagnostic(&parent, &old, true).await;
        parent.spawn("new-same-name", false).await.unwrap();
        idle(&parent).await;
        let replacement = committed(&parent);
        assert_ne!(replacement.child_id, old.child_id);
        assert_ne!(replacement.session_id, old.session_id);
        parent.tool.restore_children().await.unwrap();
        let tools = observation_tools(&parent);
        let listed = observation_call(&tools, "WorkerList", json!({}))
            .await
            .unwrap();
        assert_eq!(listed["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            listed["items"][0]["target"]["session_id"],
            replacement.session_id
        );
        assert_eq!(
            listed["sub_worker_restore_diagnostics"][0]["child_id"],
            old.child_id.to_string()
        );
        assert!(
            observation_call(
                &tools,
                "WorkerSendInput",
                json!({
                    "target":{"kind":"sub_worker","name":"child","session_id":old.session_id},
                    "content":"must not redirect",
                })
            )
            .await
            .is_err()
        );
        assert_eq!(fixture.calls(), 2);
        assert_eq!(std::fs::read(&path).unwrap(), damaged_bytes);
        drop(tools);
        parent.shutdown().await;
    })
    .await
    .expect("historical diagnostic is not control authority");
}
