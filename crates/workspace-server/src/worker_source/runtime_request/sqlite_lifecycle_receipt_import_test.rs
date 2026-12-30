//! Offline rehearsal against an actual Controller receipt and actual PostgreSQL.
use super::*;
use crate::store::{
    TicketWorkerNotificationTarget, WorkerLifecycleEvent, WorkerLifecycleNotification,
    WorkerLifecycleOutcome, worker_lifecycle_notifications::grant,
};
use std::sync::Arc;

#[path = "sqlite_lifecycle_receipt_product_test.rs"]
mod product;

#[path = "fully_populated_rehearsal/mod.rs"]
mod fully_populated_rehearsal;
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
const PENDING_SUBJECT_DELETE: &str = "rehearsal-subject-delete";
const COMPLETED_SUBJECT_DELETE: &str = "rehearsal-completed-subject-delete";
const COMPLETED_SUBJECT_RECOVERY: &str = "rehearsal-subject-recovery";
const COMPLETED_SUBJECT_RELEASE: &str = "rehearsal-subject-release";
const PENDING_SUBJECT_PINNED_REMOVAL: &str = "rehearsal-subject-pinned-removal";
const COMPLETED_SUBJECT_JOB: &str = "rehearsal-erased-job";
const COMPLETED_SUBJECT_JOB_ATTEMPT: &str = "rehearsal-erased-job-attempt";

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
        seed_worker_with_recipient(db, &worker_id, |db| {
            fixed = Some(seed_prepared_lifecycle(
                db,
                fixed_recipient,
                key,
                event_id,
                content,
                binding,
            ));
        });
    });
    let (id, target) = fixed.unwrap();
    (dir, path, id, target)
}

fn seed_prepared_lifecycle(
    db: &Connection,
    fixed_recipient: &WorkerRef,
    key: &str,
    event_id: &str,
    content: &str,
    binding: &str,
) -> (String, String) {
    // A successor can receive a new delivery without changing the
    // controller in the retained spawn grant.
    db.execute("UPDATE workspace_runtime_bindings SET public_key=?1 WHERE workspace_id='workspace' AND runtime_id='external'", [key]).unwrap();
    let id = seed_lifecycle_decision(db, event_id);
    let target = serde_json::to_string(&TicketWorkerNotificationTarget {
        worker: workdir::workspace::RuntimeWorkerRef::new(
            RUNTIME,
            fixed_recipient.worker_id.to_string(),
        ),
        authentication_binding_id: binding.into(),
    })
    .unwrap();
    db.execute("INSERT OR IGNORE INTO worker_lifecycle_scan_offers VALUES ('workspace','live',7,NULL,'before-checkpoint')", []).unwrap();
    db.execute(
        "INSERT INTO notification_requests VALUES ('workspace',?1,?2,?3)",
        (&id, content, &target),
    )
    .unwrap();
    (id, target)
}
fn seed_lifecycle_decision(db: &Connection, event_id: &str) -> String {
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
    source.delivery_id
}

