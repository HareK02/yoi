//! Archive admission is checked without PG; the rollback cases use real PG DDL,
//! privileges and commit visibility. They do not start product processes.

#[path = "pg_fixture.rs"]
mod pg_fixture;

use std::path::PathBuf;

use tempfile::TempDir;
use tokio_postgres::{Config, NoTls, config::Host};
use uuid::Uuid;

use super::*;
use crate::{SqliteWorkspaceStore, worker_source::runtime_request::OpenCatalog};

fn sqlite_fixture(fault: &str) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("source.db");
    let store = SqliteWorkspaceStore::open(&file).unwrap();
    store.setup_hosting_admin("synthetic-admin", true).unwrap();
    drop(store);
    let conn = Connection::open(&file).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    conn.execute_batch(fault).unwrap();
    let archive = dir.path().join("archive.db");
    conn.execute("VACUUM main INTO ?1", [archive.to_str().unwrap()])
        .unwrap();
    (dir, archive)
}

const CONSUMED: &str = "INSERT INTO auth_challenges(challenge_id,ceremony,challenge,user_id,rp_id,origin,expires_at,created_at,consumed_at)
    SELECT 'challenge-id','passkey_registration','synthetic-challenge',user_id,'localhost','http://localhost','2000-01-01T00:00:01Z','2000-01-01T00:00:00Z','2000-01-01T00:00:00Z' FROM users";

#[tokio::test]
async fn unsupported_source_stops_before_contacting_target() {
    for (fault, expected) in [
        (
            "UPDATE __yoi_schema_migrations SET version=version+1",
            "unsupported source Server schema",
        ),
        (
            "CREATE TABLE unclassified(secret TEXT)",
            "unexpected object in source catalog inventory",
        ),
        (
            "UPDATE hosting_settings SET self_registration_enabled=1",
            "unsupported hosting_settings",
        ),
        (
            "DELETE FROM hosting_settings",
            "unsupported hosting_settings",
        ),
        (
            CONSUMED,
            "unsupported nonempty SQLite table: auth_challenges",
        ),
        (
            "INSERT INTO worker_registry_projection_diagnostics VALUES (19,'gone-ws','gone-runtime','gone-worker','diagnostic','t0'); DELETE FROM worker_registry_projection_diagnostics",
            "unsupported allocated SQLite AUTOINCREMENT state: sqlite_sequence",
        ),
        // No Workspace or binding remains to point to this consumption row.
        (
            "INSERT INTO worker_mutation_source_proof_jtis VALUES ('gone-ws','gone-runtime','proof',9999999999,'t0')",
            "unsupported nonempty SQLite table: worker_mutation_source_proof_jtis",
        ),
        (
            "UPDATE accounts SET display_name='bad' || char(0)",
            "unrepresentable SQLite text in accounts",
        ),
    ] {
        let (dir, archive) = sqlite_fixture(fault);
        let missing_socket = dir.path().join("never-provisioned");
        let error = PostgresCatalog::import_synthetic_sqlite_admin(
            &archive,
            CatalogEndpoint {
                socket_dir: &missing_socket,
                port: 5432,
                database: "unused_fixture",
                user: "fixture_owner",
                catalog_id: Uuid::from_u128(1),
            },
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains(expected),
            "expected {expected}, got {error}"
        );
    }
}

