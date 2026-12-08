//! Legacy completion is reconciled through the real signed Runtime observation
//! boundary. SQL supplies retained legacy records and failures, never release proof.
use super::*;

#[tokio::test]
async fn legacy_completed_cleanup_observes_resources_without_runtime_dispatch() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        for case in ["absent", "remaining", "runtime_unknown", "worker_missing", "owner_unknown", "never_attached", "pending_unknown"] {
            let fixture = grant_cleanup_fixture().await;
            let api = &fixture.api;
            let (client, _server, ..) = client(api).await;
            let grant = client.external_workdir_grant_create(TEST_WORKSPACE_ID.into(), request()).await.unwrap();
            let worker = match case {
                "runtime_unknown" => RuntimeWorkerRef::new("unavailable-legacy-runtime", Uuid::now_v7().to_string()),
                "worker_missing" => RuntimeWorkerRef::new(&fixture.worker.runtime_id, Uuid::now_v7().to_string()),
                _ => fixture.worker.clone(),
            };
            if worker != fixture.worker {
                api.config_store.with_conn(|conn| {
                    conn.execute("INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at) VALUES(?1,?2,?3,'Legacy cleanup','normal','1','1')",
                        rusqlite::params![TEST_WORKSPACE_ID,worker.runtime_id,worker.worker_id])?;
                    Ok(())
                }).unwrap();
            }
            if case != "never_attached" {
                let link = api.store.attach_worker_workdir(&WorkerWorkdirLinkRecord {
                    connection_id:String::new(),workspace_id:TEST_WORKSPACE_ID.into(),worker:worker.clone(),
                    workdir_id:grant.working_directory_id.clone(),alias:"legacy".into(),
                    capabilities:workdir::WorkdirSessionCapabilities::READ_ONLY,linked_at:Utc::now().to_rfc3339(),unlinked_at:None,
                }).unwrap();
                if case == "remaining" { sync_cleanup_fixture_attachments(api,&worker).await; }
                api.store.detach_worker_workdir_connection(TEST_WORKSPACE_ID,&worker,&link.alias,&link.connection_id,&Utc::now().to_rfc3339()).unwrap();
            }
            api.config_store.with_conn(|conn| {
                conn.execute("UPDATE external_workdir_grants SET status='revoked',cleanup_state=?3,cleanup_error='[\"retained legacy observation\"]' WHERE workspace_id=?1 AND grant_id=?2",
                    rusqlite::params![TEST_WORKSPACE_ID,grant.grant_id, if case == "pending_unknown" { "retry_required" } else { "completed" }])?;
                // Deleted links do not establish never-attached ownership.
                conn.execute("DELETE FROM worker_workdir_links WHERE workspace_id=?1 AND workdir_id=?2",rusqlite::params![TEST_WORKSPACE_ID,grant.working_directory_id])?;
                if case == "owner_unknown" {
                    conn.execute("UPDATE external_workdir_grants SET resource_owner=NULL WHERE workspace_id=?1 AND grant_id=?2",rusqlite::params![TEST_WORKSPACE_ID,grant.grant_id])?;
                }
                Ok(())
            }).unwrap();
            let before = api.store.external_workdir_cleanup_observation(TEST_WORKSPACE_ID,&grant.grant_id).unwrap();
            let result = cleanup_external_workdir_attachments(api,&grant.working_directory_id).await;
            if matches!(case,"runtime_unknown" | "owner_unknown" | "pending_unknown") {
                assert_eq!(result.is_err(),case != "pending_unknown","{case}");
                assert_eq!(api.store.external_workdir_cleanup_observation(TEST_WORKSPACE_ID,&grant.grant_id).unwrap(),before,"unproven or pending cleanup must remain recoverable: {case}");
                assert!(api.store.get_external_workdir_grant(TEST_WORKSPACE_ID,&grant.grant_id).unwrap().is_some());
                assert!(api.store.external_workdir_cleanup_operation(TEST_WORKSPACE_ID,&grant.grant_id).unwrap().is_none());
                continue;
            }
            if case == "remaining" {
                assert!(result.is_err(),"a completed flag cannot settle remaining Runtime resources");
                let pending = api.store.external_workdir_cleanup_operation(TEST_WORKSPACE_ID,&grant.grant_id).unwrap().unwrap();
                assert!(pending.operation().observation_only);
                assert!(pending.operation().release_confirmed);
                assert!(!pending.operation().settled);
                assert!(!pending.operation().runtime_dispatched);
                assert!(api.store.get_workdir_registry(TEST_WORKSPACE_ID,&grant.working_directory_id).unwrap().is_some());
                // Another actual owner removes its attachment. Reentry may
                // observe absence, never resend the legacy replacement request.
                sync_cleanup_fixture_attachments(api,&worker).await;
                cleanup_external_workdir_attachments(api,&grant.working_directory_id).await.unwrap();
            } else { result.unwrap(); }
            let owner = api.store.external_workdir_cleanup_operation(TEST_WORKSPACE_ID,&grant.grant_id).unwrap().unwrap();
            assert!(owner.operation().observation_only);
            assert!(owner.operation().release_confirmed);
            assert!(owner.operation().settled);
            assert!(!owner.operation().runtime_dispatched);
            assert!(owner.operation().runtime_status.is_none());
            assert!(api.store.get_external_workdir_grant(TEST_WORKSPACE_ID,&grant.grant_id).unwrap().is_none());
            assert!(api.store.get_workdir_registry(TEST_WORKSPACE_ID,&grant.working_directory_id).unwrap().is_none());
            assert!(api.store.is_retired_external_workdir(TEST_WORKSPACE_ID,&grant.working_directory_id).unwrap());
            assert_eq!(external_workdir_cleanup_reconciliation_count(&grant.working_directory_id),0,"observation is not a new Runtime dispatch");
            cleanup_external_workdir_attachments(api,&grant.working_directory_id).await.unwrap();
        }
    }).await.expect("finite legacy resource reconciliation cases");
}