async fn prepare_original_runtime(
    native: &Path,
    parent: &WorkerRef,
    successor: &WorkerRef,
    public_key: &str,
    delivery_id: &str,
) -> FencedLifecycleReceiptSource {
    let root = native.canonicalize().unwrap().join("runtime");
    let options = FsRuntimeStoreOptions::new(&root).with_runtime_id(RUNTIME);
    let native_root = root.clone();
    let parent = parent.clone();
    let native_successor = successor.clone();
    let native_options = options.clone();
    let native_key = public_key.to_owned();
    let stable_id = delivery_id.to_owned();
    let execution = Arc::new(
        WorkerRuntimeExecutionBackend::new(
            ProfileRuntimeWorkerFactory::new(native.join("profiles"))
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
    let source = FencedLifecycleReceiptSource::open_original(&root).unwrap();
    assert!(matches!(
        Runtime::with_fs_store_and_execution_backend(options, execution),
        Err(worker_runtime::error::RuntimeError::RuntimeStoreAlreadyOpen { .. })
    ));
    source
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned PostgreSQL 17 and a private fixture socket"]
async fn lifecycle_real_import_recovers_only_same_session_positive_receipt() {
    let native = tempfile::tempdir().unwrap();
    let root = native.path().canonicalize().unwrap().join("runtime");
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
    let sources = [prepare_original_runtime(
        native.path(),
        &parent,
        &successor,
        &identity.public_key,
        &id,
    )
    .await];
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned PostgreSQL 17 and a private fixture socket"]
async fn combined_synthetic_import_reconciles_coexistent_snapshot_after_restart() {
    run_combined_rehearsal(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires pinned PostgreSQL 17 and a private fixture socket"]
async fn combined_synthetic_import_reconciles_coexistent_snapshot_after_restart_populated() {
    run_combined_rehearsal(true).await;
}

async fn run_combined_rehearsal(populated: bool) {
    let CombinedFixture {
        host: _host,
        storage: _storage,
        root,
        original,
        subject_store,
        subject,
        pending_subject,
        completed_subject,
        identity,
        parent,
        successor,
        archive,
        actor,
        old_policy,
        id,
        target,
    } = prepare_combined(populated, |_, _, _, _, _| {});
    let native = std::slice::from_ref(&subject_store);
    let coverage = populated.then(|| fully_populated_rehearsal::Coverage::read(&archive));
    let unresolved = coverage
        .as_ref()
        .map(|coverage| coverage.unresolved())
        .unwrap_or_default();
    let archive_bytes = std::fs::read(&archive).unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let runtimes = [prepare_original_runtime(
        runtime.path(),
        &parent,
        &successor,
        &identity.public_key,
        &id,
    )
    .await];
    let proof = runtimes[0]
        .verify_acceptance(
            "workspace",
            RUNTIME,
            &identity.public_key,
            successor.worker_id,
            &id,
            CONTENT,
        )
        .unwrap();

    if populated {
        let probe = fully_populated_rehearsal::storage_origins_probe(&archive);
        let error = Snapshot::read_with_lifecycle(&probe, native, Some(&root), Some(&runtimes))
            .err()
            .expect("SQLite owner provenance must not be admitted as PG authority");
        let table = fully_populated_rehearsal::STORAGE_ORIGINS;
        assert!(
            error
                .to_string()
                .contains(&format!("unsupported nonempty SQLite table: {table}")),
            "{error}"
        );
        eprintln!("Admission negative control: populated {table} rejected ({error})");
    }

    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let wrong_root = runtime.path().canonicalize().unwrap();
    for (result, reason) in [
        (
            PostgresCatalog::import_sqlite_archive(&archive, endpoint(&config)).await,
            "indeterminate Worker lifecycle delivery acceptance",
        ),
        (
            PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects(
                &archive,
                endpoint(&config),
                &root,
                native,
            )
            .await,
            "indeterminate Worker lifecycle delivery acceptance",
        ),
        (
            PostgresCatalog::import_synthetic_sqlite_workspace_with_lifecycle(
                &archive,
                endpoint(&config),
                &runtimes,
            )
            .await,
            if populated {
                "original Host secret master key"
            } else {
                "original native Subject store"
            },
        ),
        (
            PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects_and_lifecycle(
                &archive,
                endpoint(&config),
                &root,
                &[],
                &runtimes,
            )
            .await,
            "original native Subject store",
        ),
        (
            PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects_and_lifecycle(
                &archive,
                endpoint(&config),
                &wrong_root,
                native,
                &runtimes,
            )
            .await,
            "placement could not be verified",
        ),
        (
            PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects_and_lifecycle(
                &archive,
                endpoint(&config),
                &root,
                native,
                &[],
            )
            .await,
            "indeterminate Worker lifecycle delivery acceptance",
        ),
    ] {
        let error = result.unwrap_err();
        assert!(
            error.to_string().contains(reason),
            "expected {reason}: {error}"
        );
    }
    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    assert!(
        db.query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects_and_lifecycle(
        &archive,
        endpoint(&config),
        &root,
        native,
        &runtimes,
    )
    .await
    .unwrap();

    let verify = || {
        PostgresCatalog::verify_synthetic_sqlite_workspace_with_subjects_and_lifecycle(
            &archive,
            endpoint(&config),
            &root,
            native,
            &runtimes,
        )
    };
    let placement_count = async || {
        db.query_one(
            "SELECT count(*) FROM yoi_catalog.drive_storage_placement",
            &[],
        )
        .await
        .unwrap()
        .get::<_, i64>(0)
    };
    assert_eq!(placement_count().await, 0, "import must not bind placement");
    // Force a real compare failure after import; the verification transaction
    // must not bind placement until the exact compare succeeds.
    let set_offer = async |tick: i64| {
        assert_eq!(db.execute("UPDATE yoi_catalog.worker_lifecycle_scan_offers SET last_offered=$1 WHERE workspace_id='workspace' AND grant_id='live'", &[&tick]).await.unwrap(), 1);
    };
    set_offer(8).await;
    let error = verify().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("comparison mismatch in worker_lifecycle_scan_offers"),
        "{error}"
    );
    assert_eq!(placement_count().await, 0);
    set_offer(7).await;
    verify().await.unwrap();
    assert_eq!(placement_count().await, 1);
    drop(db);
    driver.await.unwrap().unwrap();

    pg.restart().await;
    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    // Observe placement before the second verify, which could otherwise bind
    // an absent singleton and mask placement loss across restart.
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM yoi_catalog.drive_storage_placement",
            &[]
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        1
    );
    verify().await.unwrap();
    let receipt = db.query_one(
        "SELECT r.delivery_id,r.content,r.target_json,a.accepted_session_id,a.accepted_segment_id
         FROM yoi_catalog.worker_lifecycle_notification_requests r
         JOIN yoi_catalog.worker_lifecycle_notification_acknowledgements a USING(workspace_id,delivery_id)
         WHERE r.workspace_id='workspace'", &[],
    ).await.unwrap();
    assert_eq!(receipt.get::<_, &str>(0), id);
    assert_eq!(receipt.get::<_, &str>(1), CONTENT);
    assert_eq!(receipt.get::<_, &str>(2), target);
    assert_eq!(receipt.get::<_, &str>(3), proof.session_id.to_string());
    assert_eq!(receipt.get::<_, &str>(4), proof.segment_id.to_string());
    if let (Some(pending), Some(completed)) = (&pending_subject, &completed_subject) {
        for (subject, operation, complete) in [
            (pending, PENDING_SUBJECT_DELETE, false),
            (completed, COMPLETED_SUBJECT_DELETE, true),
        ] {
            let progress = db
                .query_one(
                    "SELECT completed,jobs_erased,
                   EXISTS(SELECT 1 FROM yoi_catalog.workspace_configuration_policies p
                          WHERE (p.workspace_id,p.subject_id)=(d.workspace_id,d.subject_id))
                 FROM yoi_catalog.legacy_subject_deletions d
                 WHERE workspace_id='workspace' AND subject_id=$1 AND operation_id=$2",
                    &[subject, &operation],
                )
                .await
                .unwrap();
            let flag = if complete { 1 } else { 0 };
            assert_eq!(progress.get::<_, i32>(0), flag);
            assert_eq!(progress.get::<_, i32>(1), flag);
            assert_eq!(progress.get::<_, bool>(2), !complete);
            let native = subject_store.subject_deletion(subject).unwrap().unwrap();
            assert_eq!(native.operation_id, operation);
            assert_eq!(native.completed, complete);
        }
        let singleton = subjektiv::subject_worker_singleton_key(completed).unwrap();
        let history = db.query_one(
            "SELECT EXISTS(SELECT 1 FROM yoi_catalog.subject_create_recoveries
                           WHERE workspace_id='workspace' AND singleton_key=$1 AND operation_id=$2 AND completed=1),
                    EXISTS(SELECT 1 FROM yoi_catalog.subject_worker_releases
                           WHERE workspace_id='workspace' AND singleton_key=$1 AND operation_id=$3 AND completed=1)",
            &[&singleton, &COMPLETED_SUBJECT_RECOVERY, &COMPLETED_SUBJECT_RELEASE],
        ).await.unwrap();
        assert!(history.get::<_, bool>(0) && history.get::<_, bool>(1));
    }
    drop(db);
    driver.await.unwrap().unwrap();
    assert_eq!(std::fs::read(&archive).unwrap(), archive_bytes);

    // Only after comparison, park this fixture's old catalog. Open the existing
    // PG catalog with its original physical Host root and use the product code
    // for a cross-store Subject policy read and a PG-native Ticket allocation.
    std::fs::rename(&original, root.join("parked-server.db")).unwrap();
    let catalog = Arc::new(
        PostgresCatalog::open_for_serve(endpoint(&config), OpenCatalog::Existing, Some(root))
            .await
            .unwrap(),
    );
    let observed = catalog
        .subject_policy_view("workspace".into(), subject, actor.clone())
        .await
        .unwrap();
    assert_eq!((observed.change_id, observed.policy), old_policy);
    assert!(observed.can_manage);
    let new = catalog
        .create_ticket(
            "workspace",
            &actor,
            ticket::NewTicket::new("Combined fixture PG write"),
        )
        .await
        .unwrap();
    let allocated = catalog
        .read_ticket_core("workspace", &actor, "T-5")
        .await
        .unwrap()
        .into_ticket();
    assert_eq!(allocated.meta.id, new.id);
    drop(catalog);
    assert_eq!(std::fs::read(&archive).unwrap(), archive_bytes);
    pg.stop();
    eprintln!(
        "PostgreSQL import, exact reconciliation (including forced mismatch), restart, and isolated catalog operations passed"
    );
    assert!(
        unresolved.is_empty(),
        "unseeded SQLite v157 source tables: {unresolved:?}"
    );
}

struct CombinedFixture {
    host: tempfile::TempDir,
    // Dropping the manager closes the Subject database even if its store
    // handle remains. Retain it for the validated-handle rehearsal.
    storage: crate::FeatureStorage,
    root: PathBuf,
    original: PathBuf,
    subject_store: subjektiv::SubjektivStore,
    subject: String,
    pending_subject: Option<String>,
    completed_subject: Option<String>,
    identity: RuntimeIdentityMaterial,
    parent: WorkerRef,
    successor: WorkerRef,
    archive: PathBuf,
    actor: server_api::RequestActor,
    old_policy: (
        Option<String>,
        Option<server_api::authorization::CurrentSubjectPolicy>,
    ),
    id: String,
    target: String,
}

fn prepare_combined(
    populated: bool,
    extra: impl FnOnce(&Connection, &WorkerRef, &str, &str, &str),
) -> CombinedFixture {
    use crate::{
        config_source::WorkspaceConfigSchemaProvider, policy_config::PermissionConfigSchemaProvider,
    };
    use ::config_source::WorkspaceConfigSchemaBundle;
    use feature_permissions::WorkspaceId;
    use server_api::{ActorAuthMethod, RequestActor};
    use subjektiv::{SubjectRole, SubjektivStore};

    let host = tempfile::tempdir().unwrap();
    let root = host.path().canonicalize().unwrap();
    let original = crate::ServerConfig::server_database_path_for_data_dir(&root);
    std::fs::create_dir_all(original.parent().unwrap()).unwrap();
    let storage = crate::FeatureStorage::for_server_database(&original).unwrap();
    let scope = storage.workspace("workspace").unwrap();
    let registration = SubjektivStore::register(&scope).unwrap();
    let subject_store = SubjektivStore::open(&scope, &registration).unwrap();
    let create_fixture_subject = || {
        subject_store
            .create_subject(SubjectRole::new("synthetic").unwrap())
            .unwrap()
            .id
    };
    let subject = create_fixture_subject();
    let retired_policy_subject = populated.then(&create_fixture_subject);
    let pending_subject = populated.then(&create_fixture_subject);
    let completed_subject = populated.then(&create_fixture_subject);
    let identity = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
    let parent = WorkerRef::new(WorkerId::parse("018f0000-0000-7000-8000-000000000001").unwrap());
    let successor =
        WorkerRef::new(WorkerId::parse("018f0000-0000-7000-8000-000000000002").unwrap());
    let worker_id = parent.worker_id.to_string();
    let mut seeded = None;
    // One SQLite v157 archive: access/JTI and Ticket history from archive_at,
    // Worker launch facts, Subject policy/config, and a fixed lifecycle delivery.
    let archive = archive_at(&host, &original, |db| {
        seed_worker_with_recipient(db, &worker_id, |db| {
            let actor = db
                .query_row("SELECT account_id,user_id FROM users", [], |row| {
                    Ok(RequestActor {
                        account_id: row.get(0)?,
                        user_id: row.get(1)?,
                        handle: "rehearsal-admin".into(),
                        display_name: "Rehearsal admin".into(),
                        auth_method: ActorAuthMethod::ApiToken,
                    })
                })
                .unwrap();
            let store = SqliteWorkspaceStore::open(&original).unwrap();
            let schema = WorkspaceConfigSchemaBundle::compose([PermissionConfigSchemaProvider
                .contribution()
                .unwrap()])
            .unwrap();
            store
                .ensure_workspace_config_materialized_with_schema(
                    "workspace",
                    "2025-01-01T00:00:00Z",
                    schema,
                )
                .unwrap();
            let permissions = worker::feature::permissions::builtin_permission_registry(
                WorkspaceId::parse("workspace").unwrap(),
            )
            .unwrap();
            store
                .enroll_created_subject_policy(
                    "workspace",
                    &actor.account_id,
                    &subject_store,
                    &subject,
                    || Ok(((), permissions.host().clone())),
                )
                .unwrap()
                .unwrap();
            let old_policy = store
                .subject_permission_policy_state("workspace", &subject)
                .unwrap();
            assert!(old_policy.0.is_some() && old_policy.1.is_some());
            let (id, target) = seed_prepared_lifecycle(
                db,
                &successor,
                &identity.public_key,
                "run:combined:terminal",
                CONTENT,
                "original",
            );
            if let (Some(retired_policy), Some(pending), Some(completed)) = (
                &retired_policy_subject,
                &pending_subject,
                &completed_subject,
            ) {
                fully_populated_rehearsal::seed(db);
                seed_removed_policy(&store, &subject_store, &actor.account_id, retired_policy);
                seed_subject_deletion_history(
                    db,
                    &store,
                    &subject_store,
                    &actor.account_id,
                    pending,
                    completed,
                    &worker_id,
                );
                // Open of the SQLite store drains these old Job migrations.
                // Retain their pending evidence only after all fixture opens.
                fully_populated_rehearsal::seed_job_reference_migration(db);
                db.execute_batch("ANALYZE main;").unwrap();
            }
            extra(db, &successor, &identity.public_key, &id, &target);
            seeded = Some((actor, old_policy, id, target));
        });
    });
    let (actor, old_policy, id, target) = seeded.unwrap();
    CombinedFixture {
        host,
        storage,
        root,
        original,
        subject_store,
        subject,
        pending_subject,
        completed_subject,
        identity,
        parent,
        successor,
        archive,
        actor,
        old_policy,
        id,
        target,
    }
}

fn seed_removed_policy(
    store: &SqliteWorkspaceStore,
    native: &subjektiv::SubjektivStore,
    account: &str,
    removed_subject: &str,
) {
    use server_api::subject_policy::{
        SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation,
    };

    let permissions = worker::feature::permissions::builtin_permission_registry(
        feature_permissions::WorkspaceId::parse("workspace").unwrap(),
    )
    .unwrap();
    let enrolled = store
        .enroll_created_subject_policy("workspace", account, native, removed_subject, || {
            Ok(((), permissions.host().clone()))
        })
        .unwrap()
        .unwrap();
    store
        .mutate_subject_permission_policy(
            "workspace",
            account,
            removed_subject,
            &SubjectPermissionPolicyMutation {
                operation_id: "rehearsal-subject-policy-remove".into(),
                expected_change_id: Some(enrolled.change_id),
                action: SubjectPermissionPolicyAction::Remove,
            },
            permissions.host(),
        )
        .unwrap();
}

fn seed_subject_deletion_history(
    db: &Connection,
    store: &SqliteWorkspaceStore,
    native: &subjektiv::SubjektivStore,
    account: &str,
    pending: &str,
    completed: &str,
    worker_id: &str,
) {
    const WORKSPACE: &str = "workspace";
    let permissions = worker::feature::permissions::builtin_permission_registry(
        feature_permissions::WorkspaceId::parse(WORKSPACE).unwrap(),
    )
    .unwrap();
    for subject in [pending, completed] {
        store
            .enroll_created_subject_policy(WORKSPACE, account, native, subject, || {
                Ok(((), permissions.host().clone()))
            })
            .unwrap()
            .unwrap();
    }
    let pending_policy = store
        .subject_permission_policy_state(WORKSPACE, pending)
        .unwrap();
    assert!(pending_policy.0.is_some() && pending_policy.1.is_some());

    // Reuse the fixture's created Worker with its matching launch, grant
    // and registry. Native attribution associates it with this Subject; the
    // real Backend prepare pins its still-executing removal.
    assert_eq!(db.execute(
        "INSERT INTO worker_removal_operations
            (operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,
             worker_updated_at,policy_id,policy_digest,session_disposition,metadata_disposition,
             archive_retention_kind,diagnostics_disposition,blockers_json,state,reason,created_at,updated_at)
         SELECT ?1,'fixture-plan','fixture-pinned-request',workspace_id,runtime_id,worker_id,
                updated_at,'fixture-policy','fixture-policy-digest','purge','purge','forever','purge',
                '[]','executing','synthetic','t4','t4'
           FROM worker_registry WHERE workspace_id=?3 AND runtime_id=?4 AND worker_id=?2",
        rusqlite::params![PENDING_SUBJECT_PINNED_REMOVAL, worker_id, WORKSPACE, RUNTIME],
    ).unwrap(), 1);
    native
        .record_session_attribution(
            subjektiv::SubjectSessionAttribution::new(
                pending,
                RUNTIME,
                worker_id,
                "018f0000-0000-7000-8000-000000000004",
            )
            .unwrap(),
        )
        .unwrap();
    let pending_receipt = native
        .begin_subject_deletion(pending, PENDING_SUBJECT_DELETE)
        .unwrap();
    assert!(!pending_receipt.completed);
    let workers = native
        .deletion_subject_workers(pending)
        .unwrap()
        .into_iter()
        .map(|(runtime, worker)| RuntimeWorkerRef::new(runtime, worker))
        .collect::<Vec<_>>();
    assert_eq!(workers, [RuntimeWorkerRef::new(RUNTIME, worker_id)]);
    store
        .prepare_subject_deletion(WORKSPACE, pending, PENDING_SUBJECT_DELETE, &workers)
        .unwrap();
    assert_eq!(
        store
            .subject_permission_policy_state(WORKSPACE, pending)
            .unwrap(),
        pending_policy,
        "native begin and Backend prepare must not erase the current policy"
    );
    let pinned = store
        .subject_deletion_removal(WORKSPACE, &workers[0])
        .unwrap()
        .unwrap();
    assert_eq!(pinned.request.operation_id, PENDING_SUBJECT_PINNED_REMOVAL);
    assert!(!pinned.completed);
    assert_eq!(
        native
            .begin_subject_deletion(pending, PENDING_SUBJECT_DELETE)
            .unwrap(),
        pending_receipt
    );

    // Terminal create/release receipts use the actual completed Subject's
    // singleton, never a different live Subject or a placeholder identity.
    let singleton = subjektiv::subject_worker_singleton_key(completed).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE worker_create_reservations SET singleton_key=?1, singleton_generation=1
             WHERE workspace_id='workspace' AND allocation_key='failed' AND state='removed'",
            [&singleton],
        )
        .unwrap(),
        1
    );
    db.execute(
        "INSERT INTO subject_create_recoveries VALUES
            ('workspace','external','compensated',?1,1,?2,'create',1)",
        [singleton.as_str(), COMPLETED_SUBJECT_RECOVERY],
    )
    .unwrap();
    db.execute(
        "INSERT INTO subject_worker_releases
            (workspace_id,runtime_id,worker_id,singleton_key,singleton_generation,binding_id,operation_id,proof,completed,cancelled)
         VALUES ('workspace','external','compensated',?1,1,'original',?2,'runtime_disconnected',1,0)",
        [singleton.as_str(), COMPLETED_SUBJECT_RELEASE],
    )
    .unwrap();

    // A reserved Job never acquired originals. The ordinary SQLite erasure
    // APIs remove the Job and leave its exact Job and allocation fences.
    db.execute(
        "INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,request_json,
            intent_fingerprint,state,current_attempt,created_at,updated_at)
         SELECT workspace_id,?1,purpose,input_digest,input_ref,
            json_set(request_json,'$.job_id',?1,'$.grants.subjektiv_consolidation.subject_id',?2),
            intent_fingerprint,state,current_attempt,created_at,updated_at
         FROM backend_jobs WHERE workspace_id='workspace' AND job_id='queued'",
        [COMPLETED_SUBJECT_JOB, completed],
    )
    .unwrap();
    db.execute(
        "INSERT INTO backend_job_attempts (workspace_id,job_id,attempt_id,attempt,input_digest,state,
            deadline_at,created_at,updated_at)
         SELECT workspace_id,?1,?2,attempt,input_digest,state,deadline_at,created_at,updated_at
         FROM backend_job_attempts WHERE workspace_id='workspace' AND job_id='queued'",
        [COMPLETED_SUBJECT_JOB, COMPLETED_SUBJECT_JOB_ATTEMPT],
    )
    .unwrap();
    assert!(
        !native
            .begin_subject_deletion(completed, COMPLETED_SUBJECT_DELETE)
            .unwrap()
            .completed
    );
    assert!(
        native
            .deletion_subject_workers(completed)
            .unwrap()
            .is_empty()
    );
    store
        .prepare_subject_deletion(WORKSPACE, completed, COMPLETED_SUBJECT_DELETE, &[])
        .unwrap();
    store
        .erase_subject_deleted_jobs(WORKSPACE, completed, COMPLETED_SUBJECT_DELETE)
        .unwrap();
    store
        .finish_subject_deletion_record(WORKSPACE, completed, COMPLETED_SUBJECT_DELETE)
        .unwrap();
    let completed_receipt = native
        .finish_subject_deletion(completed, COMPLETED_SUBJECT_DELETE)
        .unwrap();
    assert!(completed_receipt.completed);
    assert_eq!(
        native
            .begin_subject_deletion(completed, COMPLETED_SUBJECT_DELETE)
            .unwrap(),
        completed_receipt
    );
    assert_eq!(
        store
            .subject_permission_policy_state(WORKSPACE, completed)
            .unwrap(),
        (None, None)
    );
}
