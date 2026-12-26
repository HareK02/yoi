//! Store-only scenarios: synthetic immutable intent and attempt observations.
//! No Runtime, Job execution, notification sender, or external service.

use super::{
    PgSession, backend_jobs,
    catalog::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
};
use crate::{
    Error,
    backend_job::{BackendJobAttemptState, BackendJobLimits, BackendJobRequest},
    worker_source::runtime_request::postgres_tests::pg_fixture::PgFixture,
};
use serde_json::json;
use tokio_postgres::{Config, config::Host};

const NOW: &str = "2026-01-02T03:04:05+00:00";
const WS: &str = "job-fixture";

fn endpoint(config: &Config) -> CatalogEndpoint<'_> {
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("expected private socket")
    };
    CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id: uuid::Uuid::from_u128(1),
    }
}

async fn seeded(fixture: &PgFixture) -> (PostgresCatalog, PgSession) {
    let config = fixture.config();
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::InitializeEmpty)
        .await
        .unwrap();
    let db = PgSession::connect(&config).await.unwrap();
    db.client
        .batch_execute(
            "SET search_path=yoi_catalog,pg_temp;
        INSERT INTO accounts VALUES ('fixture-owner','user','job-fixture-owner','Owner','1','1');
        INSERT INTO workspaces VALUES ('job-fixture','Fixture','active','1','1','fixture-owner');",
        )
        .await
        .unwrap();
    (catalog, db)
}

