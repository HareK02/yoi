//! Storage component fixtures: real SQLite and FeatureStorage registration/open/reopen.
//! Published extension DDL is frozen shape evidence, not a replacement domain implementation.
//! The suite proves physical retention and receipt/shape rejection, not permission adoption,
//! Job recovery, Journal release, or Host authorization. Identity/adoption races belong to the
//! FeatureStorage owner's suite. No production DB, Runtime, or external service is used.

use super::*;
use crate::{REGISTRATION, SubjectRole, SubjektivStore};
use feature_storage::{FeatureDatabase, FeatureRegistration, FeatureStorage, ScopedFeatureStorage};
use rusqlite::types::Value;
use std::path::Path;

const SCOPE: &str = "published-subjektiv-formats";
const PUBLISHED: [Format; 4] = [
    Format::Cancellation19,
    Format::Consolidation20,
    Format::Fixed20,
    Format::Cancellation20,
];

type Receipt = (u32, String, String);
type TableRows = Vec<(String, Vec<Vec<Value>>)>;

fn open(root: &Path, registration: FeatureRegistration) -> (ScopedFeatureStorage, FeatureDatabase) {
    let scope = FeatureStorage::new(root).scope(SCOPE).unwrap();
    let registered = scope.register(registration).unwrap();
    let database = scope.open(&registered).unwrap();
    (scope, database)
}

fn receipts(connection: &Connection) -> Vec<Receipt> {
    connection
        .prepare(&format!(
            "SELECT version,name,applied_at FROM {HISTORY_TABLE} ORDER BY version"
        ))
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
}

fn mark_receipts(connection: &Connection) {
    // Distinct saved bytes detect delete/reinsert, even in a single wall-clock second.
    connection
        .execute(
            "UPDATE __yoi_feature_schema_migrations
             SET applied_at=printf('original-published-%d',version)",
            [],
        )
        .unwrap();
}

fn all_rows(connection: &Connection) -> TableRows {
    let names: Vec<String> = connection
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    names
        .into_iter()
        .map(|name| {
            let quoted = name.replace('"', "\"\"");
            let columns = connection
                .prepare(&format!("SELECT * FROM \"{quoted}\""))
                .unwrap()
                .column_count();
            let order = (1..=columns)
                .map(|column| column.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let mut statement = connection
                .prepare(&format!("SELECT * FROM \"{quoted}\" ORDER BY {order}"))
                .unwrap();
            let rows = statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|column| row.get(column))
                        .collect::<std::result::Result<Vec<Value>, _>>()
                })
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            (name, rows)
        })
        .collect()
}

fn history(connection: &Connection) -> Vec<(u32, String)> {
    receipts(connection)
        .into_iter()
        .map(|(version, name, _)| (version, name))
        .collect()
}

fn assert_valid(connection: &mut Connection) {
    let tx = connection.transaction().unwrap();
    validate(&tx, &history(&tx)).unwrap();
    tx.commit().unwrap();
}

fn assert_foreign_keys(connection: &Connection) {
    assert!(
        connection
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .query([])
            .unwrap()
            .next()
            .unwrap()
            .is_none()
    );
}

// These fixture functions execute the historical SQL, including rebuilds and triggers. They
// never invent alternative tables with similar names or stamp a canonical receipt on old data.
fn scope_fixture(connection: &Connection) {
    connection.execute_batch(FIXED_SCOPE_SQL).unwrap();
    // Opaque saved payloads prove byte retention, not valid domain release authority.
    connection.execute_batch(
        "INSERT INTO journal_final_scopes VALUES('fixed','remove','binding','owner-json','members',1,1,'session',NULL);
         INSERT INTO journal_final_scope_sessions VALUES('fixed','session','metadata-json');
         INSERT INTO journal_final_scope_pages VALUES('fixed','','session','page-digest');
         UPDATE journal_final_scopes SET scope_digest='frozen' WHERE request_id='fixed';
         INSERT INTO journal_scope_release_receipts VALUES('fixed','release-json');"
    ).unwrap();
}

