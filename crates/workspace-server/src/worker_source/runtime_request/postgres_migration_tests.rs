//! Exercise the product catalog open path against isolated PostgreSQL 17.
//! Versioned SQL only seeds prior catalogs; startup owns the upgrade.

use tokio_postgres::{Client, error::SqlState};

use super::{
    CATALOG_ID, Error, OpenCatalog, PgFixture, PgSession, PostgresCatalog, endpoint,
    seed_v13_catalog,
};

async fn seed_linked_mr(db: &Client) {
    db.batch_execute(
        "INSERT INTO accounts VALUES ('owner','user','fixture-owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('existing','Retained Workspace','active','1','1','owner');
         INSERT INTO repositories
             (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,
              source_kind,source_uri,source_fingerprint)
             VALUES ('existing','repo','repo','git','https://example.test/repo','1','1',
                     'url','https://example.test/repo','fixture-fingerprint');
         INSERT INTO typed_tickets
             (workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit)
             VALUES ('existing','ticket','T-1','Linked Ticket','open','task','P2','open',TRUE);
         INSERT INTO merge_requests
             (workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at)
             VALUES ('existing','mr','repo','topic','develop','1','1');
         INSERT INTO merge_request_thread_events
             VALUES ('existing','mr','retained',1,'comment','{\"body\": \"before\"}','retained-op','1');
         INSERT INTO merge_request_ticket_relations
             VALUES ('existing','mr','ticket','implements','1');",
    )
    .await
    .unwrap();
}

async fn retained_mr(db: &Client) -> (String, String, String) {
    let row = db
        .query_one(
            "SELECT m.lifecycle, e.payload_json, r.ticket_id
             FROM merge_requests m
             JOIN merge_request_thread_events e USING (workspace_id, merge_request_id)
             JOIN merge_request_ticket_relations r USING (workspace_id, merge_request_id)
             WHERE e.event_id = 'retained'",
            &[],
        )
        .await
        .unwrap();
    (row.get(0), row.get(1), row.get(2))
}

async fn catalog_shape(db: &Client) -> (i32, [bool; 5]) {
    let row = db
        .query_one(
            "SELECT schema_version,
                    EXISTS (SELECT 1 FROM pg_constraint
                        WHERE conrelid='worker_removal_operations'::regclass
                          AND conname='worker_removal_dispatch_matches_state'),
                    to_regprocedure('yoi_catalog.merge_request_lifecycle_valid(text)') IS NOT NULL,
                    to_regclass('yoi_catalog.merge_request_source_observations') IS NOT NULL,
                    to_regprocedure('yoi_catalog.emit_merge_request_notification(text,text,text,text,text)') IS NOT NULL,
                    EXISTS (SELECT 1 FROM pg_trigger
                        WHERE tgrelid=to_regclass('yoi_catalog.merge_request_source_observations')
                          AND tgname='notification_mr_source')
             FROM catalog_identity",
            &[],
        )
        .await
        .unwrap();
    (row.get(0), std::array::from_fn(|index| row.get(index + 1)))
}

async fn seed_v14_catalog(db: &Client, schema: &str) {
    seed_v13_catalog(db).await;
    db.batch_execute(schema).await.unwrap();
    db.execute("UPDATE catalog_identity SET schema_version = 14", &[])
        .await
        .unwrap();
}

async fn seed_supported_catalog(db: &Client, version: i32) {
    match version {
        13 => seed_v13_catalog(db).await,
        14 => seed_v14_catalog(db, include_str!("postgres_catalog_v14.sql")).await,
        _ => unreachable!(),
    }
}

