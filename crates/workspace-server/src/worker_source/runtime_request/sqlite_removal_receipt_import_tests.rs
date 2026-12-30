//! Rehearse offline removal receipt retention without adopting removal authority.

use super::*;

const SEED: &str = r#"
    INSERT INTO repository_unregistration_receipts
        (workspace_id, operation_key, repository_key, registration_id, registration_json,
         unregistered_by_account_id, unregistered_at)
    VALUES ('workspace','unregister-original','project','retired-registration',
            '{ "workspace_id" : "workspace", "repository_id" : "retired-registration",
               "repository_key" : "project", "kind" : "git", "provider" : "git",
               "source" : { "kind" : "local_path", "uri" : "/retained/対照" },
               "default_ref" : "main", "source_fingerprint" : "source-original",
               "observed_status" : "unverified", "observed_at" : null,
               "created_at" : "t0", "updated_at" : "t1" }',
            'former-owner','t2');

    -- Explicit re-registration can reuse the key, but not the retired identity.
    INSERT INTO repositories
        (workspace_id, repository_id, repository_key, kind, provider, uri, default_ref,
         created_at, updated_at, source_kind, source_uri, source_fingerprint, observed_status)
    VALUES ('workspace','replacement-registration','project','git','git','/retained/replacement',
            'main','t3','t3','local_path','/retained/replacement','source-replacement','unverified');

    INSERT INTO workspace_runtime_bindings
        (workspace_id, runtime_id, display_name, base_url, public_key, public_key_fingerprint,
         binding_id, authentication_mode, created_at, updated_at, revoked_at)
    VALUES ('workspace','still-bound','Pending removal','http://127.0.0.1:12345','public-pending',
            'fp-pending','pending-generation','workspace_identity','t0','t1',NULL),
           -- A later re-registration may keep the Runtime ID, but not its removed binding generation.
           ('workspace','gone-runtime','New generation','http://127.0.0.1:12347','public-new',
            'fp-new','generation-after-removal','workspace_identity','t6','t6',NULL);

    -- Only the pending operation still has its source binding.
    INSERT INTO runtime_removal_operations
        (operation_id, workspace_id, runtime_id, request_fingerprint, expected_binding_id,
         config_digest, state, failure_category, binding_removed, runtime_registration_removed,
         created_at, updated_at, completed_at)
    VALUES ('pending','workspace','still-bound','request-pending','pending-generation',
            'config-pending','pending',NULL,0,NULL,'t2','t2',NULL),
           ('cleanup','workspace','awaiting-cleanup','request-cleanup','removed-generation',
            'config-cleanup','cleanup_pending',NULL,1,NULL,'t2','t3',NULL),
           ('failed','workspace','failed-runtime','request-failed','failed-generation',
            'config-failed','failed','active_worker',0,NULL,'t1','t3','t3'),
           ('succeeded-preserved','also-rehearsal','kept-registration','request-kept','kept-generation',
            'config-kept','succeeded',NULL,1,0,'t2','t4','t4'),
           ('succeeded-removed','workspace','gone-runtime','request-gone','gone-generation',
            'config-gone','succeeded',NULL,1,1,'t3','t5','t5');
"#;

