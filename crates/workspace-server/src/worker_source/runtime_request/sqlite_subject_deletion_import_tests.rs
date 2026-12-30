//! Rehearse offline retention without adopting SQLite deletion authority.

use super::*;

const SEED: &str = r#"
    INSERT INTO worker_removal_operations
        (operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,
         worker_updated_at,policy_id,policy_digest,session_disposition,metadata_disposition,
         archive_retention_kind,diagnostics_disposition,blockers_json,state,reason,created_at,updated_at)
    VALUES ('dispatch','dispatch-plan','dispatch-fingerprint','workspace','external','created',
            't2','policy','digest','purge','purge','forever','purge','[ ]','executing','test','t2','t2'),
           ('job-removal','job-plan','job-fingerprint','workspace','external','unknown',
            't3','policy','digest','purge','purge','forever','purge','[ ]','executing','test','t4','t4'),
           ('prior-success','prior-plan','prior-fingerprint','workspace','external','compensated',
            't1','policy','digest','purge','purge','forever','purge','[ ]','succeeded','test','t1','t2');

    INSERT INTO subject_deletions VALUES
        ('workspace','partial','delete-partial',0,0),
        ('workspace','terminal','delete-terminal',0,0);
    INSERT INTO subject_deletion_workers VALUES
        ('workspace','partial','external','created',0,NULL,0),
        ('workspace','terminal','external','unknown',1,NULL,0),
        ('workspace','terminal','external','compensated',0,'prior-success',0);
    INSERT INTO subject_deletion_removals
        (workspace_id,subject_id,runtime_id,worker_id,operation_id,input_fingerprint,request_json)
    VALUES ('workspace','partial','external','created','dispatch','dispatch-fingerprint',
            '{ "operation_id" : "dispatch", "input_fingerprint" : "dispatch-fingerprint",
               "archive_id" : null, "workspace_id" : "workspace", "source_runtime_id" : "external",
               "worker_id" : "created", "source_created_at" : "t0", "removed_at" : "t2",
               "effective_profile" : null, "retention_class" : null, "policy_id" : "policy",
               "session_disposition" : "purge", "diagnostics_disposition" : "purge" }'),
           ('workspace','terminal','external','unknown','job-removal','job-fingerprint',
            '{ "operation_id" : "job-removal", "input_fingerprint" : "job-fingerprint",
               "archive_id" : null, "workspace_id" : "workspace", "source_runtime_id" : "external",
               "worker_id" : "unknown", "source_created_at" : "t1", "removed_at" : "t4",
               "effective_profile" : "builtin:coder", "retention_class" : null, "policy_id" : "policy",
               "session_disposition" : "purge", "diagnostics_disposition" : "purge" }');

    -- The terminal Job child was pinned while executing. Advance the ordinary
    -- removal first, then save its extra Job purge evidence and finish the fence.
    UPDATE worker_create_reservations SET state='removed' WHERE allocation_key='lost';
    UPDATE core_worker_execution_grants SET revoked=1 WHERE grant_id='lost';
    DELETE FROM worker_registry WHERE workspace_id='workspace' AND runtime_id='external' AND worker_id='unknown';
    INSERT INTO worker_registry_projection_removals VALUES ('workspace','external','unknown');
    UPDATE worker_removal_operations SET state='succeeded',updated_at='t5' WHERE operation_id='job-removal';
    UPDATE subject_deletion_removals SET completed=1,job_purge_receipt_json=
        '{ "workspace_id" : "workspace", "worker_id" : "unknown",
           "operation_id" : "job-removal", "input_fingerprint" : "job-fingerprint" }'
        WHERE operation_id='job-removal';
    INSERT INTO subject_deletion_jobs VALUES ('workspace','terminal','erased-job');
    INSERT INTO subject_deletion_allocations VALUES ('workspace','terminal','lost');
    UPDATE subject_deletions SET completed=1,jobs_erased=1 WHERE subject_id='terminal';
"#;

// Order by the identity that distinguishes all rows within the fixture's Workspace.
const TABLES: [(&str, &str, usize); 5] = [
    ("subject_deletions", "subject_id", 2),
    ("subject_deletion_workers", "subject_id, worker_id", 3),
    ("subject_deletion_removals", "subject_id, worker_id", 2),
    ("subject_deletion_jobs", "job_id", 1),
    ("subject_deletion_allocations", "allocation_key", 1),
];

