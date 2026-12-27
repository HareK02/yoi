//! Fill the nonempty MR gap in the existing workspace migration controls.

use super::*;
use merge_request::{Publication, PublicationOutcome};
use serde_json::json;
use tokio_postgres::error::SqlState;

const AT: &str = "2026-01-01T00:00:00+00:00";
const TOKEN: &str = "rehearsal-review-token";

fn seed_mr(db: &Connection, settle_sources: bool) {
    db.execute_batch(&format!(
        r#"INSERT INTO repositories (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
          VALUES ('workspace','repo','repo','git','https://example.invalid/mr','{AT}','{AT}','https','https://example.invalid/mr','fp');
         INSERT INTO merge_requests (workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at)
          VALUES ('workspace','mr','repo','topic','develop','{AT}','{AT}');
         INSERT INTO merge_request_ticket_relations VALUES ('workspace','mr','ticket','implements','{AT}');
         INSERT INTO merge_request_reviewer_child_sessions VALUES ('workspace','child','runtime','owner','reviewer','{AT}','consumed');"#,
    )).unwrap();
    let worker = json!({"runtime_id":"runtime", "worker_id":"reviewer"});
    for (id, seq, kind, op, mut payload) in [
        (
            "request",
            2,
            "review_requested",
            None,
            json!({"requested_by":worker,"reviewer":worker,"subject_ref":"source"}),
        ),
        (
            "approve",
            4,
            "review",
            None,
            json!({"reviewer":worker,"request_event_id":"request","subject_ref":"source","decision":"approve","body":"OK","findings":[]}),
        ),
        (
            "published",
            6,
            "merge",
            Some("merge-op"),
            json!({"operation_id":"merge-op","approval_event_id":"approve","approved_source_ref":"source","target_ref_before":"earlier","target_ref_after":"source","strategy":"fast_forward","resolution":"none","merged_by":worker}),
        ),
    ] {
        payload["event_id"] = json!(id);
        payload["sequence"] = json!(seq);
        payload["created_at"] = json!(AT);
        db.execute(
            "INSERT INTO merge_request_thread_events VALUES ('workspace','mr',?1,?2,?3,?4,?5,?6)",
            rusqlite::params![id, seq, kind, payload.to_string(), op, AT],
        )
        .unwrap();
    }
    db.execute_batch(&format!(
        r#"UPDATE merge_requests SET state='{{"kind":"integration","started_by":"approve"}}';
         UPDATE merge_requests SET state='{{"kind":"completed", "completion":{{"kind":"published", "started_by":"approve", "merge_event_id":"published"}}}}';
         INSERT INTO merge_request_review_grants VALUES ('workspace','mr','request','source','runtime','reviewer','{TOKEN}','{AT}','{AT}',NULL,'consumed');
         INSERT INTO merge_request_source_observations VALUES (3,'workspace','mr','earlier',NULL,'{AT}'),(8,'workspace','mr','source','earlier','{AT}');
         UPDATE sqlite_sequence SET seq=18 WHERE name='merge_request_source_observations';
         DROP TRIGGER merge_request_publication_history_no_insert;"#,
    )).unwrap();
    for (rowid, operation, confirmed, outcome) in [
        (
            9,
            "first",
            1,
            json!({"kind":"not_published", "reason":"not dispatched"}),
        ),
        (16, "unknown", 0, json!({"kind":"unconfirmed"})),
    ] {
        // Only historical fixtures may bypass the old table's INSERT denial.
        let receipt = json!({"binding":{
            "workspace_id":"workspace","merge_request_id":"mr","operation_id":operation,
            "repository_id":"repo","repository_source_fingerprint":"fp","alias":"fixture",
            "target":"refs/heads/develop","source":"source","approval_event_id":"approve",
            "owner_operation_id":"owner-op","worker":worker,"working_directory_id":"workdir",
            "connection_id":"connection","target_before":"earlier"
        },"ticket_content_digest":"fixture-digest","outcome":outcome,"created_at":AT});
        db.execute("INSERT INTO merge_request_publications(rowid,workspace_id,operation_id,merge_request_id,repository_id,target,approval_event_id,confirmed,payload_json)
                    VALUES (?1,'workspace',?2,'mr','repo','refs/heads/develop','approve',?3,?4)",
            rusqlite::params![rowid, operation, confirmed, serde_json::to_string_pretty(&receipt).unwrap()]).unwrap();
    }
    db.execute_batch("CREATE TRIGGER merge_request_publication_history_no_insert BEFORE INSERT ON merge_request_publications BEGIN SELECT RAISE(ABORT,'publication history is read-only'); END;").unwrap();
    if settle_sources {
        db.execute_batch(
            "INSERT INTO notification_decisions
            SELECT sequence,workspace_id,'mr-delivery-'||sequence,'suppress','fixture','attention',0
            FROM notification_sources WHERE role='mr_worker';",
        )
        .unwrap();
    }
}

