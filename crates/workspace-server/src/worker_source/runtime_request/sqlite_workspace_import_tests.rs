//! Real PG failure controls, without starting product processes.

#[path = "sqlite_legacy_asset_import_tests.rs"]
mod legacy_assets;
#[path = "pg_fixture.rs"]
mod pg_fixture;
#[path = "sqlite_removal_receipt_import_tests.rs"]
mod removal_receipts;
#[path = "sqlite_runtime_jti_cutover_test.rs"]
mod runtime_jti_cutover;
#[path = "sqlite_subject_deletion_import_tests.rs"]
mod subject_deletion;

use std::path::PathBuf;

use tokio_postgres::{Config, NoTls, config::Host};

use super::*;
use crate::{Error, SqliteWorkspaceStore, worker_source::runtime_request::OpenCatalog};

fn archive(fault: &str) -> (tempfile::TempDir, PathBuf) {
    archive_with(|db| db.execute_batch(fault).unwrap())
}

fn archive_with(seed: impl FnOnce(&Connection)) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("source.db");
    let archive = archive_at(&dir, &file, seed);
    (dir, archive)
}

// Keep the source JSON deliberately noncanonical while still using a judgment
// a normal SQLite Server can read. The import must preserve the exact bytes.
const CLOSED_JUDGMENT: &str = r#"{ "operation_key" : "close-01", "previous_closure_operation_key" : null, "action" : { "action" : "close", "reason" : "completed" }, "explanation" : "対照", "references" : [], "author" : "user:rehearsal-admin", "at" : "2025-01-01T00:00:00Z" }"#;

fn archive_at(dir: &tempfile::TempDir, file: &Path, seed: impl FnOnce(&Connection)) -> PathBuf {
    let store = SqliteWorkspaceStore::open(file).unwrap();
    store.setup_hosting_admin("rehearsal-admin", true).unwrap();
    drop(store);
    let db = Connection::open(file).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    db.execute_batch(
        "INSERT INTO workspaces SELECT 'workspace','Rehearsal','active','t0','t0',account_id FROM accounts;
         INSERT INTO workspaces SELECT 'also-rehearsal','Revoked example','active','t0','t0',account_id FROM accounts;",
    ).unwrap();
    db.execute_batch(
        "INSERT INTO workspace_runtime_bindings VALUES
           ('workspace','embedded-worker-runtime','Embedded Runtime','in-process://embedded','public-live','fp-live','generation-2','legacy_server_issuer','t0','t2',NULL),
           ('also-rehearsal','embedded-worker-runtime','Embedded Runtime','in-process://embedded','public-revoked','fp-revoked','generation-4','legacy_server_issuer','t0','t4','t4');
         INSERT INTO workspace_runtime_binding_audit
           SELECT 'workspace','embedded-worker-runtime',account_id,'replaced','fp-prior','fp-live','generation-2','t2' FROM accounts;
         INSERT INTO workspace_runtime_binding_audit
           SELECT 'also-rehearsal','embedded-worker-runtime',account_id,'revoked','fp-revoked',NULL,'generation-4','t4' FROM accounts;
         INSERT INTO worker_mutation_source_proof_jtis VALUES
           ('workspace','embedded-worker-runtime','consumed-current',9999999999,'t2'),
           ('also-rehearsal','embedded-worker-runtime','consumed-expired',1,'t1'),
           ('gone-ws','gone-runtime','consumed-orphan',9999999999,'t3');
         INSERT INTO typed_tickets (workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
         VALUES ('workspace','ticket','test','Original','closed','task','P2','closed',1);
         INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,at,body)
           VALUES ('workspace','ticket',-1,'ticket:-1','comment','t0','current body');
         INSERT INTO workspace_membership_changes VALUES ('workspace','grant-01');
         INSERT INTO workspace_membership_operations
           SELECT 'workspace','grant-01',account_id,'{}','{ \"ok\" : true }','t1' FROM accounts;
         INSERT INTO typed_ticket_case_metadata VALUES ('workspace','ticket','close-01');
         INSERT INTO workspace_resource_key_counters VALUES ('workspace','ticket',5), ('workspace','worker',1);
         INSERT INTO workspace_resource_keys VALUES ('workspace','ticket','ticket',2,'T-2','t0');
         INSERT INTO typed_ticket_service_outbox VALUES (4,
           '00000000000000000000000000000001','workspace','ticket','changed','t0','ticket:-1',
           '0000000000000000000000000000000000000000000000000000000000000001',
           '00000000000000000000000000000001','ticket:-1');
         UPDATE sqlite_sequence SET seq=10 WHERE name='typed_ticket_service_outbox';",
    )
    .unwrap();
    serde_json::from_str::<ticket::TicketCaseHistoryEntry>(CLOSED_JUDGMENT).unwrap();
    db.execute(
        "INSERT INTO typed_ticket_case_history VALUES ('workspace','ticket',0,'close-01','case-fingerprint',?1)",
        [CLOSED_JUDGMENT],
    ).unwrap();
    seed(&db);
    let archive = dir.path().join("archive.db");
    db.execute("VACUUM main INTO ?1", [archive.to_str().unwrap()])
        .unwrap();
    archive
}

fn worker_archive(fault: &str) -> (tempfile::TempDir, PathBuf) {
    archive_with(|db| seed_worker(db, |db| db.execute_batch(fault).unwrap()))
}

fn seed_worker(db: &Connection, seed: impl FnOnce(&Connection)) {
    seed_worker_with_recipient(db, "created", seed);
}

