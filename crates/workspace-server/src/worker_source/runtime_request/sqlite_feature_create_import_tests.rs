//! Exercise the imported alias through the same catalog admission used before
//! a Subject Body Start can dispatch. The fixture never starts a Runtime.

use std::sync::Arc;

use protocol::feature_initialization::{FeatureInitialization, FeatureInitializations};
use rusqlite::params;
use server_api::{SubjectBodyStartRequest, authorization::SUBJECT_CONVERSATION_PROFILE};
use sha2::{Digest, Sha256};
use subjektiv::{SubjectRole, SubjektivStore, subject_worker_singleton_key};
use subjektiv_api::worker_initialization::{
    FEATURE_ID, ResolvedWorkerConnection, VERSION, WorkerConnectionKind, WorkerConnectionRequest,
};
use worker_runtime::config_bundle::{
    ConfigBundleMetadata, ConfigBundleProvenance, ConfigProfileDescriptor,
};

use super::*;
use crate::{
    FeatureStorage, ServerConfig,
    hosts::{WorkerControlOperation, WorkerSpawnRequest, worker_spawn_create_fingerprint},
    profile_settings::builtin_profile_source_archive,
    worker_source::runtime_request::SubjectBodyStartAdmission,
};

const WORKSPACE: &str = "workspace";
const RUNTIME: &str = "feature-create-runtime";
const OLD_BINDING: &str = "archived-binding";
const CURRENT_BINDING: &str = "test-current-binding";
const ROLE: &str = "Synthetic";

struct Start {
    subject: String,
    operation: WorkerControlOperation,
    worker: RuntimeWorkerRef,
    spawn: WorkerSpawnRequest,
}

struct Archive {
    dir: tempfile::TempDir,
    _storage: FeatureStorage,
    native: SubjektivStore,
    catalog: PathBuf,
    path: PathBuf,
    account: String,
    done: Start,
    alias: WorkerControlOperation,
    unknown: Start,
    removed: Start,
}

