//! Exercise the batch boundary with a temporary Workspace DB, embedded Runtime
//! and a real stopped target. Supply the later blocker and inventory failure
//! directly at the snapshot boundaries, not through live provider changes.
use super::*;
use crate::server::tests::{
    init_clean_git_workspace, seed_cleanup_workdir_for_runtime, stopped_cleanup_target, test_api,
    worker_operations_tests::browser_operation_context,
};

#[tokio::test]
async fn cleanup_batch_keeps_committed_child_across_later_failures_and_lost_replies() {
    for case in ["worker", "workdir", "missing", "inventory"] {
        let root = tempfile::tempdir().unwrap();
        init_clean_git_workspace(root.path());
        let api = test_api(root.path()).await;
        let worker = stopped_cleanup_target(&api, &root).await;
        let runtime = &worker.runtime_id;
        seed_cleanup_workdir_for_runtime(&api, "fixture-dir", runtime, "present", "dirty");
        let mut snapshot = plan(&api, runtime).await.unwrap();
        let first = snapshot
            .workers
            .iter()
            .find(|c| c.worker_id == worker.worker_id)
            .unwrap()
            .clone();
        let mut request = ExecuteRuntimeCleanupRequest {
            batch_id: uuid::Uuid::new_v4().to_string(),
            expected_plan_digest: snapshot.digest.clone(),
            worker_target_ids: vec![first.target_id.clone()],
            workdir_target_ids: vec![],
            confirm_dirty_discard_target_ids: vec![],
        };
        match case {
            "worker" => {
                let mut second = first;
                second.worker_id = uuid::Uuid::now_v7().to_string();
                second.runtime_worker_id = second.worker_id.clone();
                second.target_id = format!("worker:{runtime}:{}", second.worker_id);
                second.pinned = true;
                request.worker_target_ids.push(second.target_id.clone());
                snapshot.workers.push(second);
                request
                    .workdir_target_ids
                    .push("workdir:fixture-dir".into());
            }
            "workdir" => {
                snapshot
                    .workdirs
                    .iter_mut()
                    .find(|c| c.workdir_id == "fixture-dir")
                    .unwrap()
                    .blocking_reason = Some("fixture guard".into());
                request
                    .workdir_target_ids
                    .push("workdir:fixture-dir".into());
            }
            "missing" => request.workdir_target_ids.push("workdir:absent".into()),
            _ => {}
        }
        let (context, token) = browser_operation_context(&api).await;
        let key = Receipt::authorize(&api, runtime, &request, &context)
            .await
            .unwrap();
        let response = dispatch(
            &api,
            runtime,
            request.clone(),
            &context,
            key.clone(),
            &snapshot,
            remove_worker,
            async {
                if case == "inventory" {
                    Err(Error::Store("private/host/path".into()).into())
                } else {
                    plan(&api, runtime).await
                }
            },
        )
        .await
        .unwrap();
        let op = api
            .config_store
            .recover_worker_removal_plan(api.workspace_id(), &worker)
            .unwrap()
            .unwrap();
        assert_eq!(
            op.state,
            crate::retention::WorkerRemovalPlanState::Succeeded
        );
        assert_eq!(
            response.results[0].operation_id.as_ref(),
            Some(&op.operation_id)
        );
        let statuses = response
            .results
            .iter()
            .map(|row| row.status.as_str())
            .collect::<Vec<_>>();
        match case {
            "worker" => assert_eq!(statuses, ["deleted", "rejected", "not_started"]),
            "workdir" => assert_eq!(statuses, ["deleted", "rejected"]),
            "missing" => assert_eq!(statuses, ["deleted", "not_started"]),
            _ => {
                assert_eq!(statuses, ["deleted"]);
                assert_eq!(response.batch_error, None);
                assert!(response.plan_after.is_none());
                assert_eq!(
                    response.plan_after_error.as_deref(),
                    Some("cleanup_plan_store_unavailable")
                );
            }
        }
        for saved in [
            lookup(&api, runtime, request.clone(), &context)
                .await
                .unwrap(),
            execute(&api, runtime, request.clone(), &context)
                .await
                .unwrap(),
        ] {
            assert_eq!(saved.results, response.results);
            assert_eq!(saved.batch_error, response.batch_error);
            assert_eq!(saved.plan_after_error, response.plan_after_error);
            assert!(saved.plan_after.is_none());
        }
        // Interrupted after the child commit, before the parent received its reply.
        let mut interrupted = response.clone();
        interrupted.plan_after = None;
        interrupted.results[0].status = "unknown".into();
        assert!(key.save(&interrupted, false).await.unwrap());
        assert_eq!(
            lookup(&api, runtime, request.clone(), &context)
                .await
                .unwrap()
                .results[0],
            response.results[0]
        );
        let mut changed = request.clone();
        changed
            .confirm_dirty_discard_target_ids
            .push("changed".into());
        assert!(lookup(&api, runtime, changed, &context).await.is_err());
        assert!(
            lookup(&api, "other-runtime", request.clone(), &context)
                .await
                .is_err()
        );
        assert!(
            lookup(
                &api,
                runtime,
                request.clone(),
                &WorkerOperationContext::Backend
            )
            .await
            .is_err()
        );
        assert!(
            lookup(
                &api,
                runtime,
                request.clone(),
                &WorkerOperationContext::WorkerControl {
                    controller: worker.clone()
                }
            )
            .await
            .is_err()
        );
        assert!(
            api.store
                .revoke_browser_session(&token, &now_registry_timestamp())
                .unwrap()
        );
        assert!(lookup(&api, runtime, request, &context).await.is_err());
    }
}

