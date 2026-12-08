//! Resource-state recovery uses the real signed Runtime observation API.
use super::*;
#[path = "external_grant_legacy_tests.rs"]
mod legacy_completed;
use crate::grant_cleanup_operation::{CleanupAdmission, CleanupRequest, CleanupRuntimeTarget};

#[tokio::test]
async fn external_grant_resources_recover_deleted_unlinked_missing_and_remaining_targets() {
    for admitted in [false, true] {
        for case in [
            "deleted",
            "unlinked",
            "worker_missing",
            "runtime_unknown",
            "remaining",
            "deleted_before_fence",
            "remaining_before_fence",
            "legacy_unknown",
        ] {
            if admitted && case == "legacy_unknown" {
                continue;
            }
            let fixture = grant_cleanup_fixture().await;
            let api = &fixture.api;
            let (client, _server, ..) = client(api).await;
            let grant = client
                .external_workdir_grant_create(TEST_WORKSPACE_ID.into(), request())
                .await
                .unwrap();
            let worker = match case {
                "worker_missing" => {
                    RuntimeWorkerRef::new(&fixture.worker.runtime_id, Uuid::now_v7().to_string())
                }
                "runtime_unknown" => {
                    RuntimeWorkerRef::new("unavailable-cleanup-runtime", Uuid::now_v7().to_string())
                }
                _ => fixture.worker.clone(),
            };
            if worker != fixture.worker {
                api.config_store.with_conn(|conn| {
                    conn.execute("INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at) VALUES(?1,?2,?3,'Cleanup fixture','normal','1','1')", rusqlite::params![TEST_WORKSPACE_ID,worker.runtime_id,worker.worker_id])?;
                    Ok(())
                }).unwrap();
            }
            let link = api
                .store
                .attach_worker_workdir(&WorkerWorkdirLinkRecord {
                    connection_id: String::new(),
                    workspace_id: TEST_WORKSPACE_ID.into(),
                    worker: worker.clone(),
                    workdir_id: grant.working_directory_id.clone(),
                    alias: "resource".into(),
                    capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
                    linked_at: Utc::now().to_rfc3339(),
                    unlinked_at: None,
                })
                .unwrap();
            if case.starts_with("remaining") {
                sync_cleanup_fixture_attachments(api, &worker).await;
            }
            if case.ends_with("before_fence") || case == "legacy_unknown" {
                api.config_store.with_conn(|conn| {
                    conn.execute("DELETE FROM worker_workdir_links WHERE workspace_id=?1 AND workdir_id=?2", rusqlite::params![TEST_WORKSPACE_ID, grant.working_directory_id])?;
                    if case == "legacy_unknown" {
                        conn.execute("UPDATE external_workdir_grants SET resource_owner=NULL WHERE workspace_id=?1 AND grant_id=?2", rusqlite::params![TEST_WORKSPACE_ID, grant.grant_id])?;
                    }
                    Ok(())
                }).unwrap();
            }
            let now = Utc::now().to_rfc3339();
            assert!(
                api.store
                    .update_external_workdir_grant_state(
                        TEST_WORKSPACE_ID,
                        &grant.grant_id,
                        &grant.provider_instance_id,
                        grant.generation,
                        "revoked",
                        &now
                    )
                    .unwrap()
            );
            let request = CleanupRequest {
                operation_id: Uuid::now_v7().to_string(),
                workspace_id: TEST_WORKSPACE_ID.into(),
                grant_id: grant.grant_id.clone(),
                provider_instance_id: grant.provider_instance_id.clone(),
                grant_generation: grant.generation,
                working_directory_id: grant.working_directory_id.clone(),
                target: Some(CleanupRuntimeTarget {
                    worker: worker.clone(),
                    connection_id: link.connection_id.clone(),
                    alias: link.alias.clone(),
                    expected_generation: Some("obsolete-before-dispatch".into()),
                    logical_workdir_attachments: Vec::new(),
                }),
            };
            let original = if admitted {
                let CleanupAdmission::Admitted(original) = api
                    .store
                    .begin_external_workdir_cleanup_operation(&request, &[], &now)
                    .unwrap()
                else {
                    panic!("fresh intent")
                };
                Some(original)
            } else {
                None
            };
            if case == "unlinked" {
                api.store
                    .detach_worker_workdir_connection(
                        TEST_WORKSPACE_ID,
                        &worker,
                        &link.alias,
                        &link.connection_id,
                        &now,
                    )
                    .unwrap();
            } else {
                api.config_store.with_conn(|conn| {
                    conn.execute("DELETE FROM worker_workdir_links WHERE workspace_id=?1 AND workdir_id=?2", rusqlite::params![TEST_WORKSPACE_ID, grant.working_directory_id])?;
                    Ok(())
                }).unwrap();
            }
            if let Some(original) = original {
                // Retained evidence is readable even after its link disappears.
                assert_eq!(
                    api.store
                        .external_workdir_cleanup_operation(TEST_WORKSPACE_ID, &grant.grant_id)
                        .unwrap()
                        .unwrap()
                        .operation(),
                    original.operation()
                );
            }
            let result =
                cleanup_external_workdir_attachments(api, &grant.working_directory_id).await;
            let current = api
                .store
                .external_workdir_cleanup_operation(TEST_WORKSPACE_ID, &grant.grant_id)
                .unwrap();
            let state = api
                .store
                .external_workdir_cleanup_observation(TEST_WORKSPACE_ID, &grant.grant_id)
                .unwrap()
                .0;
            if case == "runtime_unknown" || case == "legacy_unknown" {
                assert!(result.is_err());
                assert_eq!(state, "pending");
                if let Some(current) = current {
                    assert!(!current.operation().settled);
                    assert!(!current.operation().runtime_dispatched);
                }
                continue;
            }
            result.unwrap();
            assert_eq!(state, "completed", "{case}, admitted={admitted}");
            let current = current.unwrap();
            assert!(current.operation().settled);
            if case.starts_with("remaining") {
                assert!(current.operation().runtime_dispatched);
                assert_ne!(
                    current.operation().request.operation_id,
                    request.operation_id
                );
                let stage = api.clone();
                let worker = worker.clone();
                let observed = tokio::task::spawn_blocking(move || {
                    stage
                        .runtime
                        .observe_worker_workdir_attachments(&worker, Vec::new())
                })
                .await
                .unwrap()
                .unwrap();
                assert_eq!(
                    observed.result,
                    Some(runtime_api::WorkerWorkdirAttachmentsMatch::Matching)
                );
            } else {
                assert!(current.operation().resources_absent);
                assert!(!current.operation().runtime_dispatched);
                if admitted {
                    assert_eq!(current.operation().request, request);
                }
            }
            let count = external_workdir_cleanup_reconciliation_count(&grant.working_directory_id);
            cleanup_external_workdir_attachments(api, &grant.working_directory_id)
                .await
                .unwrap();
            assert_eq!(
                external_workdir_cleanup_reconciliation_count(&grant.working_directory_id),
                count
            );
        }
    }
}

