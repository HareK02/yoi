//! Exercises Drive's production baseline registration with real temporary SQLite storage.
//! Schema parity uses the frozen chain as a reference; no storage boundary is mocked.
use super::{MIGRATIONS, create_current_schema};
use crate::{Drive, Mutation, RequestStatus};
use feature_storage::{FeatureDatabase, FeatureRegistration, FeatureStorage};
use rusqlite::{Connection, Transaction, types::Value};

fn receipts(database: &FeatureDatabase) -> Vec<(u32, String)> {
    database
        .with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT version,name FROM __yoi_feature_schema_migrations ORDER BY version",
            )?;
            Ok(statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .unwrap()
}

#[test]
fn fresh_drive_records_only_current_baseline_and_reopens_committed_content() {
    let temp = tempfile::tempdir().unwrap();
    let metadata = temp.path().join("metadata");
    let blobs = temp.path().join("blobs");
    let created = {
        let storage = FeatureStorage::new(&metadata).workspace("ws").unwrap();
        let registration = Drive::register(&storage).unwrap();
        let drive = Drive::open(&storage, &registration, &blobs).unwrap();
        assert_eq!(
            receipts(&drive.database),
            [(3, "name_legacy_replay_counter".into())]
        );
        drive
            .database
            .with_connection(|connection| {
                let count: i64 = connection.query_row(
                    "SELECT count(*) FROM drive_legacy_replays",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(count, 0);
                Ok(())
            })
            .unwrap();
        drive
            .mutate(
                "fresh-create",
                "actor",
                Mutation::CreateFile {
                    parent: drive.root().unwrap().id,
                    name: "file".into(),
                    content_type: "text/plain".into(),
                    bytes: b"baseline content".to_vec(),
                },
            )
            .unwrap()
    };
    let storage = FeatureStorage::new(&metadata).workspace("ws").unwrap();
    let registration = Drive::register(&storage).unwrap();
    let drive = Drive::open(&storage, &registration, &blobs).unwrap();
    assert_eq!(
        receipts(&drive.database),
        [(3, "name_legacy_replay_counter".into())]
    );
    assert_eq!(drive.metadata(created.node.id).unwrap(), created.node);
    assert_eq!(
        drive
            .read(created.node.id, "fresh-create", 0, 100)
            .unwrap()
            .bytes,
        b"baseline content"
    );
    assert_eq!(
        drive.request_status("fresh-create").unwrap(),
        RequestStatus::Committed { result: created }
    );
}

#[test]
fn baseline_registration_preserves_full_legacy_chain_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let expected: Vec<_> = MIGRATIONS
        .iter()
        .map(|migration| (migration.version(), migration.name().to_owned()))
        .collect();
    {
        let storage = FeatureStorage::new(temp.path()).workspace("ws").unwrap();
        let registration = storage
            .register(FeatureRegistration::new("workspace-drive", MIGRATIONS))
            .unwrap();
        let database = storage.open(&registration).unwrap();
        assert_eq!(receipts(&database), expected);
    }
    let storage = FeatureStorage::new(temp.path()).workspace("ws").unwrap();
    let registration = Drive::register(&storage).unwrap();
    let database = storage.open(&registration).unwrap();
    assert_eq!(receipts(&database), expected);
}

