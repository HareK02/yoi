//! Real SQLite baseline creation, receipt atomicity, and future append through the production engine.
use super::*;

fn obsolete(_: &Transaction<'_>) -> Result<()> {
    panic!("new databases must never execute retained historical conversions")
}
fn current(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE items(value TEXT NOT NULL UNIQUE); INSERT INTO items VALUES('saved');",
    )?;
    Ok(())
}
fn append(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("ALTER TABLE items ADD COLUMN extra TEXT NOT NULL DEFAULT 'future';")?;
    Ok(())
}
static PLAN: &[FeatureMigration] = &[
    FeatureMigration::new(1, "original", obsolete),
    FeatureMigration::new(2, "current", obsolete),
    FeatureMigration::new(3, "append", append),
];
const BASE: FeatureRegistration =
    FeatureRegistration::new("baseline", PLAN).with_baseline(2, "current", current);

#[test]
fn direct_baseline_skips_chain_appends_future_and_reopens_once() {
    let temp = tempfile::tempdir().unwrap();
    let mut saved = None;
    for _ in 0..2 {
        let storage = FeatureStorage::new(temp.path());
        let registered = storage.register(BASE).unwrap();
        let db = storage
            .scope("workspace")
            .unwrap()
            .open(&registered)
            .unwrap();
        db.with_connection(|c| {
            let rows:Vec<(u32,String,String)>=c.prepare("SELECT version,name,applied_at FROM __yoi_feature_schema_migrations ORDER BY version")?.query_map([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?.collect::<std::result::Result<_,_>>()?;
            assert_eq!(rows.iter().map(|r|(r.0,r.1.as_str())).collect::<Vec<_>>(),[(2,"current"),(3,"append")]);
            if let Some(saved)=&saved { assert_eq!(&rows,saved); } else { saved=Some(rows); }
            let value:(String,String)=c.query_row("SELECT value,extra FROM items",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
            assert_eq!(value,("saved".into(),"future".into()));
            Ok(())
        }).unwrap();
        drop(db);
        storage.shutdown().unwrap();
    }
}

#[test]
fn baseline_receipt_failure_rolls_back_schema_data_and_retries() {
    let mut c = Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE __yoi_feature_schema_migrations(version INTEGER PRIMARY KEY,name TEXT NOT NULL,applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
    CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON main.__yoi_feature_schema_migrations WHEN NEW.version=2 BEGIN SELECT RAISE(ABORT,'receipt failure'); END;").unwrap();
    {
        let tx = c.transaction().unwrap();
        assert!(migrate(&tx, "baseline", BASE).is_err());
    }
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='items'",
            [],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM __yoi_feature_schema_migrations",
            [],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        0
    );
    c.execute_batch("DROP TRIGGER fail_receipt").unwrap();
    let tx = c.transaction().unwrap();
    migrate(&tx, "baseline", BASE).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        c.query_row("SELECT extra FROM items", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "future"
    );
}

#[test]
fn missing_history_never_initializes_nonempty_schema_and_bad_baseline_rejects() {
    let temp = tempfile::tempdir().unwrap();
    let storage = FeatureStorage::new(temp.path());
    assert!(matches!(
        storage.register(
            FeatureRegistration::new("invalid", PLAN).with_baseline(4, "unknown", current)
        ),
        Err(FeatureStorageError::InvalidMigrationPlan { .. })
    ));
    let mut c = Connection::open_in_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE original(value TEXT); INSERT INTO original VALUES('do not erase');",
    )
    .unwrap();
    {
        let tx = c.transaction().unwrap();
        assert!(migrate(&tx, "baseline", BASE).is_err());
    }
    assert_eq!(
        c.query_row("SELECT value FROM original", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "do not erase"
    );
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='__yoi_feature_schema_migrations'",
            [],
            |r| r.get::<_, u32>(0)
        )
        .unwrap(),
        0
    );
}