#[test]
fn removal_receipt_preflight_rejects_inconsistent_identities_and_progress() {
    const REPOSITORY_IDENTITY: &str =
        "SQLite Repository unregistration receipt has inconsistent registration identity";
    const RUNTIME_STATE: &str =
        "SQLite Runtime removal receipt has inconsistent state or binding identity";

    let (_dir, path) = archive(SEED);
    Snapshot::read(&path).expect("consistent removal receipts must pass preflight");
    for (fault, reason) in [
        (
            "UPDATE repository_unregistration_receipts
             SET registration_json=json_set(registration_json,'$.repository_id','unrelated-id')",
            REPOSITORY_IDENTITY,
        ),
        (
            "UPDATE repositories SET repository_id='retired-registration'",
            REPOSITORY_IDENTITY,
        ),
        (
            "UPDATE runtime_removal_operations SET expected_binding_id='stale-generation'
             WHERE operation_id='pending'",
            RUNTIME_STATE,
        ),
        (
            "UPDATE runtime_removal_operations SET runtime_id='embedded-worker-runtime'
             WHERE operation_id='cleanup'",
            RUNTIME_STATE,
        ),
        (
            "UPDATE workspace_runtime_bindings SET binding_id='gone-generation'
             WHERE (workspace_id,runtime_id)=('workspace','gone-runtime')",
            RUNTIME_STATE,
        ),
        (
            "UPDATE runtime_removal_operations SET binding_removed=0 WHERE operation_id='cleanup'",
            RUNTIME_STATE,
        ),
        (
            "UPDATE runtime_removal_operations SET runtime_registration_removed=0
             WHERE operation_id='cleanup'",
            RUNTIME_STATE,
        ),
    ] {
        let (_dir, path) = archive(&format!("{SEED}\n{fault};"));
        let before = std::fs::read(&path).unwrap();
        let error = Snapshot::read(&path).err().expect("must fail preflight");
        assert!(
            matches!(&error, Error::Config(message) if message == reason),
            "{fault}: {error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

async fn assert_drift_detected(path: &Path, config: &Config, table: &str) {
    let error = PostgresCatalog::verify_sqlite_archive(path, endpoint(config))
        .await
        .expect_err("verification must detect missing removal receipts");
    let expected = format!("PostgreSQL comparison mismatch in {table}");
    assert!(
        matches!(&error, Error::Config(reason) if reason == &expected),
        "{error}"
    );
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn combined_offline_import_preserves_seven_tables_and_refuses_removal_authority() {
    // Import the seven tables together. The fixture already has a canonical Ticket.
    let (_dir, path) = archive(&format!(
        "{SEED}\nINSERT INTO typed_ticket_raw_frontmatter VALUES
         ('workspace','ticket','title','not the effective title'),
         ('workspace','ticket','custom','保持する値');
         INSERT INTO worker_orphan_diagnostics VALUES
            ('orphan','workspace','gone-runtime','gone-worker','orphan','詳細','t0');
         INSERT INTO worker_registry_projection_diagnostics VALUES
            (83,'workspace','gone-runtime','gone-worker','reason','t0');
         INSERT INTO workspace_runtime_binding_verification_archive VALUES
            ('workspace','gone-runtime','old-binding','verified',NULL,'fp','trust','t0');
         INSERT INTO workspace_runtime_verification_archive VALUES
            ('workspace','gone-runtime','old-binding','key','fp','trust','runtime-fp','challenge','verified','saved',NULL,'t0');"
    ));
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

    let kept = observer
        .query_one(
            "SELECT title, meta_raw_json FROM yoi_catalog.typed_tickets
             WHERE (workspace_id, ticket_id)=('workspace','ticket')",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(kept.get::<_, &str>(0), "Original");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(kept.get(1)).unwrap(),
        serde_json::json!({"title": "not the effective title", "custom": "保持する値"})
    );

    // Verification re-reads all tables. Independently assert the diagnostic
    // rows and the allocator reached the destination rather than only agreeing
    // with the importer on an omitted table.
    let diagnostic_counts: Vec<i64> = observer
        .query_one(
            "SELECT ARRAY[
            (SELECT count(*) FROM yoi_catalog.worker_orphan_diagnostics),
            (SELECT count(*) FROM yoi_catalog.worker_registry_projection_diagnostics),
            (SELECT count(*) FROM yoi_catalog.workspace_runtime_binding_verification_archive),
            (SELECT count(*) FROM yoi_catalog.workspace_runtime_verification_archive),
            (SELECT sqlite_high_watermark FROM yoi_catalog.legacy_projection_diagnostic_allocator)
        ]",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(diagnostic_counts, [1, 1, 1, 1, 83]);

    // Derive the projection from the source schemas, not the importer's mapping.
    // The comparison treats registration JSON as text and distinguishes NULL, 0 and 1.
    let source =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    for (table, order, count) in [
        (
            "repository_unregistration_receipts",
            "workspace_id, operation_key",
            1,
        ),
        ("runtime_removal_operations", "operation_id", 5),
    ] {
        let (columns, expected) = {
            let mut schema = source
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap();
            let columns: Vec<(String, String)> = schema
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?.to_ascii_lowercase(),
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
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
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(|json| serde_json::from_str(&json.unwrap()).unwrap())
                .collect();
            (columns, expected)
        };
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
            .map(|row| (row.get(0), row.get(1)))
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
            .map(|row| serde_json::from_str(row.get::<_, &str>(0)).unwrap())
            .collect();
        assert_eq!(actual, expected, "{target} exact rows");
    }
    drop(source);
    let active = observer
        .query_one("SELECT repository_id FROM yoi_catalog.repositories WHERE workspace_id='workspace' AND repository_key='project'", &[])
        .await
        .unwrap();
    assert_eq!(active.get::<_, &str>(0), "replacement-registration");

    let catalog = PostgresCatalog::open_for_serve(endpoint(&config), OpenCatalog::Existing, None)
        .await
        .unwrap();
    catalog.validate_retained_removal_receipts().await.unwrap();
    assert!(
        catalog
            .list_startup_bindings("workspace")
            .await
            .unwrap()
            .iter()
            .all(|binding| binding.runtime_id != "still-bound")
    );
    // Test the exact admission predicate, not a blanket startup refusal.
    observer
        .execute(
            "UPDATE yoi_catalog.repositories SET repository_id='retired-registration'
         WHERE workspace_id='workspace' AND repository_key='project'",
            &[],
        )
        .await
        .unwrap();
    assert!(matches!(catalog.validate_retained_removal_receipts().await,
        Err(Error::RegistryInconsistency(reason)) if reason.contains("unregistered Repository identity")));
    observer
        .execute(
            "UPDATE yoi_catalog.repositories SET repository_id='replacement-registration'
         WHERE workspace_id='workspace' AND repository_key='project'",
            &[],
        )
        .await
        .unwrap();
    observer
        .execute(
            "UPDATE yoi_catalog.workspace_runtime_bindings SET binding_id='contradictory'
         WHERE workspace_id='workspace' AND runtime_id='still-bound'",
            &[],
        )
        .await
        .unwrap();
    assert!(matches!(catalog.validate_retained_removal_receipts().await,
        Err(Error::Config(reason)) if reason.contains("Runtime removal contradicts its binding identity")));
    observer
        .execute(
            "UPDATE yoi_catalog.workspace_runtime_bindings SET binding_id='pending-generation'
         WHERE workspace_id='workspace' AND runtime_id='still-bound'",
            &[],
        )
        .await
        .unwrap();
    catalog.validate_retained_removal_receipts().await.unwrap();
    for generation in ["gone-generation", "generation-after-removal"] {
        observer
            .execute(
                "UPDATE yoi_catalog.workspace_runtime_bindings SET binding_id=$1
            WHERE (workspace_id,runtime_id)=('workspace','gone-runtime')",
                &[&generation],
            )
            .await
            .unwrap();
        let result = catalog.validate_retained_removal_receipts().await;
        if generation == "gone-generation" {
            assert!(matches!(result, Err(Error::Config(reason))
                if reason.contains("Runtime removal contradicts its binding identity")));
        } else {
            result.unwrap();
        }
    }
    drop(catalog);

    observer.batch_execute("CREATE TEMP TABLE saved_receipt AS TABLE yoi_catalog.legacy_repository_unregistration_receipts; DELETE FROM yoi_catalog.legacy_repository_unregistration_receipts;").await.unwrap();
    assert_drift_detected(&path, &config, "legacy_repository_unregistration_receipts").await;
    observer.batch_execute("INSERT INTO yoi_catalog.legacy_repository_unregistration_receipts SELECT * FROM saved_receipt;
        DELETE FROM yoi_catalog.legacy_runtime_removal_operations;").await.unwrap();
    assert_drift_detected(&path, &config, "legacy_runtime_removal_operations").await;

    assert_eq!(std::fs::read(&path).unwrap(), before);
    drop(observer);
    driver.await.unwrap().unwrap();
    fixture.stop();
}