fn rows(connection: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut statement = connection.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| {
            (0..columns).map(|column| row.get(column)).collect()
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn schema_shape(connection: &Connection) -> Vec<Vec<Vec<Value>>> {
    let mut shape = vec![rows(
        connection,
        "SELECT type,name,tbl_name FROM sqlite_schema WHERE tbl_name GLOB 'drive_*' ORDER BY type,name",
    )];
    for table in [
        "drive_state",
        "drive_nodes",
        "drive_receipts",
        "drive_legacy_replays",
    ] {
        for pragma in ["table_xinfo", "foreign_key_list", "index_list"] {
            shape.push(rows(connection, &format!("PRAGMA {pragma}('{table}')")));
        }
    }
    let indexes = rows(
        connection,
        "SELECT name,sql FROM sqlite_schema WHERE type='index' AND tbl_name GLOB 'drive_*' ORDER BY name",
    );
    for index in &indexes {
        let Value::Text(name) = &index[0] else {
            panic!("index name is not text")
        };
        shape.push(rows(connection, &format!("PRAGMA index_xinfo('{name}')")));
    }
    shape.push(indexes);
    shape
}

fn assert_current_constraints(connection: &Connection) {
    connection
        .execute_batch(
            "INSERT INTO drive_state(singleton,workspace_id) VALUES(1,'ws');
             INSERT INTO drive_nodes(id,workspace_id,parent_id,name,kind,size,updated_by,updated_at_ms)
                VALUES(1,'ws',NULL,'','directory',0,'server',42),
                      (2,'ws',1,'folder','directory',0,'actor',42);",
        )
        .unwrap();
    for sql in [
        "UPDATE drive_state SET singleton=2",
        "UPDATE drive_state SET deleting=2",
        "UPDATE drive_nodes SET workspace_id='other' WHERE id=2",
        "UPDATE drive_nodes SET parent_id=99 WHERE id=2",
        "UPDATE drive_nodes SET parent_id=NULL WHERE id=2",
        "UPDATE drive_nodes SET name=replace(hex(zeroblob(128)),'0','é') WHERE id=2",
        "UPDATE drive_nodes SET kind='other' WHERE id=2",
        "UPDATE drive_nodes SET kind='file' WHERE id=2",
        "UPDATE drive_nodes SET blob_key='blob' WHERE id=2",
        "UPDATE drive_nodes SET content_type='text/plain' WHERE id=2",
        "UPDATE drive_nodes SET size=1 WHERE id=2",
        "UPDATE drive_nodes SET last_mutation_id=NULL WHERE id=2",
        "INSERT INTO drive_nodes(workspace_id,parent_id,name,kind,size,updated_by,updated_at_ms)
            VALUES('ws',1,'folder','directory',0,'actor',42)",
        "INSERT INTO drive_nodes(workspace_id,parent_id,name,kind,blob_key,size,content_type,updated_by,updated_at_ms)
            VALUES('ws',1,'file','file','blob',-1,'text/plain','actor',42)",
        "INSERT INTO drive_nodes(workspace_id,parent_id,name,kind,blob_key,size,content_type,updated_by,updated_at_ms)
            VALUES('ws',1,'file','file','blob',16777217,'text/plain','actor',42)",
        "INSERT INTO drive_legacy_replays VALUES('missing','predecessor','1')",
    ] {
        assert!(matches!(
            connection.execute_batch(sql),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::ConstraintViolation
        ), "constraint not enforced: {sql}");
    }
    connection
        .execute_batch(
            "INSERT INTO drive_receipts VALUES('request','original-digest','{}',42);
             INSERT INTO drive_legacy_replays VALUES('request','predecessor','1');
             DELETE FROM drive_receipts WHERE request_id='request';",
        )
        .unwrap();
    assert_eq!(
        rows(connection, "SELECT count(*) FROM drive_legacy_replays"),
        vec![vec![Value::Integer(0)]]
    );
}

#[test]
fn direct_current_schema_matches_frozen_chain_structure_and_constraints() {
    let mut direct = Connection::open_in_memory().unwrap();
    let mut upgraded = Connection::open_in_memory().unwrap();
    for connection in [&mut direct, &mut upgraded] {
        connection
            .pragma_update(None, "foreign_keys", true)
            .unwrap();
    }
    let tx = direct.transaction().unwrap();
    create_current_schema(&tx).unwrap();
    tx.commit().unwrap();
    let tx = upgraded.transaction().unwrap();
    for migration in MIGRATIONS {
        migration.apply(&tx).unwrap();
    }
    tx.commit().unwrap();
    assert_eq!(schema_shape(&direct), schema_shape(&upgraded));
    for connection in [&direct, &upgraded] {
        assert_current_constraints(connection);
    }
}

fn failing_baseline(tx: &Transaction<'_>) -> feature_storage::Result<()> {
    create_current_schema(tx)?;
    tx.execute(
        "INSERT INTO drive_state(singleton,workspace_id) VALUES(1,'ws')",
        [],
    )?;
    Err(feature_storage::FeatureStorageError::operation(
        "injected failure after baseline DDL and data",
    ))
}

fn retry_baseline(tx: &Transaction<'_>) -> feature_storage::Result<()> {
    let objects: i64 = tx.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE name GLOB 'drive_*'",
        [],
        |row| row.get(0),
    )?;
    let history: i64 = tx.query_row(
        "SELECT count(*) FROM __yoi_feature_schema_migrations",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(objects, 0, "failed initializer left domain schema or data");
    assert_eq!(history, 0, "failed initializer left a receipt");
    create_current_schema(tx)
}

#[test]
fn failed_direct_initialization_rolls_back_schema_data_and_receipt_before_retry() {
    let temp = tempfile::tempdir().unwrap();
    {
        let storage = FeatureStorage::new(temp.path()).workspace("ws").unwrap();
        let registration = storage
            .register(
                FeatureRegistration::new("workspace-drive", MIGRATIONS).with_baseline(
                    3,
                    "name_legacy_replay_counter",
                    failing_baseline,
                ),
            )
            .unwrap();
        assert!(storage.open(&registration).is_err());
    }
    let storage = FeatureStorage::new(temp.path()).workspace("ws").unwrap();
    let registration = storage
        .register(
            FeatureRegistration::new("workspace-drive", MIGRATIONS).with_baseline(
                3,
                "name_legacy_replay_counter",
                retry_baseline,
            ),
        )
        .unwrap();
    let database = storage.open(&registration).unwrap();
    assert_eq!(
        receipts(&database),
        [(3, "name_legacy_replay_counter".into())]
    );
}
