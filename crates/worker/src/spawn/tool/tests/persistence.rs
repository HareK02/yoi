//! Component connection tests for production SubWorkerSpawn/restore, normal Worker
//! actors and real Feature external child stores. Only model transport is scripted.
//! Notification recovery also connects a disk-backed parent Worker's real admission
//! receipts and interceptor history commits, without test-side source deduplication.
//! Dropping and reopening all child/storage owners simulates parent reconstruction
//! in one process; process-restart E2E coverage belongs to a separate suite.
#![cfg(any(target_os = "linux", target_os = "android"))]

use super::*;
mod cleanup_failure;
mod network;
mod notification_diagnostics;
mod notification_recovery;
mod pending_recovery;
mod stopped_subtree;
mod unavailable;
use crate::feature::builtin::sub_worker::persistence::SubWorkerPersistence;
use crate::feature::builtin::worker_observation::SpawnedSubWorkerObservationProvider;
use crate::feature::contracts::{WorkerObservationProvider, WorkerObservationSubjectRef};
use serde_json::{Value, json};
use session_store::external_storage::FeatureExternalStorage;
use session_store::{LogEntry, Store, WorkerMetadataStore};
use workdir::{WorkdirSessionCapabilities, WorkdirSessionRouter};

const FIRST_INPUT: &str = "Persist this first child input without replaying it.";
const CONTINUATION: &str = "Continue the same retained child Session.";
const TEST_TIMEOUT: Duration = Duration::from_secs(20);

// Deliberately independent of any store/registry/tool lifetime. Every newly
// constructed model client shares this audit, so a silent respawn or replay on
// reopen cannot reset the test's call count.
#[derive(Clone, Default)]
struct ModelAudit {
    calls: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Request>>>,
}

#[async_trait]
impl LlmClient for ModelAudit {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.requests.lock().unwrap().push(request);
        let events = vec![
            LlmEvent::text_block_start(0),
            LlmEvent::text_delta(0, format!("durable child answer {call}")),
            LlmEvent::text_block_stop(0, None),
            LlmEvent::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

// Same direct LocalWorkdirSession/model setup as environment*.rs. Its sibling
// EnvironmentFixture is private; reuse the parent module's manifest/profile
// fixtures rather than adding a product-facing persistence harness.
struct PersistenceFixture {
    temp: TempDir,
    root: PathBuf,
    manifest: WorkerManifest,
    profiles: AvailableProfiles,
    sessions: Arc<WorkdirSessionRouter>,
    broker: WorkdirToolBrokerRouter,
    model: ModelAudit,
}

impl PersistenceFixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("profile-root");
        let profiles = write_project_profile_registry(&root, None, &[]);
        let mut manifest = parent_manifest(&root, None);
        manifest.feature.sub_worker.enabled = true;
        let sessions = Arc::new(WorkdirSessionRouter::new());
        let fixture = Self {
            temp,
            root,
            manifest,
            profiles,
            broker: WorkdirToolBrokerRouter::new(sessions.clone()),
            sessions,
            model: ModelAudit::default(),
        };
        fixture.attach("original-checkout", WorkdirSessionCapabilities::ALL);
        fixture
    }

    fn namespace(&self) -> PathBuf {
        // Host-owned aggregate storage is deliberately outside the child Workdir.
        self.temp.path().join("aggregate/external/sub_worker")
    }

    fn attach(&self, id: &str, capabilities: WorkdirSessionCapabilities) {
        let checkout = self.temp.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        self.sessions
            .attach(
                workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                Arc::new(
                    workdir::LocalWorkdirSession::materialized_bound(
                        workdir::Workdir::new(id),
                        checkout.clone(),
                        checkout.clone(),
                        SharedScope::new(Scope::writable(&checkout).unwrap()),
                        capabilities,
                    )
                    .with_command_host(workdir::CommandHost::unconfined())
                    .unwrap(),
                ),
            )
            .unwrap();
    }

    fn open(&self) -> ParentGeneration {
        self.open_with_target(ParentNotificationTarget::Durable(Arc::new(|_| Ok(()))))
    }

    fn open_with_target(&self, target: ParentNotificationTarget) -> ParentGeneration {
        // Opening this again is also an assertion that ALL previous storage
        // owners (including child handles and installed tools) released the lock.
        let persistence = SubWorkerPersistence::root(Arc::new(
            FeatureExternalStorage::open(self.namespace())
                .expect("old namespace writer must be dropped"),
        ))
        .unwrap();
        let registry = SpawnedWorkerRegistry::new_internal(
            "parent".into(),
            SharedScope::new(Scope::from_config(&self.manifest.scope).unwrap()),
        );
        registry.bind_persistence(persistence.clone());
        let (parent_events, _) = tokio::sync::broadcast::channel(256);
        registry.attach_parent_protocol(parent_events, "retained-parent-session".into());
        let tool = SubWorkerSpawnTool::new(
            "parent".into(),
            crate::worker::WorkerWorkspaceContext::local_filesystem(None),
            target,
            self.temp.path().into(),
            self.root.clone(),
            Some(self.broker.clone()),
            registry.clone(),
            self.manifest.clone(),
            PromptCatalogSource::builtins_only(),
            self.profiles.clone(),
        )
        .with_internal_client(Box::new(self.model.clone()));
        ParentGeneration {
            persistence,
            registry,
            tool,
        }
    }

    fn calls(&self) -> usize {
        self.model.calls.load(Ordering::SeqCst)
    }

    fn child_directories(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.namespace().join("children"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

struct ParentGeneration {
    persistence: SubWorkerPersistence,
    registry: Arc<SpawnedWorkerRegistry>,
    tool: SubWorkerSpawnTool,
}

impl ParentGeneration {
    async fn spawn(&self, operation: &str, command: bool) -> Result<ToolOutput, ToolError> {
        self.tool
            .execute(
                &json!({"name":"child", "task":FIRST_INPUT, "profile":"inherit", "command":command,
                "scope":[{"target_workdir":"checkout", "target":".",
                    "permission":if command { "write" } else { "read" }}]})
                .to_string(),
                agen::tool::ToolExecutionContext::direct().with_logical_call_id(operation),
            )
            .await
    }

    async fn shutdown(self) {
        let registry_weak = Arc::downgrade(&self.registry);
        let store_weak = self
            .registry
            .get_internal("child")
            .map(|record| record.session.store_drop_witness());
        self.registry.shutdown_internal().await.unwrap();
        assert!(self.registry.list_internal().is_empty());
        // Unlike remove_internal, parent shutdown must not persist explicit stop.
        // Consuming self drops the tool, registry and final persistence view.
        drop(self);
        assert_eq!(
            registry_weak.strong_count(),
            0,
            "shutdown must release registry owners before returning"
        );
        if let Some(store) = store_weak {
            assert_eq!(
                store.strong_count(),
                0,
                "shutdown must release retained handle owners before returning"
            );
        }
    }
}

#[tokio::test]
async fn spawn_preflight_rejection_leaves_no_durable_name_claim() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for (field, value) in [
            ("profile", json!("missing-spawn-profile")),
            ("instruction", json!("missing_spawn_prompt")),
            ("cwd", json!("../outside")),
            (
                "scope",
                json!([{"target": "../outside", "permission": "write"}]),
            ),
            ("scope", json!([{"target": ".", "permission": "read"}])),
            (
                "review",
                json!({"ticket_id": "T1", "merge_request_id": "MR1"}),
            ),
        ] {
            let fixture = PersistenceFixture::new();
            let parent = fixture.open();
            let before = std::fs::read(fixture.namespace().join("registry.json")).unwrap();
            let mut input = json!({
                "name": "child", "task": FIRST_INPUT,
                "profile": if field == "review" { "builtin:reviewer" } else { "inherit" },
                "command": true,
                "scope": [{"target_workdir": "checkout", "target": ".", "permission": "write"}],
            });
            input[field] = value;
            let error = parent
                .tool
                .execute(
                    &input.to_string(),
                    agen::tool::ToolExecutionContext::direct()
                        .with_logical_call_id("rejected-spawn"),
                )
                .await
                .expect_err("invalid preflight must reject the spawn");
            assert!(!error.to_string().contains("already reserved"));
            assert_eq!(
                std::fs::read(fixture.namespace().join("registry.json")).unwrap(),
                before
            );
            assert!(parent.persistence.rows().unwrap().is_empty());
            assert!(parent.registry.list_internal().is_empty());
            assert!(!fixture.namespace().join("children").exists());
            assert_eq!(fixture.calls(), 0);
            // Prove there is neither a retained disk claim nor a leaked write lease.
            parent.spawn("corrected-spawn", true).await.unwrap();
            idle(&parent).await;
            parent.shutdown().await;
        }
    })
    .await
    .expect("preflight rejection and correction must finish without polling");
}