fn intent(id: &str, resource: Option<&str>) -> BackendJobRequest {
    BackendJobRequest {
        job_id: id.into(),
        purpose: "synthetic_job".into(),
        input_ref: "synthetic-input".into(),
        input: json!({"fixture": true}),
        instruction: "Synthetic fixture; never executed".into(),
        profile: "builtin:backend-job".into(),
        grants: Default::default(),
        serialization_key: resource.map(str::to_owned),
        source_worker: None,
        notification_target: None,
        limits: BackendJobLimits {
            max_concurrent_jobs: 1,
            ..Default::default()
        },
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn concurrent_reservation_and_dispatch_claim_keep_history_across_reopen() {
    let mut fixture = PgFixture::start().await;
    let (catalog, db) = seeded(&fixture).await;
    let left = intent("job-a", Some("same-resource"));
    let right = intent("job-b", Some("same-resource"));
    let reserve = async |request: &BackendJobRequest| {
        catalog
            .pool()
            .transact(async |tx| backend_jobs::reserve_backend_job(tx, WS, request, NOW).await)
            .await
    };
    let (a, b) = tokio::join!(reserve(&left), reserve(&right));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a.resource_reused, b.resource_reused);
    assert_eq!(a.job, b.job);
    assert_eq!(a.attempt, b.attempt);

    // Exact replay is a contract test, not how an uncertain effect is checked.
    let (same_a, same_b) = tokio::join!(reserve(&a.job.request), reserve(&a.job.request));
    for same in [same_a.unwrap(), same_b.unwrap()] {
        assert!(same.replayed);
        assert_eq!(same.attempt, a.attempt);
    }
    let mut changed = a.job.request.clone();
    changed.input = json!({"changed":true});
    assert!(matches!(
        reserve(&changed).await,
        Err(Error::InvalidInput(_))
    ));

    let other = reserve(&intent("other", None)).await.unwrap();
    let claim = async |attempt: &crate::backend_job::BackendJobAttemptRecord| {
        catalog
            .pool()
            .transact(async |tx| {
                backend_jobs::claim_backend_job_attempt_dispatch(
                    tx,
                    WS,
                    &attempt.job_id,
                    &attempt.attempt_id,
                    NOW,
                )
                .await
            })
            .await
    };
    let (x, y) = tokio::join!(claim(&a.attempt), claim(&other.attempt));
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_ne!(x.1, y.1);
    let admitted = if x.1 { x.0 } else { y.0 };
    assert_eq!(admitted.attempt.state, BackendJobAttemptState::Dispatching);
    assert_eq!(admitted.attempt.attempt, 1);
    assert_eq!(admitted.attempt.deadline_at, a.attempt.deadline_at);
    let saved_id = admitted.attempt.job_id.clone();
    drop(catalog);
    let config = fixture.config();
    let reopened = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    let (history, reserved) = reopened
        .pool()
        .transact(async |tx| {
            Ok((
                backend_jobs::list_backend_job_attempts(tx, WS, &saved_id).await?,
                backend_jobs::list_reserved_backend_job_attempts(tx, WS, 10).await?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(history, [admitted.attempt]);
    assert_eq!(reserved.len(), 1);
    assert_eq!(reserved[0].state, BackendJobAttemptState::Reserved);
    assert_eq!(
        db.client
            .query_one("SELECT count(*) FROM backend_jobs", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        2
    );
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn rejected_attempt_insert_rolls_back_job_and_upgrade_failure_preserves_v16() {
    let mut fixture = PgFixture::start().await;
    let (catalog, db) = seeded(&fixture).await;
    db.client.batch_execute("ALTER TABLE backend_job_attempts ADD CONSTRAINT injected_attempt_failure CHECK (false)").await.unwrap();
    assert!(
        catalog
            .pool()
            .transact(async |tx| {
                backend_jobs::reserve_backend_job(tx, WS, &intent("never-stored", None), NOW).await
            })
            .await
            .is_err()
    );
    assert_eq!(
        db.client
            .query_one("SELECT count(*) FROM backend_jobs", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    drop(catalog);

    // Restore the exact pre-Job DDL boundary in this synthetic catalog. A
    // collision in the second table must roll the first table and marker back.
    remove_settlement_schema(&db).await;
    db.client.batch_execute("DROP TABLE backend_job_attempts, backend_jobs;
        DROP FUNCTION backend_job_reject_identity_update(), backend_job_require_input_retirement(), backend_job_guard_attempt_evidence();
        UPDATE catalog_identity SET schema_version=16 WHERE singleton;
        CREATE TABLE backend_job_attempts(dummy text);").await.unwrap();
    let config = fixture.config();
    let open = || PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing);
    assert!(open().await.is_err());
    let old = db.client.query_one("SELECT schema_version, to_regclass('backend_jobs') IS NULL, (SELECT display_name FROM workspaces WHERE workspace_id=$1) FROM catalog_identity", &[&WS]).await.unwrap();
    assert_eq!(old.get::<_, i32>(0), 16);
    assert!(old.get::<_, bool>(1));
    assert_eq!(old.get::<_, String>(2), "Fixture");
    db.client
        .batch_execute("DROP TABLE backend_job_attempts")
        .await
        .unwrap();
    assert!(open().await.is_ok());
    let row = db.client.query_one("SELECT schema_version, to_regclass('backend_jobs') IS NOT NULL, to_regclass('backend_job_attempts') IS NOT NULL FROM catalog_identity", &[]).await.unwrap();
    assert_eq!(row.get::<_, i32>(0), super::catalog::VERSION);
    assert!(row.get::<_, bool>(1) && row.get::<_, bool>(2));
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn completed_receipt_read_requires_exact_worker_and_keeps_retained_result() {
    use crate::backend_job::result_digest;
    use worker_runtime::identity::RuntimeWorkerRef;
    let mut fixture = PgFixture::start().await;
    let (catalog, db) = seeded(&fixture).await;
    let id = "completed-fixture";
    let reserved = catalog
        .pool()
        .transact(async |tx| {
            backend_jobs::reserve_backend_job(tx, WS, &intent(id, None), NOW).await
        })
        .await
        .unwrap();
    let result = json!({"private_fixture_body":["retained in storage only"]});
    let (digest, text) =
        result_digest(&result, reserved.job.request.limits.max_result_bytes).unwrap();
    // Simulate a previously accepted result; neither a Job nor a Runtime is run.
    catalog.pool().transact(async |tx| {
        tx.batch_execute("INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
            VALUES ('job-fixture','fixture-runtime','fixture-worker','Synthetic','normal','1','1')").await.map_err(super::unavailable)?;
        tx.execute("UPDATE backend_jobs SET state='finalizing',result_json=$3,result_digest=$4 WHERE workspace_id=$1 AND job_id=$2",
            &[&WS,&id,&text,&digest]).await.map_err(super::unavailable)?;
        tx.execute("UPDATE backend_job_attempts SET state='completed',runtime_id='fixture-runtime',worker_id='fixture-worker',runtime_run_id='fixture-run',result_json=$3,result_digest=$4 WHERE workspace_id=$1 AND job_id=$2",
            &[&WS,&id,&text,&digest]).await.map_err(super::unavailable)?;
        Ok(())
    }).await.unwrap();
    drop(catalog);
    let config = fixture.config();
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    let lookup = async |worker: &RuntimeWorkerRef| {
        catalog
            .pool()
            .transact(async |tx| backend_jobs::read_owned_job_attempt(tx, WS, worker).await)
            .await
            .unwrap()
    };
    let exact = RuntimeWorkerRef::new("fixture-runtime", "fixture-worker");
    let other = RuntimeWorkerRef::new("fixture-runtime", "other");
    let wrong_runtime = RuntimeWorkerRef::new("other", "fixture-worker");
    assert!(lookup(&other).await.is_none());
    assert!(lookup(&wrong_runtime).await.is_none());
    let (job, attempt) = lookup(&exact).await.unwrap();
    assert_eq!(job.result.as_ref(), Some(&result));
    assert_eq!(job.result_digest, attempt.result_digest);
    assert_eq!(attempt.result_digest.as_deref(), Some(digest.as_str()));
    assert_eq!(attempt.attempt_id, reserved.attempt.attempt_id);
    db.client
        .execute("DELETE FROM worker_registry WHERE workspace_id=$1", &[&WS])
        .await
        .unwrap();
    assert!(lookup(&exact).await.is_none());
    let history = catalog
        .pool()
        .transact(async |tx| backend_jobs::list_backend_job_attempts(tx, WS, id).await)
        .await
        .unwrap();
    assert_eq!(history, [attempt]);
    fixture.stop();
}

// Restore the v17 DDL preimage in the isolated fixture only.
async fn remove_settlement_schema(db: &PgSession) {
    db.client
        .batch_execute(
            "DROP TRIGGER notification_job_source_guard ON notification_sources;
        DROP FUNCTION require_backend_job_notification_outcome();
        DROP INDEX notification_job_identity;
        ALTER TABLE notification_sources DROP CONSTRAINT notification_source_job_ticket;
        ALTER TABLE notification_sources ALTER COLUMN ticket_id SET NOT NULL;
        DROP TABLE backend_job_execution_fences, backend_job_result_handling;
        DROP TABLE backend_job_recording_chunks;
        ALTER TABLE backend_job_recording_inputs DROP CONSTRAINT backend_job_recording_current_child;
        DROP TABLE backend_job_recording_children, backend_job_recording_inputs;
        DROP FUNCTION reject_backend_job_recording_update();
        ALTER TABLE backend_job_attempts DROP COLUMN recording_host;
        ALTER TABLE backend_jobs
            DROP CONSTRAINT backend_job_current_attempt,
            DROP CONSTRAINT backend_jobs_current_attempt_check,
            DROP COLUMN worker_attempt,
            DROP COLUMN recording_host,
            ADD CHECK (current_attempt BETWEEN 1 AND 3),
            ADD CONSTRAINT backend_job_current_attempt FOREIGN KEY (workspace_id,job_id,current_attempt)
                REFERENCES backend_job_attempts(workspace_id,job_id,attempt) DEFERRABLE INITIALLY DEFERRED;",
        )
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn product_restart_settles_only_fenced_history_and_captures_ledger_atomically() {
    use crate::backend_job::{
        BackendJobState, delivery_id, execution_evidence::ExecutionBinding, result_digest,
    };
    use crate::backend_job_host_effects::JobHostOwner;
    use crate::server::{CatalogLaunch, postgres_flow_test_router};
    let mut fixture = PgFixture::start().await;
    let (catalog, db) = seeded(&fixture).await;
    let config = fixture.config();
    let dir = tempfile::tempdir().unwrap();
    let result = json!({"fixture_result":true});
    let (digest, text) =
        result_digest(&result, BackendJobLimits::default().max_result_bytes).unwrap();
    for id in ["fenced", "unconfirmed"] {
        catalog
            .pool()
            .transact(async |tx| {
                backend_jobs::reserve_backend_job(tx, WS, &intent(id, Some(id)), NOW).await
            })
            .await
            .unwrap();
        db.client.execute("UPDATE backend_jobs SET state='finalizing',result_json=$2,result_digest=$3 WHERE job_id=$1",
            &[&id,&text,&digest]).await.unwrap();
        db.client.execute("UPDATE backend_job_attempts SET state='completed',runtime_id='test-runtime',worker_id=$1,
            runtime_run_id='test-run',result_json=$2,result_digest=$3,completed_at=$4 WHERE job_id=$1",
            &[&id,&text,&digest,&NOW]).await.unwrap();
    }
    let (job, attempt) = catalog
        .pool()
        .transact(async |tx| backend_jobs::read_current_job_attempt(tx, WS, "fenced").await)
        .await
        .unwrap()
        .unwrap();
    let owner = JobHostOwner::try_from(&attempt).unwrap();
    let owner_json = serde_json::to_string(&owner).unwrap();
    let stopped = json!({"normal_stopped":true,"worker":owner.worker,"observation_token":"saved-lifecycle-fixture"}).to_string();
    let history = serde_json::to_string(&[ExecutionBinding::from(&attempt)]).unwrap();
    db.client
        .execute(
            "INSERT INTO backend_job_execution_fences VALUES ($1,$2,$3,$4,$5,$6,$4,$7)",
            &[
                &WS,
                &job.request.job_id,
                &attempt.attempt_id,
                &owner_json,
                &history,
                &stopped,
                &NOW,
            ],
        )
        .await
        .unwrap();

    // Fail after the Job and receiver row have been written in the transaction.
    // No execution, result POST or delivery is needed to observe the rollback.
    db.client.batch_execute("ALTER TABLE notification_sources ADD CONSTRAINT synthetic_ledger_failure CHECK(role <> 'backend_job')").await.unwrap();
    assert!(catalog.recover_settleable_backend_jobs(WS).await.is_err());
    let row = db
        .client
        .query_one(
            "SELECT state, (SELECT count(*) FROM backend_job_result_handling),
        (SELECT count(*) FROM notification_sources) FROM backend_jobs WHERE job_id='fenced'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, &str>(0), "finalizing");
    assert_eq!((row.get::<_, i64>(1), row.get::<_, i64>(2)), (0, 0));
    db.client
        .batch_execute("ALTER TABLE notification_sources DROP CONSTRAINT synthetic_ledger_failure")
        .await
        .unwrap();
    drop(catalog);

    let open = async || {
        PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
            .await
            .unwrap()
    };
    for _ in 0..2 {
        let app = postgres_flow_test_router(CatalogLaunch::postgres(
            open().await,
            dir.path().join("signers"),
            None,
        ))
        .await;
        drop(app);
    }
    let catalog = open().await;
    let pair = catalog
        .pool()
        .transact(async |tx| backend_jobs::read_current_job_attempt(tx, WS, "fenced").await)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pair.0.state, BackendJobState::Completed);
    assert_eq!(pair.1, attempt);
    let id = delivery_id("fenced", &attempt.attempt_id);
    let row = db.client.query_one("SELECT input_event_id, facts_json, (SELECT count(*) FROM backend_job_result_handling),
        (SELECT state FROM backend_jobs WHERE job_id='unconfirmed'), (SELECT count(*) FROM backend_job_attempts)
        FROM notification_sources WHERE workspace_id=$1 AND role='backend_job'", &[&WS]).await.unwrap();
    assert_eq!(row.get::<_, &str>(0), id);
    let facts: serde_json::Value = serde_json::from_str(row.get(1)).unwrap();
    assert_eq!(
        facts,
        crate::backend_job::job_notification_facts(
            "fenced",
            &attempt.attempt_id,
            &id,
            &job.request.purpose,
            &None,
            Some(&digest)
        )
    );
    assert!(facts.get("fixture_result").is_none());
    assert_eq!(row.get::<_, i64>(2), 1);
    assert_eq!(row.get::<_, &str>(3), "finalizing");
    assert_eq!(row.get::<_, i64>(4), 2);
    let decisions = db
        .client
        .query(
            "SELECT d.delivery_id,d.disposition,d.reason,d.purpose FROM notification_decisions d
          JOIN notification_sources s ON s.sequence=d.source_sequence
         WHERE d.workspace_id=$1 AND s.role='backend_job'",
            &[&WS],
        )
        .await
        .unwrap();
    let [decision] = decisions.as_slice() else {
        panic!("expected exactly one result decision");
    };
    assert_eq!(decision.get::<_, &str>(0), id);
    assert_eq!(decision.get::<_, &str>(1), "suppress");
    assert_eq!(decision.get::<_, &str>(2), "no_recipient");
    assert_eq!(decision.get::<_, &str>(3), "result");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn explicit_successor_and_new_intent_serialize_without_releasing_unknown_history() {
    let mut fixture = PgFixture::start().await;
    let (catalog, db) = seeded(&fixture).await;
    let initial = intent("old", Some("shared"));
    let competing = intent("new", Some("shared"));
    let old = catalog
        .pool()
        .transact(async |tx| backend_jobs::reserve_backend_job(tx, WS, &initial, NOW).await)
        .await
        .unwrap();
    db.client
        .batch_execute(
            "UPDATE backend_jobs SET state='failed' WHERE job_id='old';
        UPDATE backend_job_attempts SET state='failed' WHERE job_id='old';",
        )
        .await
        .unwrap();
    let retry = async || {
        catalog
            .pool()
            .transact(async |tx| backend_jobs::reserve_backend_job_retry(tx, WS, "old", NOW).await)
            .await
    };
    let reserve = async || {
        catalog
            .pool()
            .transact(async |tx| backend_jobs::reserve_backend_job(tx, WS, &competing, NOW).await)
            .await
    };
    assert!(matches!(retry().await, Err(Error::InvalidInput(_))));
    let held = reserve().await.unwrap();
    assert!(held.resource_reused);
    assert_eq!(held.attempt.attempt_id, old.attempt.attempt_id);
    db.client
        .batch_execute(
            "UPDATE backend_job_attempts SET worker_cleanup_state='completed' WHERE job_id='old'",
        )
        .await
        .unwrap();
    let (retry, reserved) = tokio::join!(retry(), reserve());
    let reserved = reserved.unwrap();
    if let Ok(successor) = retry {
        assert!(reserved.resource_reused);
        assert_eq!(reserved.attempt.attempt_id, successor.attempt.attempt_id);
        assert_eq!(successor.attempt.attempt, 2);
    } else {
        assert!(!reserved.resource_reused);
        assert_eq!(reserved.job.request.job_id, "new");
    }
    let row = db
        .client
        .query_one(
            "SELECT count(*) FROM backend_job_attempts WHERE workspace_id=$1 AND state='reserved'",
            &[&WS],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn v17_upgrade_preserves_job_preimage_and_rolls_back_ledger_ddl_on_conflict() {
    let mut fixture = PgFixture::start().await;
    let (catalog, db) = seeded(&fixture).await;
    let request = intent("retained", None);
    let before = catalog
        .pool()
        .transact(async |tx| backend_jobs::reserve_backend_job(tx, WS, &request, NOW).await)
        .await
        .unwrap();
    drop(catalog);
    remove_settlement_schema(&db).await;
    db.client
        .batch_execute(
            "UPDATE catalog_identity SET schema_version=17 WHERE singleton;
        CREATE INDEX notification_job_identity ON notification_sources (workspace_id)",
        )
        .await
        .unwrap();
    let config = fixture.config();
    let open = || PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing);
    assert!(open().await.is_err());
    let row = db.client.query_one("SELECT schema_version,to_regclass('backend_job_result_handling') IS NULL AND to_regclass('backend_job_recording_inputs') IS NULL,
        (SELECT is_nullable FROM information_schema.columns WHERE table_schema='yoi_catalog' AND table_name='notification_sources' AND column_name='ticket_id')
        FROM catalog_identity",&[]).await.unwrap();
    assert_eq!(row.get::<_, i32>(0), 17);
    assert!(row.get::<_, bool>(1));
    assert_eq!(row.get::<_, &str>(2), "NO");
    db.client
        .batch_execute("DROP INDEX notification_job_identity")
        .await
        .unwrap();
    let catalog = open().await.unwrap();
    let retained = catalog
        .pool()
        .transact(async |tx| backend_jobs::read_current_job_attempt(tx, WS, "retained").await)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.0, before.job);
    assert_eq!(retained.1, before.attempt);
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn product_restart_preserves_claims_with_original_missing_or_invalid_allocation() {
    use super::backend_job_allocation::read_original_job_allocation;
    use crate::backend_job::allocation_key;
    use crate::server::{CatalogLaunch, postgres_flow_test_router};
    use crate::store::feature_initialization::{CreateEvidence, decode_saved};
    use worker_runtime::identity::{RuntimeWorkerRef, WorkerId};

    let mut fixture = PgFixture::start().await;
    let (catalog, db) = seeded(&fixture).await;
    let config = fixture.config();
    let dir = tempfile::tempdir().unwrap();
    let reserve = async |id: &str| {
        let mut request = intent(id, Some(id));
        request.limits.max_concurrent_jobs = 3;
        let pending = catalog
            .reserve_generic_job(WS, &request, NOW)
            .await
            .unwrap();
        let (claimed, first) = catalog.claim_generic_job(WS, pending, NOW).await.unwrap();
        assert!(first);
        claimed
    };
    let missing = reserve("missing").await;
    let retained = reserve("retained").await;
    let corrupted = reserve("corrupted").await;
    let make_receipt = async |attempt: &crate::backend_job::BackendJobAttemptRecord,
                              valid: bool| {
        let worker = RuntimeWorkerRef::new("original-runtime", WorkerId::now_v7().to_string());
        let key = allocation_key(&attempt.attempt_id);
        let request = "synthetic-frozen-create-request";
        let create = "synthetic-original-create";
        let (_, canonical) = decode_saved(Some("[]")).unwrap();
        let binding = CreateEvidence {
            workspace: WS,
            worker: &worker,
            request,
            create,
            initialization: &canonical,
            memory_language: None,
            plugin_plan: None,
        }
        .fingerprint();
        db.client.execute(
            "INSERT INTO worker_create_reservations (workspace_id,allocation_key,worker_id,runtime_id,
                create_fingerprint,state,created_at,updated_at,request_fingerprint,initialization_binding,
                feature_initialization_json)
             VALUES ($1,$2,$3,$4,$5,'reserved',$6,$6,$7,$8,'[]')",
            &[&WS,&key,&worker.worker_id,&worker.runtime_id,&create,&NOW,&request,
                &(if valid { binding.as_str() } else { "different-binding" })],
        ).await.unwrap();
        worker
    };
    let original = make_receipt(&retained.attempt, true).await;
    make_receipt(&corrupted.attempt, false).await;
    drop(catalog);

    // Product catalog startup, no Runtime sender, helper double, or receipt resend.
    let open = async || {
        PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
            .await
            .unwrap()
    };
    for _ in 0..2 {
        let app = postgres_flow_test_router(CatalogLaunch::postgres(
            open().await,
            dir.path().join("signers"),
            None,
        ))
        .await;
        drop(app);
    }
    let catalog = open().await;
    let lookup = async |id: &str| {
        catalog
            .pool()
            .transact(async |tx| read_original_job_allocation(tx, WS, id).await)
            .await
    };
    assert!(lookup("missing").await.unwrap().is_none());
    assert!(lookup("corrupted").await.is_err());
    let evidence = lookup("retained").await.unwrap().unwrap();
    assert_eq!(evidence.worker, original);
    assert_eq!(evidence.create_fingerprint, "synthetic-original-create");
    for saved in [missing, retained, corrupted] {
        let observed = catalog
            .pool()
            .transact(async |tx| {
                backend_jobs::read_current_job_attempt(tx, WS, &saved.job.request.job_id).await
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed, (saved.job, saved.attempt));
    }
    let row = db.client.query_one(
        "SELECT (SELECT count(*) FROM worker_create_reservations WHERE state='reserved'),
                (SELECT count(*) FROM worker_registry), (SELECT count(*) FROM notification_sources)", &[],
    ).await.unwrap();
    assert_eq!(row.get::<_, i64>(0), 2);
    assert_eq!(row.get::<_, i64>(1), 0);
    assert_eq!(row.get::<_, i64>(2), 0);
    fixture.stop();
}