fn seed_result(db: &Connection, subject_ref: &str) {
    let payload = serde_json::to_string_pretty(&json!({"operation_key":"saved-result-op", "kind":"result",
        "body":"Synthetic retained result", "merge_request":{"merge_request_id":"mr", "subject_ref":subject_ref}})).unwrap();
    db.execute("INSERT INTO ticket_implementation_results VALUES
        ('workspace','ticket','saved-result-op','saved-result','retired-runtime','retired-worker',?1,?2)",
        rusqlite::params![payload, AT]).unwrap();
}

#[test]
fn implementation_result_import_rejects_missing_evidence_or_unsettled_notification() {
    for (subject_ref, break_source, reason) in [
        (
            "different-source",
            false,
            "missing SQLite Ticket implementation result MR evidence",
        ),
        (
            "source",
            true,
            "unsettled SQLite Ticket implementation result notification evidence",
        ),
    ] {
        let (_dir, path) = archive_with(|db| {
            seed_mr(db, true);
            seed_result(db, subject_ref);
            if break_source {
                let guard: String = db.query_row(
                    "SELECT sql FROM sqlite_schema WHERE name='notification_decisions_no_delete'",
                    [],
                    |row| row.get(0),
                ).unwrap();
                db.execute_batch("DROP TRIGGER notification_decisions_no_delete;
                    DELETE FROM notification_decisions WHERE delivery_id='implementation-result:saved-result';").unwrap();
                db.execute_batch(&guard).unwrap();
            }
        });
        let err = Snapshot::read(&path)
            .err()
            .expect("must reject incomplete result evidence");
        assert!(err.to_string().contains(reason), "{err}");
    }
}

#[test]
fn mr_migration_refuses_unsettled_worker_sources() {
    let (_dir, path) = archive_with(|db| seed_mr(db, false));
    let err = Snapshot::read(&path).err().expect("unsettled capture");
    assert!(
        err.to_string()
            .contains("unsettled SQLite MR Worker notification"),
        "{err}"
    );
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL 17; run via nix shell .#postgresql-test"]
async fn mr_migration_keeps_history_and_guards_in_the_existing_import() {
    let (archive_dir, path) = archive_with(|db| {
        seed_mr(db, true);
        seed_result(db, "source");
    });
    let bytes = std::fs::read(&path).unwrap();
    let state = Snapshot::read(&path).unwrap();
    assert_eq!(state.mr_source_next, 19);
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let (observer, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);

    let error = state.import(endpoint(&config), async |tx| {
        tx.batch_execute("ALTER SEQUENCE yoi_catalog.merge_request_source_observations_sequence_seq RESTART WITH 9").await.unwrap();
        Ok(())
    }).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("MR source observation allocator"),
        "{error}"
    );
    assert!(
        !observer
            .query_one("SELECT to_regnamespace('yoi_catalog') IS NOT NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );

    PostgresCatalog::import_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    let shape = observer
        .query_one(
            "SELECT schema_version,
                (SELECT count(*) = 0 FROM yoi_catalog.backend_jobs),
                (SELECT count(*) = 0 FROM yoi_catalog.backend_job_recording_inputs)
         FROM yoi_catalog.catalog_identity",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            shape.get::<_, i32>(0),
            shape.get::<_, bool>(1),
            shape.get::<_, bool>(2)
        ),
        (super::super::super::VERSION, true, true)
    );
    let saved = observer.query_one("SELECT r.operation_key,s.actor,d.disposition
        FROM yoi_catalog.ticket_implementation_results r
        JOIN yoi_catalog.notification_sources s ON (s.workspace_id,s.ticket_id,s.input_event_id)=(r.workspace_id,r.ticket_id,'implementation-result:'||r.result_id)
        JOIN yoi_catalog.notification_decisions d ON d.source_sequence=s.sequence", &[]).await.unwrap();
    assert_eq!(saved.get::<_, &str>(0), "saved-result-op");
    assert_eq!(
        saved.get::<_, &str>(1),
        "worker:retired-runtime/retired-worker"
    );
    assert_eq!(saved.get::<_, &str>(2), "suppress");
    let rows = observer.query("SELECT payload_json,confirmed FROM yoi_catalog.merge_request_publications ORDER BY legacy_rowid DESC", &[]).await.unwrap();
    let receipt: Publication = serde_json::from_str(rows[0].get(0)).unwrap();
    assert!(matches!(
        receipt.outcome,
        PublicationOutcome::Unconfirmed {}
    ));
    assert_eq!(rows[0].get::<_, i32>(1), 0);
    assert_eq!(rows[1].get::<_, i32>(1), 1);
    let grant = observer
        .query_one(
            "SELECT capability_token,status FROM yoi_catalog.merge_request_review_grants",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(grant.get::<_, String>(0), crate::auth::token_hash(TOKEN));
    assert_eq!(grant.get::<_, &str>(1), "consumed");
    let guards = observer.query_one("SELECT NOT condeferrable,
        (SELECT tgenabled='O' FROM pg_trigger WHERE tgrelid='yoi_catalog.merge_request_source_observations'::regclass AND tgname='notification_mr_source')
        FROM pg_constraint WHERE conrelid='yoi_catalog.merge_request_thread_events'::regclass AND contype='f'", &[]).await.unwrap();
    assert!(guards.get::<_, bool>(0));
    assert!(guards.get::<_, bool>(1));
    let error = observer
        .execute(
            "DELETE FROM yoi_catalog.merge_request_publications WHERE operation_id='unknown'",
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(&SqlState::CHECK_VIOLATION));
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let account = observer
        .query_one(
            "SELECT u.account_id,u.user_id,u.handle,u.display_name FROM yoi_catalog.users u
         JOIN yoi_catalog.workspaces w ON u.account_id=w.owner_account_id
         WHERE w.workspace_id='workspace'",
            &[],
        )
        .await
        .unwrap();
    let actor =
        crate::worker_source::TicketClassificationActor::Account(server_api::RequestActor {
            account_id: account.get(0),
            user_id: account.get(1),
            handle: account.get(2),
            display_name: account.get(3),
            auth_method: server_api::ActorAuthMethod::ApiToken,
        });
    drop(observer);
    driver.abort();
    drop(archive_dir);
    assert!(!path.exists());
    fixture.restart().await;
    let catalog = std::sync::Arc::new(
        PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
            .await
            .unwrap(),
    );
    let retained = catalog
        .read_ticket_implementation_result(
            "workspace",
            &actor,
            "ticket".into(),
            "saved-result".into(),
        )
        .await
        .unwrap();
    assert_eq!(retained.created_at, AT);
    assert_eq!(retained.request.operation_key, "saved-result-op");
    assert_eq!(
        retained.request.merge_request.unwrap().subject_ref,
        "source"
    );
    drop(catalog);
    fixture.stop();
}