fn cancellation_fixture(connection: &Connection) {
    let before: Vec<_> = all_rows(connection)
        .into_iter()
        .filter(|(name, _)| {
            name.starts_with("journal_final_scope") || name == "journal_scope_release_receipts"
        })
        .collect();
    connection.execute_batch(CANCELLATION_SQL).unwrap();
    for (name, rows) in before {
        let after = all_rows(connection);
        assert_eq!(
            after.iter().find(|(table, _)| table == &name).unwrap().1,
            rows
        );
    }
    connection
        .execute_batch(
            r#"INSERT INTO journal_scope_cancellations VALUES('subject-release:cancel',
            '{"request_id":"subject-release:cancel","removal_operation_id":"cancel"}');"#,
        )
        .unwrap();
}

fn consolidation_fixture(connection: &Connection) {
    connection.execute_batch(CONSOLIDATION_SQL).unwrap();
    connection.execute_batch(
        "INSERT INTO consolidation_write_bindings VALUES('published-subjektiv-formats','job','attempt','subject','runtime','worker','input','grant','deadline','revoked');"
    ).unwrap();
}

fn record(connection: &Connection, version: u32, name: &str) {
    connection
        .execute(
            &format!("INSERT INTO {HISTORY_TABLE}(version,name) VALUES(?1,?2)"),
            params![version, name],
        )
        .unwrap();
}

fn install_published_fixture(connection: &Connection, format: Format) {
    match format {
        Format::Consolidation18 | Format::Consolidation20 => {
            consolidation_fixture(connection);
            record(connection, 18, CONSOLIDATION_18);
            if format == Format::Consolidation20 {
                scope_fixture(connection);
                cancellation_fixture(connection);
                record(connection, 20, CONVERGENCE_20);
            }
        }
        Format::Fixed18 | Format::Cancellation19 | Format::Fixed20 | Format::Cancellation20 => {
            scope_fixture(connection);
            record(connection, 18, FIXED_18);
            if format != Format::Fixed18 {
                cancellation_fixture(connection);
                if matches!(format, Format::Cancellation19 | Format::Cancellation20) {
                    record(connection, 19, CANCELLATION_19);
                }
            }
            if matches!(format, Format::Fixed20 | Format::Cancellation20) {
                consolidation_fixture(connection);
                record(connection, 20, CONVERGENCE_20);
            }
        }
        Format::Common => unreachable!("common fixtures use their original registration"),
    }
}

fn published_fixture(root: &Path, format: Format) {
    let (scope, database) = open(root, FeatureRegistration::new(SUBJEKTIV_FEATURE_ID, &[]));
    database
        .transaction(|tx| {
            crate::schema::create(tx)?;
            for (index, name) in COMMON_NAMES.iter().enumerate() {
                record(tx, index as u32 + 1, name);
            }
            install_published_fixture(tx, format);
            Ok(())
        })
        .unwrap();
    let store = SubjektivStore::from_database(database.clone()).unwrap();
    store
        .create_subject_with_behavior(
            SubjectRole::new("retained").unwrap(),
            "原文: retained\n".into(),
        )
        .unwrap();
    database.transaction(|tx| {
        // Permanent erasure evidence is deliberately not tied to a live Subject FK.
        tx.execute_batch(
            "INSERT INTO journal_erased_sessions VALUES('erased-session','erased-subject','erasure','erased-at');
             INSERT INTO subject_deletions VALUES('erased-subject','delete-request',1,'started-at');
             INSERT INTO subject_deleted_workers VALUES('erased-subject','old-runtime','old-worker');
             INSERT INTO subject_deleted_sessions VALUES('erased-subject','erased-session');"
        )?;
        mark_receipts(tx);
        Ok(())
    }).unwrap();
    drop(store);
    drop(database);
    scope.shutdown().unwrap();
}

