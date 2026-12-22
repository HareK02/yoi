//! Exercise the batch boundary with a temporary Workspace DB, embedded Runtime
//! and a real stopped target. Supply the later blocker and inventory failure
//! directly at the snapshot boundaries, not through live provider changes.
use super::*;
use crate::server::tests::{
    init_clean_git_workspace, seed_cleanup_workdir_for_runtime, stopped_cleanup_target, test_api,
};

#[tokio::test]
async fn cleanup_batch_keeps_committed_child_across_later_failures() {
    for case in ["worker", "workdir", "missing", "inventory", "other_removal"] {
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
            expected_plan_digest: snapshot.digest.clone(),
            worker_target_ids: vec![first.target_id.clone()],
            workdir_target_ids: vec![],
            confirm_dirty_discard_target_ids: vec![],
            confirm_unrecorded_discard_target_ids: vec![],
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
            "other_removal" => {
                let target = snapshot
                    .workdirs
                    .iter_mut()
                    .find(|c| c.workdir_id == "fixture-dir")
                    .unwrap();
                target.action = CleanupTargetKind::WorkdirRecordDelete;
                request.workdir_target_ids.push(target.target_id.clone());
                // Another request commits after preview but before this batch
                // reaches its Workdir target.
                let prior = reserve_requested_workdir_removal(
                    &api,
                    "fixture-dir",
                    "other",
                    "fixture",
                    "other-request",
                )
                .unwrap();
                let started = api
                    .config_store
                    .begin_workdir_removal_attempt(
                        api.workspace_id(),
                        &prior.operation_id,
                        &prior.request_fingerprint,
                        api.workdir_remove_attempt_owner,
                    )
                    .unwrap();
                api.config_store
                    .commit_workdir_removal_removed(&started)
                    .unwrap();
            }
            "missing" => request.workdir_target_ids.push("workdir:absent".into()),
            _ => {}
        }
        let response = dispatch(
            &snapshot,
            &request,
            || WorkerOperationContext::Backend.authorize_workspace(&api),
            &(&api,),
            |&(api,), c, worker, discard, item| {
                Box::pin(remove_worker(
                    api,
                    &WorkerOperationContext::Backend,
                    c,
                    worker,
                    discard,
                    item,
                ))
            },
            |adapter, c, item| Box::pin(remove_workdir(adapter.0, c, item)),
            async {
                if matches!(case, "inventory" | "worker") {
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
        let wire = serde_json::to_string(&response).unwrap();
        assert!(!wire.contains("private/host/path"));
        let response: Batch = serde_json::from_str(&wire).unwrap();
        if matches!(case, "inventory" | "worker") {
            assert!(response.plan_after.is_none());
            assert_eq!(response.diagnostics[0].code, PLAN_UNAVAILABLE);
            assert!(
                response.diagnostics[0]
                    .message
                    .contains("storage unavailable")
            );
        }
        let statuses = response
            .results
            .iter()
            .map(|row| row.status.as_str())
            .collect::<Vec<_>>();
        match case {
            "worker" => assert_eq!(statuses, ["deleted", "rejected", "not_started"]),
            "workdir" => assert_eq!(statuses, ["deleted", "rejected"]),
            "other_removal" => {
                assert_eq!(statuses, ["deleted", "rejected"]);
                assert_eq!(response.results[1].message, RESERVATION_DENIED);
                let prior = api
                    .config_store
                    .completed_workdir_removal(api.workspace_id(), "fixture-dir")
                    .unwrap()
                    .unwrap();
                assert_eq!(prior.source_actor, "other");
            }
            "missing" => {
                assert_eq!(statuses, ["deleted", "not_started"]);
                assert!(response.results[1].action.is_none());
                assert!(
                    response
                        .diagnostics
                        .iter()
                        .any(|d| d.code == "workspace_cleanup_target_not_executed")
                );
            }
            _ => assert_eq!(statuses, ["deleted"]),
        }
    }
}

#[tokio::test]
async fn cleanup_batch_preserves_prefix_and_stops_at_preflight_or_execution_failure() {
    let root = tempfile::tempdir().unwrap();
    init_clean_git_workspace(root.path());
    let api = test_api(root.path()).await;
    let runtime = "fixture";
    let context = WorkerOperationContext::Backend;
    let request = ExecuteRuntimeCleanupRequest {
        expected_plan_digest: "original".into(),
        worker_target_ids: (0..3)
            .map(|_| format!("worker:fixture:{}", uuid::Uuid::now_v7()))
            .collect(),
        workdir_target_ids: vec![],
        confirm_dirty_discard_target_ids: vec![],
        confirm_unrecorded_discard_target_ids: vec![],
    };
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
    // Compare the same typed Invalid before dispatch and while reconciling
    // the saved Archive after Runtime returned an uncertain outcome.
    let invalid = || crate::retention::WorkerRetentionError::Invalid("private-canary".into());
    snapshot.workers[1].removal_operation_id = Some("saved-operation".into());
    let candidate = &snapshot.workers[1];
    let preflight = WorkerRemovalFailure::before_retention_response(invalid()).unwrap();
    let mismatch =
        WorkerRemovalFailure::unreconciled_archive_response(Some(candidate), Some(invalid()))
            .unwrap();
    let unavailable =
        WorkerRemovalFailure::unreconciled_archive_response(Some(candidate), None).unwrap();
    assert_eq!(mismatch.status, StatusCode::SERVICE_UNAVAILABLE.as_u16());
    assert_eq!(mismatch.body, unavailable.body);
    let failure = |reason| {
        worker_remove_error_response(StatusCode::SERVICE_UNAVAILABLE, reason, "private-canary")
    };
    for (failure, reason, expected) in [
        (
            failure("retention_inventory_unavailable"),
            "retention_inventory_unavailable",
            "rejected",
        ),
        (
            failure("runtime_retention_failed"),
            "runtime_retention_failed",
            "unknown",
        ),
        (preflight, "invalid_worker_remove", "rejected"),
        (mismatch, "erased_removal_outcome_unknown", "unknown"),
    ] {
        let batch = dispatch(
            &snapshot,
            &request,
            || context.authorize_workspace(&api),
            &(&api, &request, &failure, runtime),
            |&(_, request, failure, runtime), _, _, _, row| {
                Box::pin(async move {
                    match row.target_id.as_str() {
                        id if id == request.worker_target_ids[0] => {
                            worker_result(row, None);
                            Ok(())
                        }
                        id if id == request.worker_target_ids[1] => Err(cleanup_api_error(
                            runtime,
                            "workspace_cleanup_worker_removal_rejected",
                            &failure.body,
                        )),
                        _ => panic!("dispatched untouched suffix"),
                    }
                })
            },
            |adapter, c, item| Box::pin(remove_workdir(adapter.0, c, item)),
            plan(&api, runtime),
        )
        .await
        .unwrap();
        let second = &batch.results[1];
        assert_eq!(batch.results[0].status, "deleted");
        assert_eq!(second.status, expected);
        assert!(second.message.contains(reason));
        assert!(!second.message.contains("private-canary"));
        assert_eq!(
            second.message.contains("before deletion"),
            reason == "retention_inventory_unavailable"
        );
        assert_eq!(batch.results[2].status, "not_started");
    }
    let observed = dispatch(
        &snapshot,
        &request,
        || context.authorize_workspace(&api),
        &(&api, &request, runtime),
        |&(_, request, runtime), _, _, _, row| {
            Box::pin(async move {
                match row.target_id.as_str() {
                    id if id == request.worker_target_ids[0] => {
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
                    id if id == request.worker_target_ids[1] => Err(Error::RuntimeControlFailed {
                        runtime_id: runtime.into(),
                        cause: protocol::control_failure::RuntimeControlCause::ResultUnavailable,
                    }
                    .into()),
                    _ => panic!("dispatched untouched suffix"),
                }
            })
        },
        |adapter, c, item| Box::pin(remove_workdir(adapter.0, c, item)),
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
    assert!(observed.results[1].message.contains("result_unavailable"));
}

#[tokio::test]
async fn cleanup_batch_registry_fallback_reports_partial_observation() {
    let root = tempfile::tempdir().unwrap();
    init_clean_git_workspace(root.path());
    let api = test_api(root.path()).await;
    let runtime = "offline";
    seed_cleanup_workdir_for_runtime(&api, "dirty", runtime, "present", "dirty");
    let snapshot = plan(&api, runtime).await.unwrap();
    let request = ExecuteRuntimeCleanupRequest {
        expected_plan_digest: snapshot.digest,
        worker_target_ids: vec![],
        workdir_target_ids: vec!["workdir:dirty".into()],
        confirm_dirty_discard_target_ids: vec![],
        confirm_unrecorded_discard_target_ids: vec![],
    };
    let context = WorkerOperationContext::Backend;
    let batch = execute(&api, runtime, request.clone(), &context)
        .await
        .unwrap();
    assert!(
        batch
            .plan_after
            .as_ref()
            .unwrap()
            .diagnostics
            .iter()
            .any(|d| d.code == WORKDIR_OBSERVATION_UNAVAILABLE)
    );
    assert!(
        batch
            .diagnostics
            .iter()
            .any(|d| d.code == WORKDIR_OBSERVATION_UNAVAILABLE)
    );
    assert_eq!(batch.results[0].status, "retained");
}

struct CommitRace<'a>(&'a WorkspaceApi);
impl WorkdirRemovalRuntimeProvider for CommitRace<'_> {
    fn observe_workdir(
        &self,
        _: &str,
        id: &str,
    ) -> std::result::Result<crate::hosts::RuntimeWorkingDirectoryResult, RuntimeRegistryError>
    {
        let row = self
            .0
            .store
            .get_workdir_registry(self.0.workspace_id(), id)
            .unwrap()
            .unwrap();
        Ok(crate::server::tests::workdir_removal_result(
            InternalWorkerOperationState::Accepted,
            Some(runtime_workdir_summary_from_record(&row)),
            vec![],
        ))
    }
    fn cleanup_workdir(
        &self,
        _: &str,
        id: &str,
        _discard_partial: bool,
    ) -> std::result::Result<crate::hosts::RuntimeWorkingDirectoryResult, RuntimeRegistryError>
    {
        // Provider confirms deletion of the original materialization. Metadata
        // now describes another one; the commit guard must not remove that row.
        let mut row = self
            .0
            .store
            .get_workdir_registry(self.0.workspace_id(), id)
            .unwrap()
            .unwrap();
        row.creation_selector = Some("other".into());
        self.0.store.upsert_workdir_registry(&row).unwrap();
        Ok(crate::server::tests::confirmed_workdir_cleanup_result())
    }
}

#[tokio::test]
async fn cleanup_batch_provider_absence_before_commit_conflict_remains_reconcilable() {
    let root = tempfile::tempdir().unwrap();
    init_clean_git_workspace(root.path());
    let api = test_api(root.path()).await;
    let runtime = "offline";
    seed_cleanup_workdir_for_runtime(&api, "fixture-dir", runtime, "present", "clean");
    let snapshot = plan(&api, runtime).await.unwrap();
    let candidate = &snapshot.workdirs[0];
    let actor = format!("runtime-cleanup:{runtime}");
    let request_id = "fixture-request";
    let id =
        crate::workdir_removal::workdir_removal_request_id(api.workspace_id(), &actor, &request_id)
            .unwrap();
    let original = api
        .store
        .get_workdir_registry(api.workspace_id(), "fixture-dir")
        .unwrap()
        .unwrap();
    let mut item = Target::Workdir(candidate).pending();
    let error =
        remove_bound_workdir(&api, candidate, &actor, &request_id, &CommitRace(&api)).unwrap_err();
    describe_failure(&mut item, &error);
    assert_eq!(item.status, "unknown");
    assert!(item.message.contains(PROVIDER_CONFIRMED));
    let child = api
        .config_store
        .get_workdir_removal_operation(api.workspace_id(), &id)
        .unwrap()
        .unwrap();
    assert_eq!(child.state, WorkdirRemovalOperationState::Pending);
    assert!(item.message.contains(&id));
    let retained = api
        .store
        .get_workdir_registry(api.workspace_id(), "fixture-dir")
        .unwrap()
        .unwrap();
    assert_ne!(retained.creation_selector, original.creation_selector);
}

#[tokio::test]
async fn cleanup_batch_distinguishes_hold_prepare_and_commit_races() {
    for stage in [
        "hold",
        "prepare",
        "commit",
        "historical_prepare",
        "historical_detach",
    ] {
        let root = tempfile::tempdir().unwrap();
        init_clean_git_workspace(root.path());
        let api = test_api(root.path()).await;
        let worker = stopped_cleanup_target(&api, &root).await;
        let mut snapshot = plan(&api, &worker.runtime_id).await.unwrap();
        let second = snapshot
            .workers
            .iter()
            .find(|w| w.worker_id == worker.worker_id)
            .unwrap()
            .clone();
        assert!(!second.pinned);
        let mut first = second.clone();
        first.worker_id = uuid::Uuid::now_v7().to_string();
        first.runtime_worker_id = first.worker_id.clone();
        first.target_id = format!("worker:{}:{}", worker.runtime_id, first.worker_id);
        snapshot.workers = vec![first.clone(), second.clone()];
        let request = ExecuteRuntimeCleanupRequest {
            expected_plan_digest: snapshot.digest.clone(),
            worker_target_ids: vec![first.target_id.clone(), second.target_id.clone()],
            workdir_target_ids: vec!["workdir:suffix".into()],
            confirm_dirty_discard_target_ids: vec![],
            confirm_unrecorded_discard_target_ids: vec![],
        };
        // A live hold still refuses admission or commit. Old Workdir history,
        // inserted at either boundary without a Runtime reservation, is inert.
        api.config_store.with_conn(|conn| {
            match stage {
                "hold" => conn.execute_batch("UPDATE worker_registry SET retention_state='pinned'")?,
                "prepare" => conn.execute_batch("CREATE TRIGGER pin_planned AFTER INSERT ON worker_removal_operations BEGIN UPDATE worker_registry SET retention_state='pinned' WHERE worker_id=NEW.worker_id; END;")?,
                "historical_prepare" | "historical_detach" => {
                    let (event, predicate) = if stage == "historical_prepare" {
                        ("INSERT", "NEW.state='planned'")
                    } else {
                        ("UPDATE OF state", "NEW.state='executing'")
                    };
                    conn.execute_batch(&format!(r#"
                        CREATE TRIGGER reserve_fixture_change AFTER {event} ON worker_removal_operations
                        WHEN {predicate} BEGIN
                            INSERT INTO managed_worker_workdir_operations VALUES (
                                NEW.workspace_id, 'private-change', 'private-owner',
                                json_object('operation_id','private-change','target',
                                    json_object('runtime_id',NEW.runtime_id,'worker_id',NEW.worker_id),
                                    'alias','source','expected_connection',NULL,'desired',NULL),
                                '{{"request_id":"private-child","expected_generation":"private-generation","logical_workdir_attachments":[]}}',
                                '{{"state":"unknown","reason":"fixture-only"}}'
                            );
                        END;
                        CREATE TRIGGER no_conflict_diagnostics BEFORE INSERT ON worker_retention_audit_events
                        WHEN NEW.event_kind='managed_workdir_conflict' BEGIN SELECT RAISE(ABORT,'private-audit-failure'); END;
                    "#))?;
                }
                _ => conn.execute_batch("CREATE TRIGGER pin_executing AFTER UPDATE OF state ON worker_removal_operations WHEN NEW.state='executing' BEGIN UPDATE worker_registry SET retention_state='pinned' WHERE worker_id=NEW.worker_id; END;")?,
            }
            Ok(())
        }).unwrap();
        let batch = dispatch(
            &snapshot,
            &request,
            || WorkerOperationContext::Backend.authorize_workspace(&api),
            &(&api, &first),
            |&(api, first), candidate, worker, discard_unrecorded, item| {
                Box::pin(async move {
                    {
                        if candidate.target_id == first.target_id {
                            worker_result(item, None);
                            Ok(())
                        } else {
                            remove_worker(
                                api,
                                &WorkerOperationContext::Backend,
                                candidate,
                                worker,
                                discard_unrecorded,
                                item,
                            )
                            .await
                        }
                    }
                })
            },
            |adapter, c, item| Box::pin(remove_workdir(adapter.0, c, item)),
            plan(&api, &worker.runtime_id),
        )
        .await
        .unwrap();
        let row = &batch.results[1];
        assert_eq!(batch.results[0].status, "deleted");
        if stage.starts_with("historical_") {
            assert_eq!(row.status, "deleted", "{stage}: {}", row.message);
            let saved = api
                .config_store
                .recover_worker_removal_plan(api.workspace_id(), &worker)
                .unwrap()
                .unwrap();
            assert_eq!(
                saved.state,
                crate::retention::WorkerRemovalPlanState::Succeeded
            );
            assert!(api.runtime.worker(&worker).is_err());
            assert!(
                api.store
                    .get_worker_registry(api.workspace_id(), &worker)
                    .unwrap()
                    .is_none()
            );
            let history: String = api
                .config_store
                .with_conn(|conn| {
                    Ok(conn.query_row(
                        "SELECT state_json FROM managed_worker_workdir_operations
                    WHERE workspace_id=?1 AND operation_id='private-change'",
                        [api.workspace_id()],
                        |row| row.get(0),
                    )?)
                })
                .unwrap();
            let history: serde_json::Value = serde_json::from_str(&history).unwrap();
            assert_eq!(history["state"], "unknown");
            continue;
        }
        assert_eq!(batch.results[2].status, "not_started");
        assert_eq!(
            row.status,
            if stage == "commit" {
                "unknown"
            } else {
                "rejected"
            },
            "{stage}: {}",
            row.message
        );
        assert!(
            row.message.contains(match stage {
                "hold" => "removal_held",
                "prepare" => "worker_removal_conflict",
                _ => WORKER_COMMIT_MESSAGE,
            }),
            "{stage}: {}",
            row.message
        );
        assert_eq!(api.runtime.worker(&worker).is_err(), stage == "commit");
        assert!(
            api.store
                .get_worker_registry(api.workspace_id(), &worker)
                .unwrap()
                .is_some()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_batch_registered_remote_list_failure_keeps_confirmed_result() {
    let root = tempfile::tempdir().unwrap();
    init_clean_git_workspace(root.path());
    let api = test_api(root.path()).await;
    let runtime = "list-fixture";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = hits.clone();
    let app = Router::new().route(
        "/v1/working-directories",
        axum::routing::get(move || async move {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            StatusCode::BAD_GATEWAY
        }),
    );
    seed_cleanup_workdir_for_runtime(&api, "dirty", runtime, "present", "dirty");
    let snapshot = plan(&api, runtime).await.unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    api.runtime.register_or_replace(
        RemoteWorkerRuntime::new(
            RemoteRuntimeConfig {
                runtime_id: runtime.into(),
                workspace_id: Some(api.workspace_id().to_owned()),
                display_name: "List fixture".into(),
                base_url,
                bearer_token: Some("fixture".into()),
                workspace_authorization: None,
                strict_public_egress: false,
                cached_worker_creation_available: true,
                cached_os: "linux".into(),
                cached_arch: "x86_64".into(),
                cached_status: "active".into(),
                timeout: std::time::Duration::from_secs(2),
            },
            api.workspace_id().to_owned(),
            "http://127.0.0.1:1".into(),
        )
        .unwrap(),
    );
    let request = ExecuteRuntimeCleanupRequest {
        expected_plan_digest: snapshot.digest.clone(),
        worker_target_ids: vec![],
        workdir_target_ids: vec!["workdir:dirty".into()],
        confirm_dirty_discard_target_ids: vec![],
        confirm_unrecorded_discard_target_ids: vec![],
    };
    let batch = dispatch(
        &snapshot,
        &request,
        || WorkerOperationContext::Backend.authorize_workspace(&api),
        &(&api,),
        |&(api,), c, worker, discard, item| {
            Box::pin(remove_worker(
                api,
                &WorkerOperationContext::Backend,
                c,
                worker,
                discard,
                item,
            ))
        },
        |adapter, c, item| Box::pin(remove_workdir(adapter.0, c, item)),
        plan(&api, runtime),
    )
    .await
    .unwrap();
    task.abort();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(batch.results[0].status, "retained");
    assert_eq!(batch.diagnostics[0].code, WORKDIR_OBSERVATION_UNAVAILABLE);
    assert!(batch.plan_after.unwrap().diagnostics.len() > 1);
}

#[tokio::test]
async fn cleanup_discard_requires_a_selected_worker_and_does_not_apply_to_other_workers() {
    let root = tempfile::tempdir().unwrap();
    init_clean_git_workspace(root.path());
    let api = test_api(root.path()).await;
    let worker = stopped_cleanup_target(&api, &root).await;
    let mut snapshot = plan(&api, &worker.runtime_id).await.unwrap();
    let candidate = snapshot
        .workers
        .iter()
        .find(|candidate| candidate.worker_id == worker.worker_id)
        .unwrap()
        .clone();
    let mut other = candidate.clone();
    other.target_id = "other-fixture-worker".into();
    snapshot.workers.push(other.clone());
    let context = WorkerOperationContext::Backend;
    let mut request = ExecuteRuntimeCleanupRequest {
        expected_plan_digest: snapshot.digest.clone(),
        worker_target_ids: vec![candidate.target_id.clone()],
        workdir_target_ids: vec![],
        confirm_dirty_discard_target_ids: vec![],
        confirm_unrecorded_discard_target_ids: vec![other.target_id.clone()],
    };
    let error = dispatch(
        &snapshot,
        &request,
        || context.authorize_workspace(&api),
        &(&api,),
        |_, _, _, _, _| {
            Box::pin(async move { panic!("invalid confirmation must not dispatch any Worker") })
        },
        |adapter, c, item| Box::pin(remove_workdir(adapter.0, c, item)),
        async { panic!("invalid confirmation must not rebuild inventory") },
    )
    .await
    .err()
    .expect("unselected confirmation must be rejected");
    assert!(
        matches!(error.error, Error::RuntimeOperationFailed { code, .. }
        if code == "workspace_cleanup_invalid_discard_confirmation")
    );

    request.worker_target_ids.push(other.target_id.clone());
    let response = dispatch(
        &snapshot,
        &request,
        || context.authorize_workspace(&api),
        &(&api, &other),
        |&(_, other), row, _, discard_unrecorded, item| {
            Box::pin(async move {
                {
                    assert_eq!(discard_unrecorded, row.target_id == other.target_id);
                    worker_result(item, None);
                    Ok(())
                }
            })
        },
        |adapter, c, item| Box::pin(remove_workdir(adapter.0, c, item)),
        async { Ok(snapshot.clone()) },
    )
    .await
    .unwrap();
    assert_eq!(response.results.len(), 2);
}

#[tokio::test]
async fn cleanup_adapter_is_not_called_before_account_and_plan_guards() {
    let runtime = "fixture";
    let worker_id = uuid::Uuid::now_v7().to_string();
    let target_id = format!("worker:{runtime}:{worker_id}");
    let worker = RuntimeWorkerRef::new(runtime, &worker_id);
    let control = WorkerOperationContext::WorkerControl {
        controller: worker.clone(),
    };
    for (case, expected, auth_calls, plan_calls) in [
        ("control", "permission", 0, 0),
        ("revoked", "permission", 1, 0),
        ("stale", "workspace_cleanup_plan_stale", 1, 1),
        ("ambiguous", "input", 1, 1),
        (
            "discard",
            "workspace_cleanup_invalid_discard_confirmation",
            1,
            1,
        ),
        ("blocked", "workspace_cleanup_worker_blocked", 2, 1),
        ("pinned", "workspace_cleanup_worker_pinned", 2, 1),
        ("allowed", "deleted", 3, 2),
    ] {
        let snapshot = RuntimeCleanupPlanResponse {
            workspace_id: "workspace".into(),
            runtime_id: runtime.into(),
            generated_at: "fixture".into(),
            digest: "current".into(),
            workers: vec![CleanupWorkerCandidate {
                target_id: target_id.clone(),
                action: CleanupTargetKind::WorkerDelete,
                worker_id: worker_id.clone(),
                runtime_worker_id: worker_id.clone(),
                runtime_id: runtime.into(),
                removal_operation_id: None,
                reason: "fixture".into(),
                blocking_reason: (case == "blocked").then(|| "fixture blocker".into()),
                pinned: case == "pinned",
                retention_state: "normal".into(),
                linked_workdir_ids: vec![],
                running_linked: false,
                estimated_reclaim_bytes: None,
            }],
            workdirs: vec![],
            diagnostics: vec![],
        };
        let request = ExecuteRuntimeCleanupRequest {
            expected_plan_digest: if case == "stale" {
                "previous".into()
            } else {
                snapshot.digest.clone()
            },
            worker_target_ids: vec![target_id.clone(), target_id.clone()],
            workdir_target_ids: (case == "ambiguous")
                .then(|| target_id.clone())
                .into_iter()
                .collect(),
            confirm_dirty_discard_target_ids: vec![],
            confirm_unrecorded_discard_target_ids: match case {
                "discard" => vec!["some-other-target".into()],
                "allowed" => vec![target_id.clone()],
                _ => vec![],
            },
        };
        let authorizations = std::sync::atomic::AtomicUsize::new(0);
        let observations = std::sync::atomic::AtomicUsize::new(0);
        let ordering = std::sync::atomic::Ordering::Relaxed;
        let response = execute_with(
            runtime,
            &request,
            if case == "control" {
                &control
            } else {
                &WorkerOperationContext::Backend
            },
            || async {
                authorizations.fetch_add(1, ordering);
                if case == "revoked" {
                    Err(Error::WorkspacePermissionDenied("fixture account revoked".into()).into())
                } else {
                    Ok(())
                }
            },
            || async {
                assert!(authorizations.load(ordering) > 0);
                observations.fetch_add(1, ordering);
                Ok(snapshot.clone())
            },
            &(case, &target_id, &worker),
            |&(case, target_id, worker), candidate, resolved, discard, item| {
                Box::pin(async move {
                    assert_eq!(case, "allowed");
                    assert_eq!(&candidate.target_id, target_id);
                    assert_eq!(resolved, worker);
                    assert!(discard);
                    worker_result(item, None);
                    Ok(())
                })
            },
            |_, _, _| panic!("preflight must not dispatch a Workdir"),
        )
        .await;
        assert_eq!(authorizations.load(ordering), auth_calls, "{case}");
        assert_eq!(observations.load(ordering), plan_calls, "{case}");
        match response {
            Ok(batch) => {
                assert_eq!(batch.results.len(), 1);
                assert_eq!(batch.results[0].status, expected);
            }
            Err(error) => match error.error {
                Error::WorkspacePermissionDenied(_) => assert_eq!(expected, "permission"),
                Error::InvalidInput(_) => assert_eq!(expected, "input"),
                Error::RuntimeOperationFailed { code, .. } => assert_eq!(code, expected),
                other => panic!("{case}: {other}"),
            },
        }
    }
}