#[test]
fn unconfirmed_offline_table_and_allocator_do_not_become_mapped_by_name() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE hosting_settings (singleton INTEGER, self_registration_enabled INTEGER);
         INSERT INTO hosting_settings VALUES (1, 0);
         CREATE TABLE worker_registry_projection_diagnostics (id INTEGER PRIMARY KEY AUTOINCREMENT);",
    )
    .unwrap();
    let names = ["worker_registry_projection_diagnostics"];
    require_supported_inventory(&conn, &names, &names).unwrap();
    conn.execute_batch("INSERT INTO worker_registry_projection_diagnostics VALUES (19)")
        .unwrap();
    let error = require_supported_inventory(&conn, &names, &names)
        .unwrap_err()
        .to_string();
    assert!(error.contains("unsupported nonempty SQLite table: worker_registry_projection_diagnostics; offline archive disposition is not supported"), "{error}");
    conn.execute_batch("DELETE FROM worker_registry_projection_diagnostics")
        .unwrap();
    let error = require_supported_inventory(&conn, &names, &names)
        .unwrap_err()
        .to_string();
    assert!(error.contains("unsupported allocated SQLite AUTOINCREMENT state: sqlite_sequence (worker_registry_projection_diagnostics); offline archive disposition is not supported"), "{error}");
    assert!(
        !error.contains("unsupported nonempty SQLite table"),
        "{error}"
    );
    conn.execute_batch(
        "UPDATE sqlite_sequence SET seq=0 WHERE name='worker_registry_projection_diagnostics'",
    )
    .unwrap();
    require_supported_inventory(&conn, &names, &names).unwrap();
}

fn endpoint(config: &Config) -> CatalogEndpoint<'_> {
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("fixture requires a private socket");
    };
    CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id: Uuid::from_u128(1),
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn failed_write_or_comparison_cannot_publish_a_catalog() {
    for comparison in [false, true] {
        let (_dir, archive) = sqlite_fixture("");
        let state = AdminState::read_archive(&archive).unwrap();
        let mut fixture = pg_fixture::PgFixture::start().await;
        let config = fixture.config();
        let (observer, driver) = config.connect(NoTls).await.unwrap();
        let driver = tokio::spawn(driver);
        let error = state
            .import(endpoint(&config), async |tx| {
                let sql = if comparison {
                    // A legal mutation must still fail value reconciliation.
                    "UPDATE yoi_catalog.api_tokens SET expires_at=NULL"
                } else {
                    // A real FK violation after the DDL and all original writes.
                    "UPDATE yoi_catalog.api_tokens SET user_id='missing-user'"
                };
                tx.execute(sql, &[]).await.map_err(unavailable)?;
                Ok(())
            })
            .await
            .unwrap_err();
        if comparison {
            assert!(
                error
                    .to_string()
                    .contains("PostgreSQL comparison mismatch in api_tokens")
            );
        } else {
            assert!(matches!(error, Error::DbExecutorUnavailable));
        }
        let schema_exists: bool = observer
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname='yoi_catalog')",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(
            !schema_exists,
            "the catalog identity and DDL must not survive rollback"
        );
        assert!(
            matches!(PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing).await,
            Err(Error::Config(reason)) if reason.contains("not initialized"))
        );
        drop(observer);
        driver.abort();
        fixture.stop();
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn import_refuses_existing_database_without_overwriting_marker_or_admin() {
    let (_dir, archive) = sqlite_fixture("");
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::InitializeEmpty)
        .await
        .unwrap();
    let setup = catalog
        .setup_hosting_admin("existing-admin", true)
        .await
        .unwrap();
    drop(catalog);
    let (observer, driver) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);

    for version in [PG_VERSION, 999] {
        // Explicitly construct each target state; never rerun against an unknown outcome.
        observer
            .execute(
                "UPDATE yoi_catalog.catalog_identity SET schema_version=$1",
                &[&version],
            )
            .await
            .unwrap();
        let error = PostgresCatalog::import_synthetic_sqlite_admin(&archive, endpoint(&config))
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::Config(reason) if reason.contains("empty dedicated database"))
        );
        let marker: i32 = observer
            .query_one(
                "SELECT schema_version FROM yoi_catalog.catalog_identity",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(marker, version);
        let admin: String = observer
            .query_one(
                "SELECT user_id FROM yoi_catalog.hosting_administrators",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(admin, setup.user.user_id);
    }
    drop(observer);
    driver.abort();
    fixture.stop();
}