async fn assert_lifecycle_uses_first_review_decision(db: &Client) {
    let rejected = [
        (
            "not-approved",
            r#"{"decision":"request_changes","decision":"approve","body":"before\u0000after"}"#,
        ),
        (
            "not-a-string",
            r#"{"decision":{"decision":"approve"},"decision":"approve"}"#,
        ),
        (
            "no-top-level-decision",
            r#"{"nested":{"decision":"approve"},"ot\u0000her":"approve"}"#,
        ),
    ];
    let approved = r#"{"body":"before\u0000after literal \\u0000","d\u0065cision":"\u0061pprove","decision":"request_changes","findings":[{"body":"before\u0000after"}]}"#;
    for (sequence, (event_id, payload)) in rejected
        .into_iter()
        .chain([("approved", approved)])
        .enumerate()
    {
        let sequence = i64::try_from(sequence).unwrap() + 3;
        db.execute(
            "INSERT INTO merge_request_thread_events VALUES
                 ('existing','mr',$1,$2,'review',$3,NULL,'3')",
            &[&event_id, &sequence, &payload],
        )
        .await
        .unwrap();
        let result = db
            .execute(
                "UPDATE merge_requests SET lifecycle = $1 WHERE workspace_id='existing' AND merge_request_id='mr'",
                &[&format!(r#"{{"kind":"integration","started_by":"{event_id}"}}"#)],
            )
            .await;
        if event_id == "approved" {
            assert_eq!(result.unwrap(), 1);
            let preserved: String = db
                .query_one(
                    "SELECT payload_json FROM merge_request_thread_events
                     WHERE workspace_id='existing' AND merge_request_id='mr' AND event_id='approved'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(preserved, approved);
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error.code(),
                Some(&SqlState::CHECK_VIOLATION),
                "{event_id}: {error:?}"
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn fresh_and_upgraded_catalogs_enforce_v15_mr_constraints_and_capture_notifications() {
    for source in [None, Some(13), Some(14)] {
        let mut fixture = PgFixture::start().await;
        let config = fixture.config();
        let mut observer = PgSession::connect(&config).await.unwrap();
        let db = &mut observer.client;
        let open = |mode| PostgresCatalog::open(endpoint(&config, CATALOG_ID), mode);
        if let Some(version) = source {
            seed_supported_catalog(db, version).await;
            seed_linked_mr(db).await;
            let before = retained_mr(db).await;
            drop(open(OpenCatalog::Existing).await.unwrap());
            assert_eq!(retained_mr(db).await, before, "source: {source:?}");
        } else {
            drop(open(OpenCatalog::InitializeEmpty).await.unwrap());
            db.batch_execute("SET search_path = yoi_catalog,pg_temp")
                .await
                .unwrap();
            seed_linked_mr(db).await;
        }
        drop(open(OpenCatalog::Existing).await.unwrap());
        assert_eq!(
            catalog_shape(db).await,
            (15, [true; 5]),
            "source: {source:?}"
        );
        let error = db
            .execute("UPDATE merge_requests SET lifecycle = '{\"kind\":\"integration\",\"started_by\":\"missing\"}'", &[])
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(&SqlState::CHECK_VIOLATION));
        let tx = db.transaction().await.unwrap();
        let payload = r#"{"author":{"runtime_id":"runtime","worker_id":"author"},"body":"before\u0000after"}"#;
        tx.execute(
            "INSERT INTO merge_request_thread_events VALUES
                 ('existing','mr','after',2,'comment',$1,'after-op','2')",
            &[&payload],
        )
        .await
        .unwrap();
        // Product thread writers call this directly using the typed author.
        tx.query_one(
            "SELECT emit_merge_request_notification(
                 'existing', 'mr', 'mr-event:mr:after', 'mr_comment', 'worker:runtime/author')",
            &[],
        )
        .await
        .unwrap();
        tx.batch_execute(
            "INSERT INTO merge_request_source_observations
                 (workspace_id,merge_request_id,subject_ref,previous_subject_ref,observed_at)
                 VALUES ('existing','mr','first',NULL,'2'), ('existing','mr','next','first','3');",
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let preserved: String = db
            .query_one(
                "SELECT payload_json FROM merge_request_thread_events WHERE event_id='after'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(preserved, payload);
        let observed_sequence: i64 = db
            .query_one(
                "SELECT sequence FROM merge_request_source_observations WHERE subject_ref = 'next'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let sources: Vec<(String, String, String, Option<String>)> = db
            .query(
                "SELECT ticket_id, input_event_id, kind, actor FROM notification_sources
                 WHERE role = 'mr_worker' ORDER BY sequence",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect();
        assert_eq!(
            sources,
            [
                (
                    String::from("ticket"),
                    String::from("mr-event:mr:after"),
                    String::from("mr_comment"),
                    Some(String::from("worker:runtime/author")),
                ),
                (
                    String::from("ticket"),
                    format!("mr-source:mr:{observed_sequence}"),
                    String::from("mr_source_changed"),
                    None,
                ),
            ],
            "source: {source:?}"
        );
        assert_lifecycle_uses_first_review_decision(db).await;
        fixture.stop();
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn catalog_upgrade_rejects_out_of_range_versions_without_mutation() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_v13_catalog(db).await;
    seed_linked_mr(db).await;
    let before = retained_mr(db).await;
    for version in [12_i32, 16] {
        db.execute(
            "UPDATE catalog_identity SET schema_version = $1",
            &[&version],
        )
        .await
        .unwrap();
        let result =
            PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing).await;
        assert!(matches!(
            result,
            Err(Error::Config(message)) if message == "unsupported PostgreSQL catalog schema version"
        ));
        assert_eq!(catalog_shape(db).await, (version, [false; 5]));
        assert_eq!(retained_mr(db).await, before);
    }
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn candidate_only_v14_is_not_the_adopted_catalog() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_v14_catalog(
        db,
        concat!(
            include_str!("postgres_mr_schema.sql"),
            "\n",
            include_str!("postgres_mr_notifications.sql")
        ),
    )
    .await;
    seed_linked_mr(db).await;
    let before = retained_mr(db).await;
    let result = PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing).await;
    assert!(matches!(
        result,
        Err(Error::Config(message)) if message == "unsupported PostgreSQL catalog schema version"
    ));
    assert_eq!(
        catalog_shape(db).await,
        (14, [false, true, true, true, true])
    );
    assert_eq!(retained_mr(db).await, before);
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn v13_and_adopted_v14_roll_back_on_late_v15_failure() {
    for version in [13, 14] {
        let mut fixture = PgFixture::start().await;
        let config = fixture.config();
        let observer = PgSession::connect(&config).await.unwrap();
        let db = &observer.client;
        seed_supported_catalog(db, version).await;
        seed_linked_mr(db).await;
        let before = retained_mr(db).await;
        // A name collision after the shared emitter is installed must roll back
        // both the MR schema and the preceding notification DDL.
        db.batch_execute(
            "CREATE FUNCTION capture_merge_request_notification() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RETURN NULL; END;
             $$;",
        )
        .await
        .unwrap();
        let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
        assert!(matches!(open().await, Err(Error::DbExecutorUnavailable)));
        assert_eq!(
            catalog_shape(db).await,
            (version, [version == 14, false, false, false, false])
        );
        assert_eq!(retained_mr(db).await, before);

        db.batch_execute("DROP FUNCTION capture_merge_request_notification();")
            .await
            .unwrap();
        drop(open().await.unwrap());
        assert_eq!(catalog_shape(db).await, (15, [true; 5]));
        assert_eq!(retained_mr(db).await, before);
        fixture.stop();
    }
}
