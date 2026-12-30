//! Exercise the product catalog open path against isolated PostgreSQL 17.
//! Versioned SQL only seeds prior catalogs; startup owns the upgrade.

use tokio_postgres::{Client, error::SqlState};

use super::{
    CATALOG_ID, Error, OpenCatalog, PgFixture, PgSession, PostgresCatalog, VERSION, endpoint,
    seed_v13_catalog,
};
use crate::workdir_removal::WorkdirRemovalAttemptOwner;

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

async fn version_and_asset_archive(db: &Client) -> (i32, [bool; 4]) {
    let row = db
        .query_one(
            "SELECT schema_version,
                    to_regclass('yoi_catalog.typed_ticket_resources') IS NOT NULL,
                    to_regclass('yoi_catalog.ticket_objective_link_origins') IS NOT NULL,
                    to_regclass('yoi_catalog.artifacts') IS NOT NULL,
                    to_regclass('yoi_catalog.workdir_create_legacy_ssh_archives') IS NOT NULL
             FROM yoi_catalog.catalog_identity",
            &[],
        )
        .await
        .unwrap();
    (row.get(0), std::array::from_fn(|i| row.get(i + 1)))
}

async fn assert_subject_deletion_shape(db: &Client, installed: bool) {
    for table in [
        "legacy_subject_deletions",
        "legacy_subject_deletion_workers",
        "legacy_subject_deletion_removals",
        "legacy_subject_deletion_jobs",
        "legacy_subject_deletion_allocations",
    ] {
        let row = db
            .query_one(
                "SELECT EXISTS (SELECT FROM pg_class
                          WHERE oid = to_regclass('yoi_catalog.' || $1) AND relkind = 'r'),
                        EXISTS (SELECT FROM pg_trigger
                          WHERE tgrelid = to_regclass('yoi_catalog.' || $1)
                            AND tgname = $1 || '_immutable' AND tgenabled = 'O'
                            AND pg_get_triggerdef(oid) LIKE '% BEFORE UPDATE ON %'
                            AND NOT tgisinternal
                            AND tgfoid = to_regprocedure('yoi_catalog.reject_legacy_subject_deletion_update()'))",
                &[&table],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, bool>(0), installed, "table {table}");
        assert_eq!(row.get::<_, bool>(1), installed, "update guard on {table}");
    }
}

#[derive(Debug, PartialEq, Eq)]
struct UpgradeShape {
    version: i32,
    diagnostics: Vec<bool>,
    raw_column: bool,
    removals: Vec<bool>,
    lifecycle: Vec<bool>,
    workdir_origin: Vec<bool>,
}

