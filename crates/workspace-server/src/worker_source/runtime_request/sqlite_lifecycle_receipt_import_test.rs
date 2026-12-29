//! Offline rehearsal against an actual Controller receipt and actual PostgreSQL.
use super::*;
use crate::store::{
    TicketWorkerNotificationTarget, WorkerLifecycleEvent, WorkerLifecycleNotification,
    WorkerLifecycleOutcome, worker_lifecycle_notifications::grant,
};
use std::sync::Arc;
use worker_runtime::{
    Runtime, RuntimeWorkspaceScope,
    auth::RuntimeIdentityMaterial,
    catalog::{CreateWorkerRequest, ProfileSourceArchiveSource, WorkspaceApiRef},
    fs_store::{FencedLifecycleReceiptSource, FsRuntimeStoreOptions},
    identity::{WorkerId, WorkerRef},
    interaction::WorkerInput,
    worker_backend::{ProfileRuntimeWorkerFactory, WorkerRuntimeExecutionBackend},
};

const RUNTIME: &str = "external";
const CONTENT: &str = "unchanged lifecycle delivery";
const FIXTURE_BACKEND: &str = "http://127.0.0.1:0";

#[derive(Clone)]
struct NoModel;

#[async_trait::async_trait]
impl agen::llm_client::LlmClient for NoModel {
    fn clone_boxed(&self) -> Box<dyn agen::llm_client::LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        _: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        panic!("lifecycle Notify does not start a model turn")
    }
}

