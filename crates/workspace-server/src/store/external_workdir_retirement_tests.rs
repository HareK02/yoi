// Included in store::tests. Real SQLite component coverage owns admission CAS,
// release/retirement transactions and retained-schema durability, not Runtime IO.
mod external_workdir_retirement_contract {
    use super::*;
    use crate::grant_cleanup_operation::{
        CleanupRequest, CleanupRuntimeTarget, LoadedCleanupOperation,
    };

    fn legacy(
        fixture: &CleanupStoreFixture,
    ) -> crate::grant_cleanup_operation::LoadedLegacyCleanup {
        fixture.store.with_conn(|conn| {
            conn.execute("UPDATE external_workdir_grants SET cleanup_state='completed',cleanup_error='[ \"attachment_release_failed\" ]',cleanup_updated_at='legacy-time' WHERE grant_id='grant-a'", [])?;
            Ok(())
        }).unwrap();
        fixture
            .store
            .external_workdir_legacy_completed("cleanup-ws", "grant-a")
            .unwrap()
            .unwrap()
    }

    fn response(
        store: &SqliteWorkspaceStore,
        grant_id: &str,
    ) -> server_api::ExternalWorkdirGrantResponse {
        let grant = store
            .get_external_workdir_grant("cleanup-ws", grant_id)
            .unwrap()
            .unwrap();
        server_api::ExternalWorkdirGrantResponse {
            grant_id: grant.grant_id,
            workspace_id: grant.workspace_id,
            working_directory_id: grant.workdir_id,
            provider_instance_id: grant.provider_instance_id,
            display_name: grant.display_name,
            permissions: server_api::ExternalWorkdirPermissions::WRITE,
            expires_at: grant.expires_at,
            generation: grant.generation,
            status: grant.status,
            cleanup_state: "completed".into(),
            cleanup_failures: Vec::new(),
            connection_observations: Vec::new(),
        }
    }

    fn settled(fixture: &CleanupStoreFixture) -> LoadedCleanupOperation {
        let expected = legacy(fixture);
        let owner = fixture
            .store
            .begin_external_workdir_legacy_observation(&expected, &fixture.request, "4")
            .unwrap();
        let released = fixture
            .store
            .confirm_external_workdir_cleanup_release(&owner, "5")
            .unwrap();
        fixture
            .store
            .settle_external_workdir_cleanup_resources(&released, &[], "6")
            .unwrap()
    }