const MISSING_WORKER_PROOF: &str =
    "SQLite Subject deletion progress lacks canonical Worker removal/create recovery receipts";
const INCOMPLETE_PIN: &str =
    "SQLite Subject deletion progress has an incomplete pinned Worker removal receipt";
const PIN_MISMATCH: &str =
    "SQLite Subject deletion pinned request or receipt does not match retained Worker removal";

// Exercise the SQLite preflight directly, independently of any PG checks.
fn assert_preflight(db: &Connection, reason: Option<&str>) {
    let result = super::super::subject_deletion::validate(db);
    match reason {
        None => result.unwrap(),
        Some(expected) => assert!(
            matches!(&result, Err(Error::Config(actual)) if actual == expected),
            "expected {expected:?}, got {result:?}"
        ),
    }
}

#[test]
fn sqlite_subject_deletion_progress_requires_proof_at_each_fence() {
    let (_dir, path) = worker_archive(SEED);
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         INSERT INTO subject_deletions VALUES ('workspace','gone','delete-gone',0,0);
         INSERT INTO subject_deletion_workers VALUES
             ('workspace','gone','external','missing-job',1,NULL,0),
             ('workspace','gone','external','missing-body',0,NULL,0);",
    )
    .unwrap();
    assert_preflight(&db, None); // Neither gate has been reached.
    db.execute_batch("UPDATE subject_deletions SET completed=1 WHERE subject_id='gone';")
        .unwrap();
    assert_preflight(
        &db,
        Some("SQLite Subject deletion completion lacks its Job erasure fence"),
    );
    db.execute_batch("UPDATE subject_deletions SET jobs_erased=1 WHERE subject_id='gone';")
        .unwrap();
    assert_preflight(&db, Some(MISSING_WORKER_PROOF)); // Terminal without Job evidence.
    db.execute_batch("UPDATE subject_deletions SET completed=0 WHERE subject_id='gone';")
        .unwrap();
    assert_preflight(&db, Some(MISSING_WORKER_PROOF)); // Erasure alone still requires Jobs.
    db.execute_batch(
        "UPDATE subject_deletion_workers SET originals_absent=1
         WHERE subject_id='gone' AND worker_id='missing-job';",
    )
    .unwrap();
    assert_preflight(&db, None); // Non-Job proof can still be pending after erasure.
    db.execute_batch("UPDATE subject_deletions SET completed=1 WHERE subject_id='gone';")
        .unwrap();
    assert_preflight(&db, Some(MISSING_WORKER_PROOF)); // Completion also needs non-Jobs.
    db.execute_batch(
        "UPDATE subject_deletion_workers SET originals_absent=1 WHERE subject_id='gone';",
    )
    .unwrap();
    assert_preflight(&db, None);
}

const ERASURE_JOBS: &str = r#"
    INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,request_json,
        intent_fingerprint,state,current_attempt,result_json,result_digest,created_at,updated_at,completed_at)
    SELECT workspace_id,'target-job','fixture','input','ref',
        '{"job_id":"target-job","purpose":"fixture","input_ref":"ref","input":{},"instruction":"saved job","profile":"builtin:backend-job"}',
        'intent','completed',1,'{"value":1}','result','t0','t1','t1' FROM workspaces;
    INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,request_json,
        intent_fingerprint,state,current_attempt,result_json,result_digest,created_at,updated_at,completed_at)
    SELECT workspace_id,'unlisted-job',purpose,input_digest,input_ref,json_set(request_json,'$.job_id','unlisted-job'),
        intent_fingerprint,state,current_attempt,result_json,result_digest,created_at,updated_at,completed_at
        FROM backend_jobs WHERE workspace_id='workspace';
    INSERT INTO backend_job_attempts (workspace_id,job_id,attempt_id,attempt,input_digest,state,
        deadline_at,created_at,updated_at,result_json,result_digest,completed_at)
    SELECT workspace_id,job_id,'attempt',1,input_digest,'completed','t5','t0','t1',result_json,result_digest,'t1'
        FROM backend_jobs;
    INSERT INTO backend_job_result_handling
    SELECT workspace_id,job_id,attempt_id,'completed',NULL,'t1' FROM backend_job_attempts;
"#;

const PENDING_ERASURE: &str = "
    INSERT INTO subject_deletions VALUES ('workspace','subject','delete',0,0);
    INSERT INTO subject_deletion_jobs VALUES ('workspace','subject','target-job');