fn seed_worker_with_recipient(db: &Connection, recipient: &str, seed: impl FnOnce(&Connection)) {
    use worker_runtime::config_bundle::{
        ConfigBundleMetadata, ConfigBundleProvenance, ConfigProfileDescriptor,
    };

    let bundle = ConfigBundle {
        metadata: ConfigBundleMetadata {
            id: "original-bundle".into(),
            digest: String::new(),
            workspace_id: "workspace".into(),
            created_at: "t0".into(),
            provenance: ConfigBundleProvenance {
                source: "rehearsal".into(),
                detail: None,
            },
        },
        profiles: vec![ConfigProfileDescriptor {
            selector: ProfileSelector::Builtin("builtin:coder".into()),
            label: None,
        }],
        declarations: vec![],
        prompt_catalog: None,
        profile_source_archive: None,
        profile_source_archive_handle: None,
    }
    .with_computed_digest();
    let bundle_json = serde_json::to_string_pretty(&bundle).unwrap();
    {
        db.execute_batch("INSERT INTO workspace_runtime_bindings VALUES
              ('workspace','external','External','http://127.0.0.1:12345','public-external','fp-external','original','workspace_identity','t0','t1',NULL),
              ('workspace','revoked','Revoked','http://127.0.0.1:12346','public-other','fp-other','revoked-original','workspace_identity','t0','t4','t4');
            UPDATE workspace_resource_key_counters SET next_sequence=5 WHERE workspace_id='workspace' AND resource_kind='worker';
            INSERT INTO workspace_resource_keys VALUES
              ('workspace','worker',hex('external')||':'||hex('unknown'),4,'W-4','t1');
            INSERT INTO worker_registry
              (workspace_id,runtime_id,worker_id,display_name,profile,retention_state,created_at,updated_at)
            VALUES ('workspace','external','unknown','Unknown','builtin:coder','normal','t1','t3');").unwrap();
        db.execute(
            "INSERT INTO workspace_resource_keys VALUES
            ('workspace','worker',hex('external')||':'||hex(?1),1,'W-1','t0')",
            [recipient],
        )
        .unwrap();
        db.execute("INSERT INTO worker_registry
            (workspace_id,runtime_id,worker_id,display_name,profile,retention_state,created_at,updated_at)
            VALUES ('workspace','external',?1,'Created',NULL,'pinned','t0','t2')", [recipient]).unwrap();
        let issuer: String = db
            .query_row("SELECT account_id FROM accounts", [], |r| r.get(0))
            .unwrap();
        for (operation, worker, state, revoked) in [
            ("done", recipient, "created", 1),
            ("failed", "compensated", "removed", 1),
            ("lost", "unknown", "reserved", 0),
        ] {
            db.execute("INSERT INTO worker_create_reservations
                (workspace_id,allocation_key,worker_id,runtime_id,create_fingerprint,state,created_at,updated_at,feature_initialization_json)
                VALUES ('workspace',?1,?2,'external','create',?3,'t0','t4','[ ]')",
                rusqlite::params![operation, worker, state]).unwrap();
            let grant = serde_json::json!({
                "grant_id":operation, "workspace_id":"workspace", "creation_operation_id":operation,
                "runtime_id":"external", "worker_id":worker, "profile":"builtin:coder", "profile_digest":bundle.metadata.digest,
                "assignment":{"grants":[], "exclusions":[], "revoked":false}, "reference_encoding":"feature_sets_v2",
                "issuance_ceiling":null, "source":{"kind":"account", "account_id":issuer},
            });
            db.execute("INSERT INTO core_worker_execution_grants VALUES ('workspace',?1,?1,'external',?2,?3,NULL,NULL,?4)",
                rusqlite::params![operation, worker, serde_json::to_string_pretty(&grant).unwrap(), revoked]).unwrap();
            db.execute("INSERT INTO core_worker_launch_bindings VALUES ('workspace',?1,'caller','external',?2,?3)",
                rusqlite::params![operation, worker, bundle_json]).unwrap();
            db.execute(
                "INSERT INTO worker_plugin_launches VALUES ('workspace',?1,'external',NULL)",
                [worker],
            )
            .unwrap();
        }
        // Only the completed launch needs readable initialization. Keep the
        // unresolved launch's missing evidence as-is (never reconstruct it).
        db.execute_batch("UPDATE worker_create_reservations SET request_fingerprint='caller' WHERE allocation_key='done';").unwrap();
        crate::store::refresh_worker_create_evidence(
            db,
            "workspace",
            &RuntimeWorkerRef::new("external", recipient),
        )
        .unwrap();
        db.execute_batch("UPDATE worker_create_reservations SET singleton_key='only',singleton_generation=1 WHERE allocation_key='failed';
            UPDATE worker_create_reservations SET singleton_key='only',singleton_generation=2 WHERE allocation_key='lost';
            INSERT INTO worker_singleton_owners VALUES ('workspace','only','external','unknown',2,'t0','t4');
            INSERT INTO core_worker_grant_revocations SELECT 'workspace','revoke',account_id,'done' FROM accounts;
            INSERT INTO worker_registry_projection_removals VALUES ('workspace','external','compensated');").unwrap();
        db.execute("INSERT INTO worker_control_grants
                (grant_id,workspace_id,controller_runtime_id,controller_worker_id,subject_runtime_id,subject_worker_id,relation,origin,permissions_json,operation_id,created_at,revoked_at)
            VALUES ('live','workspace','external',?1,'external','unknown','spawned','worker_spawn','[ \"observe\" ]','control-live','t0',NULL),
                   ('revoked','workspace','external',?1,'external','unknown','spawned','worker_spawn','[ \"observe\" ]','control-revoked','t0','t4')", [recipient]).unwrap();
        seed(db);
    }
}

#[test]
fn legacy_worker_snapshot_rejects_invalid_typed_json_and_unmatched_identities() {
    for (sql, reason) in [
        (
            "UPDATE core_worker_execution_grants SET grant_json='{}' WHERE grant_id='done'",
            "core_worker_execution_grants.grant_json",
        ),
        (
            "UPDATE core_worker_execution_grants SET grant_json=json_set(grant_json,'$.worker_id','different') WHERE grant_id='done'",
            "grant provenance or identity",
        ),
        (
            "UPDATE core_worker_launch_bindings SET config_bundle_json='{}' WHERE operation_id='lost'",
            "core_worker_launch_bindings.config_bundle_json",
        ),
        (
            "UPDATE core_worker_launch_bindings SET config_bundle_json=json_set(config_bundle_json,'$.metadata.workspace_id','different') WHERE operation_id='lost'",
            "bundle does not match its grant",
        ),
        (
            "UPDATE core_worker_execution_grants SET creation_operation_id='different' WHERE grant_id='done'",
            "legacy launch relationship",
        ),
        (
            "UPDATE worker_control_grants SET permissions_json='[1]' WHERE grant_id='revoked'",
            "worker_control_grants.permissions_json",
        ),
    ] {
        let (_dir, path) = worker_archive(sql);
        let before = std::fs::read(&path).unwrap();
        let error = Snapshot::read(&path).err().expect("must fail preflight");
        assert!(error.to_string().contains(reason), "{reason}: {error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn legacy_worker_snapshot_rejects_inconsistent_history_before_admission() {
    for (sql, reason) in [
        (
            "DELETE FROM worker_singleton_owners WHERE singleton_key='only'",
            "nonterminal Worker singleton reservation has no matching owner",
        ),
        (
            // The owner still matches a row, but not the unresolved successor.
            "UPDATE worker_singleton_owners SET generation=1,worker_id='compensated' WHERE singleton_key='only'",
            "nonterminal Worker singleton reservation has no matching owner",
        ),
        (
            "UPDATE core_worker_execution_grants SET revoked=0 WHERE grant_id='done'",
            "revocation receipt contradicts the grant state",
        ),
        (
            "UPDATE workspace_resource_keys SET resource_id=hex('external')||':'||hex('different') WHERE resource_key='W-1'",
            "completed Worker has no matching registration or resource key",
        ),
        (
            "DELETE FROM worker_control_grants; DELETE FROM worker_registry WHERE worker_id='created'",
            "completed Worker has no matching registration or resource key",
        ),
        (
            "UPDATE worker_create_reservations SET request_fingerprint=NULL WHERE allocation_key='done'",
            "completed Worker has missing or invalid Feature initialization evidence",
        ),
        (
            "UPDATE worker_create_reservations SET feature_initialization_json=NULL WHERE allocation_key='done'",
            "completed Worker has missing or invalid Feature initialization evidence",
        ),
        (
            "UPDATE worker_create_reservations SET initialization_binding=NULL WHERE allocation_key='done'",
            "completed Worker has missing or invalid Feature initialization evidence",
        ),
        (
            // Keep the two fingerprints equal but invalidate the saved initialization binding.
            "UPDATE worker_create_reservations SET request_fingerprint='different request' WHERE allocation_key='done';
             UPDATE core_worker_launch_bindings SET caller_fingerprint='different request' WHERE operation_id='done'",
            "completed Worker has missing or invalid Feature initialization evidence",
        ),
        (
            // Leave the reservation and its initialization binding intact.
            "UPDATE core_worker_launch_bindings SET caller_fingerprint='different caller' WHERE operation_id='done'",
            "completed Worker caller fingerprint differs from its reservation",
        ),
    ] {
        let (_dir, path) = worker_archive(sql);
        let before = std::fs::read(&path).unwrap();
        let error = Snapshot::read(&path).err().expect("must fail preflight");
        assert!(error.to_string().contains(reason), "{sql}: {error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn legacy_worker_facts_and_marker_membership_reconcile_without_native_launch() {
    // Make the completed operation readable and give it a valid singleton owner.
    let (_dir, path) = worker_archive(
        "UPDATE core_worker_grant_revocations SET grant_id='failed' WHERE grant_id='done';
         UPDATE core_worker_execution_grants SET revoked=0 WHERE grant_id='done';
         UPDATE worker_create_reservations SET singleton_key='created-only',singleton_generation=1 WHERE allocation_key='done';
         INSERT INTO worker_singleton_owners VALUES ('workspace','created-only','external','created',1,'t0','t4');",
    );
    let before = std::fs::read(&path).unwrap();
    let state = Snapshot::read(&path).expect("valid legacy Worker archive");
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);

    for (sql, table) in [
        (
            "DELETE FROM yoi_catalog.legacy_workspace_runtime_bindings WHERE runtime_id='revoked'",
            "legacy_workspace_runtime_bindings",
        ),
        (
            "UPDATE yoi_catalog.legacy_workspace_runtime_bindings SET reauthorized=TRUE WHERE runtime_id='external'",
            "legacy_workspace_runtime_bindings",
        ),
        (
            "UPDATE yoi_catalog.legacy_workspace_runtime_bindings SET reauthorized=TRUE WHERE runtime_id='revoked'",
            "legacy_workspace_runtime_bindings",
        ),
        (
            "UPDATE yoi_catalog.legacy_core_worker_launch_bindings SET config_bundle_json=trim(config_bundle_json)||' ' WHERE operation_id='lost'",
            "legacy_core_worker_launch_bindings",
        ),
        (
            "UPDATE yoi_catalog.worker_create_reservations SET state='created' WHERE allocation_key='lost'",
            "worker_create_reservations",
        ),
        (
            "DELETE FROM yoi_catalog.worker_plugin_launches WHERE worker_id='unknown'",
            "worker_plugin_launches",
        ),
    ] {
        let error = state
            .import(endpoint(&config), async |tx| {
                tx.execute(sql, &[]).await.map_err(unavailable)?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("comparison mismatch in {table}")),
            "{error}"
        );
        assert!(
            observer
                .query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
                .await
                .unwrap()
                .get::<_, bool>(0)
        );
    }

    PostgresCatalog::import_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    for runtime in ["external", "revoked"] {
        let update = "UPDATE yoi_catalog.legacy_workspace_runtime_bindings SET reauthorized=$1 WHERE runtime_id=$2";
        assert_eq!(
            observer.execute(update, &[&true, &runtime]).await.unwrap(),
            1
        );
        let error = PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("comparison mismatch in legacy_workspace_runtime_bindings"),
            "{error}"
        );
        assert_eq!(
            observer.execute(update, &[&false, &runtime]).await.unwrap(),
            1
        );
    }
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    let row = observer.query_one(
        "SELECT
            (SELECT array_agg(runtime_id::text ORDER BY runtime_id) FROM yoi_catalog.legacy_workspace_runtime_bindings),
            (SELECT count(*) FROM yoi_catalog.core_worker_launch_bindings),
            (SELECT count(*) FROM yoi_catalog.worker_plugin_launches WHERE plan_id IS NULL),
            (SELECT next_sequence FROM yoi_catalog.workspace_resource_key_counters WHERE resource_kind='worker'),
            (SELECT state FROM yoi_catalog.worker_create_reservations WHERE allocation_key='lost'),
            (SELECT resource_key FROM yoi_catalog.workspace_resource_keys WHERE resource_id='65787465726E616C:756E6B6E6F776E')", &[],
    ).await.unwrap();
    assert_eq!(row.get::<_, Vec<String>>(0), ["external", "revoked"]);
    assert_eq!(row.get::<_, i64>(1), 0);
    assert_eq!(row.get::<_, i64>(2), 3);
    assert_eq!(row.get::<_, i64>(3), 5);
    assert_eq!(row.get::<_, &str>(4), "reserved");
    assert_eq!(row.get::<_, &str>(5), "W-4");
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    let issuer: String = observer
        .query_one("SELECT account_id FROM yoi_catalog.accounts", &[])
        .await
        .unwrap()
        .get(0);
    // Read only; do not dispatch or resend a create, even for the reserved row.
    let (worker, key, singleton) = catalog
        .read_legacy_worker_creation(
            "workspace",
            &issuer,
            "done",
            "caller",
            "external",
            Some("created-only"),
        )
        .await
        .unwrap()
        .expect("matching singleton can read the completed legacy operation");
    assert_eq!(worker.worker, RuntimeWorkerRef::new("external", "created"));
    assert_eq!(key, "W-1");
    assert_eq!(singleton.as_deref(), Some("created-only"));
    for requested_singleton in [None, Some("different")] {
        let error = catalog
            .read_legacy_worker_creation(
                "workspace",
                &issuer,
                "done",
                "caller",
                "external",
                requested_singleton,
            )
            .await
            .expect_err("a singleton mismatch must be an error, not a replay or a new dispatch");
        assert!(
            matches!(error, Error::RepositoryConflict(ref reason) if reason.contains("already bound to different input")),
            "{requested_singleton:?}: {error}"
        );
    }
    let error = catalog
        .read_legacy_worker_creation(
            "workspace",
            &issuer,
            "lost",
            "caller",
            "external",
            Some("only"),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("not confirmed created"),
        "{error}"
    );
    assert!(
        catalog
            .list_startup_bindings("workspace")
            .await
            .unwrap()
            .iter()
            .all(|b| b.runtime_id != "external")
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    drop(observer);
    driver.abort();
    fixture.stop();
}

fn endpoint(config: &Config) -> CatalogEndpoint<'_> {
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("fixture requires a private socket")
    };
    CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id: uuid::Uuid::from_u128(1),
    }
}

// A create receipt may outlive the registration. No join to the current
// Workdir, checkout or Runtime binding is allowed during conversion.
const WORKDIR_CREATE_HISTORY: &str = "INSERT INTO workdir_create_operations
    (workspace_id, operation_id, request_fingerprint, repository_id, resolved_runtime_id,
     config_projection_digest, working_directory_id, state, created_at, updated_at)
    VALUES ('workspace','create','fingerprint','repository','external','config','gone','succeeded','t0','t1');";

// Complement the unmodified product archive with a separate fixture that
// populates all six Workdir tables, including retained managed operations.
// Compare them from a fresh connection and read the inventory after reopening.
#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn workdir_six_tables_preserve_saved_authority_boundaries() {
    let (_dir, path) = worker_archive(&format!(
        r#"{WORKDIR_CREATE_HISTORY}
        INSERT INTO repositories (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
        VALUES ('workspace','repository','repo','git','https://example.invalid/workdir','t0','t0','https','https://example.invalid/workdir','fp');
        INSERT INTO workdir_registry (workspace_id,workdir_id,source_kind,runtime_id,repository_id,creation_selector,creation_ref,creation_tree,current_selector,current_ref,current_tree,materialization_status,cleanliness,created_at,updated_at,observed_at_epoch_seconds)
        VALUES ('workspace','occupied','repository','external','repository','refs/heads/main','old-ref','old-tree',NULL,'current-ref','current-tree','present','clean','t0','t2',4294967297),
               ('workspace','unlinked','repository','external','repository',NULL,NULL,NULL,NULL,NULL,NULL,'present','unknown','t0','t4',NULL),
               ('workspace','reserved','repository','external','repository',NULL,NULL,NULL,NULL,NULL,NULL,'present','unknown','t0','t4',NULL),
               ('workspace','removing','repository','external','repository',NULL,NULL,NULL,NULL,NULL,NULL,'present','unknown','t0','t4',NULL);
        INSERT INTO workdir_create_operations
            (workspace_id,operation_id,request_fingerprint,repository_id,resolved_runtime_id,config_projection_digest,working_directory_id,state,created_at,updated_at)
        VALUES ('workspace','create-pending','create-fp','repository','external','config','creating','pending','t4','t4');
        INSERT INTO worker_workdir_links (workspace_id,runtime_id,worker_id,workdir_id,alias,linked_at,unlinked_at,connection_id,capabilities)
        VALUES ('workspace','external','created','occupied','live','t0',NULL,'connection-present','read_only'),
               ('workspace','external','created','unlinked','prior','t0','t3','connection-revoked','read_command');
        INSERT INTO worker_workdir_attachment_reservations VALUES ('workspace','reserved','reservation','t4');
        INSERT INTO workdir_removal_operations (workspace_id,operation_id,request_fingerprint,workdir_id,runtime_id,repository_id,materialization_fingerprint,source_actor,reason,state,attempt_id,retryable,disposition,failure_category,attempt_owner_pid,attempt_owner_start_marker,created_at,updated_at,completed_at)
        VALUES ('workspace','remove-gone','fp-removed','gone','external','repository','materialization-fp','actor','reason','completed','old-attempt',0,'removed',NULL,NULL,NULL,'t1','t2','t2'),
               ('workspace','remove-pending','fp-pending','removing','external','repository','materialization-fp','actor','reason','pending','pending-attempt',1,NULL,NULL,17,4294967298,'t4','t5',NULL);
        INSERT INTO managed_worker_workdir_operations VALUES ('workspace','managed','account:fixture',
                '{{"operation_id":"managed","target":{{"runtime_id":"external","worker_id":"unknown"}},"alias":"work","expected_connection":null,"desired":{{"working_directory_id":"unlinked","capabilities":"read_only"}}}}',
                '{{"request_id":"child","expected_generation":"saved-generation","logical_workdir_attachments":[]}}',
                '{{ "state": "unknown", "reason": "outcome not saved" }}');"#,
    ));
    let before = std::fs::read(&path).unwrap();
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    PostgresCatalog::import_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    let source = open_archive(&path).unwrap();
    let account: String = source
        .query_row(
            "SELECT owner_account_id FROM workspaces WHERE workspace_id='workspace'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    for _ in 0..2 {
        let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
            .await
            .unwrap();
        let entries = catalog
            .list_repository_workdirs("workspace", &account, 200)
            .await
            .unwrap();
        assert_eq!(entries.len(), 4);
        let occupied = entries
            .iter()
            .find(|e| e.record.workdir_id == "occupied")
            .unwrap();
        assert_eq!(occupied.occupied_by.as_ref().unwrap().worker_id, "created");
        assert_eq!(occupied.record.creation_ref.as_deref(), Some("old-ref"));
        assert_eq!(occupied.record.current_ref.as_deref(), Some("current-ref"));
        let unlinked = entries
            .iter()
            .find(|e| e.record.workdir_id == "unlinked")
            .unwrap();
        assert!(unlinked.occupied_by.is_none());
        assert!(
            catalog
                .list_startup_bindings("workspace")
                .await
                .unwrap()
                .iter()
                .all(|b| b.runtime_id != "external")
        );
    }
    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let row = db.query_one("SELECT
        (SELECT revoked FROM yoi_catalog.core_worker_execution_grants WHERE grant_id='done'),
        (SELECT count(*) FROM yoi_catalog.core_worker_grant_revocations WHERE grant_id='done'),
        (SELECT connection_id FROM yoi_catalog.worker_workdir_links WHERE workdir_id='unlinked' AND unlinked_at='t3'),
        (SELECT attempt_owner_start_marker FROM yoi_catalog.workdir_removal_operations WHERE operation_id='remove-pending' AND state='pending'),
        (SELECT state_json FROM yoi_catalog.managed_worker_workdir_operations WHERE operation_id='managed')", &[]).await.unwrap();
    assert_eq!(row.get::<_, i32>(0), 1);
    assert_eq!(row.get::<_, i64>(1), 1);
    assert_eq!(row.get::<_, &str>(2), "connection-revoked");
    assert_eq!(row.get::<_, i64>(3), 4_294_967_298);
    assert_eq!(
        row.get::<_, &str>(4),
        r#"{ "state": "unknown", "reason": "outcome not saved" }"#
    );
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    drop(db);
    driver.await.unwrap().unwrap();
    fixture.stop();
}

#[test]
fn unsupported_workdir_credential_or_column_is_not_silently_discarded() {
    for (sql, reason) in [
        (
            "INSERT INTO workdir_create_credential_candidates VALUES ('workspace','create',0,'primary','ssh','fingerprint');",
            "SQLite Workdir credential candidates lack consistent SSH evidence",
        ),
        (
            "UPDATE workdir_create_operations SET source_uri='unrepresentable' || char(0);",
            "unrepresentable SQLite value in workdir_create_operations.source_uri",
        ),
    ] {
        let (_dir, path) = archive(&format!("{WORKDIR_CREATE_HISTORY}{sql}"));
        let error = Snapshot::read(&path).err().expect("must fail preflight");
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
}

#[test]
fn unsupported_rows_and_other_allocator_history_never_get_dropped() {
    for (sql, reason) in [
        (
            "UPDATE workspace_resource_key_counters SET next_sequence=9223372036854775807 WHERE resource_kind='worker'",
            "invalid Workspace resource key allocation state",
        ),
        (
            "INSERT INTO workspace_resource_keys VALUES ('workspace','worker','72756E74696D65:776F726B6572',1,'W-1','t0')",
            "invalid Workspace resource key allocation state",
        ),
        (
            "DELETE FROM workspace_resource_key_counters WHERE resource_kind='worker';
             INSERT INTO workspace_resource_keys VALUES ('workspace','worker','72756E74696D65:776F726B6572',1,'W-1','t0')",
            "invalid Workspace resource key allocation state",
        ),
        (
            "UPDATE workspace_resource_key_counters SET next_sequence=9 WHERE resource_kind='worker';
             INSERT INTO workspace_resource_keys VALUES ('workspace','worker','72756E74696D65:776F726B6572',1,'W-2','t0')",
            "unsupported Worker resource key spelling",
        ),
        (
            "INSERT INTO workspace_resource_key_counters VALUES ('workspace','objective',1)",
            "unsupported resource allocation other than Ticket or Worker",
        ),
        (
            "INSERT INTO worker_create_reservations (workspace_id,allocation_key,worker_id,runtime_id,create_fingerprint,state,created_at,updated_at)
             VALUES ('workspace','op','worker','embedded-worker-runtime','fingerprint','reserved','t0','t1')",
            "unsupported SQLite Worker reservation without a matching legacy launch",
        ),
        (
            "INSERT INTO workspace_worker_retention_policy_snapshots
             VALUES ('workspace','bad'||char(0)||'id','digest','archive','tombstone','forever',NULL,'purge',NULL,'t0')",
            "unrepresentable SQLite value in workspace_worker_retention_policy_snapshots.policy_id",
        ),
        (
            "INSERT INTO workspace_worker_retention_policy_snapshots
             VALUES ('workspace',CAST(x'80' AS TEXT),'digest','archive','tombstone','forever',NULL,'purge',NULL,'t0')",
            "unrepresentable SQLite value in workspace_worker_retention_policy_snapshots.policy_id",
        ),
        (
            "UPDATE workspace_worker_retention_policy_snapshots SET archive_retention_kind='for_seconds', archive_retention_seconds=1.5 WHERE workspace_id='workspace'",
            "unrepresentable SQLite value in workspace_worker_retention_policy_snapshots.archive_retention_seconds",
        ),
        (
            "UPDATE workspace_worker_retention_policy_snapshots SET diagnostics_disposition='retain' WHERE workspace_id='workspace'",
            "unsupported SQLite Worker retention duration",
        ),
        (
            "INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,
             request_json,intent_fingerprint,state,current_attempt,created_at,updated_at)
             VALUES ('workspace','retained-job','fixture','digest','input','{}','intent','pending',1,'t0','t0')",
            "SQLite Backend Job current attempt or recording Host does not match its history",
        ),
        (
            "UPDATE workspace_runtime_bindings SET authentication_mode='workspace_identity'",
            "unsupported SQLite Runtime binding identity or mode",
        ),
        (
            "INSERT INTO notification_sources VALUES
             (1,'workspace','ticket','unrouted','conversation_subject','','comment','author',NULL,'{}')",
            "unsupported unsettled SQLite Ticket notification",
        ),
        (
            "INSERT INTO notification_sources VALUES
             (1,'workspace','ticket','pending','conversation_subject','','comment','author',NULL,'{}');
             INSERT INTO notification_decisions VALUES (1,'workspace','delivery','deliver','attention','attention',0)",
            "unsupported unsettled SQLite Ticket notification",
        ),
        (
            "INSERT INTO notification_sources VALUES
             (1,'workspace','ticket','source','conversation_subject','','comment','author',NULL,'{}');
             INSERT INTO notification_decisions VALUES (1,'also-rehearsal','delivery','suppress','explicit','attention',0)",
            "notification decision belongs to a different Workspace than its source",
        ),
        (
            "UPDATE typed_tickets SET workflow_state_explicit=2",
            "unrepresentable SQLite value in typed_tickets.workflow_state_explicit",
        ),
        (
            "INSERT INTO workspace_signing_identity_provisioning_operations VALUES ('op','fingerprint','workspace_create','future','key','ref','actor','pending','t0',NULL)",
            "unsupported pending Workspace signing material",
        ),
    ] {
        let (_dir, path) = archive(sql);
        let error = Snapshot::read(&path).err().expect("must fail preflight");
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
}

#[test]
fn lifecycle_scan_state_still_blocks_workspace_import() {
    let (_dir, source) = worker_archive(
        r#"INSERT INTO worker_lifecycle_scan_offers VALUES ('workspace','live',7,'{"marker":1}',NULL)"#,
    );
    let original = std::fs::read(&source).unwrap();
    let error = Snapshot::read(&source)
        .err()
        .expect("must reject the live scan cursor");
    assert!(
        error
            .to_string()
            .contains("unsupported nonempty SQLite table: worker_lifecycle_scan_offers"),
        "{error}"
    );
    assert_eq!(std::fs::read(&source).unwrap(), original);
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn diagnostic_archives_preserve_history_and_empty_watermark_after_restart() {
    let (_dir, source) = archive(
        "INSERT INTO worker_orphan_diagnostics VALUES ('orphan','workspace','gone-runtime','gone-worker','orphan','詳細','t0');
         INSERT INTO worker_registry_projection_diagnostics VALUES (83,'gone-ws','gone-runtime','gone-worker','reason','t0');
         DELETE FROM worker_registry_projection_diagnostics;
         INSERT INTO workspace_runtime_binding_verification_archive VALUES ('workspace','gone-runtime','old-binding','verified',NULL,'fp','trust','t0');
         INSERT INTO workspace_runtime_verification_archive VALUES ('workspace','gone-runtime','old-binding','key','fp','trust','runtime-fp','challenge','verified','saved',NULL,'t0');",
    );
    let original = std::fs::read(&source).unwrap();
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    PostgresCatalog::import_sqlite_archive(&source, endpoint(&config))
        .await
        .unwrap();
    fixture.restart().await;
    drop(
        PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
            .await
            .unwrap(),
    );
    PostgresCatalog::verify_sqlite_archive(&source, endpoint(&config))
        .await
        .unwrap();
    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let result = db.query_one("SELECT
        (SELECT sqlite_high_watermark FROM yoi_catalog.legacy_projection_diagnostic_allocator),
        (SELECT count(*) FROM yoi_catalog.worker_registry_projection_diagnostics),
        (SELECT count(*) FROM yoi_catalog.workspace_runtime_bindings WHERE runtime_id='gone-runtime'),
        (SELECT count(*) FROM yoi_catalog.worker_registry WHERE worker_id='gone-worker')", &[]).await.unwrap();
    assert_eq!(
        (
            result.get::<_, i64>(0),
            result.get::<_, i64>(1),
            result.get::<_, i64>(2),
            result.get::<_, i64>(3)
        ),
        (83, 0, 0, 0)
    );
    assert_eq!(std::fs::read(&source).unwrap(), original);
    drop(db);
    driver.abort();
    fixture.stop();
}

#[test]
fn drive_audit_watermark_survives_missing_row_and_does_not_seed_an_unused_allocator() {
    let (_dir, path) = archive("");
    assert_eq!(Snapshot::read(&path).unwrap().drive_grant_watermark, None);
    let (_dir, path) = archive("INSERT INTO workspace_drive_grants
       VALUES ('workspace',17,'removed-runtime','removed-worker','read_only',1,'historical-actor','created','server:worker-removal','revoked');
       DELETE FROM workspace_drive_grants WHERE grant_id=17;");
    assert_eq!(
        Snapshot::read(&path).unwrap().drive_grant_watermark,
        Some(17)
    );
}

fn seed_personal_notice(db: &Connection) {
    use sha2::{Digest, Sha256};
    use ticket::{TicketConversationComment, TicketConversationPrincipal};

    let author = TicketConversationPrincipal::User {
        account_id: "author".into(),
    };
    let recipient = TicketConversationPrincipal::User {
        account_id: "recipient".into(),
    };
    let input = TicketConversationComment {
        operation_key: "fixture-post".into(),
        body: "Original personal notice fixture".into(),
        mentions: vec![recipient.clone()],
        reply_to: None,
        author: Some(author.clone()),
    };
    let digest = |bytes: String| {
        Sha256::digest(bytes.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let original = serde_json::to_string(&input).unwrap();
    let source_digest =
        digest(serde_json::to_string(&("workspace", "ticket", "ticket:0", &recipient)).unwrap());
    let facts = serde_json::json!({
        "principal_kind": "user", "principal_id": "recipient", "runtime_id": null,
        "worker_id": null, "status": null, "case_state": "open", "released": false,
        "conversation": {"post_ref": "ticket:0", "original_digest": digest(original.clone())},
    });
    db.execute_batch("INSERT INTO typed_ticket_events
        (workspace_id,ticket_id,event_index,event_ref,kind,author,at,body)
        VALUES ('workspace','ticket',0,'ticket:0','comment','user:author','t0','Original personal notice fixture');
        INSERT INTO typed_ticket_event_references VALUES ('workspace','ticket',0,0,'mention_user','recipient');")
        .unwrap();
    db.execute(
        "INSERT INTO typed_ticket_event_attributes VALUES
        ('workspace','ticket',0,'operation_key','fixture-post'),
        ('workspace','ticket',0,'conversation_author',?1),
        ('workspace','ticket',0,'conversation_comment_input',?2)",
        rusqlite::params![serde_json::to_string(&author).unwrap(), original],
    )
    .unwrap();
    let source = format!("conversation-user-post:{source_digest}");
    db.execute(
        "INSERT INTO notification_sources VALUES
        (9,'workspace','ticket',?1,'conversation_user','','comment','user:author',0,?2)",
        rusqlite::params![source, facts.to_string()],
    )
    .unwrap();
    db.execute("INSERT INTO notification_decisions VALUES (9,'workspace',?1,'deliver','attention','attention',0)",
        [format!("conversation-user-notification:{source_digest}")]).unwrap();
    db.execute(
        r#"INSERT INTO user_notifications VALUES
        (3,'workspace','recipient','ticket_user_mention',?1,
        '{"kind":"ticket_post","ticket_id":"ticket","event_ref":"ticket:0"}','t0',NULL)"#,
        [source],
    )
    .unwrap();
    db.execute_batch("UPDATE user_notifications SET read_at='t1' WHERE id=3;")
        .unwrap();
}

#[test]
fn personal_notice_preflight_rejects_missing_receipts_and_cross_recipient_changes() {
    for (fault, expected) in [
        (
            "DELETE FROM user_notifications",
            "unsupported unsettled SQLite Ticket notification",
        ),
        (
            "UPDATE user_notification_changes SET account_id='another-user' WHERE sequence=1",
            "SQLite User notification change scope or sequence mismatch",
        ),
        (
            "DELETE FROM user_notification_changes WHERE sequence=2",
            "SQLite User notification change history mismatch",
        ),
    ] {
        let (_dir, path) = archive_with(|db| {
            seed_personal_notice(db);
            db.execute_batch(fault).unwrap();
        });
        let error = Snapshot::read(&path).err().expect("unsupported archive");
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn faults_roll_back_catalog_and_existing_database_is_never_overwritten() {
    // The highest surviving Worker key is not the allocator's high-water mark.
    let (_dir, path) = archive_with(|db| {
        seed_personal_notice(db);
        db.execute_batch(&format!(
        "{WORKDIR_CREATE_HISTORY}
         INSERT INTO user_notifications VALUES (22,'workspace','deleted-recipient','ticket_user_mention','removed-source',
           '{{}}','t0',NULL);
         UPDATE user_notifications SET read_at='t2' WHERE id=22;
         DELETE FROM user_notifications WHERE id=22;
         INSERT INTO typed_ticket_event_references VALUES ('workspace','ticket',-1,0,'ticket','historical-target');
         UPDATE typed_ticket_events SET edited_at='t1' WHERE workspace_id='workspace' AND ticket_id='ticket' AND event_index=-1;
         INSERT INTO typed_ticket_content_changes VALUES
           ('00000000000000000000000000000002','workspace','ticket','content_edit',NULL,'t1',0,1,0,'ticket:-1'),
           ('00000000000000000000000000000003','workspace','ticket','content_edit',NULL,'t2',1,0,0,NULL);
         INSERT INTO typed_ticket_service_outbox VALUES
           (5,'00000000000000000000000000000004','workspace','ticket','changed','t1',
             '00000000000000000000000000000002',printf('%064d',1),
             '00000000000000000000000000000004','00000000000000000000000000000002'),
           (6,'00000000000000000000000000000005','workspace','ticket','changed','t2',
             '00000000000000000000000000000003',printf('%064d',2),
             '00000000000000000000000000000005','00000000000000000000000000000003');
         INSERT INTO typed_ticket_artifacts VALUES ('workspace','ticket','evidence.bin',X'00FF017F');
         INSERT INTO ticket_objective_origins VALUES ('workspace','retired','ticket','O-1','done','t0','t1');
         INSERT INTO typed_ticket_legacy_workflow_snapshot VALUES ('workspace','ticket','{{\"workflow_state\":\"queued\",\"workflow_state_explicit\":true,\"status\":\"open\",\"queued_by\":null,\"queued_at\":null,\"resolution\":null}}');
         INSERT INTO typed_ticket_related_workers VALUES
           ('workspace','history','ticket','removed-runtime','removed-worker','old-actor','t0','{{\"kind\":\"historical\"}}',NULL,NULL,NULL);
         INSERT INTO notification_sources VALUES
           (7,'workspace','ticket','post-source','conversation_subject','','comment','author',-1,'{{\"principal_kind\":\"subject\"}}');
         INSERT INTO notification_decisions VALUES (7,'workspace','delivery','suppress','explicit','attention',4);
         UPDATE sqlite_sequence SET seq=15 WHERE name='notification_sources';
         UPDATE workspace_resource_key_counters SET next_sequence=9 WHERE resource_kind='worker';
         INSERT INTO workspace_resource_keys VALUES ('workspace','worker','72756E74696D65:776F726B6572',1,'W-1','t0');
         INSERT INTO workspace_resource_key_counters VALUES ('also-rehearsal','worker',13);
         INSERT INTO workspace_drive_grants
         VALUES ('workspace',5,'removed-runtime','removed-worker','read_only',1,'original','t0','server:worker-removal','t1'),
                ('workspace',17,'another-removed-runtime','removed-worker','read_write',1,'original','t1','original','t2');
         DELETE FROM workspace_drive_grants WHERE grant_id=17;",
        )).unwrap();
    });
    let archive_bytes = std::fs::read(&path).unwrap();
    let state = Snapshot::read(&path).expect("valid source archive");
    assert_eq!(state.outbox_next, 11);
    assert_eq!(state.notification_next, 16);
    assert_eq!(state.user_notification_next, 23);
    assert_eq!(state.user_notification_change_next, 5);
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);

    for (sql, mismatch) in [
        (
            "DELETE FROM yoi_catalog.user_notification_changes WHERE sequence=2",
            Some("user_notification_changes"),
        ),
        (
            "ALTER SEQUENCE yoi_catalog.user_notifications_id_seq RESTART WITH 4",
            Some("User notification allocator"),
        ),
        (
            "ALTER SEQUENCE yoi_catalog.user_notification_changes_sequence_seq RESTART WITH 3",
            Some("User notification change allocator"),
        ),
        (
            "UPDATE yoi_catalog.typed_ticket_artifacts SET content=decode('00ff01','hex')",
            Some("typed_ticket_artifacts"),
        ),
        (
            "UPDATE yoi_catalog.notification_decisions SET last_offered=0",
            Some("notification_decisions"),
        ),
        (
            "ALTER SEQUENCE yoi_catalog.notification_sources_sequence_seq RESTART WITH 8",
            Some("notification source allocator"),
        ),
        (
            "UPDATE yoi_catalog.typed_ticket_event_references SET target='wrong-history'",
            Some("typed_ticket_event_references"),
        ),
        (
            "DELETE FROM yoi_catalog.typed_ticket_content_changes WHERE source_event_ref IS NULL",
            Some("typed_ticket_content_changes"),
        ),
        (
            "UPDATE yoi_catalog.legacy_drive_grant_allocator SET sqlite_high_watermark=5",
            Some("legacy Drive grant allocator"),
        ),
        (
            "UPDATE yoi_catalog.workspace_drive_grants SET revoked_by='different' WHERE grant_id=5",
            Some("workspace_drive_grants"),
        ),
        (
            "UPDATE yoi_catalog.workdir_create_operations SET working_directory_id='replacement' WHERE operation_id='create'",
            Some("workdir_create_operations"),
        ),
        (
            "DELETE FROM yoi_catalog.worker_mutation_source_proof_jtis WHERE jti='consumed-orphan'",
            Some("worker_mutation_source_proof_jtis"),
        ),
        (
            "UPDATE yoi_catalog.workspace_worker_retention_policy_snapshots SET created_at='wrong-time' WHERE workspace_id='workspace'",
            Some("workspace_worker_retention_policy_snapshots"),
        ),
        (
            "UPDATE yoi_catalog.workspace_resource_key_counters SET next_sequence=2 WHERE resource_kind='worker'",
            Some("workspace_resource_key_counters"),
        ),
        (
            "DELETE FROM yoi_catalog.workspace_resource_keys WHERE resource_kind='worker'",
            Some("workspace_resource_keys"),
        ),
        (
            "UPDATE yoi_catalog.workspace_resource_keys SET sequence=0 WHERE resource_kind='worker'",
            None,
        ),
        (
            "UPDATE yoi_catalog.workspace_worker_retention_policy_snapshots SET diagnostics_disposition='retain' WHERE workspace_id='workspace'",
            None,
        ),
        (
            "UPDATE yoi_catalog.workspace_membership_operations SET receipt_json='{}'",
            Some("workspace_membership_operations"),
        ),
        (
            "INSERT INTO yoi_catalog.typed_ticket_case_history
             VALUES ('workspace','ticket',1,'extra','case-fingerprint','{}')",
            Some("typed_ticket_case_history"),
        ),
        (
            "UPDATE yoi_catalog.typed_tickets SET workflow_state='impossible'",
            None,
        ),
    ] {
        let error = state
            .import(endpoint(&config), async |tx| {
                tx.execute(sql, &[]).await.map_err(unavailable)?;
                Ok(())
            })
            .await
            .unwrap_err();
        if let Some(table) = mismatch {
            assert!(
                error
                    .to_string()
                    .contains(&format!("comparison mismatch in {table}")),
                "{error}"
            );
        } else {
            assert!(matches!(error, Error::DbExecutorUnavailable));
        }
        assert!(
            observer
                .query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
                .await
                .unwrap()
                .get::<_, bool>(0)
        );
        assert!(
            matches!(PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing).await, Err(Error::Config(reason)) if reason.contains("not initialized"))
        );
    }

    PostgresCatalog::import_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    let notification = observer.query_one("SELECT s.sequence,d.disposition,d.last_offered,a.last_value,a.is_called
        FROM yoi_catalog.notification_sources s JOIN yoi_catalog.notification_decisions d ON d.source_sequence=s.sequence
        CROSS JOIN yoi_catalog.notification_sources_sequence_seq a WHERE s.sequence=7", &[]).await.unwrap();
    assert_eq!(
        (
            notification.get::<_, i64>(0),
            notification.get::<_, &str>(1),
            notification.get::<_, i64>(2),
            notification.get::<_, i64>(3),
            notification.get::<_, bool>(4)
        ),
        (7, "suppress", 4, 16, false)
    );
    let saved = observer
        .query_one("SELECT id,read_at FROM yoi_catalog.user_notifications", &[])
        .await
        .unwrap();
    assert_eq!((saved.get::<_, i64>(0), saved.get::<_, &str>(1)), (3, "t1"));
    let retained = observer
        .query(
            "SELECT sequence FROM yoi_catalog.user_notification_changes ORDER BY sequence",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        retained
            .iter()
            .map(|r| r.get::<_, i64>(0))
            .collect::<Vec<_>>(),
        [1, 2]
    );
    let next = observer.query_one("SELECT i.last_value,i.is_called,c.last_value,c.is_called FROM
        yoi_catalog.user_notifications_id_seq i CROSS JOIN yoi_catalog.user_notification_changes_sequence_seq c", &[]).await.unwrap();
    assert_eq!(
        (
            next.get::<_, i64>(0),
            next.get::<_, bool>(1),
            next.get::<_, i64>(2),
            next.get::<_, bool>(3)
        ),
        (23, false, 5, false)
    );
    let bytes = observer
        .query_one(
            "SELECT content FROM yoi_catalog.typed_ticket_artifacts",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(bytes.get::<_, Vec<u8>>(0), [0, 255, 1, 127]);
    // A separate SQL oracle checks representative values independently of
    // the import projection (including the non-current generations/facts).
    let keys = observer.query_one(
        "SELECT resource_id,sequence,resource_key,allocated_at FROM yoi_catalog.workspace_resource_keys WHERE resource_kind='worker'", &[],
    ).await.unwrap();
    assert_eq!(keys.get::<_, &str>(0), "72756E74696D65:776F726B6572");
    assert_eq!(keys.get::<_, i64>(1), 1);
    assert_eq!(keys.get::<_, &str>(2), "W-1");
    assert_eq!(keys.get::<_, &str>(3), "t0");
    let counters = observer.query(
        "SELECT next_sequence FROM yoi_catalog.workspace_resource_key_counters WHERE resource_kind='worker' ORDER BY workspace_id", &[],
    ).await.unwrap();
    assert_eq!(
        counters
            .iter()
            .map(|r| r.get::<_, i64>(0))
            .collect::<Vec<_>>(),
        [13, 9]
    );
    assert_eq!(std::fs::read(&path).unwrap(), archive_bytes);
    let rows = observer.query(
        "SELECT binding_id, authentication_mode, revoked_at FROM yoi_catalog.workspace_runtime_bindings ORDER BY binding_id", &[],
    ).await.unwrap();
    let bindings = rows
        .iter()
        .map(|row| {
            (
                row.get::<_, &str>(0),
                row.get::<_, &str>(1),
                row.get::<_, Option<&str>>(2),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        bindings,
        [
            ("generation-2", "legacy_server_issuer", None),
            ("generation-4", "legacy_server_issuer", Some("t4"))
        ]
    );
    let row = observer.query_one(
        "SELECT action, old_fingerprint, new_fingerprint, at FROM yoi_catalog.workspace_runtime_binding_audit WHERE binding_id='generation-4'", &[],
    ).await.unwrap();
    assert_eq!(
        (
            row.get::<_, &str>(0),
            row.get::<_, &str>(1),
            row.get::<_, Option<&str>>(2),
            row.get::<_, &str>(3)
        ),
        ("revoked", "fp-revoked", None, "t4")
    );
    let rows = observer.query(
        "SELECT jti,expires_at,consumed_at FROM yoi_catalog.worker_mutation_source_proof_jtis ORDER BY jti", &[],
    ).await.unwrap();
    let used = rows
        .iter()
        .map(|row| {
            (
                row.get::<_, &str>(0),
                row.get::<_, i64>(1),
                row.get::<_, &str>(2),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        used,
        [
            ("consumed-current", 9999999999, "t2"),
            ("consumed-expired", 1, "t1"),
            ("consumed-orphan", 9999999999, "t3")
        ]
    );
    let retained = observer.query_one(
        "SELECT o.receipt_json, m.last_operation_key, h.operation_key, h.request_fingerprint, h.judgment_json
         FROM yoi_catalog.workspace_membership_operations o
         JOIN yoi_catalog.workspace_membership_changes m USING (workspace_id)
         JOIN yoi_catalog.typed_ticket_case_history h USING (workspace_id)", &[],
    ).await.unwrap();
    assert_eq!(retained.get::<_, &str>(0), r#"{ "ok" : true }"#);
    assert_eq!(retained.get::<_, &str>(1), "grant-01");
    assert_eq!(retained.get::<_, &str>(2), "close-01");
    assert_eq!(retained.get::<_, &str>(3), "case-fingerprint");
    assert_eq!(retained.get::<_, &str>(4), CLOSED_JUDGMENT);
    let error = PostgresCatalog::import_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("empty dedicated database"));
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    observer.execute(
        "UPDATE yoi_catalog.workspace_worker_retention_policies SET updated_at='wrong-time' WHERE workspace_id='workspace'", &[],
    ).await.unwrap();
    let error = PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("comparison mismatch in workspace_worker_retention_policies")
    );
    observer
        .batch_execute("SET search_path = yoi_catalog,pg_temp")
        .await
        .unwrap();
    let inserted = observer
        .query_one(
            "INSERT INTO yoi_catalog.user_notifications
        (workspace_id,account_id,source_domain,source_event_id,target_json,at)
        VALUES('workspace','fresh-recipient','fixture','fresh-source','{}','t2') RETURNING id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(inserted.get::<_, i64>(0), 23);
    let change = observer
        .query_one(
            "SELECT sequence FROM yoi_catalog.user_notification_changes WHERE notification_id=23",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(change.get::<_, i64>(0), 5);
    drop(observer);
    driver.abort();
    fixture.stop();
}

#[path = "sqlite_subject_import_tests.rs"]
mod subject_tests;

#[path = "sqlite_remaining_import_tests.rs"]
mod remaining_tests;

#[path = "sqlite_mr_import_tests.rs"]
mod mr_import_tests;

#[path = "sqlite_legacy_recording_integrity_tests.rs"]
mod legacy_recording_tests;

#[test]
fn legacy_job_import_refuses_missing_first_or_middle_attempt() {
    for surviving in [[2, 3], [1, 3]] {
        let (_dir, path) = archive_with(|db| {
            db.execute(
                "INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,
                    request_json,intent_fingerprint,state,current_attempt,created_at,updated_at)
                 VALUES ('workspace','retry-job','fixture','input','ref','{}','intent','pending',3,'t0','t2')",
                [],
            )
            .unwrap();
            for attempt in surviving {
                db.execute(
                    "INSERT INTO backend_job_attempts (workspace_id,job_id,attempt_id,attempt,input_digest,state,
                        deadline_at,created_at,updated_at)
                     VALUES ('workspace','retry-job','attempt-' || ?1,?1,'input','reserved','t4','t0','t2')",
                    [attempt],
                )
                .unwrap();
            }
        });
        let error = Snapshot::read(&path)
            .err()
            .expect("missing historical attempt");
        assert!(
            error
                .to_string()
                .contains("Backend Job attempt history is incomplete"),
            "{error}"
        );
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn legacy_jobs_reconcile_and_do_not_authorize_execution() {
    let source_sql = r#"INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,request_json,
                 intent_fingerprint,state,current_attempt,result_json,result_digest,created_at,updated_at,completed_at)
         VALUES ('workspace','kept','fixture','input','ref',
                '{"job_id":"kept","purpose":"fixture","input_ref":"ref","input":{},"instruction":"saved job","profile":"builtin:backend-job","notification_target":{"runtime_id":"old","worker_id":"old-worker"}}',
                'intent','completed',2,'{"value":1}','result','t0','t3','t3'),
                ('workspace','uncertain','fixture','input','ref','{}','intent','pending',1,NULL,NULL,'t0','t2',NULL),
                ('workspace','queued','fixture','input','ref','{}','intent','pending',1,NULL,NULL,'t0','t2',NULL);
         INSERT INTO backend_job_attempts (workspace_id,job_id,attempt_id,attempt,input_digest,state,
                 deadline_at,created_at,updated_at,result_json,result_digest,completed_at)
         VALUES ('workspace','kept','exact-first-id',1,'input','reserved','t5','t0','t0',NULL,NULL,NULL),
                ('workspace','kept','exact-second-id',2,'input','completed','t5','t2','t3','{"value":1}','result','t3'),
                ('workspace','uncertain','exact-unknown-id',1,'input','dispatching','t5','t0','t2',NULL,NULL,NULL),
                ('workspace','queued','exact-reserved-id',1,'input','reserved','t5','t0','t2',NULL,NULL,NULL);
         UPDATE backend_job_attempts SET state='failed', failure_category='allocation_rejected',
                 completed_at='t1', allocation_precluded_at='t1', updated_at='t1' WHERE attempt_id='exact-first-id';
         INSERT INTO backend_job_result_handling VALUES ('workspace','kept','exact-second-id','completed',NULL,'t3'),
                ('workspace','kept','exact-first-id','completed',NULL,'t1');
         INSERT INTO notification_sources VALUES (6,'workspace',NULL,'fixed-delivery','backend_job','','backend_job_result',NULL,NULL,
         '{"runtime_id":"old","worker_id":"old-worker","backend_job":{"job_id":"kept","attempt_id":"exact-second-id","delivery_id":"fixed-delivery"},"result_digest":"result"}');
         INSERT INTO notification_sources VALUES (7,'workspace',NULL,'saved-failure','backend_job','','backend_job_result',NULL,NULL,
         '{"runtime_id":"old","worker_id":"old-worker","backend_job":{"job_id":"kept","attempt_id":"exact-first-id","delivery_id":"saved-failure"},"result_digest":null}');
         INSERT INTO backend_job_reconciliation VALUES ('workspace','uncertain','exact-unknown-id','uncertain_runtime','original receipt unknown','operator_inspection','t2');
         INSERT INTO backend_job_recovery_probes VALUES ('workspace','uncertain','exact-unknown-id',4);
         INSERT INTO backend_job_reference_migration_targets VALUES ('workspace','prior-physical-id'),('also-rehearsal',NULL);
         INSERT INTO backend_job_reference_migration_jobs VALUES ('workspace','retired-job-id'),('also-rehearsal','another-retired-job-id');
         INSERT INTO notification_decisions VALUES (6,'workspace','fixed-delivery','deliver','result','result',5);
         INSERT INTO notification_requests VALUES ('workspace','fixed-delivery','saved body','{"runtime_id":"old","worker_id":"old-worker"}');
         INSERT INTO notification_job_targets VALUES ('workspace','fixed-delivery','{ "worker":{"runtime_id":"old","worker_id":"old-worker"}, "authentication_binding_id":"old-binding" }');
         INSERT INTO notification_acknowledgements SELECT * FROM notification_job_targets;
         INSERT INTO notification_failures VALUES (9,'workspace','fixed-delivery','transport_failure','t1');
         INSERT INTO notification_source_offers VALUES (6,8);
         INSERT INTO notification_source_preparation_failures VALUES (12,7,'source_lookup_failed','t1');
         UPDATE sqlite_sequence SET seq=19 WHERE name='notification_sources';
         UPDATE sqlite_sequence SET seq=25 WHERE name='notification_failures';
         UPDATE sqlite_sequence SET seq=32 WHERE name='notification_source_preparation_failures';"#;
    // A decision and its request may satisfy local FKs even when the decision
    // names a different delivery ID than its source.
    let (_bad_dir, bad_path) = archive(&format!(
        r#"{source_sql}
         INSERT INTO notification_decisions VALUES (7,'workspace','mismatched-delivery','deliver','result','result',0);
         INSERT INTO notification_requests VALUES ('workspace','mismatched-delivery','saved body','{{}}');"#
    ));
    let error = Snapshot::read(&bad_path)
        .err()
        .expect("conflicting delivery IDs");
    assert!(
        error
            .to_string()
            .contains("notification decision delivery ID does not match its source"),
        "{error}"
    );

    // The request and target may outlive their Worker; neither requires a
    // present binding. A send without an ACK is also a valid historical state.
    const ACK: &str =
        "INSERT INTO notification_acknowledgements SELECT * FROM notification_job_targets;";
    let unacknowledged = source_sql.replace(ACK, "");
    for sql in [
        unacknowledged.clone(),
        unacknowledged
            .lines()
            .filter(|line| {
                !line
                    .trim_start()
                    .starts_with("INSERT INTO notification_job_targets ")
            })
            .collect::<Vec<_>>()
            .join("\n"),
    ] {
        let (_pending_dir, pending_path) = archive(&sql);
        assert!(Snapshot::read(&pending_path).is_ok());
    }
    // Change only the request and downstream records; leave the Job and
    // captured source naming the original Worker. ACK follows the new bytes.
    let substituted_request = source_sql
        .lines()
        .map(|line| {
            if line
                .trim_start()
                .starts_with("INSERT INTO notification_requests ")
                || line
                    .trim_start()
                    .starts_with("INSERT INTO notification_job_targets ")
            {
                line.replace("old-worker", "another-worker")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    for (sql, diagnostic) in [
        (
            substituted_request,
            "notification request disagrees with its fixed recipient",
        ),
        (
            source_sql.replace(
                r#""runtime_id":"old","worker_id":"old-worker","backend_job""#,
                r#""runtime_id":"other-runtime","worker_id":"old-worker","backend_job""#,
            ),
            "notification request disagrees with its fixed recipient",
        ),
        (
            source_sql.replace(r#""notification_target":{"runtime_id":"old","worker_id":"old-worker"}"#,
                r#""notification_target":{"runtime_id":"old","worker_id":"other-worker"}"#),
            "notification request disagrees with its fixed recipient",
        ),
        (
            format!("{source_sql} INSERT INTO notification_decisions VALUES (7,'workspace','saved-failure','deliver','result','result',0);"),
            "notification decision disagrees with saved request",
        ),
        (
            source_sql.replace(ACK, "INSERT INTO notification_acknowledgements SELECT workspace_id, delivery_id,
                json_set(target_json,'$.authentication_binding_id','another-binding') FROM notification_job_targets;"),
            "notification ACK disagrees with saved authorized target",
        ),
        (
            source_sql.replace("\"worker_id\":\"old-worker\"}, \"authentication_binding_id\"", "\"worker_id\":\"another-worker\"}, \"authentication_binding_id\""),
            "notification authorized target disagrees with saved request",
        ),
    ] {
        let (_bad_dir, bad_path) = archive(&sql);
        let error = Snapshot::read(&bad_path).err().expect("inconsistent delivery evidence");
        assert!(error.to_string().contains(diagnostic), "{error}");
    }

    let (_dir, path) = archive_with(|db| {
        db.execute_batch(source_sql).unwrap();
        legacy_recording_tests::seed_empty_recording_host(db, "host");
        legacy_recording_tests::seed_recording_history(db);
    });
    let snapshot = Snapshot::read(&path).expect("source archive");
    assert_eq!(snapshot.notification_next, 20);
    assert_eq!(snapshot.notification_failure_next, 26);
    assert_eq!(snapshot.notification_preparation_failure_next, 33);
    let fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);

    // Inject storage drift after Job, attempt and notification insertion.
    // Neither the schema nor an allocator or a row may escape the transaction.
    let error = snapshot
        .import(endpoint(&config), async |tx| {
            tx.batch_execute("ALTER SEQUENCE yoi_catalog.legacy_notification_failures_sequence_seq RESTART WITH 10")
                .await
                .map_err(unavailable)?;
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("legacy notification failure allocator"),
        "{error}"
    );
    assert!(
        observer
            .query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );

    PostgresCatalog::import_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(
        observer
            .query_one(
                "SELECT current_attempt FROM yoi_catalog.backend_jobs WHERE job_id='host'",
                &[]
            )
            .await
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    let error = observer
        .execute("UPDATE yoi_catalog.backend_job_attempts SET state='dispatching' WHERE attempt_id='exact-reserved-id'", &[])
        .await
        .unwrap_err();
    assert_eq!(
        error.code(),
        Some(&tokio_postgres::error::SqlState::CHECK_VIOLATION)
    );
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    catalog
        .recover_settleable_backend_jobs("workspace")
        .await
        .unwrap();
    assert!(
        catalog
            .pending_journal_parents("workspace", None)
            .await
            .unwrap()
            .is_empty()
    );
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    let failed = observer
        .query_one(
            "SELECT a.state, a.result_digest, p.code, d.delivery_id
             FROM yoi_catalog.notification_sources s
             JOIN yoi_catalog.backend_job_attempts a ON a.workspace_id=s.workspace_id
                AND a.job_id='kept' AND a.attempt_id='exact-first-id'
             JOIN yoi_catalog.legacy_notification_source_preparation_failures p ON p.source_sequence=s.sequence
             LEFT JOIN yoi_catalog.notification_decisions d ON d.source_sequence=s.sequence
             WHERE s.input_event_id='saved-failure'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(failed.get::<_, &str>(0), "failed");
    assert_eq!(failed.get::<_, Option<&str>>(1), None);
    assert_eq!(failed.get::<_, &str>(2), "source_lookup_failed");
    assert_eq!(failed.get::<_, Option<&str>>(3), None);
    driver.abort();
}

#[path = "sqlite_flow_source_import_tests.rs"]
mod flow_source_import_tests;

#[path = "sqlite_runtime_enrollment_import_tests.rs"]
mod runtime_enrollment_import_tests;

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn device_login_import_fences_preexisting_consumed_and_undelivered_approvals() {
    use crate::auth::token_hash;
    use server_api::DeviceLoginPollStatus;
    let seed = |db: &Connection, live_undelivered: bool| {
        db.execute_batch(
            "INSERT INTO device_login_flows VALUES
             ('pending-device','PENDING','https://fixture.test/login/device',NULL,NULL,NULL,NULL,
               '2026-01-01T12:00:00Z','2099-01-01T00:00:00.123456789Z',NULL,NULL),
             ('erased-account','CONSUMED','https://fixture.test/login/device',NULL,NULL,NULL,NULL,
               '2026-01-01T12:00:00Z','2099-01-01T00:00:00Z','2026-01-01T12:00:01Z','2026-01-01T12:00:02Z');",
        ).unwrap();
        db.execute(
            "INSERT INTO api_tokens
                    (token_id,token_hash,user_id,label,created_at,revoked_at)
             SELECT 'undelivered-token-id',?1,user_id,'fixture-token','2025-01-01T00:00:00Z',
                    '2025-01-01T00:00:02Z' FROM users",
            [&token_hash("synthetic-undelivered-token")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO api_tokens (token_id,token_hash,user_id,label,created_at)
             SELECT 'consumed-token-id',?1,user_id,'fixture-token','2026-01-01T12:00:01Z' FROM users",
            [&token_hash("synthetic-consumed-token")],
        ).unwrap();
        db.execute_batch(
            "INSERT INTO device_login_flows
             SELECT 'linked-consumed','LINKED','https://fixture.test/login/device',NULL,
                    user_id,'consumed-token-id',NULL,'2026-01-01T12:00:00Z',
                    '2099-01-01T00:00:00Z','2026-01-01T12:00:01Z','2026-01-01T12:00:02Z' FROM users",
        ).unwrap();
        db.execute(
            "INSERT INTO device_login_flows
             SELECT 'undelivered-device','UNDELIVERED','https://fixture.test/login/device',NULL,
                    user_id,'undelivered-token-id','synthetic-undelivered-token','2025-01-01T00:00:00Z',
                    ?1,'2025-01-01T00:00:01Z',NULL FROM users",
            [if live_undelivered { "2099-01-01T00:00:00Z" } else { "2025-01-01T00:10:00Z" }],
        ).unwrap();
    };
    let (_blocked, blocked) = archive_with(|db| seed(db, true));
    let (_archive, archive) = archive_with(|db| seed(db, false));
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let error = PostgresCatalog::import_sqlite_archive(&blocked, endpoint(&config))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("undelivered token; drain before cutover"),
        "{error}"
    );
    assert!(
        observer
            .query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    PostgresCatalog::import_sqlite_archive(&archive, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_sqlite_archive(&archive, endpoint(&config))
        .await
        .unwrap();
    let changed_source = tempfile::tempdir().unwrap();
    // Change only history in a copy. Both tokens remain valid references to
    // the same source user, and the old boolean projection does not change.
    for (index, (device, alteration)) in [
        ("linked-consumed", "api_token_id='undelivered-token-id'"),
        ("linked-consumed", "created_at='2026-01-01T11:00:00Z'"),
        ("linked-consumed", "approved_at='2026-01-01T12:00:00Z'"),
        ("linked-consumed", "consumed_at='2026-01-01T12:00:03Z'"),
        (
            "pending-device",
            "expires_at='2099-01-01T00:00:00.123456780Z'",
        ),
        ("undelivered-device", "approved_at='2025-01-01T00:00:02Z'"),
    ]
    .into_iter()
    .enumerate()
    {
        let changed = changed_source.path().join(format!("changed-{index}.db"));
        std::fs::copy(&archive, &changed).unwrap();
        let db = Connection::open(&changed).unwrap();
        assert_eq!(
            db.execute(
                &format!("UPDATE device_login_flows SET {alteration} WHERE device_code=?1"),
                [device]
            )
            .unwrap(),
            1
        );
        drop(db);
        let error = PostgresCatalog::verify_sqlite_archive(&changed, endpoint(&config))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("comparison mismatch in legacy device authorization history"),
            "{alteration}: {error}"
        );
    }
    let retained_token = observer.query_one("SELECT token_hash,revoked_at FROM yoi_catalog.api_tokens WHERE token_id='undelivered-token-id'", &[]).await.unwrap();
    assert_eq!(
        retained_token.get::<_, &str>(0),
        token_hash("synthetic-undelivered-token")
    );
    assert_eq!(retained_token.get::<_, &str>(1), "2025-01-01T00:00:02Z");
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    for (code, status) in [
        ("pending-device", DeviceLoginPollStatus::Pending),
        ("erased-account", DeviceLoginPollStatus::Consumed),
        ("linked-consumed", DeviceLoginPollStatus::Consumed),
        ("undelivered-device", DeviceLoginPollStatus::Expired),
    ] {
        let poll = catalog.poll_device_login(code).await.unwrap();
        assert_eq!(poll.status, status);
        assert!(poll.access_token.is_none());
    }
    let old_decision = observer
        .query_one(
            "SELECT h.api_token_id, h.approved_at, h.consumed_at, a.consumed
         FROM yoi_catalog.legacy_device_authorization_history h
         JOIN yoi_catalog.device_authorizations a USING (device_digest)
         WHERE device_digest=$1",
            &[&token_hash("undelivered-device")],
        )
        .await
        .unwrap();
    assert_eq!(old_decision.get::<_, &str>(0), "undelivered-token-id");
    assert_eq!(old_decision.get::<_, &str>(1), "2025-01-01T00:00:01Z");
    assert_eq!(old_decision.get::<_, Option<&str>>(2), None);
    assert!(old_decision.get::<_, bool>(3));
    drop(catalog);
    drop(observer);
    driver.abort();
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn plugin_management_cutover_replays_expired_upload_without_reinstalling() {
    use crate::plugin_settings::tests::package_with_schema;
    use server_api::{ActorAuthMethod, PluginInstallRequest, PluginUninstallRequest, RequestActor};

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.db");
    let fixture_archive = archive_at(&dir, &source, |_| {});
    std::fs::remove_file(&fixture_archive).unwrap();
    let store = SqliteWorkspaceStore::open(&source).unwrap();
    let actor = store
        .with_conn(|db| {
            Ok(db.query_row(
                "SELECT account_id,user_id,handle,display_name FROM users",
                [],
                |row| {
                    Ok(RequestActor {
                        account_id: row.get(0)?,
                        user_id: row.get(1)?,
                        handle: row.get(2)?,
                        display_name: row.get(3)?,
                        auth_method: ActorAuthMethod::BrowserSession,
                    })
                },
            )?)
        })
        .unwrap();
    let caller = serde_json::to_string(&(&actor.account_id, &actor.user_id)).unwrap();
    let blob_root = dir.path().join("plugin-artifacts");
    let upload = store
        .plugin_upload(
            &blob_root,
            "workspace",
            &caller,
            &package_with_schema("0.1.0", "{ mode = String; }"),
        )
        .unwrap();
    let install = PluginInstallRequest {
        upload_id: upload.upload_id,
        alias: "fixture".into(),
        operation_key: "install-from-sqlite".into(),
    };
    let installed = store
        .plugin_install("workspace", &caller, &install)
        .unwrap();
    let installation = &installed.installation.installation_id;
    let removal = PluginUninstallRequest {
        operation_key: "uninstall-from-sqlite".into(),
        expected_last_operation: installed.operation_id.clone(),
    };
    let removed = store
        .plugin_uninstall("workspace", &caller, installation, &removal)
        .unwrap();
    drop(store);
    let db = Connection::open(&source).unwrap();
    let vacuum = || {
        db.execute("VACUUM main INTO ?1", [fixture_archive.to_str().unwrap()])
            .unwrap()
    };
    // Live upload bytes cannot be imported without the original Host placement.
    vacuum();
    assert!(
        Snapshot::read(&fixture_archive)
            .err()
            .unwrap()
            .to_string()
            .contains("require verified original Host bytes")
    );
    std::fs::remove_file(&fixture_archive).unwrap();
    db.execute("UPDATE plugin_uploads SET expires_at=0", [])
        .unwrap();
    // Preserve noncanonical whitespace; the history is transferred, not regenerated.
    db.execute(
        "UPDATE plugin_operations SET result_json=' ' || result_json || ' '",
        [],
    )
    .unwrap();
    vacuum();
    let bytes = std::fs::read(&fixture_archive).unwrap();
    drop(db);

    let pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    PostgresCatalog::import_sqlite_archive(&fixture_archive, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_sqlite_archive(&fixture_archive, endpoint(&config))
        .await
        .unwrap();
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    assert_eq!(
        catalog
            .plugin_install("workspace", &actor, &install)
            .await
            .unwrap(),
        installed
    );
    assert_eq!(
        catalog
            .plugin_uninstall("workspace", &actor, installation, &removal)
            .await
            .unwrap(),
        removed
    );
    assert_eq!(
        catalog
            .plugin_show("workspace", &actor, installation)
            .await
            .unwrap(),
        removed.installation
    );
    let forged = PluginInstallRequest {
        alias: "other".into(),
        ..install
    };
    assert!(matches!(
        catalog.plugin_install("workspace", &actor, &forged).await,
        Err(Error::PluginCatalog(
            crate::plugin_catalog::PluginCatalogError::Conflict
        ))
    ));
    assert_eq!(std::fs::read(&fixture_archive).unwrap(), bytes);
}

#[path = "sqlite_repository_access_import_tests.rs"]
mod repository_access;

#[path = "sqlite_plugin_ledger_import_tests.rs"]
mod plugin_ledger;

#[path = "sqlite_plugin_service_aggregate_tests.rs"]
mod plugin_service_aggregate;

#[path = "sqlite_configuration_import_tests.rs"]
mod configuration;

#[path = "sqlite_external_workdir_import_tests.rs"]
mod external_workdir;

#[path = "sqlite_feature_create_import_tests.rs"]
mod feature_create;

#[path = "sqlite_passkey_import_tests.rs"]
mod passkey_import_tests;

#[path = "sqlite_legacy_operation_import_tests.rs"]
mod legacy_operations;

// Use the actual SQLite policy mutation owner to seed create, rename (same
// identity), identical replacement (new identity), revoke and tombstone.
fn seed_launch_policy(db: &Connection) {
    use server_api::launch_policy::{
        WorkerLaunchPolicyAction as Action, WorkerLaunchPolicyMutation,
    };

    let owner: String = db
        .query_row(
            "SELECT owner_account_id FROM workspaces WHERE workspace_id='workspace'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let profiles = vec!["builtin:coder".to_string()];
    let requests = [
        (
            "issue",
            Action::Create {
                name: "Initial".into(),
                allowed_profiles: profiles.clone(),
                child_permissions: Default::default(),
            },
        ),
        (
            "rename",
            Action::Rename {
                name: "Updated".into(),
            },
        ),
        (
            "rename-again",
            Action::Rename {
                name: "Updated again".into(),
            },
        ),
        (
            "replace",
            Action::ReplaceAuthorization {
                allowed_profiles: profiles,
                child_permissions: Default::default(),
            },
        ),
        ("revoke", Action::Revoke),
        ("delete", Action::Delete),
    ];
    let mut expected = None;
    let mut issue = None;
    for (op, action) in requests {
        let request = WorkerLaunchPolicyMutation {
            policy_id: "coder".into(),
            operation_key: op.into(),
            expected,
            action,
        };
        let receipt = crate::launch_policy::mutate(db, "workspace", &owner, &request).unwrap();
        expected = Some(receipt.policy.observation());
        if op == "issue" {
            issue = Some((request, receipt));
        }
    }
    let (request, receipt) = issue.unwrap();
    assert_eq!(
        crate::launch_policy::mutate(db, "workspace", &owner, &request).unwrap(),
        receipt
    );
    // Preserve JSON bytes; a receipt is not reencoded as today's policy.
    db.execute("UPDATE worker_launch_policy_operations SET receipt_json=' '||receipt_json WHERE operation_key='issue'", []).unwrap();
}

const SEED_LOGICAL_GRANTS: &str = "INSERT INTO workspace_config_grants VALUES
    ('workspace','old','external','created','old-dir','read_write',1,'retained-owner','t0'),
    ('workspace','current','external','created','current-dir','read_only',0,'retained-owner','t1'),
    ('also-rehearsal','current','external','created','current-dir','read_write',0,'retained-owner','t2');
    INSERT INTO workdir_registry (workspace_id,workdir_id,source_kind,workspace_config_grant_id,
         materialization_status,cleanliness,created_at,updated_at)
    VALUES ('workspace','old-dir','workspace_config','old','not_found','clean','t0','t1'),
           ('workspace','current-dir','workspace_config','current','present','clean','t1','t1');";

#[test]
fn launch_config_grant_import_rejects_unmatched_records_and_unsupported_policy_lineage() {
    for (sql, reason) in [
        (
            "UPDATE worker_launch_policy_operations SET receipt_json='{}' WHERE operation_key='issue'",
            "launch policy receipt",
        ),
        (
            "DELETE FROM worker_launch_policy_history WHERE operation_key='delete'",
            "head has no matching history",
        ),
        (
            "UPDATE workdir_registry SET workspace_config_grant_id='old' WHERE workdir_id='current-dir'",
            "Workdir has no matching grant identity",
        ),
        (
            "DELETE FROM worker_launch_policy_history WHERE workspace_id='workspace' AND operation_key='issue';
             DELETE FROM worker_launch_policy_operations WHERE workspace_id='workspace' AND operation_key='issue';",
            "no matching predecessor history and receipt",
        ),
        (
            "UPDATE worker_launch_policy_operations
             SET request_json=json_set(request_json, '$.expected.authorization_key', 'operation:revoke')
             WHERE operation_key='replace'",
            "expected authorization does not match predecessor",
        ),
        (
            "UPDATE worker_launch_policy_operations
             SET request_json=json_set(request_json, '$.expected.last_operation_key', 'rename')
             WHERE operation_key='rename'",
            "no matching predecessor history and receipt",
        ),
        // Check both a live and an explicitly revoked binding. Neither can
        // be reinterpreted as an account grant or as a new launch operation.
        (
            "UPDATE core_worker_execution_grants SET policy_id='coder',policy_authorization_key='operation:replace' WHERE grant_id='lost'",
            "require PostgreSQL policy-lineage authority",
        ),
        (
            "UPDATE core_worker_execution_grants SET policy_id='coder',policy_authorization_key='operation:issue' WHERE grant_id='done'",
            "require PostgreSQL policy-lineage authority",
        ),
    ] {
        let (_dir, path) = archive_with(|db| {
            seed_worker(db, |db| {
                seed_launch_policy(db);
                db.execute_batch(SEED_LOGICAL_GRANTS).unwrap();
                db.execute_batch(sql).unwrap();
            })
        });
        let before = std::fs::read(&path).unwrap();
        let error = Snapshot::read(&path).err().expect("must fail preflight");
        assert!(error.to_string().contains(reason), "{reason}: {error}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn launch_config_grant_import_preserves_receipts_tombstones_and_grant_fences() {
    use tokio_postgres::error::SqlState;

    let (_dir, path) = archive_with(|db| {
        seed_worker(db, |db| {
            seed_launch_policy(db);
            db.execute_batch(SEED_LOGICAL_GRANTS).unwrap();
        })
    });
    let before = std::fs::read(&path).unwrap();
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    PostgresCatalog::import_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    drop(
        PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
            .await
            .unwrap(),
    );
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute("SET search_path = yoi_catalog,pg_temp")
        .await
        .unwrap();
    let head = db.query_one("SELECT authorization_key,state,last_operation_key FROM worker_launch_policies WHERE policy_id='coder'", &[]).await.unwrap();
    assert_eq!(
        (
            head.get::<_, &str>(0),
            head.get::<_, &str>(1),
            head.get::<_, &str>(2)
        ),
        ("operation:delete", "deleted", "delete")
    );
    let lineage = db.query_one("SELECT array_agg(authorization_key ORDER BY operation_key) FROM worker_launch_policy_history WHERE policy_id='coder'", &[]).await.unwrap();
    assert_eq!(
        lineage.get::<_, Vec<String>>(0),
        [
            "operation:delete",
            "operation:issue",
            "operation:issue",
            "operation:issue",
            "operation:replace",
            "operation:revoke"
        ]
    );
    let receipt = db
        .query_one(
            "SELECT receipt_json FROM worker_launch_policy_operations WHERE operation_key='issue'",
            &[],
        )
        .await
        .unwrap();
    assert!(receipt.get::<_, &str>(0).starts_with(' '));
    for (sql, code) in [
        (
            "INSERT INTO worker_launch_policy_operations SELECT workspace_id,operation_key,actor_account_id,request_json,'{}' FROM worker_launch_policy_operations WHERE operation_key='issue'",
            SqlState::UNIQUE_VIOLATION,
        ),
        (
            "UPDATE core_worker_execution_grants SET policy_id='coder',policy_authorization_key='operation:issue' WHERE grant_id='done'",
            SqlState::CHECK_VIOLATION,
        ),
        (
            "UPDATE workspace_config_grants SET revoked=0 WHERE workspace_id='workspace' AND grant_id='old'",
            SqlState::UNIQUE_VIOLATION,
        ),
        (
            "UPDATE workdir_registry SET workspace_config_grant_id='old' WHERE workdir_id='current-dir'",
            SqlState::FOREIGN_KEY_VIOLATION,
        ),
    ] {
        assert_eq!(
            db.execute(sql, &[]).await.unwrap_err().code(),
            Some(&code),
            "{sql}"
        );
    }
    db.execute("UPDATE worker_launch_policy_operations SET receipt_json=trim(receipt_json) WHERE operation_key='issue'", &[]).await.unwrap();
    let changed = PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap_err();
    assert!(
        changed
            .to_string()
            .contains("comparison mismatch in worker_launch_policy_operations"),
        "{changed}"
    );
    drop(db);
    driver.await.unwrap().unwrap();
    fixture.stop();
}

#[test]
fn ticket_raw_metadata_preflight_rejects_lossy_or_unscoped_rows() {
    for (fault, reason) in [
        (
            "INSERT INTO typed_ticket_raw_frontmatter VALUES ('workspace','ticket','key',X'FF')",
            "typed_ticket_raw_frontmatter.value",
        ),
        (
            "INSERT INTO typed_ticket_raw_frontmatter VALUES ('workspace','ticket',CAST(X'FF' AS TEXT),'value')",
            "typed_ticket_raw_frontmatter.key",
        ),
        (
            "PRAGMA foreign_keys=OFF;
             INSERT INTO typed_ticket_raw_frontmatter VALUES ('also-rehearsal','ticket','key','value')",
            "foreign_key_check",
        ),
        (
            "ALTER TABLE typed_ticket_raw_frontmatter ADD COLUMN unmapped TEXT",
            "server schema or saved receipts do not match",
        ),
    ] {
        let (_dir, path) = archive(fault);
        let before = std::fs::read(&path).unwrap();
        let error = Snapshot::read(&path).err().expect("must reject");
        assert!(error.to_string().to_lowercase().contains(reason), "{error}");
        assert_eq!(std::fs::read(path).unwrap(), before);
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn ticket_raw_metadata_round_trips_through_import_restart_and_product_edit() {
    use server_api::{ActorAuthMethod, RequestActor};
    use ticket::{NewTicket, SqliteTicketBackend, TicketBackend, TicketIdOrSlug, TicketItemEdit};

    let raw = BTreeMap::from([
        ("", ""),
        ("title", "not the typed title"),
        ("workflow_state", "not the typed state"),
        ("quotes\"\\\0key", " \r\n\t対照📝e\u{301}\0 "),
        ("quotes\"\\\0key_suffix", "left\0right"),
        ("structured-looking", r#" {"json": [1, null, false]} "#),
    ]);
    let (_dir, path) = archive_with(|db| {
        db.execute_batch("INSERT INTO typed_tickets (workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
            VALUES ('workspace','raw-ticket','raw-test','Typed title','open','task','P2','open',1),
                   ('also-rehearsal','raw-ticket','raw-test','Other Workspace','open','task','P2','open',1);
            INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,at,body)
            VALUES ('workspace','raw-ticket',-1,'raw-ticket:-1','comment','t0','body'),
                   ('also-rehearsal','raw-ticket',-1,'raw-ticket:-1','comment','t0','other body');
            INSERT INTO workspace_resource_keys VALUES ('workspace','ticket','raw-ticket',3,'T-3','t0'),
                   ('also-rehearsal','ticket','raw-ticket',1,'T-1','t0');
            INSERT INTO workspace_resource_key_counters VALUES ('also-rehearsal','ticket',2);
            INSERT INTO typed_ticket_raw_frontmatter VALUES ('also-rehearsal','raw-ticket','title','other raw');").unwrap();
        for (&key, &value) in &raw {
            db.execute(
                "INSERT INTO typed_ticket_raw_frontmatter VALUES ('workspace','raw-ticket',?1,?2)",
                [key, value],
            )
            .unwrap();
        }
    });
    let read_sqlite = |workspace| {
        SqliteTicketBackend::open_verified(path.clone(), workspace)
            .unwrap()
            .show(TicketIdOrSlug::Id("raw-ticket".into()))
            .unwrap()
    };
    let original = std::fs::read(&path).unwrap();
    let before = read_sqlite("workspace");
    let other_before = read_sqlite("also-rehearsal");
    assert_eq!(
        before.meta.raw,
        raw.into_iter().map(|(k, v)| (k.into(), v.into())).collect()
    );

    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    PostgresCatalog::import_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    pg.restart().await;
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);

    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let ids = db.query_one("SELECT w.owner_account_id,u.user_id FROM yoi_catalog.workspaces w
        JOIN yoi_catalog.users u ON u.account_id=w.owner_account_id WHERE w.workspace_id='workspace'", &[]).await.unwrap();
    let actor = RequestActor {
        user_id: ids.get(1),
        account_id: ids.get(0),
        handle: "rehearsal-admin".into(),
        display_name: "Rehearsal admin".into(),
        auth_method: ActorAuthMethod::ApiToken,
    };
    let get = async |workspace, reference| {
        catalog
            .read_ticket_core(workspace, &actor, reference)
            .await
            .unwrap()
            .into_ticket()
    };
    let after = get("workspace", "T-3").await;
    assert_eq!(after.meta.raw, before.meta.raw);
    assert_eq!(after.meta.title, before.meta.title);
    assert_eq!(after.meta.workflow_state, before.meta.workflow_state);
    assert!(after.document.raw_frontmatter.is_empty());
    assert_eq!(
        get("also-rehearsal", "T-1").await.meta.raw,
        other_before.meta.raw
    );

    let edited = catalog
        .edit_ticket_item(
            "workspace",
            &actor,
            "T-3",
            TicketItemEdit {
                title: Some("Edited typed title".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(edited.meta.title, "Edited typed title");
    assert_eq!(edited.meta.raw, before.meta.raw);
    assert_eq!(get("workspace", "T-3").await.meta.raw, before.meta.raw);

    let created = catalog
        .create_ticket("workspace", &actor, NewTicket::new("PG-native"))
        .await
        .unwrap();
    assert!(get("workspace", &created.id).await.meta.raw.is_empty());
    drop(db);
    driver.abort();
    pg.stop();
}

#[test]
fn lifecycle_import_refuses_prepared_delivery_without_exact_acknowledgement() {
    for ack in [None, Some(r#"{"binding":"replacement"}"#)] {
        let (_dir, path) = archive_with(|db| {
            db.execute_batch(
                "INSERT INTO notification_sources
                    (workspace_id,input_event_id,role,mr_owner_operation_id,kind,facts_json)
                 VALUES ('workspace','fixed','worker_lifecycle','','worker_lifecycle','{}');
                 INSERT INTO notification_decisions
                    (source_sequence,workspace_id,delivery_id,disposition,reason,purpose)
                 SELECT sequence,workspace_id,'fixed','deliver','attention','attention'
                   FROM notification_sources WHERE role='worker_lifecycle';
                 INSERT INTO notification_requests VALUES ('workspace','fixed','fixed bytes','{}');",
            )
            .unwrap();
            if let Some(ack) = ack {
                db.execute(
                    "INSERT INTO notification_acknowledgements VALUES ('workspace','fixed',?1)",
                    [ack],
                )
                .unwrap();
            }
        });
        // A prepared-only request and a genuinely accepted request whose
        // Runtime receipt expired are indistinguishable here. No "not
        // accepted" result, synthetic ack, target access or replay is allowed.
        let error = Snapshot::read(&path)
            .err()
            .expect("reject before PG admission");
        assert!(
            error
                .to_string()
                .contains("indeterminate Worker lifecycle delivery acceptance"),
            "{error}"
        );
        let source = open_archive(&path).unwrap();
        assert_eq!(source.query_row(
            "SELECT target_json FROM notification_acknowledgements WHERE delivery_id='fixed'",
            [],
            |row| row.get::<_, String>(0),
        ).optional().unwrap().as_deref(), ack);
    }
}

#[tokio::test]
#[ignore = "requires pinned PostgreSQL 17 and a private fixture socket"]
async fn lifecycle_real_import_preserves_fixed_delivery_ack_and_scan_across_restart() {
    use crate::store::{
        TicketWorkerNotificationTarget, WorkerLifecycleEvent, WorkerLifecycleNotification,
        WorkerLifecycleOutcome, worker_lifecycle_notifications::grant,
    };
    let successor = workdir::workspace::RuntimeWorkerRef::new("external", "successor");
    let mut fixed = None;
    let (_src, path) = archive_with(|db| {
        seed_worker(db, |db| {
            let saved_grant = grant(db, "workspace", "live").unwrap();
            let source = WorkerLifecycleNotification::from_event(
                &saved_grant,
                &WorkerLifecycleEvent {
                    event_id: "run:offline-test:terminal".into(),
                    occurred_at: "2026-12-28T12:00:00Z".into(),
                    outcome: WorkerLifecycleOutcome::Completed,
                    session_entry_ref: Some("terminal".into()),
                    run_id: None,
                },
            )
            .unwrap();
            assert_eq!(source.parent.worker_id, "created");
            assert_ne!(source.parent, successor);
            // A new delivery after Subject succession was fixed to P2. The
            // retained archive need not have a current registry row for P2.
            let target = TicketWorkerNotificationTarget {
                worker: successor.clone(),
                authentication_binding_id: "original".into(),
            };
            let target = serde_json::to_string(&target).unwrap();
            db.execute("INSERT INTO worker_lifecycle_scan_offers VALUES ('workspace','live',7,NULL,'stopped-before-checkpoint')", []).unwrap();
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
                "INSERT INTO notification_requests VALUES ('workspace',?1,'fixed bytes',?2)",
                (&source.delivery_id, &target),
            )
            .unwrap();
            db.execute(
                "INSERT INTO notification_acknowledgements VALUES ('workspace',?1,?2)",
                (&source.delivery_id, &target),
            )
            .unwrap();
            fixed = Some((source.delivery_id, target));
        })
    });
    let (delivery_id, target) = fixed.unwrap();
    let original = std::fs::read(&path).unwrap();
    let mut pg = pg_fixture::PgFixture::start().await;
    let pg_config = pg.config();
    assert!(
        PostgresCatalog::import_sqlite_archive(&path, endpoint(&pg_config))
            .await
            .is_err()
    );
    PostgresCatalog::import_synthetic_sqlite_workspace_with_lifecycle(
        &path,
        endpoint(&pg_config),
        &[],
    )
    .await
    .unwrap();
    pg.restart().await;
    PostgresCatalog::verify_synthetic_sqlite_workspace_with_lifecycle(
        &path,
        endpoint(&pg_config),
        &[],
    )
    .await
    .unwrap();
    let (db, driver) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);
    let row = db.query_one(
        "SELECT r.content,r.target_json,o.last_offered,o.run_cursor_json,o.stop_after,
                a.accepted_session_id,a.accepted_segment_id,s.facts_json
         FROM yoi_catalog.worker_lifecycle_notification_requests r
         JOIN yoi_catalog.worker_lifecycle_notification_acknowledgements a USING(workspace_id,delivery_id)
         JOIN yoi_catalog.notification_decisions d USING(workspace_id,delivery_id)
         JOIN yoi_catalog.notification_sources s ON s.sequence=d.source_sequence
         JOIN yoi_catalog.worker_lifecycle_scan_offers o ON o.workspace_id=r.workspace_id
         WHERE r.delivery_id=$1 AND o.grant_id='live'", &[&delivery_id],
    ).await.unwrap();
    assert_eq!(row.get::<_, &str>(0), "fixed bytes");
    assert_eq!(row.get::<_, &str>(1), target);
    assert_eq!(row.get::<_, i64>(2), 7);
    assert_eq!(row.get::<_, Option<&str>>(3), None);
    assert_eq!(row.get::<_, &str>(4), "stopped-before-checkpoint");
    assert_eq!(row.get::<_, Option<&str>>(5), None);
    assert_eq!(row.get::<_, Option<&str>>(6), None);
    let source: WorkerLifecycleNotification = serde_json::from_str(row.get(7)).unwrap();
    assert_eq!(source.parent.worker_id, "created");
    let fixed: TicketWorkerNotificationTarget = serde_json::from_str(row.get(1)).unwrap();
    assert_eq!(fixed.worker, successor);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    drop(db);
    driver.abort();
    pg.stop();
}

#[path = "sqlite_lifecycle_receipt_import_test.rs"]
mod lifecycle_receipt;