#[tokio::test]
async fn spawn_scope_conflict_leaves_name_reusable_after_reopen() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let parent = fixture.open();
        parent.tool.execute(
            &json!({"name": "holder", "task": FIRST_INPUT, "profile": "inherit", "command": true,
                "scope": [{"target_workdir": "checkout", "target": ".", "permission": "write"}]}).to_string(),
            agen::tool::ToolExecutionContext::direct().with_logical_call_id("scope-holder"),
        ).await.unwrap();
        let before = std::fs::read(fixture.namespace().join("registry.json")).unwrap();
        let children = fixture.child_directories();
        let error = parent.spawn("conflicting-spawn", true).await.unwrap_err();
        assert!(error.to_string().contains("overlaps an active child scope"), "{error}");
        assert_eq!(std::fs::read(fixture.namespace().join("registry.json")).unwrap(), before);
        assert!(parent.persistence.get("child").unwrap().is_none());
        assert!(parent.registry.get_internal("child").is_none());
        assert_eq!(fixture.child_directories(), children);
        parent.registry.remove_internal("holder").await.unwrap().unwrap();
        parent.shutdown().await;

        let parent = fixture.open();
        parent.tool.restore_children().await.unwrap();
        assert!(parent.persistence.get("child").unwrap().is_none());
        parent.spawn("new-spawn-after-conflict", true).await.unwrap();
        idle(&parent).await;
        let saved = committed(&parent);
        parent.spawn("new-spawn-after-conflict", true).await.unwrap();
        idle(&parent).await;
        assert_eq!(committed(&parent), saved);
        parent.shutdown().await;
    }).await.expect("scope rejection must not retain the rejected name across reopen");
}

#[tokio::test]
async fn failed_creation_releases_name_without_stopping_or_deleting_operation_evidence() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for checkpoint in [
            CreationCheckpoint::OperationRecorded,
            CreationCheckpoint::Materialized,
        ] {
            for reopen in [false, true] {
                let fixture = PersistenceFixture::new();
                let parent = fixture.open();
                *parent.tool.creation_fault.lock().unwrap() = Some(checkpoint);
                assert!(parent.spawn("failed-creation", true).await.is_err());
                let old = parent.persistence.rows().unwrap().pop().unwrap();
                assert!(!old.registered && !old.stop_requested);
                assert!(parent.registry.get_internal("child").is_none());
                assert_eq!(fixture.calls(), 0);
                let parent = if reopen {
                    parent.shutdown().await;
                    fixture.open()
                } else {
                    parent
                };
                parent.spawn("replacement-creation", true).await.unwrap();
                idle(&parent).await;
                let replacement = parent
                    .registry
                    .get_internal("child")
                    .unwrap()
                    .durable_id
                    .unwrap();
                assert_ne!(replacement, old.id);
                assert_eq!(parent.persistence.row(old.id).unwrap(), old);
                assert!(
                    parent.spawn("failed-creation", true).await.is_err(),
                    "old replay cannot address the replacement"
                );
                assert_eq!(fixture.calls(), 1);
                parent.shutdown().await;

                let parent = fixture.open();
                parent.tool.restore_children().await.unwrap();
                assert_eq!(
                    parent.registry.get_internal("child").unwrap().durable_id,
                    Some(replacement)
                );
                assert_eq!(parent.persistence.row(old.id).unwrap(), old);
                assert_eq!(
                    fixture.calls(),
                    1,
                    "observation must not start the old attempt"
                );
                parent.shutdown().await;
            }
        }
    })
    .await
    .expect("failed creation must release its own reservation");
}

#[tokio::test]
async fn cancelled_creation_cleans_scope_and_releases_name_without_a_durable_stop() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for checkpoint in [
            CreationCheckpoint::OperationRecorded,
            CreationCheckpoint::Materialized,
        ] {
            let fixture = PersistenceFixture::new();
            let parent = Arc::new(fixture.open());
            let (reached, ready) = tokio::sync::oneshot::channel();
            let (_resume, paused) = tokio::sync::oneshot::channel();
            *parent.tool.creation_pause.lock().unwrap() = Some(CreationPause {
                checkpoint,
                reached,
                resume: paused,
            });
            let creation = {
                let parent = parent.clone();
                tokio::spawn(async move { parent.spawn("cancelled-creation", true).await })
            };
            ready.await.unwrap();
            let old = parent.persistence.rows().unwrap().pop().unwrap();
            creation.abort();
            assert!(creation.await.unwrap_err().is_cancelled());
            // Parent shutdown is the authoritative drain for cancellation-owned cleanup.
            parent.registry.shutdown_internal().await.unwrap();
            assert!(parent.registry.list_internal().is_empty());
            assert!(!parent.persistence.row(old.id).unwrap().stop_requested);
            parent.registry.reopen_internal();
            parent
                .spawn("replacement-after-cancel", true)
                .await
                .unwrap();
            idle(&parent).await;
            let replacement = parent
                .registry
                .get_internal("child")
                .unwrap()
                .durable_id
                .unwrap();
            assert_ne!(replacement, old.id);
            assert_eq!(fixture.calls(), 1);
            let parent = Arc::try_unwrap(parent).ok().unwrap();
            parent.shutdown().await;
            let parent = fixture.open();
            parent.tool.restore_children().await.unwrap();
            assert_eq!(
                parent.registry.get_internal("child").unwrap().durable_id,
                Some(replacement)
            );
            assert_eq!(fixture.calls(), 1);
            parent.shutdown().await;
        }
    })
    .await
    .expect("cancelled creation cleanup must drain and permit name reuse");
}

#[tokio::test]
async fn initial_delivery_failure_never_stops_a_same_name_replacement() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let parent = Arc::new(fixture.open());
        let (reached, ready) = tokio::sync::oneshot::channel();
        let (resume, paused) = tokio::sync::oneshot::channel();
        *parent.tool.creation_pause.lock().unwrap() = Some(CreationPause {
            checkpoint: CreationCheckpoint::Registered,
            reached,
            resume: paused,
        });
        let first_creation = {
            let parent = parent.clone();
            tokio::spawn(async move { parent.spawn("first-creation", true).await })
        };
        ready.await.unwrap();
        let original_session = parent
            .registry
            .get_internal("child")
            .unwrap()
            .session
            .session_id_string();
        parent
            .registry
            .remove_internal_exact("child", &original_session)
            .await
            .unwrap()
            .unwrap();
        parent.spawn("replacement-creation", true).await.unwrap();
        idle(&parent).await;
        let replacement = committed(&parent);
        assert_ne!(replacement.session_id, original_session);
        resume.send(()).unwrap();
        assert!(first_creation.await.unwrap().is_err());
        assert_eq!(committed(&parent), replacement);
        assert!(
            !parent
                .persistence
                .row(replacement.child_id)
                .unwrap()
                .stop_requested
        );
        assert_eq!(fixture.calls(), 1);
        Arc::try_unwrap(parent).ok().unwrap().shutdown().await;
    })
    .await
    .expect("late cleanup must remain qualified to its original Session");
}