";

#[test]
fn sqlite_subject_deletion_job_erasure_rejects_a_retained_job_body() {
    let (_dir, path) = archive(&format!("{ERASURE_JOBS}{PENDING_ERASURE}"));
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    assert_preflight(&db, None); // An exact live Job is expected before the erasure fence.
    db.execute_batch("UPDATE subject_deletions SET jobs_erased=1 WHERE subject_id='subject';")
        .unwrap();
    let diagnostic = "SQLite Subject deletion Job erasure contradicts a retained Backend Job body";
    assert_preflight(&db, Some(diagnostic)); // Erasure alone is enough, before completion.
    let error = Snapshot::read(&path)
        .err()
        .expect("must fail archive preflight");
    assert!(
        matches!(&error, Error::Config(reason) if reason == diagnostic),
        "{error}"
    );
    db.execute_batch(
        "DELETE FROM backend_jobs WHERE workspace_id='workspace' AND job_id='target-job';
         INSERT INTO backend_job_reference_migration_targets VALUES ('workspace',NULL);
         INSERT INTO backend_job_reference_migration_jobs VALUES ('workspace','target-job');
         UPDATE subject_deletions SET completed=1 WHERE subject_id='subject';",
    )
    .unwrap();
    assert_preflight(&db, None); // Unlisted Jobs and both content-free ID ledgers remain.
}

