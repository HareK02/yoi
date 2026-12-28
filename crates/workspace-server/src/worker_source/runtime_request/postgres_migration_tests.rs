//! Exercise the product catalog open path against isolated PostgreSQL 17.
//! Versioned SQL only seeds prior catalogs; startup owns the upgrade.

use tokio_postgres::{Client, error::SqlState};

use super::{
    CATALOG_ID, Error, OpenCatalog, PgFixture, PgSession, PostgresCatalog, VERSION, endpoint,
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

pub(super) async fn seed_supported_catalog(db: &Client, version: i32) {
    assert!(matches!(version, 26 | 27 | 28));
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
    if version >= 27 {
        db.batch_execute(include_str!("postgres_legacy_subject_deletions.sql"))
            .await
            .unwrap();
    }
    if version == 28 {
        db.batch_execute(include_str!("postgres_passkey_ceremonies.sql"))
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
    for source in [None, Some(26), Some(27)] {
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
            (VERSION, [true; 5]),
            "source: {source:?}"
        );
        assert_subject_deletion_shape(db, true).await;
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
async fn adopted_v26_job_stays_native_and_can_take_its_original_claim() {
    use crate::backend_job::{BackendJobAttemptState, BackendJobRequest};

    const AT: &str = "2026-01-02T03:04:05+00:00";
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let db = PgSession::connect(&config).await.unwrap();
    seed_supported_catalog(&db.client, 26).await;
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

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn v26_catalog_upgrade_rolls_back_when_passkey_ddl_fails() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_supported_catalog(db, 26).await;
    seed_linked_mr(db).await;
    let retained = retained_mr(db).await;
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    let passkey_installed = async || {
        db.query_one(
            "SELECT ARRAY[
                to_regclass('yoi_catalog.auth_challenges') IS NOT NULL,
                to_regclass('yoi_catalog.passkey_addition_codes') IS NOT NULL,
                to_regclass('yoi_catalog.passkey_addition_receipts') IS NOT NULL
            ]",
            &[],
        )
        .await
        .unwrap()
        .get::<_, Vec<bool>>(0)
    };
    // A standalone type passes the relation precheck but collides with the
    // row type of the last Passkey table after the v27 DDL has run.
    db.batch_execute("CREATE TYPE yoi_catalog.passkey_addition_receipts AS ENUM ('fixture')")
        .await
        .unwrap();
    assert!(matches!(open().await, Err(Error::DbExecutorUnavailable)));
    assert_eq!(version_and_asset_archive(db).await, (26, [true; 4]));
    assert_subject_deletion_shape(db, false).await;
    assert_eq!(passkey_installed().await, [false; 3]);
    assert_eq!(retained_mr(db).await, retained);
    db.batch_execute("DROP TYPE yoi_catalog.passkey_addition_receipts")
        .await
        .unwrap();
    drop(open().await.unwrap());
    drop(open().await.unwrap());
    assert_eq!(version_and_asset_archive(db).await, (VERSION, [true; 4]));
    assert_subject_deletion_shape(db, true).await;
    assert_eq!(passkey_installed().await, [true; 3]);
    assert_eq!(retained_mr(db).await, retained);
    db.batch_execute(
        "ALTER TABLE passkey_addition_receipts DROP CONSTRAINT passkey_receipt_credential_owner",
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
    seed_supported_catalog(db, 26).await;
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    db.batch_execute("CREATE TABLE yoi_catalog.legacy_subject_deletion_allocations (fixture text)")
        .await
        .unwrap();
    assert!(matches!(open().await, Err(Error::Config(_))));
    assert_eq!(version_and_asset_archive(db).await, (26, [true; 4]));
    db.batch_execute("DROP TABLE yoi_catalog.legacy_subject_deletion_allocations")
        .await
        .unwrap();
    assert_subject_deletion_shape(db, false).await;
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
async fn v26_upgrade_preserves_native_audit_provenance_defaults() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_supported_catalog(db, 26).await;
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
    assert_eq!(version, 26);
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
async fn worker_lifecycle_source_scope_from_v28_remains_narrow_after_restart() {
    const INSERT: &str = "INSERT INTO yoi_catalog.notification_sources
        (workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,facts_json)
        VALUES ('existing',$1,'lifecycle-test-id',$2,'','worker_lifecycle','{}')";
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    seed_supported_catalog(&observer.client, 28).await;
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