fn prepared_archive(
    parent: &WorkerRef,
    fixed_recipient: &WorkerRef,
    key: &str,
    event_id: &str,
    content: &str,
    binding: &str,
) -> (tempfile::TempDir, PathBuf, String, String) {
    let mut fixed = None;
    let worker_id = parent.worker_id.to_string();
    let (dir, path) = archive_with(|db| {
        // A successor can receive a new delivery without changing the
        // controller in the retained spawn grant.
        seed_worker_with_recipient(db, &worker_id, |db| {
            db.execute("UPDATE workspace_runtime_bindings SET public_key=?1 WHERE workspace_id='workspace' AND runtime_id='external'", [key]).unwrap();
            let source = WorkerLifecycleNotification::from_event(
                &grant(db, "workspace", "live").unwrap(),
                &WorkerLifecycleEvent {
                    event_id: event_id.into(),
                    occurred_at: "2026-12-28T12:00:00Z".into(),
                    outcome: WorkerLifecycleOutcome::Completed,
                    session_entry_ref: Some("terminal".into()),
                    run_id: None,
                },
            )
            .unwrap();
            let target = serde_json::to_string(&TicketWorkerNotificationTarget {
                worker: workdir::workspace::RuntimeWorkerRef::new(
                    RUNTIME,
                    fixed_recipient.worker_id.to_string(),
                ),
                authentication_binding_id: binding.into(),
            })
            .unwrap();
            db.execute("INSERT INTO worker_lifecycle_scan_offers VALUES ('workspace','live',7,NULL,'before-checkpoint')", []).unwrap();
            db.execute(
                "INSERT INTO notification_sources
                (workspace_id,input_event_id,role,mr_owner_operation_id,kind,facts_json)
                VALUES ('workspace',?1,'worker_lifecycle','','worker_lifecycle',?2)",
                (&source.delivery_id, serde_json::to_string(&source).unwrap()),
            )
            .unwrap();
            db.execute(
                "INSERT INTO notification_decisions
                (source_sequence,workspace_id,delivery_id,disposition,reason,purpose)
                SELECT sequence,workspace_id,input_event_id,'deliver','attention','attention'
                FROM notification_sources WHERE input_event_id=?1",
                [&source.delivery_id],
            )
            .unwrap();
            db.execute(
                "INSERT INTO notification_requests VALUES ('workspace',?1,?2,?3)",
                (&source.delivery_id, content, &target),
            )
            .unwrap();
            fixed = Some((source.delivery_id, target));
        });
    });
    let (id, target) = fixed.unwrap();
    (dir, path, id, target)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned PostgreSQL 17 and a private fixture socket"]
async fn lifecycle_real_import_recovers_only_same_session_positive_receipt() {
    let native = tempfile::tempdir().unwrap();
    let root = native.path().canonicalize().unwrap().join("runtime");
    let options = FsRuntimeStoreOptions::new(&root).with_runtime_id(RUNTIME);
    let identity = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
    let parent = WorkerRef::new(WorkerId::now_v7());
    let successor = WorkerRef::new(WorkerId::now_v7());
    let (_accepted, accepted, id, target) = prepared_archive(
        &parent,
        &successor,
        &identity.public_key,
        "run:accepted:terminal",
        CONTENT,
        "original",
    );
    let (_prepared, prepared, missing_id, _) = prepared_archive(
        &parent,
        &successor,
        &identity.public_key,
        "run:prepared:terminal",
        CONTENT,
        "original",
    );
    let (_replacement, replacement, _, _) = prepared_archive(
        &parent,
        &successor,
        &identity.public_key,
        "run:accepted:terminal",
        CONTENT,
        "replacement",
    );
    let (_wrong_body, wrong_body, _, _) = prepared_archive(
        &parent,
        &successor,
        &identity.public_key,
        "run:accepted:terminal",
        "changed body",
        "original",
    );
    let (_fixed_parent, fixed_parent, same_id, parent_target) = prepared_archive(
        &parent,
        &parent,
        &identity.public_key,
        "run:accepted:terminal",
        CONTENT,
        "original",
    );
    assert_eq!(id, same_id);
    assert_ne!(target, parent_target);
    assert_ne!(id, missing_id);
    let original_source = std::fs::read(&accepted).unwrap();
    let native_root = root.clone();
    let native_successor = successor.clone();
    let native_options = options.clone();
    let native_key = identity.public_key.clone();
    let stable_id = id.clone();
    let execution = Arc::new(
        WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(native.path().join("profiles"))
                .with_runtime_id(RUNTIME)
                .with_runtime_store_dir(&root)
                .with_spawn_model_client_factory(|| Box::new(NoModel)),
        )
        .unwrap(),
    );
    let native_backend = execution.clone();
    tokio::task::spawn_blocking(move || {
        let runtime =
            Runtime::with_fs_store_and_execution_backend(native_options, native_backend).unwrap();
        // Minimal local auth identity for the fixture. No HTTP listener or dispatch
        // is installed; the Runtime/Controller input and durable stop are real.
        std::fs::write(
            native_root.join("auth.toml"),
            format!("[identity]\nidentity_id={RUNTIME:?}\npublic_key={native_key:?}\n"),
        )
        .unwrap();
        std::fs::File::create(native_root.join("auth-command.lock")).unwrap();
        assert!(FencedLifecycleReceiptSource::open_original(&native_root).is_err());
        let scope = RuntimeWorkspaceScope::new("workspace", FIXTURE_BACKEND);
        let selector = ProfileSelector::Builtin("builtin:companion".into());
        for worker in [&parent, &native_successor] {
            runtime
                .create_worker_scoped(
                    &scope,
                    CreateWorkerRequest {
                        worker_id: worker.worker_id,
                        create_fingerprint: format!("receipt-fixture-{}", worker.worker_id),
                        profile_source: ProfileSourceArchiveSource::Embedded {
                            archive: crate::profile_settings::builtin_profile_source_archive(
                                &selector,
                            )
                            .unwrap(),
                        },
                        profile: selector.clone(),
                        display_name: None,
                        config_bundle: None,
                        initial_input: None,
                        workdir_attachment_requests: vec![],
                        workdir_attachments: vec![],
                        worker_observation_enabled: false,
                        worker_observation_grants: vec![],
                        // The companion profile has Workspace tools (including
                        // Ticket). Create its Workspace context normally; no tool
                        // or Backend HTTP request is needed to accept Notify.
                        workspace_api: Some(WorkspaceApiRef {
                            workspace_id: "workspace".into(),
                            base_url: FIXTURE_BACKEND.into(),
                        }),
                        memory_settings: None,
                        feature_initialization: Default::default(),
                        plugin_execution: None,
                        backend_job: None,
                    },
                )
                .unwrap();
        }
        let mut notice = WorkerInput::notify(CONTENT);
        notice.submission_request_id = Some(stable_id.clone());
        notice.source = Some(protocol::AuthenticatedInputSource::Backend {
            operation_id: stable_id.clone(),
        });
        let ack = runtime
            .send_input_scoped(&scope, &native_successor, notice)
            .unwrap();
        assert_eq!(ack.notification.unwrap().notification_request_id, stable_id);
        // Simulate a lost response: only the Runtime stores acceptance; there
        // is deliberately no acknowledgement row in the SQLite archive.
        for worker in [&parent, &native_successor] {
            runtime.stop_worker_scoped(&scope, worker, None).unwrap();
        }
        runtime.stop_runtime().unwrap();
    })
    .await
    .unwrap();
    let sources = [FencedLifecycleReceiptSource::open_original(&root).unwrap()];
    assert!(matches!(
        Runtime::with_fs_store_and_execution_backend(options, execution),
        Err(worker_runtime::error::RuntimeError::RuntimeStoreAlreadyOpen { .. })
    ));
    let proof = sources[0]
        .verify_acceptance(
            "workspace",
            RUNTIME,
            &identity.public_key,
            successor.worker_id,
            &id,
            CONTENT,
        )
        .unwrap();
    let session = root
        .join("workers")
        .join(successor.worker_id.to_string())
        .join("session");
    let read_session = || {
        session_store::WorkerSessionStore::open_read_only(&session)
            .unwrap()
            .read_all_read_only_bounded(proof.session_id, proof.segment_id, 16 * 1024 * 1024)
            .unwrap()
            .0
    };
    let before_session = serde_json::to_vec(&read_session()).unwrap();

    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    for (case, archive) in [
        ("no receipt", &prepared),
        ("different binding", &replacement),
        ("different body", &wrong_body),
        // The same binding, request ID and body do not make P2's receipt
        // evidence of acceptance by the stopped P1.
        ("successor receipt for parent-fixed request", &fixed_parent),
    ] {
        let before_archive = std::fs::read(archive).unwrap();
        let error = PostgresCatalog::import_synthetic_sqlite_workspace_with_lifecycle(
            archive,
            endpoint(&config),
            &sources,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("indeterminate"),
            "{case}: {error}"
        );
        assert_eq!(std::fs::read(archive).unwrap(), before_archive, "{case}");
    }
    let (db, driver) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);
    assert!(
        db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    drop(db);
    driver.abort();
    assert_eq!(serde_json::to_vec(&read_session()).unwrap(), before_session);
    eprintln!(
        "lifecycle rejection: no receipt, different binding, different body, and successor receipt for parent-fixed request were indeterminate; no PG catalog/ack and no Runtime or SQLite write"
    );

    PostgresCatalog::import_synthetic_sqlite_workspace_with_lifecycle(
        &accepted,
        endpoint(&config),
        &sources,
    )
    .await
    .unwrap();
    pg.restart().await;
    PostgresCatalog::verify_synthetic_sqlite_workspace_with_lifecycle(
        &accepted,
        endpoint(&config),
        &sources,
    )
    .await
    .unwrap();
    let (db, driver) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);
    let rows = db.query(
        "SELECT r.delivery_id,r.content,r.target_json,a.accepted_session_id,a.accepted_segment_id
         FROM yoi_catalog.worker_lifecycle_notification_requests r
         JOIN yoi_catalog.worker_lifecycle_notification_acknowledgements a USING(workspace_id,delivery_id)
         WHERE workspace_id='workspace'", &[],
    ).await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.get::<_, &str>(0), id);
    assert_eq!(row.get::<_, &str>(1), CONTENT);
    assert_eq!(row.get::<_, &str>(2), target);
    assert_eq!(row.get::<_, &str>(3), proof.session_id.to_string());
    assert_eq!(row.get::<_, &str>(4), proof.segment_id.to_string());
    assert_eq!(serde_json::to_vec(&read_session()).unwrap(), before_session);
    assert_eq!(std::fs::read(&accepted).unwrap(), original_source);
    eprintln!(
        "lifecycle recovery: one exact Session/Segment ack after PG restart; fixed request, Runtime receipt and SQLite source unchanged"
    );
    drop(db);
    driver.abort();
    pg.stop();
}