#[test]
fn sqlite_subject_deletion_job_erasure_rejects_notification_without_job_body() {
    let (_dir, path) = archive(
        &[
            ERASURE_JOBS,
            r#"
        INSERT INTO notification_sources (workspace_id,input_event_id,role,mr_owner_operation_id,kind,facts_json)
        SELECT workspace_id,'delivery:'||job_id,'backend_job','','backend_job_result',
            json_object('job_id','target-job','result_digest',result_digest,'backend_job',
                json_object('job_id',job_id,'attempt_id','attempt','delivery_id','delivery:'||job_id))
        FROM backend_jobs;
        INSERT INTO notification_sources (workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,facts_json)
        VALUES ('workspace','ticket','ticket-delivery','conversation_subject','','comment',
                '{"backend_job":{"job_id":"target-job"}}');
        INSERT INTO notification_decisions
        SELECT sequence,workspace_id,input_event_id,'deliver','fixture','fixture',0 FROM notification_sources;
        INSERT INTO notification_requests SELECT workspace_id,delivery_id,'saved body','{}' FROM notification_decisions;
        INSERT INTO notification_acknowledgements SELECT workspace_id,delivery_id,'{}' FROM notification_requests;
        INSERT INTO notification_job_targets SELECT workspace_id,delivery_id,'{}' FROM notification_requests WHERE delivery_id='delivery:target-job';
        INSERT INTO notification_failures (workspace_id,delivery_id,code)
        SELECT workspace_id,delivery_id,'transport_failure' FROM notification_decisions;
        INSERT INTO notification_source_offers SELECT sequence,1 FROM notification_sources;
        INSERT INTO notification_source_preparation_failures (source_sequence,code)
        SELECT sequence,'source_lookup_failed' FROM notification_sources;
        "#,
            PENDING_ERASURE,
        ]
        .concat(),
    );
    let db = Connection::open(path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    assert_preflight(&db, None); // Pending erasure can retain an exact source and its evidence.
    db.execute_batch(
        "DELETE FROM backend_jobs WHERE workspace_id='workspace' AND job_id='target-job';
         UPDATE subject_deletions SET jobs_erased=1,completed=1 WHERE subject_id='subject';",
    )
    .unwrap();
    assert_preflight(
        &db,
        Some(
            "SQLite Subject deletion Job erasure contradicts a retained Backend Job notification source",
        ),
    );
    db.execute_batch(
        "DELETE FROM notification_acknowledgements WHERE workspace_id='workspace' AND delivery_id='delivery:target-job';
         DELETE FROM notification_job_targets WHERE workspace_id='workspace' AND delivery_id='delivery:target-job';
         DELETE FROM notification_failures WHERE workspace_id='workspace' AND delivery_id='delivery:target-job';
         DELETE FROM notification_requests WHERE workspace_id='workspace' AND delivery_id='delivery:target-job';
         DELETE FROM notification_source_preparation_failures WHERE source_sequence IN (
             SELECT sequence FROM notification_sources WHERE workspace_id='workspace' AND input_event_id='delivery:target-job');
         DELETE FROM notification_source_offers WHERE source_sequence IN (
             SELECT sequence FROM notification_sources WHERE workspace_id='workspace' AND input_event_id='delivery:target-job');
         DELETE FROM notification_decisions WHERE workspace_id='workspace' AND delivery_id='delivery:target-job';
         DELETE FROM notification_sources WHERE workspace_id='workspace' AND input_event_id='delivery:target-job';",
    )
    .unwrap();
    assert_preflight(&db, None); // The other Workspace and non-Job role still have evidence.
}

#[test]
fn sqlite_subject_deletion_unpinned_proof_matches_identity_and_policy() {
    let (_dir, path) = worker_archive(SEED);
    let db = Connection::open(path).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
    // SEED's terminal Subject already demonstrates exact saved prior success
    // even though its saved success uses purge metadata, not a tombstone.
    assert_preflight(&db, None);
    db.execute_batch("UPDATE worker_removal_operations SET runtime_id='revoked' WHERE operation_id='prior-success';")
        .unwrap();
    assert_preflight(
        &db,
        Some("SQLite Subject deletion prior removal is not the exact saved Worker success"),
    );
    db.execute_batch(
        "UPDATE worker_removal_operations SET runtime_id='external' WHERE operation_id='prior-success';
         INSERT INTO subject_deletions VALUES ('workspace','unpinned','delete-unpinned',1,1);
         INSERT INTO subject_deletion_workers VALUES ('workspace','unpinned','external','compensated',0,NULL,0);",
    )
    .unwrap();
    assert_preflight(&db, Some(MISSING_WORKER_PROOF)); // Unpinned cannot reuse the prior's policy.
    db.execute_batch(
        "INSERT INTO worker_removal_operations
            (operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,
             worker_updated_at,policy_id,policy_digest,session_disposition,metadata_disposition,
             archive_retention_kind,diagnostics_disposition,blockers_json,state,reason,created_at,updated_at)
         VALUES ('current','current-plan','current-fingerprint','workspace','external','compensated',
                 't1','policy','digest','archive','tombstone','forever','retain','[]','succeeded','test','t5','t5');",
    )
    .unwrap();
    assert_preflight(&db, None);
    for (near_match, exact) in [
        ("workspace_id='also-rehearsal'", "workspace_id='workspace'"),
        ("runtime_id='revoked'", "runtime_id='external'"),
        ("worker_id='other'", "worker_id='compensated'"),
        ("state='failed'", "state='succeeded'"),
        (
            "metadata_disposition='purge'",
            "metadata_disposition='tombstone'",
        ),
        (
            "archive_retention_kind='for_seconds',archive_retention_seconds=60",
            "archive_retention_kind='forever',archive_retention_seconds=NULL",
        ),
        (
            "diagnostics_disposition='purge'",
            "diagnostics_disposition='retain'",
        ),
    ] {
        db.execute_batch(&format!(
            "UPDATE worker_removal_operations SET {near_match} WHERE operation_id='current';"
        ))
        .unwrap();
        assert_preflight(&db, Some(MISSING_WORKER_PROOF));
        db.execute_batch(&format!(
            "UPDATE worker_removal_operations SET {exact} WHERE operation_id='current';"
        ))
        .unwrap();
    }
    db.execute_batch(
        "UPDATE worker_removal_operations SET state='failed' WHERE operation_id='current';
         INSERT INTO subject_create_recoveries VALUES
             ('workspace','revoked','compensated','only',1,'recover','create',1),
             ('workspace','external','compensated','only',1,'recover-exact','create',0);",
    )
    .unwrap();
    assert_preflight(&db, Some(MISSING_WORKER_PROOF)); // Wrong Runtime or incomplete recovery.
    db.execute_batch(
        "UPDATE subject_create_recoveries SET completed=1 WHERE operation_id='recover-exact';",
    )
    .unwrap();
    assert_preflight(&db, None);
    db.execute_batch("UPDATE subject_deletion_workers SET is_job=1 WHERE subject_id='unpinned';")
        .unwrap();
    assert_preflight(&db, Some(MISSING_WORKER_PROOF)); // Create recovery cannot prove Job purge.
    db.execute_batch(
        "UPDATE worker_removal_operations SET state='succeeded',session_disposition='purge'
         WHERE operation_id='current';",
    )
    .unwrap();
    assert_preflight(&db, Some(MISSING_WORKER_PROOF)); // Job diagnostics must also be purged.
    db.execute_batch(
        "UPDATE worker_removal_operations SET diagnostics_disposition='purge'
         WHERE operation_id='current';",
    )
    .unwrap();
    assert_preflight(&db, None);
}

#[test]
fn sqlite_subject_deletion_pin_cannot_be_bypassed_by_absence_or_later_success() {
    let (_dir, path) = worker_archive(SEED);
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=ON;
         UPDATE subject_deletion_workers SET originals_absent=1 WHERE subject_id='partial';
         INSERT INTO worker_removal_operations
            (operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,
             worker_updated_at,policy_id,policy_digest,session_disposition,metadata_disposition,
             archive_retention_kind,diagnostics_disposition,blockers_json,state,reason,created_at,updated_at)
         VALUES ('later','later-plan','later-fingerprint','workspace','external','created',
                 't2','policy','digest','archive','tombstone','forever','retain','[]','succeeded','test','t5','t5');
         UPDATE subject_deletions SET jobs_erased=1 WHERE subject_id='partial';",
    )
    .unwrap();
    assert_preflight(&db, None); // A non-Job pin is not held to the erasure gate.
    db.execute_batch("UPDATE subject_deletions SET completed=1 WHERE subject_id='partial';")
        .unwrap();
    assert_preflight(&db, Some(INCOMPLETE_PIN));
    db.execute_batch(
        "UPDATE subject_deletions SET completed=0 WHERE subject_id='partial';
         UPDATE subject_deletion_workers SET is_job=1 WHERE subject_id='partial';",
    )
    .unwrap();
    assert_preflight(&db, Some(INCOMPLETE_PIN)); // An unfinished Job pin blocks erasure too.
    db.execute_batch(
        "UPDATE worker_removal_operations SET state='succeeded' WHERE operation_id='dispatch';",
    )
    .unwrap();
    assert_preflight(&db, Some(INCOMPLETE_PIN)); // The canonical success alone does not finish the pin.
    db.execute_batch(
        "UPDATE subject_deletion_removals SET completed=1 WHERE operation_id='dispatch';",
    )
    .unwrap();
    assert_preflight(&db, Some(PIN_MISMATCH)); // A completed Job pin must carry its own purge receipt.
    db.execute_batch(
        "SAVEPOINT wrong_receipt;
         UPDATE subject_deletion_removals SET job_purge_receipt_json=json_object(
             'workspace_id','workspace','worker_id','created','operation_id','dispatch',
             'input_fingerprint','later-fingerprint') WHERE operation_id='dispatch';",
    )
    .unwrap();
    assert_preflight(&db, Some(PIN_MISMATCH));
    db.execute_batch(
        "ROLLBACK TO wrong_receipt;
         RELEASE wrong_receipt;
         UPDATE subject_deletion_removals SET job_purge_receipt_json=json_object(
             'workspace_id','workspace','worker_id','created','operation_id','dispatch',
             'input_fingerprint','dispatch-fingerprint') WHERE operation_id='dispatch';
         UPDATE subject_deletions SET completed=1 WHERE subject_id='partial';",
    )
    .unwrap();
    assert_preflight(&db, None);
    db.execute_batch(
        "UPDATE worker_removal_operations SET input_fingerprint='later-fingerprint'
         WHERE operation_id='dispatch';",
    )
    .unwrap();
    assert_preflight(&db, Some(PIN_MISMATCH));
}

