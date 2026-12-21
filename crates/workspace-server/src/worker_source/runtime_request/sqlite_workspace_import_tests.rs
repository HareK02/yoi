//! Real PG failure controls, without starting product processes.

#[path = "pg_fixture.rs"]
mod pg_fixture;

use std::path::PathBuf;

use tokio_postgres::{Config, NoTls, config::Host};

use super::*;
use crate::{Error, SqliteWorkspaceStore, worker_source::runtime_request::OpenCatalog};

fn archive(fault: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("source.db");
    let store = SqliteWorkspaceStore::open(&file).unwrap();
    store.setup_hosting_admin("rehearsal-admin", true).unwrap();
    drop(store);
    let db = Connection::open(&file).unwrap();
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
         VALUES ('workspace','ticket','test','Original','open','task','P2','open',1);
         INSERT INTO workspace_membership_changes VALUES ('workspace','grant-01');
         INSERT INTO workspace_membership_operations
           SELECT 'workspace','grant-01',account_id,'{}','{ \"ok\" : true }','t1' FROM accounts;
         INSERT INTO typed_ticket_case_metadata VALUES ('workspace','ticket','close-01');
         INSERT INTO typed_ticket_case_history VALUES ('workspace','ticket',0,'close-01','case-fingerprint','{ \"key\" : \"対照\" }');
         INSERT INTO workspace_resource_key_counters VALUES ('workspace','ticket',5), ('workspace','worker',1);
         INSERT INTO workspace_resource_keys VALUES ('workspace','ticket','ticket',2,'T-2','t0');
         INSERT INTO typed_ticket_service_outbox VALUES (4,
           '00000000000000000000000000000001','workspace','ticket','changed','t0','ticket:-1',
           '0000000000000000000000000000000000000000000000000000000000000001','c','c');
         UPDATE sqlite_sequence SET seq=10 WHERE name='typed_ticket_service_outbox';",
    )
    .unwrap();
    db.execute_batch(fault).unwrap();
    let archive = dir.path().join("archive.db");
    db.execute("VACUUM main INTO ?1", [archive.to_str().unwrap()])
        .unwrap();
    (dir, archive)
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

#[test]
fn unsupported_rows_and_other_allocator_history_never_get_dropped() {
    for (sql, reason) in [
        (
            "UPDATE workspace_resource_key_counters SET next_sequence=2 WHERE resource_kind='worker'",
            "unsupported non-Ticket resource allocation",
        ),
        (
            "UPDATE workspace_resource_key_counters SET next_sequence=2 WHERE resource_kind='worker';
             INSERT INTO workspace_resource_keys VALUES ('workspace','worker','allocated',1,'W-1','t0')",
            "unsupported non-Ticket resource allocation",
        ),
        (
            "INSERT INTO workspace_resource_key_counters VALUES ('workspace','objective',1)",
            "unsupported non-Ticket resource allocation",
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
            "INSERT INTO workspace_runtime_binding_verification_archive
             VALUES ('workspace','embedded-worker-runtime','old-generation','verified','key','fp','trust','t0')",
            "unsupported nonempty SQLite table: workspace_runtime_binding_verification_archive",
        ),
        (
            "INSERT INTO worker_registry_projection_diagnostics VALUES (19,'gone-ws','gone-runtime','gone-worker','diagnostic','t0'); DELETE FROM worker_registry_projection_diagnostics",
            "unsupported allocated SQLite AUTOINCREMENT state",
        ),
        (
            "UPDATE workspace_runtime_bindings SET authentication_mode='workspace_identity'",
            "unsupported non-embedded SQLite Runtime binding",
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

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn faults_roll_back_catalog_and_existing_database_is_never_overwritten() {
    let (_dir, path) = archive("");
    let state = Snapshot::read(&path).expect("valid source archive");
    assert_eq!(state.outbox_next, 11);
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);

    for (sql, mismatch) in [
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

    PostgresCatalog::import_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    // A separate SQL oracle checks representative values independently of
    // the import projection (including the non-current generations/facts).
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
    assert_eq!(retained.get::<_, &str>(4), r#"{ "key" : "対照" }"#);
    let error = PostgresCatalog::import_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("empty dedicated database"));
    PostgresCatalog::verify_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    observer.execute(
        "UPDATE yoi_catalog.workspace_worker_retention_policies SET updated_at='wrong-time' WHERE workspace_id='workspace'", &[],
    ).await.unwrap();
    let error = PostgresCatalog::verify_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("comparison mismatch in workspace_worker_retention_policies")
    );
    drop(observer);
    driver.abort();
    fixture.stop();
}