#[tokio::test]
async fn retained_review_spawn_does_not_reissue_or_reconstruct_receipt_bearing_input() {
    let fixture = PersistenceFixture::new();
    let mut parent = fixture.open();
    let client = Arc::new(DriveAllowingParentClient {
        review_registration_response: Some(Ok((200, r#"{"request_event_id":"saved-request"}"#))),
        ..Default::default()
    });
    parent.tool.workspace_context = crate::worker::WorkerWorkspaceContext::with_client(
        Some(WorkspaceId::new("workspace-test").unwrap()),
        client.clone(),
    );
    let input = json!({
        "name": "child", "task": FIRST_INPUT, "profile": "builtin:reviewer", "command": true,
        "scope": [{"target_workdir": "checkout", "target": ".", "permission": "write"}],
        "review": {"ticket_id": "T1", "merge_request_id": "MR1"},
    })
    .to_string();
    let first = parent
        .tool
        .execute(
            &input,
            agen::tool::ToolExecutionContext::direct().with_logical_call_id("review-spawn"),
        )
        .await
        .unwrap();
    assert!(first.content.unwrap().contains("saved-request"));
    let record = parent.registry.get_internal("child").unwrap();
    tokio::time::timeout(TEST_TIMEOUT, record.session.wait_until_idle())
        .await
        .unwrap();
    drop(record);
    let before = committed(&parent);
    let repeated = parent
        .tool
        .execute(
            &input,
            agen::tool::ToolExecutionContext::direct().with_logical_call_id("review-spawn"),
        )
        .await
        .unwrap();
    assert!(repeated.summary.contains("review input not resent"));
    let content: Value = serde_json::from_str(&repeated.content.unwrap()).unwrap();
    assert!(content["review_request"]["request_event_id"].is_null());
    assert_eq!(fixture.calls(), 1);
    assert_eq!(committed(&parent), before);
    assert_eq!(
        client
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.path.ends_with("/review-capabilities"))
            .count(),
        1
    );
    parent.shutdown().await;
}

#[derive(Debug, PartialEq)]
struct CommittedChild {
    child_id: uuid::Uuid,
    session_id: String,
    segment_id: String,
    history: Value,
    inputs: usize,
    answers: usize,
    runs: usize,
}

fn committed(parent: &ParentGeneration) -> CommittedChild {
    let row = parent.persistence.get("child").unwrap().unwrap();
    let record = parent.registry.get_internal("child").unwrap();
    assert_eq!(record.durable_id, Some(row.id));
    let store = parent.persistence.child_store(row.id, false).unwrap();
    let active = store
        .read_by_name("child")
        .unwrap()
        .unwrap()
        .active
        .unwrap();
    let segment = active.segment_id.unwrap();
    let disk = store.read_all(active.session_id, segment).unwrap();
    let live = record.session.entries();
    let disk_history = session_store::collect_state(&disk);
    assert_eq!(
        serde_json::to_value(&disk_history.annotated_history).unwrap(),
        serde_json::to_value(session_store::collect_state(&live).annotated_history).unwrap()
    );
    assert_eq!(
        record.session.session_id_string(),
        active.session_id.to_string()
    );
    assert!(!disk_history.last_run_interrupted);
    CommittedChild {
        child_id: row.id,
        session_id: active.session_id.to_string(),
        segment_id: segment.to_string(),
        history: serde_json::to_value(disk_history.annotated_history).unwrap(),
        inputs: disk
            .iter()
            .filter(|entry| matches!(entry, LogEntry::AnnotatedUserInput { .. }))
            .count(),
        answers: disk
            .iter()
            .filter(|entry| matches!(entry, LogEntry::AnnotatedAssistantItem { .. }))
            .count(),
        runs: disk
            .iter()
            .filter(|entry| matches!(entry, LogEntry::RunCompleted { .. }))
            .count(),
    }
}

async fn idle(parent: &ParentGeneration) {
    let record = parent
        .registry
        .get_internal("child")
        .expect("production spawn/restore must register child");
    assert_eq!(
        record.session.wait_until_idle().await,
        WorkerStatus::Idle,
        "child execution/restore error: {:?}",
        record.session.protocol_snapshot().error
    );
}

#[tokio::test]
async fn spawn_shutdown_reopen_restores_same_session_without_replaying_first_input() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let before = {
            let parent = fixture.open();
            parent.spawn("first-spawn", false).await.unwrap();
            idle(&parent).await;
            let saved = committed(&parent);
            assert_eq!(
                (saved.inputs, saved.answers, saved.runs, fixture.calls()),
                (1, 1, 1, 1)
            );
            assert!(saved.history.to_string().contains(FIRST_INPUT));
            assert!(saved.history.to_string().contains("durable child answer 1"));
            parent.shutdown().await;
            saved
        };
        // No old handle, record, tool, registry or storage survives this boundary.
        let parent = fixture.open();
        let row = parent.persistence.get("child").unwrap().unwrap();
        assert_eq!(row.id, before.child_id);
        assert!(row.registered && !row.stop_requested);
        parent.tool.restore_children().await.unwrap();
        idle(&parent).await;
        assert_eq!(committed(&parent), before);
        assert_eq!(fixture.calls(), 1, "restoration must not invoke the model");
        parent.tool.restore_children().await.unwrap();
        parent.spawn("first-spawn", false).await.unwrap();
        idle(&parent).await;
        assert_eq!(
            committed(&parent),
            before,
            "exact logical call replay must not resubmit input"
        );
        assert_eq!(fixture.calls(), 1);

        {
            let record = parent.registry.get_internal("child").unwrap();
            record.session.send(CONTINUATION).await.unwrap();
        }
        idle(&parent).await;
        let after = committed(&parent);
        assert_eq!(after.child_id, before.child_id);
        assert_eq!(after.session_id, before.session_id);
        assert_eq!(after.segment_id, before.segment_id);
        assert_eq!(
            (after.inputs, after.answers, after.runs, fixture.calls()),
            (2, 2, 2, 2)
        );
        assert!(
            after
                .history
                .as_array()
                .unwrap()
                .starts_with(before.history.as_array().unwrap())
        );
        let requests = fixture.model.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let continuation_request = serde_json::to_string(&requests[1].items).unwrap();
        for expected in [FIRST_INPUT, "durable child answer 1", CONTINUATION] {
            assert!(
                continuation_request.contains(expected),
                "restored model context lost {expected}"
            );
        }
        drop(requests);
        parent.shutdown().await;
    })
    .await
    .expect("spawn/reopen/continuation must finish without polling");
}

async fn creation_checkpoint_reopens_as_same_operation(checkpoint: CreationCheckpoint) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let (identity, input_id, materialized_session) = {
            let parent = fixture.open();
            *parent.tool.creation_fault.lock().unwrap() = Some(checkpoint);
            let error = parent.spawn("checkpoint-spawn", true).await.unwrap_err();
            assert!(error.to_string().contains("injected creation checkpoint"));
            let row = parent.persistence.get("child").unwrap().unwrap();
            assert_eq!(row.registered, checkpoint == CreationCheckpoint::Registered);
            assert_eq!(
                row.creation_started,
                checkpoint != CreationCheckpoint::OperationRecorded
            );
            assert_eq!(
                fixture.calls(),
                0,
                "no initial input admitted at the checkpoint"
            );
            let session = if checkpoint == CreationCheckpoint::OperationRecorded {
                assert!(parent.persistence.child_store(row.id, false).is_err());
                None
            } else {
                let store = parent.persistence.child_store(row.id, false).unwrap();
                Some(
                    store
                        .read_by_name("child")
                        .unwrap()
                        .unwrap()
                        .active
                        .unwrap()
                        .session_id,
                )
            };
            parent.shutdown().await;
            (row.id, row.initial_input_id, session)
        };

        // Reconstruct twice before replay. Merely observing/restoring a child
        // must not admit the saved task, even after registration reconciliation.
        for _ in 0..2 {
            let parent = fixture.open();
            parent.tool.restore_children().await.unwrap();
            parent.tool.restore_children().await.unwrap();
            let row = parent.persistence.get("child").unwrap().unwrap();
            assert_eq!((row.id, row.initial_input_id), (identity, input_id.clone()));
            assert_eq!(fixture.calls(), 0);
            if checkpoint == CreationCheckpoint::Registered {
                let record = parent.registry.get_internal("child").unwrap();
                assert_eq!(
                    record.session.session_id_string(),
                    materialized_session.unwrap().to_string()
                );
                assert_eq!(record.session.status(), WorkerStatus::Idle);
            } else {
                assert!(
                    parent.registry.get_internal("child").is_none(),
                    "unfinished operation must not acquire a control name during restore"
                );
            }
            parent.shutdown().await;
        }
        let parent = fixture.open();
        parent.spawn("checkpoint-spawn", true).await.unwrap();
        idle(&parent).await;
        let saved = committed(&parent);
        assert_eq!(saved.child_id, identity);
        if let Some(session_id) = materialized_session {
            assert_eq!(saved.session_id, session_id.to_string());
        }
        assert_eq!(
            (saved.inputs, saved.answers, saved.runs, fixture.calls()),
            (1, 1, 1, 1)
        );
        assert_eq!(
            parent
                .persistence
                .get("child")
                .unwrap()
                .unwrap()
                .initial_input_id,
            input_id
        );
        parent.spawn("checkpoint-spawn", true).await.unwrap();
        idle(&parent).await;
        assert_eq!(committed(&parent), saved);
        assert_eq!(fixture.calls(), 1);
        assert_eq!(fixture.child_directories(), vec![identity.to_string()]);
        parent.shutdown().await;

        let parent = fixture.open();
        parent.spawn("checkpoint-spawn", true).await.unwrap();
        idle(&parent).await;
        assert_eq!(committed(&parent), saved);
        assert_eq!(
            fixture.calls(),
            1,
            "reopen/replay must reuse the admission receipt"
        );
        assert_eq!(parent.persistence.rows().unwrap().len(), 1);
        parent.shutdown().await;
    })
    .await
    .expect("creation checkpoint reconciliation must finish without polling");
}