fn database_path(root: &Path) -> std::path::PathBuf {
    root.join(SCOPE).join("features/subjektiv.sqlite")
}

#[test]
fn published_families_add_failure_receipts_without_changing_original_data() {
    for format in PUBLISHED {
        let temp = tempfile::tempdir().unwrap();
        published_fixture(temp.path(), format);
        let mut original = Connection::open(database_path(temp.path())).unwrap();
        assert_valid(&mut original);
        assert_eq!(recognize(&history(&original)).unwrap(), format);
        let saved_shape = domain_shape(&original).unwrap();
        let saved_rows = all_rows(&original);
        let saved_receipts = receipts(&original);
        drop(original);

        // Only the common failure-receipt extension is added; published domain
        // extensions and their original migration identities remain untouched.
        for _ in 0..2 {
            let (scope, database) = open(temp.path(), REGISTRATION);
            database
                .with_connection(|connection| {
                    let shape = domain_shape(connection)?;
                    assert_eq!(
                        shape,
                        reference_shape_with_failures(format, true)?,
                        "{format:?}"
                    );
                    assert!(saved_shape.iter().all(|object| shape.contains(object)));
                    let rows = all_rows(connection);
                    for (table, saved) in &saved_rows {
                        if table != HISTORY_TABLE {
                            assert_eq!(
                                &rows.iter().find(|(name, _)| name == table).unwrap().1,
                                saved
                            );
                        }
                    }
                    let current = receipts(connection);
                    assert_eq!(
                        &current[..saved_receipts.len()],
                        saved_receipts.as_slice(),
                        "{format:?}"
                    );
                    assert_eq!(current.len(), saved_receipts.len() + 1);
                    assert_eq!(current.last().unwrap().0, 21);
                    assert_foreign_keys(connection);
                    Ok(())
                })
                .unwrap();
            drop(database);
            scope.shutdown().unwrap();
        }
    }
}

#[test]
fn unknown_mixed_missing_receipts_and_shape_mismatches_refuse_without_mutation() {
    let cases = [
        (
            Format::Cancellation19,
            "DELETE FROM __yoi_feature_schema_migrations WHERE version=19",
        ),
        (
            Format::Consolidation20,
            "DELETE FROM __yoi_feature_schema_migrations WHERE version=18",
        ),
        (
            Format::Fixed20,
            "UPDATE __yoi_feature_schema_migrations SET name='unknown provenance' WHERE version=20",
        ),
        (
            Format::Cancellation20,
            "DELETE FROM __yoi_feature_schema_migrations WHERE version=3",
        ),
        (
            Format::Cancellation20,
            "INSERT INTO __yoi_feature_schema_migrations(version,name) VALUES(21,'future')",
        ),
        (
            Format::Cancellation20,
            "CREATE TABLE unknown_payload(secret BLOB)",
        ),
    ];
    for (format, corrupt) in cases {
        let temp = tempfile::tempdir().unwrap();
        published_fixture(temp.path(), format);
        let mut raw = Connection::open(database_path(temp.path())).unwrap();
        raw.execute_batch(corrupt).unwrap();
        // Snapshot AFTER deliberate corruption. Rejection must not repair or adopt it.
        let saved_shape = domain_shape(&raw).unwrap();
        let saved_rows = all_rows(&raw);
        let tx = raw.transaction().unwrap();
        let error = validate(&tx, &history(&tx)).unwrap_err();
        assert!(
            matches!(error, FeatureStorageError::MigrationHistory { .. }),
            "{format:?}: {corrupt}: {error}"
        );
        drop(tx);
        drop(raw);

        let scope = FeatureStorage::new(temp.path()).scope(SCOPE).unwrap();
        let registered = scope.register(REGISTRATION).unwrap();
        let result = scope.open(&registered);
        assert!(
            matches!(result, Err(FeatureStorageError::MigrationHistory { .. })),
            "{format:?}: {corrupt}"
        );
        scope.shutdown().unwrap();
        let raw = Connection::open(database_path(temp.path())).unwrap();
        assert_eq!(domain_shape(&raw).unwrap(), saved_shape);
        assert_eq!(all_rows(&raw), saved_rows);
    }
}

