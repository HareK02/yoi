use super::*;
use tempfile::TempDir;
use yoi_workspace_server::SqliteWorkspaceStore;

#[path = "replay_tests.rs"]
mod replay_tests;

fn fixture() -> (TempDir, std::path::PathBuf, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("source.db");
    drop(SqliteWorkspaceStore::open(&db).unwrap());
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         INSERT INTO accounts VALUES('owner','user','owner','Owner','t0','t0'),
             ('member','user','member','Member','t0','t0');
         INSERT INTO workspaces(workspace_id,display_name,state,created_at,updated_at,owner_account_id)
             VALUES('ws','Synthetic','active','t0','t0','owner');
         INSERT INTO workspace_members VALUES('ws','member','granted');
         INSERT INTO workspace_membership_changes VALUES('ws','granted');
         INSERT INTO workspace_membership_operations VALUES('ws','granted','owner','{}','{}','t0');
         INSERT INTO workspace_resource_key_counters VALUES('ws','ticket',18);
         INSERT INTO workspace_resource_keys VALUES('ws','ticket','sample-ticket',8,'T-8','t0');
         INSERT INTO worker_registry_projection_diagnostics
            VALUES(19,'ws','runtime','worker','synthetic','t0');
         DELETE FROM worker_registry_projection_diagnostics WHERE diagnostic_id=19;
         PRAGMA wal_checkpoint(TRUNCATE);",
    ).unwrap();
    (dir, db, conn)
}

#[test]
fn copy_and_restore_include_final_wal_commit_but_not_rolled_back_rows() {
    let (dir, db, writer) = fixture();
    let main_only = dir.path().join("main-only.db");
    let archive = dir.path().join("archive.db");
    let restored = dir.path().join("restored.db");
    writer.execute_batch(
        "BEGIN;
         UPDATE workspaces SET display_name='From WAL' WHERE workspace_id='ws';
         INSERT INTO worker_mutation_source_proof_jtis VALUES('ws','runtime','committed',200,'t1');
         COMMIT;
         BEGIN;
         INSERT INTO worker_mutation_source_proof_jtis VALUES('ws','runtime','rolled-back',201,'t2');
         ROLLBACK;",
    ).unwrap();
    assert!(
        fs::metadata(dir.path().join("source.db-wal"))
            .unwrap()
            .len()
            > 32
    );
    fs::copy(&db, &main_only).unwrap();
    assert!(
        compare(&db, &main_only)
            .unwrap_err()
            .to_string()
            .contains("mismatch")
    );
    copy(&db, &archive).unwrap();
    assert!(!dir.path().join("archive.db-wal").exists());
    copy(&archive, &restored).unwrap();
    compare(&db, &restored).unwrap();
    let restored = read_snapshot(&restored).unwrap();
    let jti: (String, i64, String) = restored
        .query_row(
            "SELECT jti,expires_at,consumed_at FROM worker_mutation_source_proof_jtis",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(jti, ("committed".into(), 200, "t1".into()));
    let count: i64 = restored
        .query_row(
            "SELECT count(*) FROM worker_mutation_source_proof_jtis",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let seq: i64 = restored
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name='worker_registry_projection_diagnostics'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(seq, 19);
}

#[test]
fn invalid_catalogs_stop_before_publishing_destination() {
    for (fault, expected) in [
        ("UPDATE __yoi_schema_migrations SET version=version-1", "unsupported source Server schema"),
        ("UPDATE __yoi_schema_migrations SET version=version+1", "unsupported source Server schema"),
        ("UPDATE __yoi_schema_migrations SET name='unrecognized'", "schema or saved receipts"),
        ("DROP INDEX idx_api_tokens_token_hash", "schema or saved receipts"),
        ("CREATE TABLE unclassified(value TEXT)", "unexpected object in source catalog inventory"),
        ("UPDATE merge_request_schema SET version=version-1", "schema"),
        ("PRAGMA foreign_keys=OFF; UPDATE workspaces SET owner_account_id='missing'", "foreign_key_check"),
        ("PRAGMA writable_schema=ON;
          UPDATE sqlite_schema SET rootpage=(SELECT rootpage FROM sqlite_schema WHERE name='idx_browser_sessions_token_hash')
          WHERE name='idx_api_tokens_token_hash'; PRAGMA writable_schema=OFF", "integrity_check"),
        ("UPDATE workspace_resource_key_counters SET next_sequence=8", "allocation state"),
        ("UPDATE workspace_resource_keys SET resource_key='T-18' WHERE resource_kind='ticket'",
         "next Workspace resource key is already allocated"),
        ("UPDATE workspace_resource_keys SET resource_key='W-1' WHERE resource_kind='ticket'",
         "next Workspace resource key is already allocated"),
        ("INSERT INTO worker_registry_projection_diagnostics VALUES(4,'ws','runtime','worker','test','t0');
          DELETE FROM sqlite_sequence WHERE name='worker_registry_projection_diagnostics'", "missing SQLite AUTOINCREMENT"),
    ] {
        let (dir, db, writer) = fixture();
        writer.execute_batch(fault).unwrap();
        let destination = dir.path().join("archive.db");
        let error = copy(&db, &destination).expect_err(fault);
        assert!(error.to_string().contains(expected), "{fault}: {error}");
        assert!(!destination.exists());
    }
}

#[test]
fn same_count_history_and_permission_changes_are_not_equivalent() {
    let (dir, db, _writer) = fixture();
    let backup = dir.path().join("archive.db");
    for (name, sql) in [
        (
            "workspace_membership_operations",
            "UPDATE workspace_membership_operations SET receipt_json='[]'",
        ),
        (
            "workspace_members",
            "UPDATE workspace_members SET membership_key='different'",
        ),
        (
            "workspace_resource_key_counters",
            "UPDATE workspace_resource_key_counters SET next_sequence=19",
        ),
    ] {
        let candidate = dir.path().join(format!("{name}.db"));
        copy(&db, &candidate).unwrap();
        Connection::open(&candidate)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        let error = compare(&db, &candidate).unwrap_err().to_string();
        assert_eq!(error, format!("stored row mismatch in {name}"));
    }
    fs::write(&backup, b"preserve existing output").unwrap();
    assert!(copy(&db, &backup).is_err());
    assert_eq!(fs::read(&backup).unwrap(), b"preserve existing output");
    let stale_sidecar_target = dir.path().join("unsafe.db");
    fs::write(dir.path().join("unsafe.db-wal"), b"preserve sidecar").unwrap();
    assert!(copy(&db, &stale_sidecar_target).is_err());
    assert!(!stale_sidecar_target.exists());
}