#[derive(Debug)]
struct ResourceSession {
    workdir: workdir::Workdir,
    fail_close: std::sync::atomic::AtomicBool,
    closes: std::sync::atomic::AtomicUsize,
}

macro_rules! resource_session {
    ($($name:ident($input:ty) -> $output:ty;)*) => {
        #[async_trait::async_trait]
        impl workdir::WorkdirSession for ResourceSession {
            fn workdir(&self) -> &workdir::Workdir { &self.workdir }
            fn capabilities(&self) -> workdir::WorkdirSessionCapabilities { workdir::WorkdirSessionCapabilities::READ_ONLY }
            $(async fn $name(&self, _: $input) -> std::result::Result<$output, workdir::WorkdirError> {
                Err(workdir::WorkdirError::UnsupportedOperation("close-only fixture".into()))
            })*
            async fn close(&self) -> std::result::Result<(), workdir::WorkdirError> {
                use std::sync::atomic::Ordering;
                self.closes.fetch_add(1, Ordering::SeqCst);
                if self.fail_close.load(Ordering::SeqCst) {
                    Err(workdir::WorkdirError::Unavailable("close unconfirmed".into()))
                } else { Ok(()) }
            }
        }
    };
}
resource_session! {
    stat(workdir::StatRequest) -> workdir::StatResult;
    read(workdir::ReadRequest) -> workdir::ReadResult;
    write(workdir::WriteRequest) -> workdir::WriteResult;
    edit(workdir::EditRequest) -> workdir::EditResult;
    list(workdir::ListRequest) -> workdir::ListResult;
    glob(workdir::GlobRequest) -> workdir::GlobResult;
    grep(workdir::GrepRequest) -> workdir::GrepResult;
    start_command(workdir::CommandRequest) -> workdir::CommandHandle;
    command_status(workdir::CommandHandle) -> workdir::CommandStatus;
    command_output(workdir::CommandOutputRequest) -> workdir::CommandOutput;
    cancel_command(workdir::CommandHandle) -> ();
}

#[tokio::test]
async fn external_grant_resource_session_close_retains_failure_without_closing_reused_alias() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let fixture = grant_cleanup_fixture().await;
    let api = &fixture.api;
    let old = Arc::new(ResourceSession {
        workdir: workdir::Workdir::new("old-grant"),
        fail_close: AtomicBool::new(true),
        closes: AtomicUsize::new(0),
    });
    let replacement = Arc::new(ResourceSession {
        workdir: workdir::Workdir::new("new-grant"),
        fail_close: AtomicBool::new(false),
        closes: AtomicUsize::new(0),
    });
    {
        let mut sessions = api.workdir_sessions.lock().unwrap();
        sessions.insert_attachment(fixture.worker.clone(), replacement.clone());
        sessions.register_command(
            fixture.worker.clone(),
            "reused".into(),
            old.clone(),
            workdir::CommandHandle("old".into()),
        );
        sessions.register_command(
            fixture.worker.clone(),
            "reused".into(),
            replacement.clone(),
            workdir::CommandHandle("new".into()),
        );
        sessions.retired.push(RegisteredWorkdirSession::Retired {
            worker: fixture.worker.clone(),
            attachment_alias: Some("reused".into()),
            source: old.clone(),
        });
    }
    let lock = current_worker_session_lock(api, &fixture.worker);
    let _guard = lock.lock_owned().await;
    assert!(
        grant_cleanup::close_workdir_sessions(api, &fixture.worker, "old-grant")
            .await
            .is_err()
    );
    assert_eq!(old.closes.load(Ordering::SeqCst), 2);
    assert_eq!(replacement.closes.load(Ordering::SeqCst), 0);
    assert_eq!(
        api.workdir_sessions
            .lock()
            .unwrap()
            .observe_worker(&fixture.worker)
            .len(),
        4
    );
    old.fail_close.store(false, Ordering::SeqCst);
    grant_cleanup::close_workdir_sessions(api, &fixture.worker, "old-grant")
        .await
        .unwrap();
    assert_eq!(replacement.closes.load(Ordering::SeqCst), 0);
    assert_eq!(
        api.workdir_sessions
            .lock()
            .unwrap()
            .observe_worker(&fixture.worker)
            .len(),
        2
    );
}