    #[test]
    fn legacy_observation_rejects_changed_document_owner_latest_link_and_generation() {
        for mutation in [
            // Semantically identical JSON still changes the exact stored preimage.
            "UPDATE external_workdir_grants SET cleanup_error='[\"attachment_release_failed\"]' WHERE grant_id='grant-a'",
            "UPDATE external_workdir_grants SET resource_owner=resource_owner || ' ' WHERE grant_id='grant-a'",
            "UPDATE worker_workdir_links SET alias='changed' WHERE workdir_id='external-a'",
            "UPDATE external_workdir_grants SET generation=2 WHERE grant_id='grant-a'",
        ] {
            let fixture = CleanupStoreFixture::new();
            fixture.detach();
            let expected = legacy(&fixture);
            assert!(expected.resource_snapshot_known());
            assert_eq!(
                expected.resource_target().unwrap().connection_id,
                fixture.link.connection_id
            );
            fixture
                .store
                .with_conn(|conn| {
                    conn.execute_batch(mutation)?;
                    Ok(())
                })
                .unwrap();
            let before = fixture.snapshot();
            assert!(
                matches!(
                    fixture.store.begin_external_workdir_legacy_observation(
                        &expected,
                        &fixture.request,
                        "7"
                    ),
                    Err(Error::WorkdirAttachmentConflict(_))
                ),
                "{mutation}"
            );
            assert_eq!(fixture.snapshot(), before);
            assert!(
                fixture
                    .store
                    .external_workdir_cleanup_operation("cleanup-ws", "grant-a")
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn legacy_observation_rejects_request_identity_or_owner_substitution() {
        let fixture = CleanupStoreFixture::new();
        let expected = legacy(&fixture);
        for field in [
            "workspace",
            "grant",
            "provider",
            "generation",
            "workdir",
            "connection",
            "worker",
            "alias",
            "missing_target",
        ] {
            let mut request = fixture.request.clone();
            match field {
                "workspace" => request.workspace_id = "other-workspace".into(),
                "grant" => request.grant_id = "grant-b".into(),
                "provider" => request.provider_instance_id = "other-provider".into(),
                "generation" => request.grant_generation += 1,
                "workdir" => request.working_directory_id = "external-b".into(),
                "connection" => {
                    request.target.as_mut().unwrap().connection_id = "replacement".into()
                }
                "worker" => {
                    request.target.as_mut().unwrap().worker.runtime_id = "other-runtime".into()
                }
                "alias" => request.target.as_mut().unwrap().alias = "replacement".into(),
                "missing_target" => request.target = None,
                _ => unreachable!(),
            }
            let before = fixture.snapshot();
            assert!(
                matches!(
                    fixture
                        .store
                        .begin_external_workdir_legacy_observation(&expected, &request, "4"),
                    Err(Error::WorkdirAttachmentConflict(_))
                ),
                "{field}"
            );
            assert_eq!(fixture.snapshot(), before);
        }
    }

    #[test]
    fn observation_only_requires_actual_release_and_absence_and_never_authorizes_dispatch() {
        let fixture = CleanupStoreFixture::new();
        let expected = legacy(&fixture);
        let old_raw = fixture.snapshot().1.unwrap();
        let owner = fixture
            .store
            .begin_external_workdir_legacy_observation(&expected, &fixture.request, "4")
            .unwrap();
        assert!(owner.operation().observation_only);
        assert!(!owner.operation().release_confirmed);
        assert!(!owner.operation().runtime_dispatched);
        assert!(!owner.operation().resources_absent);
        assert!(!owner.operation().settled);
        assert_eq!(fixture.snapshot().0, "pending");
        let document: serde_json::Value =
            serde_json::from_str(&fixture.snapshot().1.unwrap()).unwrap();
        assert_eq!(document["legacy_evidence"].as_str(), Some(old_raw.as_str()));
        assert_eq!(
            owner.operation().failures(),
            vec![protocol::background_failure::StoredFailure::from_storage(
                "attachment_release_failed".into()
            )]
        );
        assert_eq!(
            fixture
                .store
                .external_workdir_cleanup_operation("cleanup-ws", "grant-a")
                .unwrap()
                .unwrap(),
            owner
        );
        assert!(
            fixture
                .store
                .settle_external_workdir_cleanup_resources(&owner, &[], "5")
                .is_err()
        );
        assert!(
            fixture
                .store
                .retire_external_workdir_registration(
                    &owner,
                    &response(&fixture.store, "grant-a"),
                    "5"
                )
                .is_err()
        );

        fixture.store.with_conn(|conn| {
            conn.execute_batch("CREATE TEMP TRIGGER ignore_legacy_unlink BEFORE UPDATE OF unlinked_at ON worker_workdir_links BEGIN SELECT RAISE(IGNORE); END;")?;
            Ok(())
        }).unwrap();
        let before = fixture.snapshot();
        assert!(
            fixture
                .store
                .confirm_external_workdir_cleanup_release(&owner, "5")
                .is_err()
        );
        assert_eq!(fixture.snapshot(), before);
        fixture
            .store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER ignore_legacy_unlink;")?;
                Ok(())
            })
            .unwrap();
        fixture.detach();
        // Even an absent Backend link cannot substitute for confirmed release.
        assert!(
            fixture
                .store
                .settle_external_workdir_cleanup_resources(&owner, &[], "5")
                .is_err()
        );
        assert_eq!(fixture.snapshot(), before);
        let released = fixture
            .store
            .confirm_external_workdir_cleanup_release(&owner, "5")
            .unwrap();
        let before = fixture.snapshot();
        assert!(
            fixture
                .store
                .mark_external_workdir_cleanup_runtime_dispatched(&released, "6")
                .is_err()
        );
        assert!(
            fixture
                .store
                .refresh_external_workdir_cleanup_runtime_request(
                    &released,
                    "fresh-generation",
                    &[],
                    "6"
                )
                .is_err()
        );
        assert!(
            fixture
                .store
                .settle_external_workdir_cleanup_operation(&released, None, "6")
                .is_err()
        );
        assert!(
            fixture
                .store
                .retire_external_workdir_registration(
                    &released,
                    &response(&fixture.store, "grant-a"),
                    "6"
                )
                .is_err()
        );
        let still_present = worker_runtime::catalog::LogicalWorkdirAttachment {
            alias: workdir::WorkdirAttachmentAlias::new("external").unwrap(),
            working_directory_id: "external-a".into(),
            capabilities: workdir::WorkdirSessionCapabilities::READ_WRITE,
        };
        assert!(
            fixture
                .store
                .settle_external_workdir_cleanup_resources(&released, &[still_present], "6")
                .is_err()
        );
        assert_eq!(fixture.snapshot(), before);
        let completed = fixture
            .store
            .settle_external_workdir_cleanup_resources(&released, &[], "7")
            .unwrap();
        assert!(completed.operation().release_confirmed);
        assert!(completed.operation().resources_absent);
        assert!(completed.operation().settled);
        assert!(!completed.operation().runtime_dispatched);
        assert!(completed.operation().runtime_status.is_none());
        assert_eq!(fixture.snapshot().0, "completed");
        assert_eq!(
            fixture
                .store
                .external_workdir_cleanup_operation("cleanup-ws", "grant-a")
                .unwrap()
                .unwrap(),
            completed
        );
    }

    fn registrations(store: &SqliteWorkspaceStore) -> (i64, i64, i64, i64, i64) {
        store.with_conn(|conn| {
            Ok(conn.query_row("SELECT
                (SELECT count(*) FROM external_workdir_grants WHERE grant_id='grant-a'),
                (SELECT count(*) FROM workdir_registry WHERE workdir_id='external-a'),
                (SELECT count(*) FROM worker_workdir_links WHERE workdir_id='external-a'),
                (SELECT count(*) FROM external_workdir_connection_observations WHERE grant_id='grant-a'),
                (SELECT count(*) FROM external_workdir_cleanup_receipts WHERE grant_id='grant-a')",
                [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?)
        }).unwrap()
    }

    #[test]
    fn retirement_receipt_and_registration_cascades_commit_or_roll_back_together() {
        let fixture = CleanupStoreFixture::new();
        let grant = fixture
            .store
            .get_external_workdir_grant("cleanup-ws", "grant-a")
            .unwrap()
            .unwrap();
        assert!(
            fixture
                .store
                .record_external_workdir_connection_observation(
                    &grant,
                    1,
                    server_api::ExternalWorkdirConnectionClosedReason::PeerClosed,
                    None,
                    "3"
                )
                .unwrap()
        );
        let completed = settled(&fixture);
        let response = response(&fixture.store, "grant-a");
        let before = fixture.snapshot();
        assert_eq!(registrations(&fixture.store), (1, 1, 1, 1, 0));
        for trigger in [
            "CREATE TEMP TRIGGER fail_retirement BEFORE INSERT ON external_workdir_cleanup_receipts BEGIN SELECT RAISE(ABORT,'receipt failure'); END;",
            "CREATE TEMP TRIGGER fail_retirement BEFORE DELETE ON external_workdir_connection_observations BEGIN SELECT RAISE(ABORT,'cascade failure'); END;",
        ] {
            fixture
                .store
                .with_conn(|conn| {
                    conn.execute_batch(trigger)?;
                    Ok(())
                })
                .unwrap();
            assert!(
                fixture
                    .store
                    .retire_external_workdir_registration(&completed, &response, "8")
                    .is_err()
            );
            assert_eq!(registrations(&fixture.store), (1, 1, 1, 1, 0));
            assert_eq!(fixture.snapshot(), before);
            assert!(
                fixture
                    .store
                    .completed_external_workdir_receipt("cleanup-ws", "grant-a")
                    .unwrap()
                    .is_none()
            );
            fixture
                .store
                .with_conn(|conn| {
                    conn.execute_batch("DROP TRIGGER fail_retirement;")?;
                    Ok(())
                })
                .unwrap();
        }
        let mut wrong_response = response.clone();
        wrong_response.generation += 1;
        assert!(
            fixture
                .store
                .retire_external_workdir_registration(&completed, &wrong_response, "8")
                .is_err()
        );
        assert_eq!(registrations(&fixture.store), (1, 1, 1, 1, 0));
        fixture.store.with_conn(|conn| {
            conn.execute("INSERT INTO worker_workdir_attachment_reservations VALUES('cleanup-ws','external-a','competing-reservation','8')", [])?;
            Ok(())
        }).unwrap();
        assert!(
            !fixture
                .store
                .retire_external_workdir_registration(&completed, &response, "8")
                .unwrap()
        );
        assert_eq!(registrations(&fixture.store), (1, 1, 1, 1, 0));
        assert_eq!(fixture.snapshot(), before);
        fixture.store.with_conn(|conn| {
            conn.execute("DELETE FROM worker_workdir_attachment_reservations WHERE reservation_id='competing-reservation'", [])?;
            Ok(())
        }).unwrap();
        assert!(
            fixture
                .store
                .retire_external_workdir_registration(&completed, &response, "8")
                .unwrap()
        );
        assert_eq!(registrations(&fixture.store), (0, 0, 0, 0, 1));
        assert_eq!(
            fixture
                .store
                .completed_external_workdir_receipt("cleanup-ws", "grant-a")
                .unwrap(),
            Some(("cleanup-owner".into(), response))
        );
        assert_eq!(
            fixture
                .store
                .external_workdir_cleanup_operation("cleanup-ws", "grant-a")
                .unwrap()
                .unwrap(),
            completed
        );
        assert!(
            fixture
                .store
                .get_external_workdir_grant("cleanup-ws", "grant-b")
                .unwrap()
                .is_some()
        );
        fixture.store.with_conn(|conn| {
            let (raw, history): (String, String) = conn.query_row("SELECT cleanup_document,connection_history_json FROM external_workdir_cleanup_receipts WHERE grant_id='grant-a'", [], |r| Ok((r.get(0)?,r.get(1)?)))?;
            assert_eq!(Some(raw), before.1);
            let history: serde_json::Value = serde_json::from_str(&history).unwrap();
            assert_eq!(history.as_array().unwrap().len(), 1);
            assert_eq!(history[0]["closed_reason"], "peer_closed");
            assert_eq!(history[0]["connection_generation"], 1);
            assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
            Ok(())
        }).unwrap();
    }

    // A narrow row view preserves the authority/cleanup bytes whose rewrite a
    // schema-only migration must not accidentally treat as cleanup evidence.
    type GrantEvidence = (
        String,
        String,
        u64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    );

    fn grant_evidence(conn: &Connection) -> Vec<GrantEvidence> {
        conn.prepare("SELECT grant_id,status,generation,cleanup_state,cleanup_error,cleanup_updated_at,resource_owner,updated_at FROM external_workdir_grants ORDER BY grant_id").unwrap()
            .query_map([], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?))).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap()
    }

    fn retained_fixture(version: i64) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retained-external-cleanup.db");
        prepare_retained_schema(&path, version);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
            VALUES('cleanup-owner','user','cleanup-owner','Owner','1','1');
            INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
            VALUES('cleanup-ws','cleanup-owner','Cleanup','active','1','1');
            INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
            VALUES('cleanup-ws','runtime-a','00000000-0000-7000-8000-000000000001','Worker','normal','1','1');").unwrap();
        for (grant, workdir, state, raw, owner) in [
            (
                "known",
                "external-known",
                "completed",
                Some("[ \"attachment_release_failed\" ]"),
                Some(
                    r#"{"state":"attached","target":{"worker":{"runtime_id":"runtime-a","worker_id":"00000000-0000-7000-8000-000000000001"},"connection_id":"historical-connection","alias":"external"}}"#,
                ),
            ),
            (
                "never",
                "external-never",
                "completed",
                None,
                Some(external_workdir_owner::NEVER_ATTACHED),
            ),
            (
                "pending",
                "external-pending",
                "pending",
                Some("attachment_release_failed"),
                None,
            ),
            (
                "unsupported",
                "external-unsupported",
                "completed",
                Some(r#"{"format":"future_cleanup_v99"}"#),
                None,
            ),
            (
                "unknown-owner",
                "external-unknown",
                "completed",
                Some("[\"attachment_release_failed\"]"),
                None,
            ),
        ] {
            tx.execute("INSERT INTO external_workdir_grants(grant_id,workspace_id,workdir_id,provider_instance_id,display_name,permissions,created_by,created_at,generation,status,updated_at,cleanup_state,cleanup_error,cleanup_updated_at,resource_owner)
                VALUES(?1,'cleanup-ws',?2,'provider-a','External','read_write','cleanup-owner','1',1,'revoked','original-authority-time',?3,?4,'legacy-time',?5)", params![grant,workdir,state,raw,owner]).unwrap();
            tx.execute("INSERT INTO workdir_registry(workspace_id,workdir_id,source_kind,external_grant_id,materialization_status,cleanliness,created_at,updated_at)
                VALUES('cleanup-ws',?1,'external_grant',?2,'pending','unknown','1','original-registry-time')", params![workdir,grant]).unwrap();
        }
        tx.execute_batch("INSERT INTO worker_workdir_links(workspace_id,runtime_id,worker_id,workdir_id,alias,capabilities,linked_at,unlinked_at,connection_id)
            VALUES('cleanup-ws','runtime-a','00000000-0000-7000-8000-000000000001','external-known','external','read_write','2','3','historical-connection');").unwrap();
        tx.commit().unwrap();
        storage_formats::verify_history(&conn, version).unwrap();
        drop(conn);
        (dir, path)
    }

    fn retained_request(
        grant: &str,
        workdir: &str,
        target: Option<CleanupRuntimeTarget>,
    ) -> CleanupRequest {
        CleanupRequest {
            operation_id: format!("observe-{grant}"),
            workspace_id: "cleanup-ws".into(),
            grant_id: grant.into(),
            provider_instance_id: "provider-a".into(),
            grant_generation: 1,
            working_directory_id: workdir.into(),
            target,
        }
    }

    #[test]
    fn retained_completed_candidates_migrate_without_deletion_then_reconcile_and_retire_durably() {
        for version in [150, 151] {
            reconcile_retained_candidates(version);
        }
    }

    fn reconcile_retained_candidates(version: i64) {
        let (_dir, path) = retained_fixture(version);
        let conn = Connection::open(&path).unwrap();
        let before = grant_evidence(&conn);
        drop(conn);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store
            .with_conn(|conn| {
                storage_formats::verify_history(conn, LATEST_SCHEMA_VERSION)?;
                assert_eq!(grant_evidence(conn), before);
                assert_eq!(
                    conn.query_row(
                        "SELECT count(*) FROM external_workdir_cleanup_receipts",
                        [],
                        |r| r.get::<_, i64>(0)
                    )?,
                    0
                );
                Ok(())
            })
            .unwrap();
        let mut receipts = Vec::new();
        for (grant, workdir) in [("known", "external-known"), ("never", "external-never")] {
            let expected = store
                .external_workdir_legacy_completed("cleanup-ws", grant)
                .unwrap()
                .unwrap();
            assert!(expected.resource_snapshot_known());
            let target = expected
                .resource_target()
                .map(|target| CleanupRuntimeTarget {
                    worker: target.worker.clone(),
                    connection_id: target.connection_id.clone(),
                    alias: target.alias.clone(),
                    expected_generation: None,
                    logical_workdir_attachments: Vec::new(),
                });
            assert_eq!(target.is_some(), grant == "known");
            let request = retained_request(grant, workdir, target);
            let owner = store
                .begin_external_workdir_legacy_observation(&expected, &request, "4")
                .unwrap();
            let released = store
                .confirm_external_workdir_cleanup_release(&owner, "5")
                .unwrap();
            let completed = store
                .settle_external_workdir_cleanup_resources(&released, &[], "6")
                .unwrap();
            let response = response(&store, grant);
            assert!(
                store
                    .retire_external_workdir_registration(&completed, &response, "7")
                    .unwrap()
            );
            receipts.push((grant, completed, response));
        }
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        for (grant, completed, response) in receipts {
            assert!(
                reopened
                    .get_external_workdir_grant("cleanup-ws", grant)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                reopened
                    .completed_external_workdir_receipt("cleanup-ws", grant)
                    .unwrap(),
                Some(("cleanup-owner".into(), response))
            );
            assert_eq!(
                reopened
                    .external_workdir_cleanup_operation("cleanup-ws", grant)
                    .unwrap()
                    .unwrap(),
                completed
            );
        }
        reopened.with_conn(|conn| {
            let untouched: Vec<_> = before.into_iter().filter(|row| row.0 != "known" && row.0 != "never").collect();
            assert_eq!(grant_evidence(conn), untouched);
            assert_eq!(conn.query_row("SELECT count(*) FROM workdir_registry WHERE workdir_id IN ('external-known','external-never')", [], |r| r.get::<_,i64>(0))?, 0);
            assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
            Ok(())
        }).unwrap();
        for grant in ["pending", "unsupported"] {
            assert!(
                reopened
                    .external_workdir_legacy_completed("cleanup-ws", grant)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn unknown_legacy_owner_keeps_diagnostics_and_refuses_observation_admission() {
        let (_dir, path) = retained_fixture(151);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let before = store.with_conn(|conn| Ok(grant_evidence(conn))).unwrap();
        let expected = store
            .external_workdir_legacy_completed("cleanup-ws", "unknown-owner")
            .unwrap()
            .unwrap();
        assert!(!expected.resource_snapshot_known());
        assert!(expected.resource_target().is_none());
        let (state, failures) = store
            .external_workdir_cleanup_observation("cleanup-ws", "unknown-owner")
            .unwrap();
        assert_eq!(state, "completed");
        assert_eq!(
            failures,
            vec![protocol::background_failure::StoredFailure::from_storage(
                "attachment_release_failed".into()
            )]
        );
        let request = retained_request("unknown-owner", "external-unknown", None);
        assert!(matches!(
            store.begin_external_workdir_legacy_observation(&expected, &request, "4"),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert!(
            store
                .begin_external_workdir_cleanup_operation(&request, &[], "4")
                .is_err()
        );
        assert!(
            store
                .external_workdir_cleanup_operation("cleanup-ws", "unknown-owner")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .completed_external_workdir_receipt("cleanup-ws", "unknown-owner")
                .unwrap()
                .is_none()
        );
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert_eq!(
            reopened.with_conn(|conn| Ok(grant_evidence(conn))).unwrap(),
            before
        );
        let (state, failures) = reopened
            .external_workdir_cleanup_observation("cleanup-ws", "unknown-owner")
            .unwrap();
        assert_eq!(state, "completed");
        assert_eq!(
            failures,
            vec![protocol::background_failure::StoredFailure::from_storage(
                "attachment_release_failed".into()
            )]
        );
    }

    #[test]
    fn retirement_schema_migration_failure_preserves_151_values_and_rolls_back_ddl() {
        let (_dir, path) = retained_fixture(151);
        let conn = Connection::open(&path).unwrap();
        configure_sqlite(&conn).unwrap();
        let before = grant_evidence(&conn);
        let history: Vec<(i64, String, String)> = conn
            .prepare("SELECT version,name,applied_at FROM __yoi_schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        conn.execute_batch("CREATE TEMP TRIGGER fail_retirement_migration BEFORE INSERT ON __yoi_schema_migrations WHEN NEW.version=152 BEGIN SELECT RAISE(ABORT,'migration failure'); END;").unwrap();
        assert!(external_workdir_retirement::migrate(&conn).is_err());
        storage_formats::verify_history(&conn, 151).unwrap();
        assert_eq!(grant_evidence(&conn), before);
        let after: Vec<(i64, String, String)> = conn
            .prepare("SELECT version,name,applied_at FROM __yoi_schema_migrations ORDER BY version")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(after, history);
        assert_eq!(conn.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('external_workdir_cleanup_receipts','external_workdir_retired_grant_identity','external_workdir_retired_registry_identity')", [], |r| r.get::<_,i64>(0)).unwrap(), 0);
        drop(conn);
        let conn = Connection::open(&path).unwrap();
        storage_formats::verify_history(&conn, 151).unwrap();
        assert_eq!(grant_evidence(&conn), before);
        configure_sqlite(&conn).unwrap();
        external_workdir_retirement::migrate(&conn).unwrap();
        storage_formats::verify_history(&conn, 152).unwrap();
        assert_eq!(grant_evidence(&conn), before);
        drop(conn);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        reopened
            .with_conn(|conn| {
                storage_formats::verify_history(conn, LATEST_SCHEMA_VERSION)?;
                let prefix = conn.prepare("SELECT version,name,applied_at FROM __yoi_schema_migrations WHERE version<=151 ORDER BY version")?
                    .query_map([], |row| Ok((row.get::<_,i64>(0)?, row.get::<_,String>(1)?, row.get::<_,String>(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                assert_eq!(prefix, history, "latest open preserves the historical receipts and timestamps");
                assert_eq!(grant_evidence(conn), before);
                assert_eq!(
                    conn.query_row(
                        "SELECT count(*) FROM external_workdir_cleanup_receipts",
                        [],
                        |r| r.get::<_, i64>(0)
                    )?,
                    0
                );
                Ok(())
            })
            .unwrap();
    }
}