async fn assert_retained_subject_fences(config: &Config, subjects: &[&str]) {
    use super::super::super::super::subject_lifecycle::{
        LegacySubjectUse, require_unfenced_subject_use,
    };
    let catalog = PostgresCatalog::open_for_serve(endpoint(config), OpenCatalog::Existing, None)
        .await
        .unwrap();
    catalog.validate_retained_subject_deletions().await.unwrap();
    catalog.pool().transact(async |tx| {
        for subject in subjects {
            assert!(matches!(
                require_unfenced_subject_use(tx, "workspace", LegacySubjectUse::for_subject(subject)).await,
                Err(Error::WorkspacePermissionDenied(reason)) if reason == "Subject deletion fences this operation"
            ));
        }
        assert!(matches!(
            require_unfenced_subject_use(tx, "workspace", LegacySubjectUse { job_id: Some("erased-job"), ..Default::default() }).await,
            Err(Error::WorkspacePermissionDenied(_))
        ));
        require_unfenced_subject_use(tx, "also-rehearsal", LegacySubjectUse::for_subject("terminal")).await
    }).await.unwrap();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn offline_subject_deletion_import_preserves_progress_and_fences_use() {
    let (_dir, path) = worker_archive(SEED);
    let before = std::fs::read(&path).unwrap();
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);

    PostgresCatalog::import_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();

    // Compare the SQLite schema and whole rows independently of the importer's
    // mapping. In particular, request/receipt strings must not be reserialized.
    let source =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    for (table, order, count) in TABLES {
        let mut schema = source
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        let columns: Vec<(String, String)> = schema
            .query_map([], |row| Ok((row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(|column| {
                let (name, kind): (String, String) = column.unwrap();
                (name, kind.to_ascii_lowercase())
            })
            .collect();
        let fields = columns
            .iter()
            .map(|(name, _)| format!("'{name}', {name}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut rows = source
            .prepare(&format!(
                "SELECT json_object({fields}) FROM {table} ORDER BY {order}"
            ))
            .unwrap();
        let expected: Vec<serde_json::Value> = rows
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|json| serde_json::from_str(&json.unwrap()).unwrap())
            .collect();
        assert_eq!(expected.len(), count, "source {table}");

        let target = format!("legacy_{table}");
        let actual_columns: Vec<(String, String)> = observer
            .query(
                "SELECT column_name::text,data_type::text FROM information_schema.columns
                 WHERE table_schema='yoi_catalog' AND table_name::text=$1 ORDER BY ordinal_position",
                &[&target],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        assert_eq!(actual_columns, columns, "{target} columns and types");
        let actual: Vec<serde_json::Value> = observer
            .query(
                &format!("SELECT to_jsonb(saved)::text FROM yoi_catalog.{target} AS saved ORDER BY {order}"),
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_str(r.get::<_, &str>(0)).unwrap())
            .collect();
        assert_eq!(actual, expected, "{target} exact rows");
    }
    drop(source);

    let rows = observer
        .query(
            "SELECT operation_id,state FROM yoi_catalog.legacy_worker_removal_operations
             ORDER BY operation_id",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (r.get::<_, &str>(0), r.get::<_, &str>(1)))
            .collect::<Vec<_>>(),
        [
            ("dispatch", "executing"),
            ("job-removal", "succeeded"),
            ("prior-success", "succeeded")
        ]
    );
    assert_eq!(
        observer
            .query_one(
                "SELECT count(*) FROM yoi_catalog.worker_removal_operations",
                &[]
            )
            .await
            .unwrap()
            .get::<_, i64>(0),
        0,
        "legacy removals must not become native operations or completion receipts"
    );
    assert_retained_subject_fences(&config, &["partial", "terminal"]).await;

    // An immutable ledger can still drift by losing a row. Delete and restore
    // a childless Job fence so the verifier must pinpoint precisely this table.
    assert_eq!(
        observer
            .execute(
                "DELETE FROM yoi_catalog.legacy_subject_deletion_jobs WHERE job_id='erased-job'",
                &[]
            )
            .await
            .unwrap(),
        1
    );
    let error = PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .expect_err("verification must detect a missing retained Job fence");
    assert!(
        matches!(&error, Error::Config(reason) if reason ==
            "PostgreSQL comparison mismatch in legacy_subject_deletion_jobs"),
        "{error}"
    );
    observer
        .execute(
            "INSERT INTO yoi_catalog.legacy_subject_deletion_jobs VALUES ('workspace','terminal','erased-job')",
            &[],
        )
        .await
        .unwrap();
    PostgresCatalog::verify_sqlite_archive(&path, endpoint(&config))
        .await
        .unwrap();

    // A terminal fence is still a fence. Remove the partial one from this
    // disposable destination only, so it cannot mask a fence tied only to pending state.
    assert_eq!(
        observer
            .execute(
                "DELETE FROM yoi_catalog.legacy_subject_deletions WHERE subject_id='partial'",
                &[]
            )
            .await
            .unwrap(),
        1
    );
    assert_retained_subject_fences(&config, &["terminal"]).await;
    assert_eq!(std::fs::read(&path).unwrap(), before);
    drop(observer);
    driver.await.unwrap().unwrap();
    fixture.stop();
}
