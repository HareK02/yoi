//! Exercise the product catalog open path against isolated PostgreSQL 17.
//! Versioned SQL only seeds prior catalogs; startup owns the upgrade.

use tokio_postgres::{Client, error::SqlState};

use super::{
    CATALOG_ID, Error, OpenCatalog, PgFixture, PgSession, PostgresCatalog, endpoint,
    seed_v12_catalog,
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
                    to_regclass('yoi_catalog.workspace_tag_operations') IS NOT NULL,
                    to_regclass('yoi_catalog.typed_ticket_parent_operations') IS NOT NULL,
                    to_regprocedure('yoi_catalog.merge_request_lifecycle_valid(text)') IS NOT NULL,
                    to_regclass('yoi_catalog.merge_request_source_observations') IS NOT NULL,
                    to_regprocedure('yoi_catalog.capture_merge_request_notification()') IS NOT NULL
             FROM catalog_identity",
            &[],
        )
        .await
        .unwrap();
    (row.get(0), std::array::from_fn(|index| row.get(index + 1)))
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn fresh_and_upgraded_catalogs_enforce_v14_mr_constraints_and_capture_notifications() {
    for source in [None, Some(12), Some(13)] {
        let mut fixture = PgFixture::start().await;
        let config = fixture.config();
        let observer = PgSession::connect(&config).await.unwrap();
        let db = &observer.client;
        let open = |mode| PostgresCatalog::open(endpoint(&config, CATALOG_ID), mode);
        if let Some(version) = source {
            seed_v12_catalog(db).await;
            if version == 13 {
                db.batch_execute(include_str!("postgres_catalog_v13.sql"))
                    .await
                    .unwrap();
                db.batch_execute(
                    "UPDATE catalog_identity SET schema_version = 13;
                     INSERT INTO workspace_tag_operations VALUES
                         ('existing','tag-op','create','tag','{ \"name\": \"retained\" }','{}','{}','{}','1');",
                )
                .await
                .unwrap();
            }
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
            (14, [true; 5]),
            "source: {source:?}"
        );
        if source == Some(13) {
            let receipt: String = db
                .query_one(
                    "SELECT input_json FROM workspace_tag_operations WHERE operation_key='tag-op'",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(receipt, "{ \"name\": \"retained\" }");
        }

        let error = db
            .execute("UPDATE merge_requests SET lifecycle = '{\"kind\":\"integration\",\"started_by\":\"missing\"}'", &[])
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(&SqlState::CHECK_VIOLATION));
        db.batch_execute(
            "INSERT INTO merge_request_thread_events VALUES
                 ('existing','mr','after',2,'comment','{}','after-op','2');
             INSERT INTO merge_request_source_observations
                 (workspace_id,merge_request_id,subject_ref,previous_subject_ref,observed_at)
                 VALUES ('existing','mr','first',NULL,'2'), ('existing','mr','next','first','3');",
        )
        .await
        .unwrap();
        let observed_sequence: i64 = db
            .query_one(
                "SELECT sequence FROM merge_request_source_observations WHERE subject_ref = 'next'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        let sources: Vec<(String, String, String)> = db
            .query(
                "SELECT ticket_id, input_event_id, kind FROM notification_sources
                 WHERE role = 'mr_worker' ORDER BY sequence",
                &[],
            )
            .await
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        assert_eq!(
            sources,
            [
                (
                    String::from("ticket"),
                    String::from("mr-event:mr:after"),
                    String::from("mr_comment"),
                ),
                (
                    String::from("ticket"),
                    format!("mr-source:mr:{observed_sequence}"),
                    String::from("mr_source_changed"),
                ),
            ],
            "source: {source:?}"
        );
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
    seed_v12_catalog(db).await;
    seed_linked_mr(db).await;
    let before = retained_mr(db).await;
    for version in [11_i32, 15] {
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
async fn v12_catalog_upgrade_rolls_back_v13_and_v14_when_notification_install_fails() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_v12_catalog(db).await;
    seed_linked_mr(db).await;
    let before = retained_mr(db).await;
    db.batch_execute(
        "CREATE FUNCTION fixture_trigger() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN RETURN NULL; END;
         $$;
         CREATE TRIGGER notification_mr_event AFTER INSERT ON merge_request_thread_events
             FOR EACH ROW EXECUTE FUNCTION fixture_trigger();",
    )
    .await
    .unwrap();
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    assert!(matches!(open().await, Err(Error::DbExecutorUnavailable)));
    assert_eq!(catalog_shape(db).await, (12, [false; 5]));
    assert_eq!(retained_mr(db).await, before);

    db.batch_execute("DROP TRIGGER notification_mr_event ON merge_request_thread_events; DROP FUNCTION fixture_trigger();")
        .await
        .unwrap();
    drop(open().await.unwrap());
    assert_eq!(catalog_shape(db).await, (14, [true; 5]));
    assert_eq!(retained_mr(db).await, before);
    fixture.stop();
}
