//! Exercise old product writes, source rejection and late PG reconciliation
//! failure through the existing offline transaction and private PG fixture.

use crate::store::ControlPlaneStore;
use flow::FlowSourceKind;

use super::*;

const OLD: &str = r#"{
    schema_version = 1; name = "coder-review"; initial = "done";
    states = { done = { instructions = "既存"; terminal = true; }; };
}"#;

fn flow_archive(fault: &str) -> (tempfile::TempDir, PathBuf) {
    archive_with(|db| {
        let store = SqliteWorkspaceStore::open(db.path().unwrap()).unwrap();
        for (path, content, at) in [
            ("flows/coder-review.dcdl", OLD.to_owned(), "t3"),
            (
                "updated/coder-review.dcdl",
                OLD.replace("既存", "現行"),
                "t4",
            ),
        ] {
            store
                .put_flow_source_for_kind(
                    "workspace",
                    FlowSourceKind::Workspace,
                    path,
                    &content,
                    at,
                )
                .unwrap();
        }
        drop(store);
        db.execute_batch(fault).unwrap();
    })
}

#[test]
fn unrepresentable_legacy_flow_rows_are_refused_without_substitution() {
    for (fault, diagnostic) in [
        (
            "UPDATE flow_sources SET source_kind='builtin'",
            "source kind",
        ),
        (
            "UPDATE flow_sources SET content='other'",
            "current content mismatch",
        ),
        (
            "DELETE FROM flow_source_contents WHERE created_at='t4'",
            "current content mismatch",
        ),
        (
            "UPDATE flow_sources SET path='different.dcdl'",
            "path does not match",
        ),
        (
            "UPDATE flow_source_contents SET content_digest='other' WHERE created_at='t3'",
            "content identity mismatch",
        ),
        (
            "UPDATE flow_source_contents SET definition_json=replace(definition_json,'既存','違い') WHERE created_at='t3'",
            "definition mismatch",
        ),
        (
            "ALTER TABLE flow_sources ADD COLUMN unknown_value TEXT",
            "Server schema or saved receipts do not match",
        ),
    ] {
        let (_dir, path) = flow_archive(fault);
        let err = Snapshot::read(&path).err().expect(fault);
        assert!(err.to_string().contains(diagnostic), "{fault}: {err}");
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn sqlite_flow_source_mismatch_rolls_back_schema_rows_and_allocators() {
    let (_dir, path) = flow_archive("");
    let state = Snapshot::read(&path).unwrap();
    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let (observer, driver) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);
    let err = state
        .import(endpoint(&config), async |tx| {
            // Fault after both Flow tables and the global allocators were written.
            tx.batch_execute("UPDATE yoi_catalog.flow_source_contents SET content='other'::bytea WHERE created_at='t3'")
                .await.map_err(unavailable)?;
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("flow_source_contents"), "{err}");
    assert!(
        observer
            .query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    // The preceding failure is definite and the target is independently empty.
    PostgresCatalog::import_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(observer.query_one(
        "SELECT last_value,is_called FROM yoi_catalog.typed_ticket_service_outbox_sequence_seq", &[],
    ).await.unwrap().get::<_, i64>(0), 11);
    drop(observer);
    driver.abort();
    pg.stop();
}
