//! Storage-level rollback and source-corruption controls for the enrollment slice.

use server_api::{RuntimeEnrollmentDecision, RuntimeEnrollmentIntent, RuntimePublicIdentityBundle};
use worker_runtime::auth::RuntimeIdentityMaterial;

use super::*;

fn enrollment_archive(fault: &str) -> (tempfile::TempDir, PathBuf) {
    archive_with(|db| {
        db.execute_batch(
            "INSERT INTO workspace_signing_identities VALUES
             ('workspace','WK-old','ed25519','public','fingerprint','secret/old','active','t0','t0','t0');
             INSERT INTO runtime_enrollment_clock VALUES ('also-rehearsal', 2000000000);",
        )
        .unwrap();
        let store = SqliteWorkspaceStore::open(db.path().unwrap()).unwrap();
        let owner: String = db
            .query_row(
                "SELECT owner_account_id FROM workspaces WHERE workspace_id='workspace'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        for runtime in ["pending-runtime", "approved-runtime", "rejected-runtime"] {
            let identity = RuntimeIdentityMaterial::generate(runtime).unwrap();
            let intent = RuntimeEnrollmentIntent {
                requested_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                workspace_id: "workspace".into(),
                workspace_key_id: "WK-old".into(),
                public_bundle: RuntimePublicIdentityBundle {
                    identity_id: identity.identity_id,
                    public_key: identity.public_key,
                },
                endpoint: "https://runtime.test".into(),
                display_name: None,
            };
            let saved = store.submit_runtime_enrollment(intent.clone()).unwrap();
            if runtime == "approved-runtime" {
                let binding = crate::store::WorkspaceRuntimeBinding {
                    workspace_id: intent.workspace_id.clone(),
                    runtime_id: runtime.into(),
                    display_name: runtime.into(),
                    base_url: intent.endpoint.clone(),
                    public_key: intent.public_bundle.public_key.clone(),
                    public_key_fingerprint: String::new(),
                    binding_id: "original-binding".into(),
                    authentication_mode:
                        crate::store::WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
                    created_at: "t0".into(),
                    updated_at: "t0".into(),
                    revoked_at: None,
                };
                let approved = store
                    .decide_runtime_enrollment(
                        "workspace",
                        &saved.enrollment_id,
                        RuntimeEnrollmentDecision::Approve,
                        &owner,
                        Some(binding),
                    )
                    .unwrap();
                assert!(approved.binding_current);
                assert!(
                    store
                        .revoke_workspace_runtime_binding("workspace", runtime, "t2")
                        .unwrap()
                );
                store
                    .delete_workspace_runtime_binding("workspace", runtime)
                    .unwrap();
                assert!(
                    !store
                        .get_runtime_enrollment("workspace", &saved.enrollment_id)
                        .unwrap()
                        .unwrap()
                        .binding_current
                );
            } else if runtime == "rejected-runtime" {
                store
                    .decide_runtime_enrollment(
                        "workspace",
                        &saved.enrollment_id,
                        RuntimeEnrollmentDecision::Reject,
                        &owner,
                        None,
                    )
                    .unwrap();
            }
        }
        drop(store);
        // Preserve the exact trigger definition: the preflight gate would
        // otherwise reject the changed source schema before checking the rows.
        if !fault.is_empty() {
            let trigger: String = db.query_row(
                "SELECT sql FROM sqlite_schema WHERE type='trigger' AND name='runtime_enrollments_immutable'",
                [],
                |row| row.get(0),
            ).unwrap();
            db.execute_batch("DROP TRIGGER runtime_enrollments_immutable")
                .unwrap();
            db.execute_batch(fault).unwrap();
            db.execute_batch(&trigger).unwrap();
        }
    })
}