async fn fail_allocated_creation_publication(
    fixture: &PersistenceFixture,
    parent: &ParentGeneration,
) -> crate::feature::builtin::sub_worker::persistence::ChildRecord {
    let namespace = fixture.namespace();
    parent.persistence.before_creation_publication(move || {
        // Preserve the real saved reservation, but make its destination reject
        // atomic publication. This is not an early return from the spawn tool.
        let saved: Value =
            serde_json::from_slice(&std::fs::read(namespace.join("registry.json")).unwrap())
                .unwrap();
        let row = &saved["rows"][0];
        assert_eq!(row["registered"], false);
        assert_eq!(row["creation_started"], false);
        let child = namespace.join("children").join(row["id"].as_str().unwrap());
        assert!(child.join("session/segments").is_dir());
        assert!(!child.join("metadata.json").exists());
        assert!(!child.join("session/session.json").exists());
        assert_eq!(
            std::fs::read_dir(child.join("session/segments"))
                .unwrap()
                .count(),
            0
        );
        std::fs::rename(
            namespace.join("registry.json"),
            namespace.join("registry.fault-held"),
        )
        .unwrap();
        std::fs::create_dir(namespace.join("registry.json")).unwrap();
    });
    let result = parent.spawn("allocation-fence-spawn", true).await;
    let registry = fixture.namespace().join("registry.json");
    assert!(
        registry.is_dir(),
        "the real publisher must encounter the fault"
    );
    std::fs::remove_dir(&registry).unwrap();
    std::fs::rename(fixture.namespace().join("registry.fault-held"), registry).unwrap();
    assert!(
        result.is_err(),
        "registry publication must fail after allocation"
    );
    assert_eq!(fixture.calls(), 0);
    assert!(parent.registry.get_internal("child").is_none());
    let row = parent.persistence.get("child").unwrap().unwrap();
    assert!(!row.creation_started && !row.registered);
    row
}

async fn allocated_creation_fence_exact_retry(reopen_before_retry: bool) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let parent = fixture.open();
        let row = fail_allocated_creation_publication(&fixture, &parent).await;
        let parent = if reopen_before_retry {
            parent.shutdown().await;
            let parent = fixture.open();
            parent.tool.restore_children().await.unwrap();
            assert!(parent.registry.get_internal("child").is_none());
            assert_eq!(fixture.calls(), 0);
            parent
        } else {
            // A different input must not clear or publish the pending fence.
            assert!(parent.spawn("allocation-fence-spawn", false).await.is_err());
            assert!(parent.spawn("different-operation", true).await.is_err());
            parent
        };
        parent.spawn("allocation-fence-spawn", true).await.unwrap();
        idle(&parent).await;
        let saved = committed(&parent);
        assert_eq!(saved.child_id, row.id);
        let retained = parent.persistence.get("child").unwrap().unwrap();
        assert_eq!(retained.operation_id, row.operation_id);
        assert_eq!(retained.initial_input_id, row.initial_input_id);
        assert_eq!(retained.config, row.config);
        assert!(retained.registered && retained.creation_started);
        assert_eq!(
            (saved.inputs, saved.answers, saved.runs, fixture.calls()),
            (1, 1, 1, 1)
        );
        parent.spawn("allocation-fence-spawn", true).await.unwrap();
        idle(&parent).await;
        assert_eq!(committed(&parent), saved);
        assert_eq!(fixture.child_directories(), vec![row.id.to_string()]);
        parent.shutdown().await;

        let parent = fixture.open();
        parent.spawn("allocation-fence-spawn", true).await.unwrap();
        idle(&parent).await;
        assert_eq!(committed(&parent), saved);
        assert_eq!(fixture.calls(), 1);
        assert_eq!(parent.persistence.rows().unwrap().len(), 1);
        assert_eq!(
            parent
                .persistence
                .get("child")
                .unwrap()
                .unwrap()
                .initial_input_id,
            row.initial_input_id
        );
        parent.shutdown().await;

        // Even an exact empty allocator scaffold is not reusable once the
        // creation fence permits Worker/Session publication. Preserve damage.
        let child = fixture
            .namespace()
            .join("children")
            .join(row.id.to_string());
        std::fs::remove_file(child.join("metadata.json")).unwrap();
        std::fs::remove_dir_all(child.join("session")).unwrap();
        std::fs::create_dir_all(child.join("session/segments")).unwrap();
        let parent = fixture.open();
        parent.tool.restore_children().await.unwrap();
        assert!(parent.spawn("allocation-fence-spawn", true).await.is_err());
        assert!(parent.registry.get_internal("child").is_none());
        assert!(!child.join("metadata.json").exists());
        assert!(!child.join("session/session.json").exists());
        assert_eq!(fixture.calls(), 1);
        assert_eq!(parent.persistence.rows().unwrap().len(), 1);
        assert_eq!(fixture.child_directories(), vec![row.id.to_string()]);
        parent.shutdown().await;
    })
    .await
    .expect("allocation/fence publication retry must converge without polling");
}

#[tokio::test]
async fn allocated_creation_fence_failure_exact_retry_in_generation_keeps_identity_and_input_once()
{
    allocated_creation_fence_exact_retry(false).await;
}

#[tokio::test]
async fn allocated_creation_fence_failure_exact_retry_after_reopen_keeps_identity_and_input_once() {
    allocated_creation_fence_exact_retry(true).await;
}

#[tokio::test]
async fn reservation_only_exact_replay_creates_original_child_and_input_once() {
    creation_checkpoint_reopens_as_same_operation(CreationCheckpoint::OperationRecorded).await;
}

#[tokio::test]
async fn materialized_unregistered_exact_replay_adopts_original_session_and_input_once() {
    creation_checkpoint_reopens_as_same_operation(CreationCheckpoint::Materialized).await;
}

#[tokio::test]
async fn registered_before_admission_exact_replay_uses_original_session_and_input_once() {
    creation_checkpoint_reopens_as_same_operation(CreationCheckpoint::Registered).await;
}

#[tokio::test]
async fn unregistered_materialized_child_missing_or_corrupt_is_never_recreated() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for missing in [false, true] {
            let fixture = PersistenceFixture::new();
            let row = {
                let parent = fixture.open();
                *parent.tool.creation_fault.lock().unwrap() =
                    Some(CreationCheckpoint::Materialized);
                assert!(parent.spawn("damaged-checkpoint", false).await.is_err());
                let row = parent.persistence.get("child").unwrap().unwrap();
                assert!(row.creation_started && !row.registered);
                parent.shutdown().await;
                row
            };
            let child_root = fixture
                .namespace()
                .join("children")
                .join(row.id.to_string());
            if missing {
                std::fs::remove_dir_all(&child_root).unwrap();
            } else {
                std::fs::write(child_root.join("session/session.json"), b"corrupt Session")
                    .unwrap();
            }
            for _ in 0..2 {
                let parent = fixture.open();
                parent.tool.restore_children().await.unwrap();
                assert!(parent.spawn("damaged-checkpoint", false).await.is_err());
                assert!(parent.registry.get_internal("child").is_none());
                let retained = parent.persistence.get("child").unwrap().unwrap();
                assert_eq!(retained.id, row.id);
                assert_eq!(retained.initial_input_id, row.initial_input_id);
                assert!(!retained.registered && !retained.stop_requested);
                assert_eq!(parent.persistence.rows().unwrap().len(), 1);
                assert_eq!(fixture.calls(), 0);
                if missing {
                    assert!(!child_root.exists());
                } else {
                    assert_eq!(
                        std::fs::read(child_root.join("session/session.json")).unwrap(),
                        b"corrupt Session"
                    );
                }
                parent.shutdown().await;
            }
        }
    })
    .await
    .expect("damaged checkpoint must remain diagnostic without replacement");
}