#[tokio::test]
async fn cleanup_batch_waiting_then_transport_loss_does_not_dispatch_suffix() {
    let root = tempfile::tempdir().unwrap();
    init_clean_git_workspace(root.path());
    let api = test_api(root.path()).await;
    let runtime = "fixture";
    let context = WorkerOperationContext::Backend;
    let request = ExecuteRuntimeCleanupRequest {
        batch_id: uuid::Uuid::new_v4().to_string(),
        expected_plan_digest: "original".into(),
        worker_target_ids: (0..3)
            .map(|_| format!("worker:fixture:{}", uuid::Uuid::now_v7()))
            .collect(),
        workdir_target_ids: vec![],
        confirm_dirty_discard_target_ids: vec![],
    };
    let key = Receipt::authorize(&api, runtime, &request, &context)
        .await
        .unwrap();
    let mut snapshot = plan(&api, runtime).await.unwrap();
    snapshot.digest = request.expected_plan_digest.clone();
    for target_id in &request.worker_target_ids {
        let id = target_id
            .strip_prefix("worker:fixture:")
            .unwrap()
            .to_string();
        snapshot.workers.push(CleanupWorkerCandidate {
            target_id: target_id.clone(),
            action: CleanupTargetKind::WorkerDelete,
            worker_id: id.clone(),
            runtime_worker_id: id,
            runtime_id: runtime.into(),
            removal_operation_id: None,
            reason: "fixture".into(),
            blocking_reason: None,
            pinned: false,
            retention_state: "normal".into(),
            linked_workdir_ids: vec![],
            running_linked: false,
            estimated_reclaim_bytes: None,
        });
    }
    let observed = dispatch(
        &api,
        runtime,
        request.clone(),
        &context,
        key.clone(),
        &snapshot,
        async |_, _, _, child: ChildBinding, row: &mut Item| {
            match child.index {
                0 => {
                    child
                        .operation
                        .set("waiting-operation".to_string())
                        .unwrap();
                    worker_result(
                        row,
                        Some(server_api::WorkerRemovalObservation {
                            operation_id: "waiting-operation".into(),
                            state: server_api::WorkerRemovalState::Waiting,
                            phase: server_api::WorkerRemovalPhase::InputHandoff,
                            cause: Some(server_api::WorkerRemovalCause::JobPending),
                        }),
                    );
                    Ok(())
                }
                1 => {
                    // Read an interrupted batch while B has no observable outcome.
                    let mid = lookup(&api, runtime, request.clone(), &context)
                        .await
                        .unwrap();
                    assert_eq!(
                        mid.results
                            .iter()
                            .map(|r| r.status.as_str())
                            .collect::<Vec<_>>(),
                        ["waiting", "unknown", "not_started"]
                    );
                    assert_eq!(mid.batch_error.as_deref(), Some("execution_incomplete"));
                    Err(Error::RuntimeControlFailed {
                        runtime_id: runtime.into(),
                        cause: protocol::control_failure::RuntimeControlCause::ResultUnavailable,
                    }
                    .into())
                }
                _ => panic!("dispatched untouched suffix"),
            }
        },
        plan(&api, runtime),
    )
    .await
    .unwrap();
    assert_eq!(
        observed
            .results
            .iter()
            .map(|r| r.status.as_str())
            .collect::<Vec<_>>(),
        ["waiting", "unknown", "not_started"]
    );
    assert_eq!(
        observed.results[0].removal.as_ref().unwrap().operation_id,
        "waiting-operation"
    );
    assert!(!key.save(&observed, true).await.unwrap());
    let saved = lookup(&api, runtime, request.clone(), &context)
        .await
        .unwrap();
    assert_eq!(saved.results, observed.results);
    assert_eq!(
        execute(&api, runtime, request, &context).await.unwrap(),
        saved
    );
}