#[test]
fn mixed_known_families_are_not_inferred_from_column_presence() {
    let temp = tempfile::tempdir().unwrap();
    published_fixture(temp.path(), Format::Cancellation19);
    let mut raw = Connection::open(database_path(temp.path())).unwrap();
    consolidation_fixture(&raw);
    let before = all_rows(&raw);
    let shape = domain_shape(&raw).unwrap();
    let tx = raw.transaction().unwrap();
    let error = validate(&tx, &history(&tx)).unwrap_err();
    assert!(error.to_string().contains("SQLite shape"));
    drop(tx);
    assert_eq!(all_rows(&raw), before);
    assert_eq!(domain_shape(&raw).unwrap(), shape);
    drop(raw);
    let scope = FeatureStorage::new(temp.path()).scope(SCOPE).unwrap();
    let registered = scope.register(REGISTRATION).unwrap();
    assert!(matches!(
        scope.open(&registered),
        Err(FeatureStorageError::MigrationHistory { .. })
    ));
    scope.shutdown().unwrap();
    let raw = Connection::open(database_path(temp.path())).unwrap();
    assert_eq!(all_rows(&raw), before);
    assert_eq!(domain_shape(&raw).unwrap(), shape);
}

#[test]
fn nonempty_schema_without_receipt_table_is_not_treated_as_new() {
    let temp = tempfile::tempdir().unwrap();
    published_fixture(temp.path(), Format::Cancellation19);
    let mut raw = Connection::open(database_path(temp.path())).unwrap();
    raw.execute_batch("DROP TABLE __yoi_feature_schema_migrations;")
        .unwrap();
    let before = all_rows(&raw);
    let shape = domain_shape(&raw).unwrap();
    let tx = raw.transaction().unwrap();
    assert!(matches!(
        validate(&tx, &[]),
        Err(FeatureStorageError::MigrationHistory { .. })
    ));
    drop(tx);
    drop(raw);
    let scope = FeatureStorage::new(temp.path()).scope(SCOPE).unwrap();
    let registered = scope.register(REGISTRATION).unwrap();
    assert!(matches!(
        scope.open(&registered),
        Err(FeatureStorageError::MigrationHistory { .. })
    ));
    scope.shutdown().unwrap();
    let raw = Connection::open(database_path(temp.path())).unwrap();
    // Even the engine's CREATE TABLE IF NOT EXISTS must roll back after rejection.
    assert_eq!(all_rows(&raw), before);
    assert_eq!(domain_shape(&raw).unwrap(), shape);
}

#[test]
fn direct_current_baseline_reopens_and_older_or_future_receipts_refuse() {
    let temp = tempfile::tempdir().unwrap();
    let (scope, db) = open(temp.path(), REGISTRATION);
    db.with_connection(|c| {
        assert_eq!(
            history(c),
            vec![(21, crate::surface_failure::MIGRATION_NAME.into())]
        );
        assert_eq!(
            domain_shape(c)?,
            reference_shape_with_failures(Format::Common, true)?
        );
        Ok(())
    })
    .unwrap();
    let subject = SubjektivStore::from_database(db.clone())
        .unwrap()
        .create_subject_with_behavior(SubjectRole::new("retained").unwrap(), "current-data".into())
        .unwrap();
    drop(db);
    scope.shutdown().unwrap();
    let (scope, db) = open(temp.path(), REGISTRATION);
    assert_eq!(
        SubjektivStore::from_database(db.clone())
            .unwrap()
            .subject(&subject.id)
            .unwrap(),
        Some(subject)
    );
    drop(db);
    scope.shutdown().unwrap();
    for version in [18, 22] {
        let c = Connection::open(database_path(temp.path())).unwrap();
        c.execute(
            "UPDATE __yoi_feature_schema_migrations SET version=?1",
            [version],
        )
        .unwrap();
        let before = all_rows(&c);
        drop(c);
        let scope = FeatureStorage::new(temp.path()).scope(SCOPE).unwrap();
        let registration = scope.register(REGISTRATION).unwrap();
        assert!(scope.open(&registration).is_err());
        scope.shutdown().unwrap();
        let c = Connection::open(database_path(temp.path())).unwrap();
        assert_eq!(all_rows(&c), before);
        c.execute("UPDATE __yoi_feature_schema_migrations SET version=21", [])
            .unwrap();
    }
}