#[tokio::test]
async fn unregistered_checkpoint_revalidates_attachment_and_command_before_admission() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for changed_attachment in [false, true] {
            let fixture = PersistenceFixture::new();
            let (identity, session) = {
                let parent = fixture.open();
                *parent.tool.creation_fault.lock().unwrap() =
                    Some(CreationCheckpoint::Materialized);
                assert!(parent.spawn("reauthorized-checkpoint", true).await.is_err());
                let row = parent.persistence.get("child").unwrap().unwrap();
                let store = parent.persistence.child_store(row.id, false).unwrap();
                let session = store
                    .read_by_name("child")
                    .unwrap()
                    .unwrap()
                    .active
                    .unwrap()
                    .session_id;
                drop(store);
                parent.shutdown().await;
                (row.id, session)
            };
            let alias = workdir::WorkdirAttachmentAlias::new("checkout").unwrap();
            fixture.sessions.detach(&alias).await.unwrap();
            fixture.attach(
                if changed_attachment {
                    "replacement-checkout"
                } else {
                    "original-checkout"
                },
                if changed_attachment {
                    WorkdirSessionCapabilities::ALL
                } else {
                    WorkdirSessionCapabilities::READ_WRITE
                },
            );
            let parent = fixture.open();
            parent.tool.restore_children().await.unwrap();
            let row = parent.persistence.get("child").unwrap().unwrap();
            assert!(!row.registered && row.creation_started);
            assert!(
                row.last_error.is_none(),
                "observation does not automatically attempt unfinished creation"
            );
            assert!(parent.spawn("reauthorized-checkpoint", true).await.is_err());
            assert!(parent.registry.get_internal("child").is_none());
            assert_eq!(fixture.calls(), 0);

            // A failed restore is not a stopped actor occupying the active name.
            // Rechecking current authority can recover in this same generation.
            fixture.sessions.detach(&alias).await.unwrap();
            fixture.attach("original-checkout", WorkdirSessionCapabilities::ALL);
            parent.spawn("reauthorized-checkpoint", true).await.unwrap();
            idle(&parent).await;
            let saved = committed(&parent);
            assert_eq!(saved.child_id, identity);
            assert_eq!(saved.session_id, session.to_string());
            assert_eq!(
                (saved.inputs, saved.answers, saved.runs, fixture.calls()),
                (1, 1, 1, 1)
            );
            assert!(
                parent
                    .persistence
                    .get("child")
                    .unwrap()
                    .unwrap()
                    .last_error
                    .is_none()
            );
            assert_eq!(fixture.child_directories(), vec![identity.to_string()]);
            parent.shutdown().await;
        }
    })
    .await
    .expect("checkpoint recovery must revalidate present authority");
}

type ObservationTools = std::collections::BTreeMap<String, Arc<dyn agen::tool::Tool>>;

fn observation_tools(parent: &ParentGeneration) -> ObservationTools {
    observation_tools_for_registry(parent.registry.clone())
}

fn observation_tools_for_registry(registry: Arc<SpawnedWorkerRegistry>) -> ObservationTools {
    use crate::feature::FeatureRegistryBuilder;
    use crate::feature::builtin::manage_worker::sub_worker_control_feature;
    use crate::feature::builtin::worker_observation::WorkerObservationFeature;
    use crate::hook::HookRegistryBuilder;

    // Actual Tool installation, direct-child authorization and capture provider.
    // The unused Workspace transport is outside this parent-local connection.
    let mut definitions = Vec::new();
    let report = FeatureRegistryBuilder::new()
        .with_module(sub_worker_control_feature(
            Arc::new(DriveAllowingParentClient::default()),
            registry.clone(),
        ))
        .with_module(WorkerObservationFeature::new(Arc::new(
            SpawnedSubWorkerObservationProvider::new(registry),
        )))
        .install_into_pending(&mut definitions, &mut HookRegistryBuilder::default());
    assert!(!report.has_errors());
    definitions
        .into_iter()
        .map(|definition| {
            let (meta, tool) = definition();
            (meta.name, tool)
        })
        .collect()
}

async fn observation_call(
    tools: &ObservationTools,
    name: &str,
    input: Value,
) -> Result<Value, ToolError> {
    let output = tools[name]
        .execute(
            &input.to_string(),
            agen::tool::ToolExecutionContext::direct()
                .with_logical_call_id(uuid::Uuid::now_v7().to_string()),
        )
        .await?;
    Ok(serde_json::from_str(output.content.as_deref().unwrap()).unwrap())
}

async fn assert_stopped_history(parent: &ParentGeneration, old: &CommittedChild) -> String {
    let tools = observation_tools(parent);
    let list = observation_call(&tools, "WorkerList", json!({}))
        .await
        .unwrap();
    let item = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["target"]["session_id"] == old.session_id)
        .expect("ordinary list must retain stopped identity");
    assert_eq!(item["state"], "stopped");
    assert_eq!(item["permissions"], json!(["observe"]));
    let target = item["target"].clone();
    let search = observation_call(
        &tools,
        "SearchSessionEntries",
        json!({
            "target":target, "query":"durable child answer 1"
        }),
    )
    .await
    .unwrap();
    let entry_ref = search["entries"][0]["entry_ref"].as_str().unwrap();
    let read = observation_call(
        &tools,
        "ReadSessionEntry",
        json!({
            "target":target, "entry_ref":entry_ref
        }),
    )
    .await
    .unwrap();
    assert!(
        read["entries"][0]["text"]
            .as_str()
            .unwrap()
            .contains("durable child answer 1")
    );
    assert!(!read.to_string().contains("durable child answer 2"));
    let overview = observation_call(&tools, "ViewSessionOverview", json!({"target":target}))
        .await
        .unwrap();
    assert!(!overview["entries"].as_array().unwrap().is_empty());
    for (name, input) in [
        (
            "WorkerSendInput",
            json!({"target":target, "content":"must not redirect"}),
        ),
        ("WorkerStop", json!({"target":target})),
    ] {
        assert!(observation_call(&tools, name, input).await.is_err());
    }
    // A Session known under this parent still cannot be selected with another
    // child's name, and an unknown Session is not redirected to the active name.
    for invalid in [
        json!({"kind":"sub_worker", "name":"another-child", "session_id":old.session_id}),
        json!({"kind":"sub_worker", "name":"child", "session_id":"unknown-session"}),
    ] {
        for (name, input) in [
            ("ViewSessionOverview", json!({"target":invalid})),
            ("SearchSessionEntries", json!({"target":invalid})),
            (
                "ReadSessionEntry",
                json!({"target":invalid, "entry_ref":entry_ref}),
            ),
        ] {
            assert!(observation_call(&tools, name, input).await.is_err());
        }
    }
    let other_parent =
        observation_tools_for_registry(SpawnedWorkerRegistry::new_for_internal_services());
    let hidden = observation_call(&other_parent, "WorkerList", json!({}))
        .await
        .unwrap();
    assert!(hidden["items"].as_array().unwrap().is_empty());
    for (name, input) in [
        ("ViewSessionOverview", json!({"target":target})),
        ("SearchSessionEntries", json!({"target":target})),
        (
            "ReadSessionEntry",
            json!({"target":target, "entry_ref":entry_ref}),
        ),
    ] {
        assert!(observation_call(&other_parent, name, input).await.is_err());
    }
    let observer = SpawnedSubWorkerObservationProvider::new(parent.registry.clone());
    let subjects = observer.list_worker_sessions().await.unwrap();
    assert!(subjects.iter().any(|subject| {
        subject.status == "stopped"
            && subject.subject
                == (WorkerObservationSubjectRef::SubWorker {
                    name: "child".into(),
                    session_id: old.session_id.clone(),
                })
    }));
    let capture = observer
        .capture_worker_session(&WorkerObservationSubjectRef::SubWorker {
            name: "child".into(),
            session_id: old.session_id.clone(),
        })
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&capture.session)
            .unwrap()
            .contains(FIRST_INPUT)
    );
    let snapshots = parent.registry.internal_worker_snapshots();
    let snapshot = snapshots
        .iter()
        .find(|snapshot| snapshot.worker.session_id == old.session_id)
        .expect("parent reconnect projection must include stopped history");
    assert_eq!(snapshot.status, protocol::WorkerStatus::Stopped);
    assert!(
        serde_json::to_string(&snapshot.session)
            .unwrap()
            .contains("durable child answer 1")
    );
    let record = parent
        .registry
        .get_internal_observation("child", &old.session_id)
        .unwrap();
    assert_eq!(record.durable_id, Some(old.child_id));
    assert!(record.workdir_tool_scope.session_router().is_empty());
    assert!(record.session.send("no actor").await.is_err());
    entry_ref.to_owned()
}