fn operation(
    account: &str,
    subject: &str,
    request_id: &str,
    token: Option<String>,
) -> WorkerControlOperation {
    // The fixture represents the dedicated route's serialized public intent,
    // separate from the reservation's semantic WorkerSpawnRequest fingerprint.
    let identity = serde_json::to_vec(&(account, WORKSPACE, subject, request_id)).unwrap();
    let request = SubjectBodyStartRequest {
        request_id: request_id.into(),
        expected_current: None,
        expected_observation_token: token,
    };
    let intent = serde_json::to_vec(&(account, WORKSPACE, subject, &request)).unwrap();
    let digest = |bytes| {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    WorkerControlOperation {
        operation_id: format!("subject-body-start:{}", digest(identity)),
        input_fingerprint: format!("sha256:{}", digest(intent)),
    }
}

fn spawn(subject: &str, bundle: &ConfigBundle) -> WorkerSpawnRequest {
    let singleton = subject_worker_singleton_key(subject).unwrap();
    let request = FeatureInitialization::encode(
        FEATURE_ID,
        VERSION,
        &WorkerConnectionRequest {
            subject_id: subject.into(),
        },
    )
    .unwrap();
    let resolved = FeatureInitialization::encode(
        FEATURE_ID,
        VERSION,
        &ResolvedWorkerConnection {
            workspace_id: WORKSPACE.into(),
            subject_id: Some(subject.into()),
            kind: WorkerConnectionKind::SubjectBody,
        },
    )
    .unwrap();
    let mut spawn: WorkerSpawnRequest = serde_json::from_value(serde_json::json!({
        "intent": {"kind": "workspace_coding"},
        "requested_worker_name": ROLE,
        "singleton_key": singleton,
        "acceptance": {"kind": "run_accepted", "expected_segments": 0},
        "profile": {"kind": "builtin", "value": SUBJECT_CONVERSATION_PROFILE},
    }))
    .unwrap();
    spawn.authorization = Some(
        server_api::launch_policy::WorkerCreationAuthorization::Assignment { assignment: None },
    );
    spawn.feature_connections = FeatureInitializations::new(vec![request]).unwrap();
    spawn.resolved_feature_initialization = FeatureInitializations::new(vec![resolved]).unwrap();
    spawn.resolved_config_bundle = Some(bundle.clone());
    spawn
}

fn fixture(missing_native_state: Option<&str>) -> Archive {
    let dir = tempfile::tempdir().unwrap();
    let catalog = ServerConfig::server_database_path_for_data_dir(dir.path());
    std::fs::create_dir_all(catalog.parent().unwrap()).unwrap();
    let storage = FeatureStorage::for_server_database(&catalog).unwrap();
    let scope = storage.workspace(WORKSPACE).unwrap();
    let registration = SubjektivStore::register(&scope).unwrap();
    let native = SubjektivStore::open(&scope, &registration).unwrap();
    let role = SubjectRole::new(ROLE).unwrap();

    let selector = ProfileSelector::Builtin(SUBJECT_CONVERSATION_PROFILE.into());
    let profile_source_archive = builtin_profile_source_archive(&selector).unwrap();
    let bundle = ConfigBundle {
        metadata: ConfigBundleMetadata {
            id: "feature-create-archive-bundle".into(),
            digest: String::new(),
            workspace_id: WORKSPACE.into(),
            created_at: "t0".into(),
            provenance: ConfigBundleProvenance {
                source: "test".into(),
                detail: None,
            },
        },
        profiles: vec![ConfigProfileDescriptor {
            selector,
            label: None,
        }],
        declarations: vec![],
        prompt_catalog: None,
        profile_source_archive: Some(profile_source_archive),
        profile_source_archive_handle: None,
    }
    .with_computed_digest();

    let mut seeded = None;
    let path = archive_at(&dir, &catalog, |db| {
        db.execute("INSERT INTO workspace_runtime_bindings VALUES
           (?1,?2,'Feature Runtime','http://127.0.0.1:12345','public-feature','fp-feature',?3,'workspace_identity','t0','t0',NULL)",
           [WORKSPACE, RUNTIME, OLD_BINDING]).unwrap();
        db.execute(
            "INSERT INTO subjektiv_memory_settings (workspace_id,language,created_at,updated_at)
          VALUES (?1,'English','t0','t0') ON CONFLICT(workspace_id) DO NOTHING",
            [WORKSPACE],
        )
        .unwrap();
        let account: String = db
            .query_row(
                "SELECT owner_account_id FROM workspaces WHERE workspace_id=?1",
                [WORKSPACE],
                |r| r.get(0),
            )
            .unwrap();
        let store = SqliteWorkspaceStore::open(&catalog).unwrap();
        let make = |state: &str| {
            let subject = if missing_native_state == Some(state) {
                format!("missing-subject-{}", uuid::Uuid::now_v7())
            } else {
                native.create_subject(role.clone()).unwrap().id
            };
            let request_id = format!("feature-create-{state}");
            let operation = operation(&account, &subject, &request_id, None);
            let mut spawn = spawn(&subject, &bundle);
            spawn.resolved_control_operation = Some(operation.clone());
            let request = worker_spawn_create_fingerprint(&spawn).unwrap();
            let reserve = |op: &WorkerControlOperation| {
                store
                    .reserve_feature_worker_launch(
                        WORKSPACE,
                        RUNTIME,
                        &op.operation_id,
                        &op.input_fingerprint,
                        &request,
                        spawn.singleton_key.as_deref(),
                        SUBJECT_CONVERSATION_PROFILE,
                        &bundle,
                        &spawn.resolved_feature_initialization,
                    )
                    .unwrap()
            };
            let reservation = reserve(&operation);
            let worker = RuntimeWorkerRef::new(RUNTIME, reservation.worker_id.to_string());
            let mut alias = None;
            if state == "created" {
                let secondary =
                    self::operation(&account, &subject, "feature-create-second-public-key", None);
                assert_eq!(reserve(&secondary).worker_id, reservation.worker_id);
                assert_ne!(secondary.input_fingerprint, operation.input_fingerprint);
                assert_ne!(request, operation.input_fingerprint);
                alias = Some(secondary);
                db.execute("INSERT INTO worker_plugin_launches (workspace_id,worker_id,runtime_id,plan_id) VALUES (?1,?2,?3,NULL)",
                    params![WORKSPACE, worker.worker_id, RUNTIME]).unwrap();
                db.execute("INSERT INTO worker_registry (workspace_id,runtime_id,worker_id,display_name,profile,retention_state,created_at,updated_at)
                    VALUES (?1,?2,?3,?4,?5,'normal','t0','t0')",
                    params![WORKSPACE, RUNTIME, worker.worker_id, ROLE, SUBJECT_CONVERSATION_PROFILE]).unwrap();
                store
                    .complete_worker_create_reservation(WORKSPACE, reservation.worker_id)
                    .unwrap();
            } else if state == "removed" {
                db.execute("UPDATE worker_create_reservations SET state='removed' WHERE workspace_id=?1 AND worker_id=?2",
                    params![WORKSPACE, worker.worker_id]).unwrap();
            }
            (
                Start {
                    subject,
                    operation,
                    worker,
                    spawn,
                },
                alias,
            )
        };
        let (done, alias) = make("created");
        seeded = Some((
            account.clone(),
            done,
            alias.unwrap(),
            make("reserved").0,
            make("removed").0,
        ));
    });
    let (account, done, alias, unknown, removed) = seeded.unwrap();
    Archive {
        dir,
        _storage: storage,
        native,
        catalog,
        path,
        account,
        done,
        alias,
        unknown,
        removed,
    }
}

#[test]
fn feature_create_archive_rejects_unprovable_aliases_and_conflicting_lifecycle_evidence() {
    let fixture = fixture(None);
    Snapshot::read_with_subjects(&fixture.path, std::slice::from_ref(&fixture.native))
        .expect("valid dedicated Subject Body Start archive");
    let db = Connection::open(&fixture.path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    for (fault, reason) in [
        ("DELETE FROM worker_create_operation_bindings WHERE allocation_key=(SELECT allocation_key FROM worker_create_reservations WHERE state='created')
              AND operation_id=substr(allocation_key,8)", "original root operation"),
        ("UPDATE worker_create_operation_bindings SET operation_id='human-worker:account:key' WHERE operation_id<>substr(allocation_key,8)", "not a dedicated"),
        ("UPDATE worker_create_operation_bindings SET config_bundle_json=config_bundle_json||' ' WHERE operation_id<>substr(allocation_key,8)", "frozen Profile or bundle bytes"),
        ("UPDATE worker_create_reservations SET request_fingerprint=NULL WHERE state='created'", "request fingerprint"),
        ("UPDATE worker_create_reservations SET initialization_binding='changed' WHERE state='removed'", "initialization evidence"),
        ("UPDATE worker_create_reservations SET feature_initialization_json='[]' WHERE state='reserved'", "initialization evidence"),
        ("UPDATE worker_create_operation_bindings SET config_bundle_json='{}'", "config_bundle_json"),
        ("DROP TRIGGER worker_plugin_launch_retained; DELETE FROM worker_plugin_launches", "Plugin evidence"),
        ("INSERT INTO core_worker_execution_grants
            SELECT workspace_id,'collision',allocation_key,runtime_id,worker_id,'{}',NULL,NULL,1
            FROM worker_create_reservations WHERE state='created';
          INSERT INTO core_worker_launch_bindings
            SELECT r.workspace_id,r.allocation_key,b.caller_fingerprint,r.runtime_id,r.worker_id,b.config_bundle_json
            FROM worker_create_reservations r JOIN worker_create_operation_bindings b USING (workspace_id,allocation_key)
            WHERE r.state='created' AND b.operation_id=substr(r.allocation_key,8)", "Core evidence"),
    ] {
        db.execute_batch("SAVEPOINT corruption;").unwrap();
        db.execute_batch(fault).unwrap();
        let error = super::super::feature_create::validate(&db).unwrap_err();
        assert!(error.to_string().contains(reason), "{reason}: {error}");
        db.execute_batch("ROLLBACK TO corruption; RELEASE corruption;").unwrap();
    }
    db.execute_batch("DELETE FROM worker_create_operation_bindings;")
        .unwrap();
    let error = validate_worker_snapshot(&db).unwrap_err();
    assert!(error.to_string().contains("reservation without"), "{error}");
}

#[test]
fn feature_create_archive_requires_active_native_subjects_but_keeps_removed_fences() {
    for state in ["created", "reserved"] {
        let fixture = fixture(Some(state));
        let native = std::slice::from_ref(&fixture.native);
        let root = fixture.dir.path().canonicalize().unwrap();
        subject_import::verify_placement(&root, &fixture.path, native).unwrap();
        let error = Snapshot::read_with_subjects_and_placement(&fixture.path, native, Some(&root))
            .err()
            .expect("a nonterminal reservation references a missing Subject");
        assert!(
            error
                .to_string()
                .contains("native Subject Body Start source is missing or inactive"),
            "{state}: {error}"
        );
    }
    let removed = fixture(Some("removed"));
    let native = std::slice::from_ref(&removed.native);
    assert!(
        removed
            .native
            .subject(&removed.removed.subject)
            .unwrap()
            .is_none()
    );
    let snapshot = Snapshot::read_with_subjects(&removed.path, native)
        .expect("removed operation is historical evidence, not an active Subject");
    let aliases = imported_tables()
        .zip(&snapshot.tables)
        .find(|(table, _)| table.name == "worker_create_operation_bindings")
        .unwrap()
        .1;
    assert_eq!(aliases.len(), 4, "including the removed operation fence");
}

#[tokio::test]
#[ignore = "requires pinned PostgreSQL 17; private socket and a new catalog"]
async fn feature_create_archive_pg_replays_the_same_alias_without_readmission() {
    use SubjectBodyStartAdmission::{Completed, Removed, Unresolved};

    let fixture = fixture(None);
    let native = std::slice::from_ref(&fixture.native);
    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let root = fixture.dir.path().canonicalize().unwrap();
    let bytes = std::fs::read(&fixture.path).unwrap();
    let error =
        PostgresCatalog::import_synthetic_sqlite_workspace(&fixture.path, endpoint(&config))
            .await
            .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("require exactly one original native Subject store per Workspace"),
        "{error}"
    );
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    assert!(
        observer
            .query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    drop(observer);
    driver.await.unwrap().unwrap();
    PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects(
        &fixture.path,
        endpoint(&config),
        &root,
        native,
    )
    .await
    .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace_with_subjects(
        &fixture.path,
        endpoint(&config),
        &root,
        native,
    )
    .await
    .unwrap();
    std::fs::rename(&fixture.catalog, root.join("parked-server.db")).unwrap();
    pg.restart().await;
    let catalog = Arc::new(
        PostgresCatalog::open_for_serve(endpoint(&config), OpenCatalog::Existing, Some(root))
            .await
            .unwrap(),
    );
    let read = |start: &Start, account: &str, binding: &str, op: &WorkerControlOperation| {
        let (subject, account, binding, op) = (
            start.subject.clone(),
            account.to_owned(),
            binding.to_owned(),
            op.clone(),
        );
        let catalog = Arc::clone(&catalog);
        async move {
            catalog
                .read_subject_body_start(
                    WORKSPACE, &account, &subject, RUNTIME, &binding, &op, None,
                )
                .await
        }
    };
    assert!(matches!(
        read(&fixture.done, &fixture.account, OLD_BINDING, &fixture.alias).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));

    // Isolate the product Start admission from the separate Runtime enrollment
    // ceremony: after proving quarantine, model the new binding in this test DB.
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    assert_eq!(observer.execute("UPDATE yoi_catalog.workspace_runtime_bindings SET binding_id=$1 WHERE workspace_id=$2 AND runtime_id=$3", &[&CURRENT_BINDING, &WORKSPACE, &RUNTIME]).await.unwrap(), 1);
    assert_eq!(observer.execute("UPDATE yoi_catalog.legacy_workspace_runtime_bindings SET reauthorized=TRUE WHERE workspace_id=$1 AND runtime_id=$2", &[&WORKSPACE, &RUNTIME]).await.unwrap(), 1);
    let read_current = |start, op| read(start, &fixture.account, CURRENT_BINDING, op);
    for operation in [&fixture.done.operation, &fixture.alias] {
        assert!(matches!(
            read_current(&fixture.done, operation).await.unwrap(),
            Completed
        ));
    }
    let observed = catalog
        .read_subject_body(WORKSPACE, &fixture.account, &fixture.done.subject)
        .await
        .unwrap();
    assert_eq!(observed.lease.unwrap().worker, fixture.done.worker);
    assert_eq!(observed.registered.unwrap().0.worker, fixture.done.worker);
    let changed_input = operation(
        &fixture.account,
        &fixture.done.subject,
        "feature-create-second-public-key",
        Some("changed".into()),
    );
    assert_eq!(changed_input.operation_id, fixture.alias.operation_id);
    assert!(matches!(
        read_current(&fixture.done, &changed_input).await,
        Err(Error::RepositoryConflict(_))
    ));
    assert!(matches!(
        read(
            &fixture.done,
            "former-owner",
            CURRENT_BINDING,
            &fixture.alias
        )
        .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(matches!(
        read(&fixture.done, &fixture.account, OLD_BINDING, &fixture.alias).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(matches!(
        read_current(&fixture.unknown, &fixture.unknown.operation)
            .await
            .unwrap(),
        Unresolved
    ));
    assert!(matches!(
        read_current(&fixture.removed, &fixture.removed.operation)
            .await
            .unwrap(),
        Removed
    ));
    assert!(matches!(
        catalog
            .reserve_subject_body(
                WORKSPACE,
                &fixture.account,
                &fixture.unknown.subject,
                RUNTIME,
                CURRENT_BINDING,
                &fixture.unknown.operation,
                ROLE,
                SUBJECT_CONVERSATION_PROFILE,
                &fixture.unknown.spawn
            )
            .await
            .unwrap(),
        Unresolved
    ));
    let replacement = operation(
        &fixture.account,
        &fixture.unknown.subject,
        "feature-create-replacement",
        None,
    );
    assert_ne!(
        replacement.operation_id,
        fixture.unknown.operation.operation_id
    );
    assert!(matches!(
        catalog
            .reserve_subject_body(
                WORKSPACE,
                &fixture.account,
                &fixture.unknown.subject,
                RUNTIME,
                CURRENT_BINDING,
                &replacement,
                ROLE,
                SUBJECT_CONVERSATION_PROFILE,
                &fixture.unknown.spawn
            )
            .await,
        Err(Error::SubjectBodySuperseded)
    ));
    let wrong_subject = read_current(&fixture.unknown, &fixture.alias).await;
    assert!(matches!(wrong_subject, Err(Error::RepositoryConflict(_))));
    let rows = observer
        .query_one(
            "SELECT
        (SELECT count(*) FROM yoi_catalog.worker_create_operation_bindings),
        (SELECT count(*) FROM yoi_catalog.worker_create_reservations),
        (SELECT state FROM yoi_catalog.worker_create_reservations WHERE worker_id=$1),
        (SELECT count(*) FROM yoi_catalog.core_worker_execution_grants)",
            &[&fixture.unknown.worker.worker_id],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            rows.get::<_, i64>(0),
            rows.get::<_, i64>(1),
            rows.get::<_, &str>(2),
            rows.get::<_, i64>(3)
        ),
        (4, 3, "reserved", 0)
    );
    assert_eq!(std::fs::read(&fixture.path).unwrap(), bytes);
    assert!(!fixture.catalog.exists());
    drop(catalog);
    drop(observer);
    driver.abort();
    pg.stop();
}