async fn upgrade_shape(db: &Client) -> UpgradeShape {
    let row = db
        .query_one(
            "SELECT schema_version,
                ARRAY[
                    to_regclass('yoi_catalog.worker_orphan_diagnostics') IS NOT NULL,
                    to_regclass('yoi_catalog.worker_registry_projection_diagnostics') IS NOT NULL,
                    to_regclass('yoi_catalog.legacy_projection_diagnostic_allocator') IS NOT NULL,
                    to_regclass('yoi_catalog.workspace_runtime_binding_verification_archive') IS NOT NULL,
                    to_regclass('yoi_catalog.workspace_runtime_verification_archive') IS NOT NULL
                ],
                EXISTS (SELECT FROM pg_attribute
                    WHERE attrelid = 'yoi_catalog.typed_tickets'::regclass
                      AND attname = 'meta_raw_json' AND NOT attisdropped),
                ARRAY[
                    to_regclass('yoi_catalog.legacy_repository_unregistration_receipts') IS NOT NULL,
                    to_regclass('yoi_catalog.legacy_runtime_removal_operations') IS NOT NULL,
                    to_regclass('yoi_catalog.legacy_runtime_removal_one_active_runtime') IS NOT NULL,
                    to_regprocedure('yoi_catalog.reject_legacy_removal_receipt_update()') IS NOT NULL,
                    EXISTS (SELECT FROM pg_trigger
                        WHERE tgrelid = to_regclass('yoi_catalog.legacy_repository_unregistration_receipts')
                          AND tgname = 'legacy_repository_unregistration_receipt_immutable' AND tgenabled = 'O'),
                    EXISTS (SELECT FROM pg_trigger
                        WHERE tgrelid = to_regclass('yoi_catalog.legacy_runtime_removal_operations')
                          AND tgname = 'legacy_runtime_removal_operation_immutable' AND tgenabled = 'O')
                ],
                ARRAY[
                    to_regclass('yoi_catalog.notification_worker_lifecycle_identity') IS NOT NULL,
                    to_regclass('yoi_catalog.worker_lifecycle_scan_offers') IS NOT NULL,
                    to_regclass('yoi_catalog.worker_lifecycle_notification_requests') IS NOT NULL,
                    to_regclass('yoi_catalog.worker_lifecycle_notification_acknowledgements') IS NOT NULL
                ],
                ARRAY[
                    EXISTS (SELECT FROM pg_attribute
                        WHERE attrelid = 'yoi_catalog.workdir_removal_operations'::regclass
                          AND attname = 'operation_origin' AND NOT attisdropped),
                    EXISTS (SELECT FROM pg_constraint
                        WHERE conrelid = 'yoi_catalog.workdir_removal_operations'::regclass
                          AND conname = 'workdir_removal_operation_origin' AND convalidated),
                    to_regprocedure('yoi_catalog.guard_workdir_removal_origin()') IS NOT NULL,
                    EXISTS (SELECT FROM pg_trigger
                        WHERE tgrelid = 'yoi_catalog.workdir_removal_operations'::regclass
                          AND tgname = 'workdir_removal_origin_guard' AND tgenabled = 'O'),
                    EXISTS (SELECT FROM pg_attribute a JOIN pg_attrdef d
                        ON (d.adrelid,d.adnum) = (a.attrelid,a.attnum)
                        WHERE a.attrelid = 'yoi_catalog.workdir_removal_operations'::regclass
                          AND a.attname = 'operation_origin' AND NOT a.attisdropped
                          AND pg_get_expr(d.adbin,d.adrelid) = '''unknown''::text')
                ]
             FROM yoi_catalog.catalog_identity",
            &[],
        )
        .await
        .unwrap();
    UpgradeShape {
        version: row.get(0),
        diagnostics: row.get(1),
        raw_column: row.get(2),
        removals: row.get(3),
        lifecycle: row.get(4),
        workdir_origin: row.get(5),
    }
}

fn complete_shape(version: i32) -> UpgradeShape {
    UpgradeShape {
        version,
        diagnostics: vec![version >= 31; 5],
        raw_column: version >= 31,
        removals: vec![version >= 31; 6],
        lifecycle: vec![version >= 32; 4],
        workdir_origin: vec![version >= 33; 5],
    }
}

async fn combined_schema_definitions(db: &Client) -> Vec<String> {
    db.query_one(
        "SELECT ARRAY[
            (SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef d
                JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum
                WHERE d.adrelid = 'typed_tickets'::regclass AND a.attname = 'meta_raw_json'),
            (SELECT pg_get_constraintdef(oid) FROM pg_constraint
                WHERE conrelid = 'typed_tickets'::regclass AND conname = 'typed_ticket_meta_raw_object'),
            pg_get_indexdef('legacy_runtime_removal_one_active_runtime'::regclass),
            (SELECT pg_get_triggerdef(oid) FROM pg_trigger
                WHERE tgrelid = 'legacy_repository_unregistration_receipts'::regclass
                  AND tgname = 'legacy_repository_unregistration_receipt_immutable'),
            (SELECT pg_get_triggerdef(oid) FROM pg_trigger
                WHERE tgrelid = 'legacy_runtime_removal_operations'::regclass
                  AND tgname = 'legacy_runtime_removal_operation_immutable'),
            (SELECT format_type(a.atttypid, a.atttypmod) || ':' || a.attnotnull::text || ':' ||
                        pg_get_expr(d.adbin, d.adrelid)
                FROM pg_attribute a JOIN pg_attrdef d ON a.attrelid = d.adrelid AND a.attnum = d.adnum
                WHERE a.attrelid = 'workdir_removal_operations'::regclass
                  AND a.attname = 'operation_origin'),
            (SELECT pg_get_constraintdef(oid) FROM pg_constraint
                WHERE conrelid = 'workdir_removal_operations'::regclass
                  AND conname = 'workdir_removal_operation_origin'),
            (SELECT pg_get_triggerdef(oid) FROM pg_trigger
                WHERE tgrelid = 'workdir_removal_operations'::regclass
                  AND tgname = 'workdir_removal_origin_guard'),
            pg_get_functiondef('yoi_catalog.guard_workdir_removal_origin()'::regprocedure)
        ]",
        &[],
    )
    .await
    .unwrap()
    .get(0)
}

async fn ticket_row(db: &Client) -> serde_json::Value {
    let row = db
        .query_one(
            "SELECT to_jsonb(t)::text FROM typed_tickets t
             WHERE workspace_id = 'existing' AND ticket_id = 'ticket'",
            &[],
        )
        .await
        .unwrap();
    serde_json::from_str(row.get(0)).unwrap()
}

async fn assert_ticket_raw_metadata(db: &Client) {
    // This tests the default for both freshly inserted and retained PG Tickets.
    let mut ticket = ticket_row(db).await;
    assert_eq!(
        ticket.as_object_mut().unwrap().remove("meta_raw_json"),
        Some(serde_json::json!("{}"))
    );
    // JSONB can't represent the escaped NULs, and would normalize the text.
    let raw = r#"{ "z\u0000key" : "before\u0000after", "a": "[2, 1]" }"#;
    let observed: String = db
        .query_one(
            "UPDATE typed_tickets SET meta_raw_json = $1
             WHERE workspace_id = 'existing' AND ticket_id = 'ticket'
             RETURNING meta_raw_json",
            &[&raw],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(observed, raw);
    for (invalid, state) in [
        ("'[]'", SqlState::CHECK_VIOLATION),
        ("'null'", SqlState::CHECK_VIOLATION),
        ("'not json'", SqlState::INVALID_TEXT_REPRESENTATION),
        ("NULL", SqlState::NOT_NULL_VIOLATION),
    ] {
        let error = db
            .execute(
                &format!("UPDATE typed_tickets SET meta_raw_json = {invalid}"),
                &[],
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(&state), "{invalid}: {error:?}");
    }
    let mut after = ticket_row(db).await;
    assert_eq!(
        after.as_object_mut().unwrap().remove("meta_raw_json"),
        Some(serde_json::json!(raw))
    );
    assert_eq!(
        after, ticket,
        "raw frontmatter must not change canonical fields"
    );
}

pub(super) async fn seed_supported_catalog(db: &Client, version: i32) {
    assert!(matches!(version, 31 | 32));
    seed_prior_catalog(db, version).await;
}

async fn seed_prior_catalog(db: &Client, version: i32) {
    // v30 exists only as a negative control for the v33 open path.
    assert!(matches!(version, 30..=32));
    seed_catalog_before_removal_cutover(db).await;
    for schema in [
        include_str!("postgres_legacy_job_history.sql"),
        include_str!("postgres_legacy_job_recovery.sql"),
        include_str!("postgres_legacy_notification_history.sql"),
        include_str!("postgres_device_login.sql"),
        "ALTER TABLE worker_removal_operations
         DROP COLUMN worker_observation_fingerprint, DROP COLUMN completion_fingerprint",
        include_str!("postgres_plugin_catalog.sql"),
        crate::plugin_receipt::postgres::SCHEMA_SQL,
        include_str!("postgres_plugin_data.sql"),
        include_str!("postgres_plugin_service.sql"),
        include_str!("postgres_plugin_service_delivery.sql"),
        include_str!("postgres_audit_provenance.sql"),
        include_str!("postgres_legacy_asset_archives.sql"),
    ] {
        db.batch_execute(schema).await.unwrap();
    }
    for schema in [
        include_str!("postgres_legacy_subject_deletions.sql"),
        include_str!("postgres_passkey_ceremonies.sql"),
        include_str!("postgres_legacy_operation_fences.sql"),
        include_str!("postgres_launch_config_grants.sql"),
    ] {
        db.batch_execute(schema).await.unwrap();
    }
    if version >= 31 {
        for schema in [
            include_str!("postgres_worker_runtime_diagnostic_archives.sql"),
            include_str!("postgres_ticket_raw_metadata.sql"),
            include_str!("postgres_legacy_removal_receipts.sql"),
        ] {
            db.batch_execute(schema).await.unwrap();
        }
    }
    if version == 32 {
        db.batch_execute(include_str!("postgres_worker_lifecycle_notifications.sql"))
            .await
            .unwrap();
    }
    db.execute(
        "UPDATE catalog_identity SET schema_version = $1",
        &[&version],
    )
    .await
    .unwrap();
}

async fn seed_catalog_before_removal_cutover(db: &Client) {
    seed_v13_catalog(db).await;
    for schema in [
        include_str!("postgres_catalog_v14.sql"),
        include_str!("postgres_mr_schema.sql"),
        include_str!("postgres_mr_notifications.sql"),
        include_str!("postgres_implementation_result.sql"),
    ] {
        db.batch_execute(schema).await.unwrap();
    }
    for schema in [
        include_str!("postgres_external_workdir_schema.sql"),
        include_str!("postgres_external_grant_audit.sql"),
    ] {
        db.batch_execute(schema).await.unwrap();
    }
    for schema in crate::worker_source::runtime_request::postgres::catalog::V18_FIXTURE_STORES {
        db.batch_execute(schema).await.unwrap();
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
    let mut fresh_definitions = None;
    for source in [None, Some(31), Some(32)] {
        let mut fixture = PgFixture::start().await;
        let config = fixture.config();
        let mut observer = PgSession::connect(&config).await.unwrap();
        let db = &mut observer.client;
        let open = |mode| PostgresCatalog::open(endpoint(&config, CATALOG_ID), mode);
        if let Some(version) = source {
            seed_supported_catalog(db, version).await;
            assert_eq!(upgrade_shape(db).await, complete_shape(version));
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
            (VERSION, [true; 5]),
            "source: {source:?}"
        );
        assert_subject_deletion_shape(db, true).await;
        assert_eq!(
            upgrade_shape(db).await,
            complete_shape(VERSION),
            "source: {source:?}"
        );
        let definitions = combined_schema_definitions(db).await;
        if let Some(fresh) = &fresh_definitions {
            assert_eq!(&definitions, fresh, "source: {source:?}");
        } else {
            fresh_definitions = Some(definitions);
        }
        assert_ticket_raw_metadata(db).await;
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
    for version in [15_i32, VERSION + 1] {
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
async fn implementation_result_admission_replay_and_settlement_share_the_product_store() {
    use std::sync::Arc;

    use feature_permissions::{
        NamespaceId, NamespacePermissions, PermissionAssignment, PermissionKey, PermissionReference,
    };
    use server_api::{
        ActorAuthMethod, MergeRequestReviewSubject, RequestActor, TicketImplementationResultKind,
        TicketImplementationResultRequest, WorkspaceCreateRequest,
        authorization::{
            CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
        },
    };
    use worker_runtime::identity::RuntimeWorkerRef;

    use crate::{
        store::WorkerRegistryRecord,
        worker_source::{TicketClassificationActor, VerifiedRuntimeRequestSource},
        workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore,
    };

    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let store = Arc::new(
        PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::InitializeEmpty)
            .await
            .unwrap(),
    );
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    db.batch_execute(
        "SET search_path = yoi_catalog,pg_temp;
        INSERT INTO accounts VALUES ('owner','user','fixture-owner','Owner','1','1');
        INSERT INTO users VALUES ('owner-user','owner','fixture-owner','Owner','1','1');",
    )
    .await
    .unwrap();
    let workspace = store
        .create_workspace(
            WorkspaceCreateRequest {
                operation_key: "fixture-workspace".into(),
                display_name: "Results fixture".into(),
                repository: None,
            },
            "owner".into(),
            Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
        )
        .await
        .unwrap()
        .workspace
        .workspace_id;
    let owner = RequestActor {
        user_id: "owner-user".into(),
        account_id: "owner".into(),
        handle: "fixture-owner".into(),
        display_name: "Owner".into(),
        auth_method: ActorAuthMethod::ApiToken,
    };
    let canonical = store
        .create_ticket(&workspace, &owner, ticket::NewTicket::new("Linked"))
        .await
        .unwrap();
    let other = store
        .create_ticket(&workspace, &owner, ticket::NewTicket::new("Unlinked"))
        .await
        .unwrap();
    let linked = canonical.id;
    let other = other.id;
    db.execute(
        "INSERT INTO repositories
             (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,
              source_kind,source_uri,source_fingerprint)
          VALUES ($1,'repo','repo','git','https://example.test/repo','1','1',
                  'url','https://example.test/repo','fixture-fingerprint')",
        &[&workspace],
    )
    .await
    .unwrap();
    db.execute("INSERT INTO merge_requests
             (workspace_id,merge_request_id,repository_id,selector_from,selector_to,created_at,updated_at)
          VALUES ($1,'mr','repo','topic','develop','1','1')", &[&workspace]).await.unwrap();
    db.execute(
        "INSERT INTO merge_request_ticket_relations VALUES ($1,'mr',$2,'implements','1')",
        &[&workspace, &linked],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO merge_request_source_observations
             (workspace_id,merge_request_id,subject_ref,observed_at)
          VALUES ($1,'mr','observed','1')",
        &[&workspace],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO workspace_runtime_bindings
           (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
            binding_id,authentication_mode,created_at,updated_at)
           VALUES ($1,'runtime','Runtime','http://fixture.invalid','unused','fixture-key',
                   'binding','workspace_identity','1','1')",
        &[&workspace],
    )
    .await
    .unwrap();
    let grant = CoreWorkerExecutionGrant {
        grant_id: "fixture-grant".into(),
        workspace_id: workspace.clone(),
        creation_operation_id: "create".into(),
        runtime_id: "runtime".into(),
        worker_id: uuid::Uuid::now_v7().to_string(),
        profile: "builtin:coder".into(),
        profile_digest: "fixture-profile".into(),
        assignment: PermissionAssignment {
            grants: vec![PermissionReference::Namespace(NamespacePermissions {
                namespace: NamespaceId::parse("ticket").unwrap(),
                keys: [
                    "ticket.implementation_result.read",
                    "ticket.implementation_result.write",
                ]
                .map(|key| PermissionKey::parse(key).unwrap())
                .into(),
            })],
            ..Default::default()
        },
        reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
        issuance_ceiling: None,
        source: CoreWorkerGrantSource::Account {
            account_id: owner.account_id.clone(),
        },
    };
    store
        .reserve_account_worker(&owner.account_id, &grant, "request", "create", None, None)
        .await
        .unwrap();
    let worker = RuntimeWorkerRef::new("runtime", &grant.worker_id);
    store
        .register_worker(
            &WorkerRegistryRecord {
                workspace_id: workspace.clone(),
                worker: worker.clone(),
                display_name: "Fixture Worker".into(),
                profile: Some(grant.profile.clone()),
                retention_state: "normal".into(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            },
            "create",
        )
        .await
        .unwrap();
    store
        .complete_worker_create(&workspace, &worker, "create")
        .await
        .unwrap();
    let actor = TicketClassificationActor::Worker(VerifiedRuntimeRequestSource {
        runtime_id: worker.runtime_id.clone(),
        worker_id: Some(worker.worker_id.clone()),
        authentication_binding_id: "binding".into(),
        token_id_hash: None,
    });
    let owner = TicketClassificationActor::Account(owner);
    let input = TicketImplementationResultRequest {
        operation_key: "fixture-result".into(),
        kind: TicketImplementationResultKind::Result,
        body: "Synthetic result".into(),
        merge_request: Some(MergeRequestReviewSubject {
            merge_request_id: "mr".into(),
            subject_ref: "observed".into(),
        }),
    };
    let record = |ticket: String| {
        store.record_ticket_implementation_result(&workspace, &actor, ticket, input.clone())
    };
    assert!(matches!(
        store
            .record_ticket_implementation_result(&workspace, &owner, linked.clone(), input.clone())
            .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(matches!(
        record(other.clone()).await,
        Err(Error::InvalidInput(_))
    ));
    db.batch_execute("ALTER TABLE notification_decisions ADD CONSTRAINT fixture_result_failure CHECK (purpose <> 'result')").await.unwrap();
    assert!(matches!(
        record(linked.clone()).await,
        Err(Error::DbExecutorUnavailable)
    ));
    let counts = async || {
        let row = db
            .query_one(
                "SELECT (SELECT count(*) FROM ticket_implementation_results),
                   (SELECT count(*) FROM notification_sources WHERE role='implementation_result'),
                   (SELECT count(*) FROM notification_decisions WHERE purpose='result')",
                &[],
            )
            .await
            .unwrap();
        std::array::from_fn::<i64, 3, _>(|index| row.get(index))
    };
    assert_eq!(counts().await, [0, 0, 0]);
    db.batch_execute("ALTER TABLE notification_decisions DROP CONSTRAINT fixture_result_failure")
        .await
        .unwrap();
    let (first, concurrent) = tokio::join!(record(linked.clone()), record(linked.clone()));
    let first = first.unwrap();
    assert_eq!(concurrent.unwrap(), first);
    assert_eq!(counts().await, [1, 1, 1]);
    let settled = db
        .query_one(
            "SELECT d.disposition,d.reason,s.facts_json
         FROM notification_sources s JOIN notification_decisions d ON d.source_sequence=s.sequence
         WHERE s.role='implementation_result'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(settled.get::<_, &str>(0), "suppress");
    assert_eq!(settled.get::<_, &str>(1), "no_recipient");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(settled.get(2)).unwrap(),
        serde_json::json!({"result_id":first.result_id,"merge_request_id":"mr"})
    );
    let get = |actor, ticket: String| {
        store.read_ticket_implementation_result(&workspace, actor, ticket, first.result_id.clone())
    };
    assert_eq!(get(&actor, linked.clone()).await.unwrap(), first);
    assert!(matches!(
        get(&owner, other.clone()).await,
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        record(other).await,
        Err(Error::RepositoryConflict(_))
    ));
    db.execute(
        "UPDATE workspace_runtime_bindings SET revoked_at='2' WHERE workspace_id=$1",
        &[&workspace],
    )
    .await
    .unwrap();
    assert!(matches!(
        record(linked.clone()).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(matches!(
        get(&actor, linked.clone()).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert_eq!(get(&owner, linked).await.unwrap(), first);
    assert_eq!(counts().await, [1, 1, 1]);
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn adopted_prior_catalog_job_stays_native_and_can_take_its_original_claim() {
    use crate::backend_job::{BackendJobAttemptState, BackendJobRequest};

    const AT: &str = "2026-01-02T03:04:05+00:00";
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let db = PgSession::connect(&config).await.unwrap();
    seed_supported_catalog(&db.client, 32).await;
    seed_linked_mr(&db.client).await;
    let request: BackendJobRequest = serde_json::from_value(serde_json::json!({
        "job_id": "keep-native", "purpose": "synthetic_job", "input_ref": "input",
        "input": {"fixture": true}, "instruction": "fixture only", "profile": "builtin:backend-job"
    }))
    .unwrap();
    let attempt_id = crate::backend_job::attempt_id(&request.job_id, 1);
    let digest = request.input_digest().unwrap();
    let fingerprint = request.fingerprint().unwrap();
    let raw = serde_json::to_string(&request).unwrap();
    db.client
        .batch_execute("BEGIN; SET CONSTRAINTS ALL DEFERRED")
        .await
        .unwrap();
    db.client.execute(
        "INSERT INTO backend_jobs (workspace_id,job_id,purpose,input_digest,input_ref,request_json,
            intent_fingerprint,state,current_attempt,created_at,updated_at)
         VALUES ('existing',$1,$2,$3,$4,$5,$6,'pending',1,$7,$7)",
        &[&request.job_id, &request.purpose, &digest, &request.input_ref, &raw, &fingerprint, &AT],
    ).await.unwrap();
    db.client.execute(
        "INSERT INTO backend_job_attempts (workspace_id,job_id,attempt_id,attempt,input_digest,state,
            deadline_at,created_at,updated_at) VALUES ('existing',$1,$2,1,$3,'reserved',$4,$4,$4)",
        &[&request.job_id,&attempt_id,&digest,&AT],
    ).await.unwrap();
    db.client.batch_execute("COMMIT").await.unwrap();

    let catalog = PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing)
        .await
        .unwrap();
    let match_row = db
        .client
        .query_one(
            "SELECT NOT is_legacy_backend_job(workspace_id,job_id), state FROM backend_job_attempts
         WHERE workspace_id='existing' AND job_id=$1 AND attempt_id=$2",
            &[&request.job_id, &attempt_id],
        )
        .await
        .unwrap();
    assert!(match_row.get::<_, bool>(0));
    assert_eq!(match_row.get::<_, &str>(1), "reserved");
    let observed = catalog
        .reserve_generic_job("existing", &request, AT)
        .await
        .unwrap();
    assert!(observed.replayed);
    assert_eq!(observed.attempt.attempt_id, attempt_id);
    let observed = catalog
        .claim_generic_job("existing", observed, AT)
        .await
        .unwrap();
    assert!(observed.1);
    assert_eq!(
        observed.0.attempt.state,
        BackendJobAttemptState::Dispatching
    );
    fixture.stop();
}

const INSERT_WORKDIR_REMOVAL: &str = "INSERT INTO workdir_removal_operations
    (workspace_id, operation_id, workdir_id, runtime_id, repository_id, request_fingerprint,
     materialization_fingerprint, source_actor, reason, state, attempt_id, retryable,
     attempt_owner_pid, attempt_owner_start_marker, created_at, updated_at, completed_at, disposition)
    VALUES ('existing', $1, $2, 'runtime', 'repo', 'request', 'fixture-materialization',
            'account:owner', 'fixture only', $3, 'original-attempt', $3 = 'pending',
            CASE WHEN $3 = 'pending' THEN 123 END, CASE WHEN $3 = 'pending' THEN 456 END,
            '1', '2', CASE WHEN $3 = 'completed' THEN '2' END,
            CASE WHEN $3 = 'completed' THEN 'retained' END)";

async fn insert_workdir_removal(db: &Client, id: &str, workdir: &str, state: &str) {
    db.execute(INSERT_WORKDIR_REMOVAL, &[&id, &workdir, &state])
        .await
        .unwrap();
}

async fn workdir_removal_row(db: &Client, id: &str) -> serde_json::Value {
    let row = db
        .query_one(
            "SELECT to_jsonb(r)::text FROM workdir_removal_operations r
             WHERE workspace_id = 'existing' AND operation_id = $1",
            &[&id],
        )
        .await
        .unwrap();
    serde_json::from_str(row.get(0)).unwrap()
}

fn assert_workdir_origin(
    mut observed: serde_json::Value,
    before: &serde_json::Value,
    origin: &str,
) {
    assert_eq!(
        observed.as_object_mut().unwrap().remove("operation_origin"),
        Some(serde_json::json!(origin))
    );
    assert_eq!(&observed, before, "only the origin may change on upgrade");
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn v33_distinguishes_retained_workdir_removals_from_new_pg_admissions() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_supported_catalog(db, 32).await;
    seed_linked_mr(db).await;
    insert_workdir_removal(db, "old-pending", "old-workdir", "pending").await;
    insert_workdir_removal(db, "old-completed", "settled-workdir", "completed").await;
    let pending = workdir_removal_row(db, "old-pending").await;
    let completed = workdir_removal_row(db, "old-completed").await;

    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    drop(open().await.unwrap());
    let catalog = open().await.unwrap();
    for include_workdir in [false, true] {
        assert!(matches!(
            catalog.require_no_unsettled_runtime_recovery(include_workdir).await,
            Err(Error::Config(message)) if message.contains("pending Workdir removal")
                && message.contains("unknown origin")
        ));
    }
    assert_workdir_origin(
        workdir_removal_row(db, "old-pending").await,
        &pending,
        "unknown",
    );
    assert_workdir_origin(
        workdir_removal_row(db, "old-completed").await,
        &completed,
        "unknown",
    );

    // A post-upgrade writer that omits the column must not create native evidence.
    insert_workdir_removal(db, "omitted", "omitted-workdir", "pending").await;
    let omitted = workdir_removal_row(db, "omitted").await;
    assert_eq!(omitted["operation_origin"], serde_json::json!("unknown"));

    const INSERT_WITH_ORIGIN: &str = "INSERT INTO workdir_removal_operations
        (workspace_id, operation_id, workdir_id, runtime_id, repository_id, request_fingerprint,
         materialization_fingerprint, source_actor, reason, state, attempt_id, retryable,
         attempt_owner_pid, attempt_owner_start_marker, created_at, updated_at, operation_origin)
        VALUES ('existing', $1, $2, 'runtime', 'repo', 'request', 'fixture-materialization',
                'account:owner', 'fixture only', 'pending', 'original-attempt', TRUE,
                123, 456, '1', '2', $3)";
    for (origin, state) in [
        (Some("other"), SqlState::CHECK_VIOLATION),
        (None, SqlState::NOT_NULL_VIOLATION),
    ] {
        let error = db
            .execute(
                INSERT_WITH_ORIGIN,
                &[&"invalid", &"invalid-workdir", &origin],
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(&state), "origin {origin:?}");
    }
    // Use the same pending evidence for imported and native rows, changing only origin and IDs.
    db.execute(
        INSERT_WITH_ORIGIN,
        &[&"copied", &"copied-workdir", &"sqlite"],
    )
    .await
    .unwrap();
    let copied = workdir_removal_row(db, "copied").await;
    assert_eq!(copied["operation_origin"], serde_json::json!("sqlite"));

    // Reusing a Workdir cannot bypass a retained pending fence, even with explicit native origin.
    for workdir in ["old-workdir", "omitted-workdir", "copied-workdir"] {
        let error = db
            .execute(INSERT_WITH_ORIGIN, &[&"duplicate", &workdir, &"postgres"])
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(&SqlState::UNIQUE_VIOLATION));
        assert_eq!(
            error.as_db_error().unwrap().constraint(),
            Some("idx_workdir_removal_operations_one_pending")
        );
    }

    db.execute(
        INSERT_WITH_ORIGIN,
        &[&"native", &"native-workdir", &"postgres"],
    )
    .await
    .unwrap();
    let native = workdir_removal_row(db, "native").await;
    assert_eq!(native["operation_origin"], serde_json::json!("postgres"));
    drop(catalog);
    let catalog = open().await.unwrap();
    let recoverable = catalog
        .recoverable_workdir_removal_operations("existing", "runtime", 10)
        .await
        .unwrap();
    assert_eq!(recoverable.len(), 1);
    let candidate = &recoverable[0];
    assert_eq!(candidate.operation_id, "native");
    assert_eq!(candidate.attempt_id.as_deref(), Some("original-attempt"));
    assert_eq!(
        candidate.attempt_owner,
        Some(WorkdirRemovalAttemptOwner {
            process_id: 123,
            process_start_marker: 456,
        })
    );
    for (id, change) in [
        ("old-pending", "attempt_id = 'replacement'"),
        ("old-pending", "state = 'completed'"),
        ("old-pending", "operation_origin = 'postgres'"),
        ("old-completed", "operation_origin = 'postgres'"),
        ("omitted", "operation_origin = 'postgres'"),
        ("copied", "attempt_id = 'replacement'"),
        ("native", "operation_origin = 'unknown'"),
    ] {
        let error = db
            .execute(
                &format!("UPDATE workdir_removal_operations SET {change} WHERE operation_id = $1"),
                &[&id],
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.code(),
            Some(&SqlState::RAISE_EXCEPTION),
            "{id}: {change}"
        );
    }
    let reclaim = |id, owner| {
        catalog.reclaim_workdir_removal_attempt_for_recovery(
            "existing",
            id,
            "request",
            owner,
            candidate.attempt_owner,
            candidate.attempt_id.as_deref(),
        )
    };
    let first_owner = WorkdirRemovalAttemptOwner {
        process_id: 124,
        process_start_marker: 457,
    };
    let second_owner = WorkdirRemovalAttemptOwner {
        process_id: 125,
        process_start_marker: 458,
    };
    for id in ["old-pending", "omitted", "copied"] {
        assert!(matches!(
            reclaim(id, first_owner).await,
            Err(Error::WorkdirAttachmentConflict(message))
                if message.contains("is not a native PostgreSQL operation")
        ));
    }
    assert_workdir_origin(
        workdir_removal_row(db, "old-pending").await,
        &pending,
        "unknown",
    );
    assert_workdir_origin(
        workdir_removal_row(db, "old-completed").await,
        &completed,
        "unknown",
    );
    assert_eq!(workdir_removal_row(db, "omitted").await, omitted);
    assert_eq!(workdir_removal_row(db, "copied").await, copied);
    assert_eq!(workdir_removal_row(db, "native").await, native);

    // Both recoverers use the same observation; only one can replace the
    // attempt. This exercises catalog bookkeeping, not provider I/O.
    let (left, right) = tokio::join!(
        reclaim("native", first_owner),
        reclaim("native", second_owner)
    );
    let (claimed, stale, winning_owner) = match (left, right) {
        (Ok(claimed), Err(stale)) => (claimed, stale, first_owner),
        (Err(stale), Ok(claimed)) => (claimed, stale, second_owner),
        outcomes => panic!("expected exactly one reclaim, got {outcomes:?}"),
    };
    assert!(matches!(
        stale,
        Error::WorkdirAttachmentConflict(message) if message.contains("changed after orphan proof")
    ));
    assert_eq!(claimed.attempt_owner, Some(winning_owner));
    let replacement = claimed.attempt_id.as_deref().unwrap();
    assert_ne!(replacement, "original-attempt");
    let mut expected = native;
    expected["attempt_id"] = serde_json::json!(replacement);
    expected["attempt_owner_pid"] = serde_json::json!(winning_owner.process_id);
    expected["attempt_owner_start_marker"] = serde_json::json!(winning_owner.process_start_marker);
    expected["updated_at"] = serde_json::json!(claimed.updated_at);
    assert_eq!(workdir_removal_row(db, "native").await, expected);
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn v30_catalog_requires_v32_without_mutating_rows_or_shape() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_prior_catalog(db, 30).await;
    seed_linked_mr(db).await;
    insert_workdir_removal(db, "old", "old-workdir", "pending").await;
    let retained = retained_mr(db).await;
    let workdir = workdir_removal_row(db, "old").await;
    assert_eq!(upgrade_shape(db).await, complete_shape(30));
    assert!(matches!(
        PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing).await,
        Err(Error::Config(message)) if message.contains("v30") && message.contains("v32 Server")
    ));
    assert_eq!(upgrade_shape(db).await, complete_shape(30));
    assert_eq!(version_and_asset_archive(db).await, (30, [true; 4]));
    assert_subject_deletion_shape(db, true).await;
    assert_eq!(retained_mr(db).await, retained);
    assert_eq!(workdir_removal_row(db, "old").await, workdir);
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn current_catalog_rejects_partial_passkey_and_workdir_ssh_shapes() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_supported_catalog(db, 31).await;
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    drop(open().await.unwrap());
    assert_eq!(version_and_asset_archive(db).await, (VERSION, [true; 4]));
    db.batch_execute(
        "ALTER TABLE passkey_addition_receipts DROP CONSTRAINT passkey_receipt_credential_owner",
    )
    .await
    .unwrap();
    assert!(matches!(open().await, Err(Error::Config(_))));
    db.batch_execute("ALTER TABLE passkey_addition_receipts ADD CONSTRAINT passkey_receipt_credential_owner FOREIGN KEY (credential_id, user_id) REFERENCES passkey_credentials(credential_id, user_id) ON DELETE CASCADE").await.unwrap();
    drop(open().await.unwrap());
    db.batch_execute(
        "ALTER TABLE workdir_create_credential_retentions DROP CONSTRAINT retained_ssh_key_version",
    )
    .await
    .unwrap();
    assert!(matches!(open().await, Err(Error::Config(_))));
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn prior_and_current_catalogs_reject_partial_subject_deletion_archive_shape() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_supported_catalog(db, 31).await;
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    let guard = "ALTER TABLE yoi_catalog.legacy_subject_deletion_jobs DISABLE TRIGGER legacy_subject_deletion_jobs_immutable";
    let restore_guard = "ALTER TABLE yoi_catalog.legacy_subject_deletion_jobs ENABLE TRIGGER legacy_subject_deletion_jobs_immutable";
    db.batch_execute(guard).await.unwrap();
    assert!(matches!(open().await, Err(Error::Config(_))));
    assert_eq!(version_and_asset_archive(db).await, (31, [true; 4]));
    db.batch_execute(restore_guard).await.unwrap();
    drop(open().await.unwrap());
    assert_subject_deletion_shape(db, true).await;
    db.batch_execute("ALTER TABLE yoi_catalog.legacy_subject_deletion_jobs DISABLE TRIGGER legacy_subject_deletion_jobs_immutable")
        .await
        .unwrap();
    assert!(matches!(open().await, Err(Error::Config(_))));
    assert_eq!(version_and_asset_archive(db).await, (VERSION, [true; 4]));
    db.batch_execute("ALTER TABLE yoi_catalog.legacy_subject_deletion_jobs ENABLE TRIGGER legacy_subject_deletion_jobs_immutable; DROP TABLE yoi_catalog.legacy_subject_deletion_allocations")
        .await
        .unwrap();
    assert!(matches!(open().await, Err(Error::Config(_))));
    assert_eq!(version_and_asset_archive(db).await, (VERSION, [true; 4]));
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn prior_catalog_upgrade_preserves_native_audit_provenance_defaults() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_supported_catalog(db, 31).await;
    db.batch_execute(
        "INSERT INTO accounts VALUES ('owner','user','fixture-owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('existing','Retained Workspace','active','1','1','owner');",
    )
    .await
    .unwrap();
    let record = async |id: &str| {
        db.execute(
            "INSERT INTO audit_events
                (workspace_id, audit_event_id, created_at, actor_kind, actor_key, actor_display,
                 action, target_kind, outcome)
             VALUES ('existing', $1, '1', 'account', 'owner', 'Owner', 'fixture', 'workspace', 'ok')",
            &[&id],
        )
        .await
        .unwrap();
    };
    record("before").await;
    let state = async || {
        let row = db
            .query_one(
                "SELECT schema_version, 'plugin_service_delivery_attempts'::regclass::oid
                 FROM catalog_identity",
                &[],
            )
            .await
            .unwrap();
        (row.get::<_, i32>(0), row.get::<_, u32>(1))
    };
    let (version, service_oid) = state().await;
    assert_eq!(version, 31);
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);

    drop(open().await.unwrap());
    record("after").await;
    drop(open().await.unwrap());
    assert_eq!(state().await, (VERSION, service_oid));
    let observed = db
        .query(
            "SELECT audit_event_id, sqlite_imported FROM audit_events ORDER BY audit_event_id",
            &[],
        )
        .await
        .unwrap();
    let rows: Vec<(&str, bool)> = observed
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(rows, [("after", false), ("before", false)]);
    let error = db
        .execute("UPDATE audit_events SET sqlite_imported = NULL", &[])
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(&SqlState::NOT_NULL_VIOLATION));
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn v33_upgrade_rolls_back_version_shape_and_retained_rows() {
    for version in [31, 32] {
        let mut fixture = PgFixture::start().await;
        let config = fixture.config();
        let observer = PgSession::connect(&config).await.unwrap();
        let db = &observer.client;
        seed_supported_catalog(db, version).await;
        seed_linked_mr(db).await;
        assert_ticket_raw_metadata(db).await;
        db.batch_execute(
            "INSERT INTO legacy_runtime_removal_operations
                (operation_id, workspace_id, runtime_id, request_fingerprint, expected_binding_id,
                 config_digest, state, binding_removed, runtime_registration_removed,
                 created_at, updated_at, completed_at)
             VALUES ('legacy-runtime-removal', 'existing', 'retired-runtime', 'fingerprint',
                     'binding', 'digest', 'succeeded', 1, 1, '1', '2', '2')",
        )
        .await
        .unwrap();
        let runtime_receipt = async || {
            db.query_one(
                "SELECT to_jsonb(r)::text FROM legacy_runtime_removal_operations r
                 WHERE operation_id = 'legacy-runtime-removal'",
                &[],
            )
            .await
            .unwrap()
            .get::<_, String>(0)
        };
        let retained_runtime_receipt = runtime_receipt().await;
        insert_workdir_removal(db, "old", "old-workdir", "pending").await;
        let ticket = ticket_row(db).await;
        let mr = retained_mr(db).await;
        let workdir = workdir_removal_row(db, "old").await;
        let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
        // Reject the final version write, after both v32 (when applicable) and
        // v33 DDL have run. Nothing from the failed upgrade may become visible.
        db.batch_execute(
            "ALTER TABLE catalog_identity ADD CONSTRAINT fixture_reject_v33 CHECK (schema_version < 33)",
        )
        .await
        .unwrap();
        assert_eq!(upgrade_shape(db).await, complete_shape(version));
        assert!(matches!(open().await, Err(Error::DbExecutorUnavailable)));
        assert_eq!(upgrade_shape(db).await, complete_shape(version));
        assert_eq!(ticket_row(db).await, ticket);
        assert_eq!(retained_mr(db).await, mr);
        assert_eq!(runtime_receipt().await, retained_runtime_receipt);
        assert_eq!(workdir_removal_row(db, "old").await, workdir);

        db.batch_execute("ALTER TABLE catalog_identity DROP CONSTRAINT fixture_reject_v33")
            .await
            .unwrap();
        drop(open().await.unwrap());
        drop(open().await.unwrap());
        assert_eq!(upgrade_shape(db).await, complete_shape(33));
        assert_eq!(ticket_row(db).await, ticket);
        assert_eq!(retained_mr(db).await, mr);
        assert_eq!(runtime_receipt().await, retained_runtime_receipt);
        assert_workdir_origin(workdir_removal_row(db, "old").await, &workdir, "unknown");
        fixture.stop();
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn prior_and_current_catalogs_reject_partial_combined_shapes() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_supported_catalog(db, 31).await;
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    let reject = async |corrupt: &str, restore: &str| {
        db.batch_execute(corrupt).await.unwrap();
        let before = upgrade_shape(db).await;
        assert!(matches!(open().await, Err(Error::Config(_))), "{corrupt}");
        assert_eq!(upgrade_shape(db).await, before, "{corrupt}");
        db.batch_execute(restore).await.unwrap();
    };
    reject(
        "ALTER TABLE workspace_runtime_verification_archive RENAME TO fixture_verification_archive",
        "ALTER TABLE fixture_verification_archive RENAME TO workspace_runtime_verification_archive",
    )
    .await;
    reject(
        "ALTER TABLE typed_tickets RENAME COLUMN meta_raw_json TO fixture_raw_json",
        "ALTER TABLE typed_tickets RENAME COLUMN fixture_raw_json TO meta_raw_json",
    )
    .await;
    reject(
        "ALTER TABLE legacy_runtime_removal_operations RENAME TO fixture_runtime_removal_operations",
        "ALTER TABLE fixture_runtime_removal_operations RENAME TO legacy_runtime_removal_operations",
    )
    .await;
    reject(
        "ALTER TABLE workdir_removal_operations ADD COLUMN operation_origin TEXT",
        "ALTER TABLE workdir_removal_operations DROP COLUMN operation_origin",
    )
    .await;
    assert_eq!(upgrade_shape(db).await, complete_shape(31));

    drop(open().await.unwrap());
    assert_eq!(upgrade_shape(db).await, complete_shape(VERSION));
    reject(
        "ALTER TABLE workspace_runtime_verification_archive RENAME TO fixture_verification_archive",
        "ALTER TABLE fixture_verification_archive RENAME TO workspace_runtime_verification_archive",
    )
    .await;
    reject(
        "ALTER TABLE typed_tickets RENAME COLUMN meta_raw_json TO fixture_raw_json",
        "ALTER TABLE typed_tickets RENAME COLUMN fixture_raw_json TO meta_raw_json",
    )
    .await;
    reject(
        "ALTER TABLE typed_tickets DROP CONSTRAINT typed_ticket_meta_raw_object",
        "ALTER TABLE typed_tickets ADD CONSTRAINT typed_ticket_meta_raw_object CHECK (json_typeof(meta_raw_json::json) = 'object')",
    )
    .await;
    reject(
        "ALTER TABLE legacy_runtime_removal_operations RENAME TO fixture_runtime_removal_operations",
        "ALTER TABLE fixture_runtime_removal_operations RENAME TO legacy_runtime_removal_operations",
    )
    .await;
    reject(
        "ALTER INDEX legacy_runtime_removal_one_active_runtime RENAME TO fixture_removal_index",
        "ALTER INDEX fixture_removal_index RENAME TO legacy_runtime_removal_one_active_runtime",
    )
    .await;
    reject(
        "ALTER TABLE legacy_repository_unregistration_receipts DISABLE TRIGGER legacy_repository_unregistration_receipt_immutable",
        "ALTER TABLE legacy_repository_unregistration_receipts ENABLE TRIGGER legacy_repository_unregistration_receipt_immutable",
    )
    .await;
    // An earlier v33 rehearsal schema inferred native origin from omission.
    // Refuse that shape rather than trusting rows written under that default.
    reject(
        "ALTER TABLE workdir_removal_operations ALTER COLUMN operation_origin SET DEFAULT 'postgres'",
        "ALTER TABLE workdir_removal_operations ALTER COLUMN operation_origin SET DEFAULT 'unknown'",
    )
    .await;
    reject(
        "ALTER TABLE workdir_removal_operations DISABLE TRIGGER workdir_removal_origin_guard",
        "ALTER TABLE workdir_removal_operations ENABLE TRIGGER workdir_removal_origin_guard",
    )
    .await;
    drop(open().await.unwrap());
    assert_eq!(upgrade_shape(db).await, complete_shape(VERSION));
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn worker_lifecycle_source_scope_from_v31_remains_narrow_after_restart() {
    const INSERT: &str = "INSERT INTO yoi_catalog.notification_sources
        (workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,facts_json)
        VALUES ('existing',$1,'lifecycle-test-id',$2,'','worker_lifecycle','{}')";
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    seed_supported_catalog(&observer.client, 31).await;
    seed_linked_mr(&observer.client).await;
    let absent: Option<&str> = None;
    let lifecycle = "worker_lifecycle";
    let rejected = observer
        .client
        .execute(INSERT, &[&absent, &lifecycle])
        .await
        .unwrap_err();
    assert_eq!(
        rejected.as_db_error().unwrap().constraint(),
        Some("notification_source_job_ticket")
    );

    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    drop(open().await.unwrap());
    assert_eq!(
        observer
            .client
            .execute(INSERT, &[&absent, &lifecycle])
            .await
            .unwrap(),
        1
    );
    drop(observer);
    fixture.restart().await;
    drop(open().await.unwrap());
    let observer = PgSession::connect(&config).await.unwrap();
    let duplicate = observer
        .client
        .execute(INSERT, &[&absent, &lifecycle])
        .await
        .unwrap_err();
    assert_eq!(
        duplicate.as_db_error().unwrap().constraint(),
        Some("notification_worker_lifecycle_identity")
    );
    for (ticket, role) in [(Some("ticket"), lifecycle), (None, "mr_comment")] {
        let rejected = observer
            .client
            .execute(INSERT, &[&ticket, &role])
            .await
            .unwrap_err();
        assert_eq!(
            rejected.as_db_error().unwrap().constraint(),
            Some("notification_source_job_ticket")
        );
    }
    let missing_job = observer
        .client
        .execute(INSERT, &[&absent, &"backend_job"])
        .await
        .unwrap_err();
    assert!(
        missing_job
            .as_db_error()
            .unwrap()
            .message()
            .contains("captured execution outcome")
    );
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn worker_lifecycle_storage_replays_uncheckpointed_facts_and_refuses_new_binding() {
    use crate::store::{
        TicketWorkerNotificationTarget, WorkerLifecycleEvent, WorkerLifecycleOutcome,
    };
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let open = |mode| PostgresCatalog::open(endpoint(&config, CATALOG_ID), mode);
    let catalog = open(OpenCatalog::InitializeEmpty).await.unwrap();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    db.batch_execute("SET search_path=yoi_catalog,pg_temp")
        .await
        .unwrap();
    seed_linked_mr(db).await;
    db.batch_execute("INSERT INTO worker_registry
             (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
             VALUES ('existing','r','child','Child','normal','1','1'),
                    ('existing','r','parent','Parent','normal','1','1');
         INSERT INTO legacy_worker_registry_observations VALUES ('existing','r','child','observed','{}','1');
         INSERT INTO worker_control_grants
            (workspace_id,grant_id,controller_runtime_id,controller_worker_id,subject_runtime_id,
             subject_worker_id,relation,origin,permissions_json,operation_id,created_at)
            VALUES ('existing','g','r','parent','r','child','spawned','worker_spawn','[\"observe\"]','op','1');
         INSERT INTO workspace_runtime_bindings
            (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
             binding_id,authentication_mode,created_at,updated_at)
            VALUES ('existing','r','Synthetic Runtime','http://127.0.0.1:11111','fixture','fixture',
                    'original','workspace_identity','1','1');").await.unwrap();
    let binding = crate::store::WorkspaceRuntimeBinding {
        workspace_id: "existing".into(),
        runtime_id: "r".into(),
        display_name: "Synthetic Runtime".into(),
        base_url: "http://127.0.0.1:11111".into(),
        public_key: "fixture".into(),
        public_key_fingerprint: "fixture".into(),
        binding_id: "original".into(),
        authentication_mode: crate::store::WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
        created_at: "1".into(),
        updated_at: "1".into(),
        revoked_at: None,
    };
    let first = catalog
        .offer_worker_lifecycle_scans("existing", "r", 1)
        .await
        .unwrap()
        .remove(0);
    assert!(first.run_cursor.is_none());
    let event = WorkerLifecycleEvent {
        event_id: "run:session:entry".into(),
        occurred_at: "2026-12-28T12:00:00Z".into(),
        outcome: WorkerLifecycleOutcome::Completed,
        session_entry_ref: Some("entry".into()),
        run_id: None,
    };
    let source = catalog
        .capture_lifecycle_event("existing", "g", &event)
        .await
        .unwrap();
    let target = TicketWorkerNotificationTarget {
        worker: source.parent.clone(),
        authentication_binding_id: binding.binding_id.clone(),
    };
    assert_eq!(
        catalog
            .prepare_lifecycle_delivery(&binding, &source, "fixed bytes", &target)
            .await
            .unwrap()
            .as_deref(),
        Some("fixed bytes")
    );

    // No checkpoint and no ack committed before shutdown. This test observes
    // only the PG half; it does not stand in for a Runtime acceptance test.
    drop(observer);
    drop(catalog);
    fixture.restart().await;
    let catalog = open(OpenCatalog::Existing).await.unwrap();
    let scan = catalog
        .offer_worker_lifecycle_scans("existing", "r", 1)
        .await
        .unwrap()
        .remove(0);
    assert!(scan.run_cursor.is_none());
    let again = catalog
        .capture_lifecycle_event("existing", "g", &event)
        .await
        .unwrap();
    assert_eq!(source.delivery_id, again.delivery_id);
    assert_eq!(
        catalog
            .pending_lifecycle_deliveries(&binding, 100)
            .await
            .unwrap()
            .len(),
        1
    );
    catalog
        .checkpoint_lifecycle_scan(&scan, Some("{}"), None)
        .await
        .unwrap();
    assert!(
        catalog
            .checkpoint_lifecycle_scan(&first, None, None)
            .await
            .is_err()
    );
    assert_eq!(
        catalog
            .prepare_lifecycle_delivery(&binding, &again, "different rendering", &target)
            .await
            .unwrap()
            .as_deref(),
        Some("fixed bytes")
    );

    let observer = PgSession::connect(&config).await.unwrap();
    observer.client.execute("UPDATE yoi_catalog.workspace_runtime_bindings SET binding_id='new-generation' WHERE runtime_id='r'", &[]).await.unwrap();
    let new_binding = crate::store::WorkspaceRuntimeBinding {
        binding_id: "new-generation".into(),
        ..binding.clone()
    };
    let changed_target = TicketWorkerNotificationTarget {
        worker: target.worker.clone(),
        authentication_binding_id: new_binding.binding_id.clone(),
    };
    assert!(
        catalog
            .prepare_lifecycle_delivery(&binding, &again, "fixed bytes", &target)
            .await
            .is_err()
    );
    assert!(
        matches!(catalog.prepare_lifecycle_delivery(&new_binding, &again, "fixed bytes", &changed_target).await,
        Err(Error::InvalidInput(message)) if message.contains("target changed after preparation"))
    );
    assert!(
        catalog
            .ack_lifecycle_delivery("existing", &source.delivery_id, &changed_target)
            .await
            .is_err()
    );
    assert_eq!(
        catalog
            .pending_lifecycle_deliveries(&new_binding, 100)
            .await
            .unwrap()
            .len(),
        1
    );
    fixture.stop();
}