#[tokio::test]
async fn explicit_stop_does_not_resume_and_reused_name_has_a_new_durable_identity() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let (old, old_entry_ref) = {
            let parent = fixture.open();
            parent.spawn("old-spawn", false).await.unwrap();
            idle(&parent).await;
            let saved = committed(&parent);
            let tools = observation_tools(&parent);
            let listed = observation_call(&tools, "WorkerList", json!({}))
                .await
                .unwrap();
            let target = listed["items"][0]["target"].clone();
            assert_eq!(target["session_id"], saved.session_id);
            observation_call(&tools, "WorkerStop", json!({"target":target}))
                .await
                .unwrap();
            drop(tools);
            let entry_ref = assert_stopped_history(&parent, &saved).await;
            assert!(parent.persistence.get("child").unwrap().is_none());
            let rows = parent.persistence.rows().unwrap();
            assert_eq!(rows.len(), 1);
            assert!(rows[0].stop_requested);
            parent.shutdown().await;
            (saved, entry_ref)
        };
        let parent = fixture.open();
        parent.tool.restore_children().await.unwrap();
        assert!(parent.registry.get_internal("child").is_none());
        assert_eq!(assert_stopped_history(&parent, &old).await, old_entry_ref);
        parent.tool.restore_children().await.unwrap();
        assert_eq!(parent.registry.list_observable_internal().len(), 1);
        let stopped = parent.spawn("old-spawn", false).await.unwrap();
        assert!(stopped.summary.contains("explicitly stopped"));
        assert!(parent.registry.get_internal("child").is_none());
        assert_eq!(fixture.calls(), 1);
        parent.spawn("new-spawn", false).await.unwrap();
        idle(&parent).await;
        let new = committed(&parent);
        assert_ne!(new.child_id, old.child_id);
        assert_ne!(new.session_id, old.session_id);
        assert_eq!(
            (new.inputs, new.answers, new.runs, fixture.calls()),
            (1, 1, 1, 2)
        );
        let rows = parent.persistence.rows().unwrap();
        assert_eq!(rows.len(), 2);
        let old_row = rows.iter().find(|row| row.id == old.child_id).unwrap();
        let new_row = rows.iter().find(|row| row.id == new.child_id).unwrap();
        assert!(old_row.stop_requested && !new_row.stop_requested);
        assert_ne!(old_row.initial_input_id, new_row.initial_input_id);
        {
            let old_store = parent.persistence.child_store(old.child_id, false).unwrap();
            let old_active = old_store
                .read_by_name("child")
                .unwrap()
                .unwrap()
                .active
                .unwrap();
            assert_eq!(old_active.session_id.to_string(), old.session_id);
            let old_entries = old_store
                .read_all(old_active.session_id, old_active.segment_id.unwrap())
                .unwrap();
            assert_eq!(
                serde_json::to_value(session_store::collect_state(&old_entries).annotated_history)
                    .unwrap(),
                old.history
            );
        }
        parent.spawn("old-spawn", false).await.unwrap();
        assert_eq!(
            committed(&parent),
            new,
            "old replay must not redirect to the reused name"
        );
        assert_eq!(fixture.calls(), 2);
        assert_eq!(assert_stopped_history(&parent, &old).await, old_entry_ref);
        assert_eq!(
            committed(&parent),
            new,
            "old controls cannot affect the new child"
        );
        parent.shutdown().await;

        // Reopen with both identities present: restore must not skip the old
        // stopped row merely because the reused name now has a live owner.
        let parent = fixture.open();
        parent.tool.restore_children().await.unwrap();
        idle(&parent).await;
        assert_eq!(assert_stopped_history(&parent, &old).await, old_entry_ref);
        assert_eq!(committed(&parent), new);
        let tools = observation_tools(&parent);
        let list = observation_call(&tools, "WorkerList", json!({}))
            .await
            .unwrap();
        assert_eq!(list["items"].as_array().unwrap().len(), 2);
        let target = list["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["target"]["session_id"] == new.session_id)
            .unwrap()["target"]
            .clone();
        assert!(
            observation_call(
                &tools,
                "ReadSessionEntry",
                json!({
                    "target":target, "entry_ref":old_entry_ref
                })
            )
            .await
            .is_err(),
            "old entry identity must not select the replacement Session"
        );
        observation_call(&tools, "WorkerStop", json!({"target":target}))
            .await
            .unwrap();
        drop(tools);
        assert_eq!(assert_stopped_history(&parent, &old).await, old_entry_ref);
        assert!(parent.registry.get_internal("child").is_none());
        assert_eq!(parent.registry.list_observable_internal().len(), 2);
        assert_eq!(fixture.calls(), 2, "neither stopped history is auto-run");
        parent.shutdown().await;
        let parent = fixture.open();
        parent.tool.restore_children().await.unwrap();
        assert_eq!(assert_stopped_history(&parent, &old).await, old_entry_ref);
        assert_eq!(parent.registry.list_observable_internal().len(), 2);
        assert!(parent.registry.get_internal("child").is_none());
        assert_eq!(fixture.calls(), 2);
        parent.shutdown().await;
    })
    .await
    .expect("explicit stop/name reuse must finish without polling");
}

#[tokio::test]
async fn corrupt_known_child_is_diagnosed_without_creating_a_replacement() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let old = {
            let parent = fixture.open();
            parent.spawn("known-spawn", false).await.unwrap();
            idle(&parent).await;
            let saved = committed(&parent);
            parent.shutdown().await;
            saved
        };
        let metadata = fixture
            .namespace()
            .join("children")
            .join(old.child_id.to_string())
            .join("metadata.json");
        let corrupt = b"deliberately corrupt known child metadata";
        std::fs::write(&metadata, corrupt).unwrap();
        let directories = fixture.child_directories();
        let parent = fixture.open();
        parent.tool.restore_children().await.unwrap();
        let row = parent.persistence.get("child").unwrap().unwrap();
        assert_eq!(row.id, old.child_id);
        assert!(row.registered && !row.stop_requested && row.last_error.is_some());
        assert!(
            parent.registry.get_internal("child").is_none(),
            "unreadable metadata cannot produce a fresh actor"
        );
        assert!(parent.spawn("known-spawn", false).await.is_err());
        assert!(parent.spawn("replacement-attempt", false).await.is_err());
        assert_eq!(parent.persistence.rows().unwrap().len(), 1);
        assert_eq!(fixture.child_directories(), directories);
        assert_eq!(std::fs::read(metadata).unwrap(), corrupt);
        assert_eq!(fixture.calls(), 1);
        parent.shutdown().await;
    })
    .await
    .expect("corrupt-child restoration must fail closed without polling");
}