#[test]
fn inconsistent_enrollment_archive_is_refused_before_publication() {
    for (fault, expected) in [
        (
            "DELETE FROM runtime_enrollment_clock WHERE workspace_id='workspace'",
            "missing its Workspace clock",
        ),
        (
            "UPDATE runtime_enrollment_clock SET observed_at_unix=(SELECT max(expires_at_unix) FROM runtime_enrollments) WHERE workspace_id='workspace'",
            "state, clock or binding mismatch",
        ),
        (
            "UPDATE runtime_enrollments SET intent_json='{}' WHERE state='pending'",
            "invalid SQLite Runtime enrollment intent",
        ),
        (
            "UPDATE runtime_enrollments SET enrollment_id='wrong' WHERE state='pending'",
            "identity mismatch",
        ),
        (
            "UPDATE runtime_enrollments SET expires_at_unix=expires_at_unix+1 WHERE state='pending'",
            "deadline mismatch",
        ),
    ] {
        let (_dir, archive) = enrollment_archive(fault);
        let error = Snapshot::read(&archive).err().expect(fault);
        assert!(error.to_string().contains(expected), "{fault}: {error}");
    }
}

#[test]
fn terminal_enrollment_requires_saved_clock_window_even_without_pending_rows() {
    use crate::store::runtime_enrollment_store::RECEIPT_RETENTION;
    let lifetime = server_api::RUNTIME_ENROLLMENT_LIFETIME_SECONDS;
    for (expires_minus_clock, valid) in [
        (lifetime + 31, false),
        (lifetime + 30, true),
        (1 - RECEIPT_RETENTION, true),
        (-RECEIPT_RETENTION, false),
    ] {
        let (_dir, archive) = enrollment_archive(&format!(
            "DELETE FROM runtime_enrollments WHERE state <> 'rejected';
             UPDATE runtime_enrollment_clock SET observed_at_unix =
                 (SELECT expires_at_unix FROM runtime_enrollments) - ({expires_minus_clock})
             WHERE workspace_id='workspace';"
        ));
        match (valid, Snapshot::read(&archive)) {
            (true, Ok(_)) => {}
            (false, Err(err)) => assert!(
                err.to_string().contains("outside its saved clock window"),
                "{expires_minus_clock}: {err}"
            ),
            (true, Err(err)) => panic!("{expires_minus_clock}: {err}"),
            (false, Ok(_)) => panic!(
                "accepted terminal receipt outside a possible saved clock: {expires_minus_clock}"
            ),
        }
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn enrollment_clock_mismatch_rolls_back_whole_import_and_preserves_receipts() {
    let (_dir, archive) = enrollment_archive("");
    let snapshot = Snapshot::read(&archive).unwrap();
    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let (observer, driver) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);
    let error = snapshot
        .import(endpoint(&config), async |tx| {
            tx.batch_execute("UPDATE yoi_catalog.runtime_enrollment_clock SET observed_at_unix=observed_at_unix-1")
                .await.map_err(unavailable)?;
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("PostgreSQL comparison mismatch in runtime_enrollment_clock"),
        "{error}"
    );
    assert!(
        observer
            .query_one("SELECT to_regnamespace('yoi_catalog') IS NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );

    // This retry follows a known failed transaction and independently observed rollback.
    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    let approved = observer.query_one(
        "SELECT binding_id, NOT EXISTS (SELECT 1 FROM yoi_catalog.workspace_runtime_bindings b WHERE b.workspace_id=e.workspace_id AND b.binding_id=e.binding_id) FROM yoi_catalog.runtime_enrollments e WHERE state='approved'", &[],
    ).await.unwrap();
    assert!(!approved.get::<_, String>(0).is_empty());
    assert!(approved.get::<_, bool>(1));
    let allocator = observer
        .query_one(
            "SELECT last_value,is_called FROM yoi_catalog.typed_ticket_service_outbox_sequence_seq",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (allocator.get::<_, i64>(0), allocator.get::<_, bool>(1)),
        (11, false)
    );
    assert_eq!(observer.query_one(
        "SELECT observed_at_unix FROM yoi_catalog.runtime_enrollment_clock WHERE workspace_id='also-rehearsal'", &[],
    ).await.unwrap().get::<_, i64>(0), 2_000_000_000);
    drop(observer);
    driver.abort();
    pg.stop();
}