#[test]
fn retained_receipt_failure_rolls_back_schema_then_retry_reopens() {
    let temp = tempfile::tempdir().unwrap();
    published_fixture(temp.path(), Format::Cancellation19);
    let mut c = Connection::open(database_path(temp.path())).unwrap();
    let before = all_rows(&c);
    let shape = domain_shape(&c).unwrap();
    c.execute_batch("CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON main.__yoi_feature_schema_migrations WHEN NEW.version=21 BEGIN SELECT RAISE(ABORT,'receipt failure'); END;").unwrap();
    {
        let tx = c.transaction().unwrap();
        validate(&tx, &history(&tx)).unwrap();
        crate::surface_failure::migrate(&tx).unwrap();
        assert!(
            tx.execute(
                "INSERT INTO __yoi_feature_schema_migrations(version,name) VALUES(21,?1)",
                [crate::surface_failure::MIGRATION_NAME]
            )
            .is_err()
        );
    }
    assert_eq!(all_rows(&c), before);
    assert_eq!(domain_shape(&c).unwrap(), shape);
    drop(c);
    for _ in 0..2 {
        let (scope, db) = open(temp.path(), REGISTRATION);
        db.with_connection(|c| {
            assert_eq!(history(c).last().unwrap().0, 21);
            assert_foreign_keys(c);
            Ok(())
        })
        .unwrap();
        drop(db);
        scope.shutdown().unwrap();
    }
}

#[test]
fn retained_current_histories_keep_original_extension_shapes_and_receipt_bytes() {
    for format in [
        Format::Common,
        Format::Consolidation18,
        Format::Fixed18,
        Format::Cancellation19,
        Format::Consolidation20,
        Format::Fixed20,
        Format::Cancellation20,
    ] {
        let temp = tempfile::tempdir().unwrap();
        if format == Format::Common {
            let (scope, db) = open(temp.path(), REGISTRATION);
            db.transaction(|tx| {
                tx.execute("DELETE FROM __yoi_feature_schema_migrations", [])?;
                for (i, name) in COMMON_NAMES.iter().enumerate() {
                    record(tx, i as u32 + 1, name);
                }
                record(tx, 21, crate::surface_failure::MIGRATION_NAME);
                Ok(())
            })
            .unwrap();
            drop(db);
            scope.shutdown().unwrap();
        } else {
            published_fixture(temp.path(), format);
            let mut c = Connection::open(database_path(temp.path())).unwrap();
            let tx = c.transaction().unwrap();
            crate::surface_failure::migrate(&tx).unwrap();
            record(&tx, 21, crate::surface_failure::MIGRATION_NAME);
            tx.commit().unwrap();
        }
        let c = Connection::open(database_path(temp.path())).unwrap();
        mark_receipts(&c);
        let before = all_rows(&c);
        let shape = domain_shape(&c).unwrap();
        drop(c);
        for _ in 0..2 {
            let (scope, db) = open(temp.path(), REGISTRATION);
            db.with_connection(|c| {
                assert_eq!(all_rows(c), before);
                assert_eq!(domain_shape(c)?, shape);
                assert_foreign_keys(c);
                Ok(())
            })
            .unwrap();
            drop(db);
            scope.shutdown().unwrap();
        }
    }
}