#[tokio::test]
async fn revoked_command_or_changed_attachment_restores_failed_observation_not_execution() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for changed_attachment in [false, true] {
            let fixture = PersistenceFixture::new();
            let old = {
                let parent = fixture.open();
                parent.spawn("authorized-spawn", true).await.unwrap();
                idle(&parent).await;
                let saved = committed(&parent);
                parent.shutdown().await;
                saved
            };
            // Retain the same parent router and broker, but replace its live
            // attachment. A same-ID capability reduction exercises command
            // revocation independently of the changed-ID branch.
            fixture
                .sessions
                .detach(&workdir::WorkdirAttachmentAlias::new("checkout").unwrap())
                .await
                .unwrap();
            fixture.attach(
                if changed_attachment {
                    "replacement-checkout"
                } else {
                    "original-checkout"
                },
                if changed_attachment {
                    WorkdirSessionCapabilities::ALL
                } else {
                    WorkdirSessionCapabilities::READ_WRITE
                },
            );
            let parent = fixture.open();
            parent.tool.restore_children().await.unwrap();
            let row = parent.persistence.get("child").unwrap().unwrap();
            assert_eq!(row.id, old.child_id);
            assert!(row.registered && !row.stop_requested);
            let diagnostic = row
                .last_error
                .as_deref()
                .expect("authority mismatch must be retained");
            assert!(
                diagnostic.contains(if changed_attachment {
                    "attachment identity"
                } else {
                    "Command"
                }),
                "{diagnostic}"
            );
            {
                let retained = parent
                    .registry
                    .get_internal("child")
                    .expect("valid old history remains observable");
                assert_eq!(retained.session.status(), WorkerStatus::Stopped);
                assert_eq!(retained.session.session_id_string(), old.session_id);
                assert!(retained.workdir_tool_scope.session_router().is_empty());
                assert!(retained.session.send("must not run").await.is_err());
            }
            let observer = SpawnedSubWorkerObservationProvider::new(parent.registry.clone());
            let subjects = observer.list_worker_sessions().await.unwrap();
            assert_eq!(subjects.len(), 1);
            assert_eq!(subjects[0].status, "stopped");
            let capture = observer
                .capture_worker_session(&WorkerObservationSubjectRef::SubWorker {
                    name: "child".into(),
                    session_id: old.session_id.clone(),
                })
                .await
                .expect("failed retained child must still expose its committed history");
            let observed = serde_json::to_string(&capture.session).unwrap();
            assert!(observed.contains(FIRST_INPUT));
            assert!(observed.contains("durable child answer 1"));
            drop(observer);
            assert_eq!(committed(&parent), old);
            parent.tool.restore_children().await.unwrap();
            assert_eq!(fixture.calls(), 1);
            assert_eq!(fixture.child_directories(), vec![old.child_id.to_string()]);
            parent.shutdown().await;
        }
    })
    .await
    .expect("authority-loss restoration must terminate without polling");
}

// A disk audit of EVERY delivery attempt, not a receipt implementation. In
// particular recording_target(false) accepts duplicate sources unconditionally;
// only the production cursor can prevent another accepted append in that test.
#[derive(Clone)]
struct DeliveryAudit {
    path: PathBuf,
    changed: Arc<tokio::sync::Notify>,
}

impl DeliveryAudit {
    fn new(fixture: &PersistenceFixture) -> Self {
        let path = fixture.temp.path().join("lifecycle-deliveries.jsonl");
        std::fs::write(&path, b"").unwrap();
        Self {
            path,
            changed: Arc::default(),
        }
    }

    fn record(
        &self,
        source: &str,
        message: &str,
        new_receipt: Option<bool>,
        reply_lost: bool,
    ) -> std::io::Result<()> {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new().append(true).open(&self.path)?;
        writeln!(
            file,
            "{}",
            json!({"source_id":source, "message":message,
            "new_receipt":new_receipt, "returned_error":reply_lost})
        )?;
        file.sync_all()?;
        self.changed.notify_one();
        Ok(())
    }

    fn attempts(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn recording_target(&self, reject: bool) -> ParentNotificationTarget {
        let audit = self.clone();
        ParentNotificationTarget::Durable(Arc::new(move |method| {
            let Method::NotifyTracked {
                notification_request_id,
                message,
                ..
            } = method
            else {
                return Err(std::io::Error::other("expected tracked lifecycle source"));
            };
            audit.record(&notification_request_id, &message, None, reject)?;
            if reject {
                Err(std::io::Error::other(
                    "transient notification target unavailable",
                ))
            } else {
                Ok(())
            }
        }))
    }
}

fn lifecycle_sources(
    persistence: &SubWorkerPersistence,
    id: uuid::Uuid,
) -> Vec<crate::internal_worker::InternalWorkerLifecycleEvent> {
    let metadata = persistence.read_child_metadata(id).unwrap();
    let active = metadata.active.unwrap();
    let store = persistence.child_store(id, false).unwrap();
    store
        .read_all(active.session_id, active.segment_id.unwrap())
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry {
            LogEntry::Extension {
                domain, payload, ..
            } if domain == "internal_worker_lifecycle" => {
                Some(serde_json::from_value(payload).unwrap())
            }
            _ => None,
        })
        .collect()
}

fn notification_cursor(persistence: &SubWorkerPersistence, id: uuid::Uuid) -> Option<String> {
    persistence
        .rows()
        .unwrap()
        .into_iter()
        .find(|row| row.id == id)
        .unwrap()
        .last_notified_source
}

#[tokio::test]
async fn failed_completion_delivery_recovers_for_stopped_child_and_cursor_survives_reopen() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        use crate::internal_worker::InternalWorkerLifecycleFact;
        let fixture = PersistenceFixture::new();
        let audit = DeliveryAudit::new(&fixture);
        let (saved, sources) = {
            let parent = fixture.open_with_target(audit.recording_target(true));
            parent.spawn("failed-delivery-spawn", false).await.unwrap();
            // Idle can precede lifecycle source publication. This permit is
            // emitted by the actual delivery callback AFTER its disk audit.
            audit.changed.notified().await;
            idle(&parent).await;
            let saved = committed(&parent);
            let first = lifecycle_sources(&parent.persistence, saved.child_id);
            assert_eq!(first.len(), 1);
            assert_eq!(first[0].fact, InternalWorkerLifecycleFact::RunFinished);
            assert!(first[0].source_recorded);
            assert_eq!(first[0].session_id, saved.session_id);
            let initial_input_id = parent
                .persistence
                .get("child")
                .unwrap()
                .unwrap()
                .initial_input_id;
            assert_eq!(
                first[0].input_id.as_deref(),
                Some(initial_input_id.as_str())
            );
            assert!(first[0].terminal_entry_id.is_some());
            assert_eq!(
                notification_cursor(&parent.persistence, saved.child_id),
                None
            );
            assert_eq!(audit.attempts().len(), 1);

            // Stop joins the actor callback. Its own flush retries the oldest
            // unacknowledged completion and fails too, before reaching Stopped.
            parent
                .registry
                .remove_internal("child")
                .await
                .unwrap()
                .unwrap();
            let sources = lifecycle_sources(&parent.persistence, saved.child_id);
            assert_eq!(sources.len(), 2);
            assert!(matches!(
                sources[1].fact,
                InternalWorkerLifecycleFact::Stopped { .. }
            ));
            assert_eq!(
                notification_cursor(&parent.persistence, saved.child_id),
                None
            );
            let attempts = audit.attempts();
            assert_eq!(attempts.len(), 2);
            assert_eq!(
                attempts[0], attempts[1],
                "shutdown must retry the identical oldest source/body"
            );
            parent.shutdown().await;
            (saved, sources)
        };

        let parent = fixture.open_with_target(audit.recording_target(false));
        parent.tool.restore_children().await.unwrap();
        assert!(
            parent.registry.get_internal("child").is_none(),
            "explicit stop must not be resumed to deliver facts"
        );
        let rows = parent.persistence.rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, saved.child_id);
        assert!(rows[0].stop_requested);
        let attempts = audit.attempts();
        assert_eq!(attempts.len(), 4);
        assert_eq!(attempts[2]["source_id"], sources[0].source_id);
        assert_eq!(attempts[2]["message"], attempts[0]["message"]);
        assert_eq!(attempts[3]["source_id"], sources[1].source_id);
        assert_eq!(attempts[2]["returned_error"], false);
        assert_eq!(attempts[3]["returned_error"], false);
        assert_eq!(
            notification_cursor(&parent.persistence, saved.child_id).as_deref(),
            Some(sources[1].source_id.as_str())
        );
        parent.tool.restore_children().await.unwrap();
        assert_eq!(
            audit.attempts(),
            attempts,
            "cursor must suppress even a non-idempotent target"
        );
        assert_eq!(fixture.calls(), 1);
        parent.shutdown().await;

        let parent = fixture.open_with_target(audit.recording_target(false));
        assert_eq!(
            notification_cursor(&parent.persistence, saved.child_id).as_deref(),
            Some(sources[1].source_id.as_str())
        );
        parent.tool.restore_children().await.unwrap();
        assert_eq!(
            audit.attempts(),
            attempts,
            "delivery cursor must survive another full storage reopen"
        );
        assert_eq!(
            fixture.calls(),
            1,
            "notification recovery must not replay child execution"
        );
        parent.shutdown().await;
    })
    .await
    .expect("durable lifecycle failure recovery must finish without polling");
}