fn append_archive(tx: &Transaction<'_>) -> feature_storage::Result<()> {
    tx.execute(
        "INSERT INTO legacy_record_archive VALUES('future-test',0,'{}')",
        [],
    )?;
    Ok(())
}
fn validate_future(tx: &Transaction<'_>, applied: &[(u32, String)]) -> feature_storage::Result<()> {
    let history = if applied
        .last()
        .is_some_and(|(v, n)| *v == 22 && n == "test future archive")
    {
        &applied[..applied.len() - 1]
    } else {
        applied
    };
    validate(tx, history)
}
#[test]
fn retained_and_direct_histories_allow_explicit_future_append_once() {
    static PLAN: &[crate::FeatureMigration] = &[
        crate::FeatureMigration::new(
            21,
            crate::surface_failure::MIGRATION_NAME,
            crate::surface_failure::migrate,
        ),
        crate::FeatureMigration::new(22, "test future archive", append_archive),
    ];
    let registration = FeatureRegistration::new(SUBJEKTIV_FEATURE_ID, PLAN)
        .with_history_validation(validate_future)
        .with_baseline(
            21,
            crate::surface_failure::MIGRATION_NAME,
            crate::create_current_schema,
        );
    for retained in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        if retained {
            published_fixture(temp.path(), Format::Cancellation19);
        }
        for _ in 0..2 {
            let (scope, db) = open(temp.path(), registration);
            db.with_connection(|c|{
                assert_eq!(history(c).last().unwrap(),&(22,"test future archive".into()));
                assert_eq!(c.query_row("SELECT count(*) FROM legacy_record_archive WHERE source_table='future-test'",[],|r|r.get::<_,u32>(0))?,1);
                Ok(())
            }).unwrap();
            drop(db);
            scope.shutdown().unwrap();
        }
    }
}

#[test]
fn retained_failure_projection_is_not_forged_into_an_attempt_receipt() {
    let temp = tempfile::tempdir().unwrap();
    published_fixture(temp.path(), Format::Cancellation19);
    let (scope, db) = open(
        temp.path(),
        FeatureRegistration::new(SUBJEKTIV_FEATURE_ID, &[]).with_history_validation(validate),
    );
    let store = SubjektivStore::from_database(db.clone()).unwrap();
    let subject = store
        .create_subject(SubjectRole::new("retained-failure").unwrap())
        .unwrap();
    let run = store
        .prepare_job_surface_generation(&subject.id, Some(("job", "attempt")))
        .unwrap();
    store.memory_transaction(|tx| {
        tx.execute("INSERT INTO surface_generation_state(subject_id,memory_fingerprint,status,reason_code,updated_at) VALUES(?1,?2,'failed','editor_failed','original-time')",
            params![subject.id, run.memory_fingerprint])?;
        Ok(())
    }).unwrap();
    drop(store);
    drop(db);
    scope.shutdown().unwrap();
    for _ in 0..2 {
        let (scope, db) = open(temp.path(), REGISTRATION);
        let store = SubjektivStore::from_database(db.clone()).unwrap();
        assert_eq!(
            store.resident_surface(&subject.id).unwrap().availability,
            crate::SurfaceAvailability::Failed
        );
        assert!(
            crate::job::lookup_result(&store, &subject.id, &[], "job", "attempt")
                .unwrap()
                .is_none()
        );
        db.with_connection(|c| {
            assert_eq!(
                c.query_row(
                    "SELECT count(*) FROM surface_generation_failures",
                    [],
                    |r| r.get::<_, u32>(0)
                )?,
                0
            );
            assert_eq!(
                c.query_row(
                    "SELECT updated_at FROM surface_generation_state WHERE subject_id=?1",
                    [&subject.id],
                    |r| r.get::<_, String>(0)
                )?,
                "original-time"
            );
            Ok(())
        })
        .unwrap();
        drop(store);
        drop(db);
        scope.shutdown().unwrap();
    }
}