type NotificationStore =
    session_store::CombinedStore<session_store::FsStore, session_store::FsWorkerStore>;
type NotificationWorker = Worker<Box<dyn LlmClient>, NotificationStore>;

// Actual parent Worker admission, append-only receipts and normal interceptor
// commits on disk. The adapter below only connects exposed production pending /
// NotifyBuffer APIs (the controller's target factory is private to its module).
// It intentionally has NO test-side set/map of accepted IDs.
struct NotificationParent {
    worker: NotificationWorker,
    store: NotificationStore,
}

impl NotificationParent {
    async fn open(fixture: &PersistenceFixture, model: &ModelAudit, restore: bool) -> Self {
        let root = fixture.temp.path().join("notification-parent");
        let store = session_store::CombinedStore::new(
            session_store::FsStore::new(root.join("session")).unwrap(),
            session_store::FsWorkerStore::new(root.join("metadata")).unwrap(),
        );
        let mut manifest = parent_manifest(&fixture.root, None);
        manifest.worker.name = "notification-parent".into();
        let context = crate::worker::WorkerWorkspaceContext::local_filesystem(None);
        let mut worker = if restore {
            NotificationWorker::prepare_restored_from_worker_metadata_with_context_and_model_client(
                "notification-parent",
                manifest,
                store.clone(),
                PromptCatalogSource::builtins_only(),
                context,
                WorkerFilesystemAuthority::None,
                Some(Box::new(model.clone())),
            )
            .await
            .unwrap()
            .activate_internal()
            .await
            .unwrap()
        } else {
            NotificationWorker::from_internal_manifest_with_context(
                manifest,
                store.clone(),
                PromptCatalogSource::builtins_only(),
                context,
                WorkerFilesystemAuthority::None,
                Some(Box::new(model.clone())),
            )
            .await
            .unwrap()
        };
        worker.attach_log_writer(Arc::new(worker.log_writer_handle()));
        worker.materialize_durable_session_head().await.unwrap();
        Self { worker, store }
    }

    fn target(&self, audit: &DeliveryAudit, lose_reply: bool) -> ParentNotificationTarget {
        let pending = self.worker.pending_submission_handle();
        let buffer = self.worker.notify_buffer_handle();
        let audit = audit.clone();
        ParentNotificationTarget::Durable(Arc::new(move |method| {
            let Method::NotifyTracked {
                receipt_scope,
                notification_request_id,
                message,
                source,
            } = method
            else {
                return Err(std::io::Error::other("expected tracked lifecycle source"));
            };
            let is_new = pending
                .accept_notification_from_source(
                    notification_request_id.clone(),
                    message.clone(),
                    receipt_scope.namespace(source.namespace()),
                    crate::worker::authenticated_input_provenance(&source),
                )
                .map_err(std::io::Error::other)?;
            for (notification, identity) in pending.prepare_notification_batch() {
                buffer.push_durable_notify(notification.message, notification.provenance, identity);
            }
            audit.record(&notification_request_id, &message, Some(is_new), lose_reply)?;
            // Acceptance is durably saved, but the sender receives no proof and
            // therefore must leave its Feature cursor behind this source.
            if lose_reply {
                Err(std::io::Error::other("notification acceptance reply lost"))
            } else {
                Ok(())
            }
        }))
    }

    fn notification_count(&self, source: &str) -> usize {
        self.store
            .read_all(self.worker.session_id(), self.worker.segment_id())
            .unwrap()
            .iter()
            .filter(|entry| {
                matches!(entry, LogEntry::AnnotatedSystemItem { entry, .. }
                if matches!(&entry.item, session_store::SystemItem::Notification { message, .. }
                    if message.contains(&format!("source={source},"))))
            })
            .count()
    }

    async fn commit_notifications(&mut self) {
        assert!(matches!(
            self.worker
                .run_text("Consume accepted lifecycle facts.")
                .await
                .unwrap(),
            crate::worker::WorkerRunResult::Finished
        ));
        assert_eq!(self.worker.pending_submissions().notification_count, 0);
        assert!(self.worker.notify_buffer_handle().is_empty());
    }

    async fn close(mut self) {
        self.worker
            .stop_feature_runtime_report("notification fixture parent shutdown")
            .await
            .unwrap();
        drop(self);
    }
}

#[tokio::test]
async fn lost_completion_cursor_retry_uses_restored_worker_receipt_not_test_side_dedup() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let audit = DeliveryAudit::new(&fixture);
        let receiver_model = ModelAudit::default();
        let mut receiver = NotificationParent::open(&fixture, &receiver_model, false).await;
        let receiver_session = receiver.worker.session_id();
        let receiver_segment = receiver.worker.segment_id();
        let (saved, sources) = {
            let parent = fixture.open_with_target(receiver.target(&audit, true));
            parent.spawn("lost-cursor-spawn", false).await.unwrap();
            audit.changed.notified().await;
            idle(&parent).await;
            let saved = committed(&parent);
            let sources = lifecycle_sources(&parent.persistence, saved.child_id);
            assert_eq!(sources.len(), 1);
            assert_eq!(
                notification_cursor(&parent.persistence, saved.child_id),
                None
            );
            assert_eq!(audit.attempts()[0]["new_receipt"], true);
            receiver.commit_notifications().await;
            assert_eq!(
                receiver.notification_count(&sources[0].source_id),
                1,
                "history is committed before sender receives a successful reply"
            );

            parent
                .registry
                .remove_internal("child")
                .await
                .unwrap()
                .unwrap();
            let sources = lifecycle_sources(&parent.persistence, saved.child_id);
            assert_eq!(sources.len(), 2);
            assert_eq!(
                notification_cursor(&parent.persistence, saved.child_id),
                None
            );
            let attempts = audit.attempts();
            assert_eq!(attempts.len(), 2);
            assert_eq!(attempts[1]["source_id"], sources[0].source_id);
            assert_eq!(
                attempts[1]["new_receipt"], false,
                "real Worker receipt must reject duplicate admission after history commit"
            );
            assert!(receiver.worker.notify_buffer_handle().is_empty());
            parent.shutdown().await;
            (saved, sources)
        };
        receiver.close().await;

        let mut receiver = NotificationParent::open(&fixture, &receiver_model, true).await;
        assert_eq!(receiver.worker.session_id(), receiver_session);
        assert_eq!(receiver.worker.segment_id(), receiver_segment);
        assert_eq!(receiver.notification_count(&sources[0].source_id), 1);
        assert_eq!(
            receiver_model.calls.load(Ordering::SeqCst),
            1,
            "parent restore must not replay its model either"
        );
        let parent = fixture.open_with_target(receiver.target(&audit, false));
        parent.tool.restore_children().await.unwrap();
        assert!(parent.registry.get_internal("child").is_none());
        let attempts = audit.attempts();
        assert_eq!(attempts.len(), 4);
        assert_eq!(attempts[2]["source_id"], sources[0].source_id);
        assert_eq!(attempts[2]["message"], attempts[0]["message"]);
        assert_eq!(
            attempts[2]["new_receipt"], false,
            "dedup must survive actual parent Worker/store reconstruction"
        );
        assert_eq!(attempts[3]["source_id"], sources[1].source_id);
        assert_eq!(attempts[3]["new_receipt"], true);
        assert_eq!(
            notification_cursor(&parent.persistence, saved.child_id).as_deref(),
            Some(sources[1].source_id.as_str())
        );
        receiver.commit_notifications().await;
        for source in &sources {
            assert_eq!(receiver.notification_count(&source.source_id), 1);
        }
        parent.shutdown().await;

        let parent = fixture.open_with_target(receiver.target(&audit, false));
        assert_eq!(
            notification_cursor(&parent.persistence, saved.child_id).as_deref(),
            Some(sources[1].source_id.as_str())
        );
        parent.tool.restore_children().await.unwrap();
        assert_eq!(audit.attempts(), attempts);
        assert!(receiver.worker.notify_buffer_handle().is_empty());
        assert_eq!(fixture.calls(), 1);
        assert_eq!(receiver_model.calls.load(Ordering::SeqCst), 2);
        parent.shutdown().await;
        receiver.close().await;
    })
    .await
    .expect("lost-cursor recovery must use durable Worker receipts without polling");
}
