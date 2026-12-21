//! Restore entry -> real SQLite attachment registry -> embedded Runtime restore
//! coordination. Only execution is deterministic; Workdir providers are absent.
//! This suite covers restore preparation, not HTTP authentication or model turns.

use super::*;

async fn create_restore_worker(api: &WorkspaceApi) -> RuntimeWorkerRef {
    let Json(created) = create_workspace_worker_as_owner(
        State(api.clone()),
        HeaderMap::new(),
        Json(CreateWorkspaceWorkerRequest {
            runtime_id: EMBEDDED_WORKER_RUNTIME_ID.into(),
            display_name: "Restore without providers".into(),
            singleton_key: None,
            profile: Some("builtin:coder".into()),
            initial_submit: Vec::new(),
            workdir_attachments: Vec::new(),
            feature_connections: Default::default(),
            control_operation_id: Some(uuid::Uuid::now_v7().to_string()),
            authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: None,
            },
        }),
    )
    .await
    .unwrap();
    RuntimeWorkerRef::new(&created.runtime_id, &created.worker_id)
}

#[tokio::test]
async fn restore_keeps_offline_external_and_unmaterialized_repository_attachments() {
    let temp = tempfile::tempdir().unwrap();
    init_clean_git_workspace(temp.path());
    let (api, execution) = test_api_with_recording_backend(temp.path()).await;
    execution.accept_restores();
    let worker = create_restore_worker(&api).await;
    let grant = ExternalWorkdirGrantRecord {
        grant_id: "restore-external-grant".into(),
        workspace_id: TEST_WORKSPACE_ID.into(),
        workdir_id: "restore-external".into(),
        provider_instance_id: "offline-provider".into(),
        session_credential_digest: Some(crate::auth::token_hash(&"a".repeat(64))),
        reconnect_deadline_at: Some((Utc::now() + Duration::seconds(120)).to_rfc3339()),
        display_name: "Offline external".into(),
        permissions: "read_only".into(),
        created_by: test_browser_request_actor().account_id,
        created_at: TEST_CREATED_AT.into(),
        expires_at: None,
        generation: 1,
        status: "pending".into(),
        updated_at: TEST_CREATED_AT.into(),
    };
    for (alias, workdir_id, source) in [
        (
            "external",
            grant.workdir_id.as_str(),
            WorkdirRegistrySource::ExternalGrant {
                grant_id: grant.grant_id.clone(),
            },
        ),
        (
            "repository",
            "restore-missing-repository",
            WorkdirRegistrySource::Repository {
                runtime_id: EMBEDDED_WORKER_RUNTIME_ID.into(),
                repository_id: test_repository_id(&api),
            },
        ),
    ] {
        let record = WorkdirRegistryRecord {
            workspace_id: TEST_WORKSPACE_ID.into(),
            workdir_id: workdir_id.into(),
            display_name: Some(alias.into()),
            source,
            creation_selector: None,
            creation_ref: None,
            creation_tree: None,
            current_selector: None,
            current_ref: None,
            current_tree: None,
            observed_at_epoch_seconds: None,
            materialization_status: "not_found".into(),
            cleanliness: "unknown".into(),
            created_at: TEST_CREATED_AT.into(),
            updated_at: TEST_CREATED_AT.into(),
        };
        if alias == "external" {
            api.store
                .create_external_workdir_grant(&grant, &record)
                .unwrap();
            assert!(
                api.store
                    .activate_external_workdir_grant(
                        TEST_WORKSPACE_ID,
                        &grant.grant_id,
                        &grant.provider_instance_id,
                        1,
                        TEST_CREATED_AT,
                    )
                    .unwrap()
            );
        } else {
            api.store.upsert_workdir_registry(&record).unwrap();
        }
        api.store
            .attach_worker_workdir(&WorkerWorkdirLinkRecord {
                connection_id: String::new(),
                workspace_id: TEST_WORKSPACE_ID.into(),
                worker: worker.clone(),
                workdir_id: workdir_id.into(),
                alias: alias.into(),
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
                linked_at: TEST_CREATED_AT.into(),
                unlinked_at: None,
            })
            .unwrap();
    }
    let links = api
        .store
        .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
        .unwrap();
    api.runtime
        .stop_worker(
            &worker,
            WorkerLifecycleRequest {
                stop_intent: None,
                reason: None,
            },
        )
        .unwrap();
    let result = api
        .restore_workspace_worker(
            &worker,
            server_api::WorkerRestoreRequest {
                expected_observation_token: api
                    .runtime
                    .worker(&worker)
                    .unwrap()
                    .restore_observation_token
                    .unwrap(),
                request_id: uuid::Uuid::now_v7().to_string(),
            },
        )
        .unwrap();
    assert_eq!(result.state, server_api::WorkerRestoreState::Accepted);
    let attachments = restore_logical_workdir_attachments(&api, &worker).unwrap();
    assert_eq!(attachments.len(), 2);
    assert!(
        attachments
            .iter()
            .any(|attachment| attachment.alias.as_str() == "external"
                && attachment.working_directory_id == grant.workdir_id)
    );
    assert!(
        attachments
            .iter()
            .any(|attachment| attachment.alias.as_str() == "repository"
                && attachment.working_directory_id == "restore-missing-repository")
    );
    assert_eq!(
        api.store
            .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
            .unwrap(),
        links
    );
    let lock = current_worker_session_lock(&api, &worker);
    let guard = Arc::new(lock.lock_owned().await);
    for link in &links {
        let error = open_current_worker_workdir_session_locked(&api, &worker, link, &guard)
            .await
            .unwrap_err();
        match link.alias.as_str() {
            "external" => assert!(matches!(
                error,
                Error::RuntimeOperationFailed { code, .. }
                    if code == "external_workdir_provider_connection_missing"
            )),
            "repository" => assert!(matches!(
                error,
                Error::WorkdirSessionOpenFailed { transport, .. }
                    if transport.code == workdir::http::WorkdirTransportErrorCode::Unavailable
            )),
            alias => panic!("unexpected attachment: {alias}"),
        }
    }
    assert_eq!(
        api.store
            .list_worker_workdir_links(TEST_WORKSPACE_ID, &worker)
            .unwrap(),
        links
    );
    api.runtime
        .stop_worker(
            &worker,
            WorkerLifecycleRequest {
                stop_intent: None,
                reason: None,
            },
        )
        .unwrap();
}

#[tokio::test]
async fn durable_managed_intent_blocks_new_and_owned_restore_before_execution() {
    use crate::store::managed_workdirs::{
        ManagedWorkdirOperationRecord, ManagedWorkdirOperationStore,
    };
    use server_api::worker_workdirs::{
        ManagedWorkerWorkdirMutationRequest, ManagedWorkerWorkdirOperation,
        ManagedWorkerWorkdirOperationState, ManagedWorkerWorkdirTarget,
    };

    for retain_preparation in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        init_clean_git_workspace(temp.path());
        let (api, execution) = test_api_with_recording_backend(temp.path()).await;
        execution.accept_restores();
        let worker = create_restore_worker(&api).await;
        api.runtime
            .stop_worker(
                &worker,
                WorkerLifecycleRequest {
                    stop_intent: None,
                    reason: None,
                },
            )
            .unwrap();
        let request = server_api::WorkerRestoreRequest {
            expected_observation_token: api
                .runtime
                .worker(&worker)
                .unwrap()
                .restore_observation_token
                .unwrap(),
            request_id: "restore-with-pending-connection".into(),
        };
        if retain_preparation {
            // A previous caller retained preparation but has not dispatched
            // execution. Recovery must not reuse it across a new pending fence.
            let (result, preparation) = api
                .runtime
                .coordinate_worker_restore(
                    &worker,
                    runtime_api::WorkerRestoreCoordinationRequest {
                        expected_observation_token: request.expected_observation_token.clone(),
                        request_id: request.request_id.clone(),
                        preparation: Some(runtime_api::WorkerRestorePreparation {
                            workspace_api: Some(
                                runtime_contract_restore(api.workspace_api_ref(&worker.runtime_id))
                                    .unwrap(),
                            ),
                            workdir_attachments: Some(Vec::new()),
                            repository_access: Vec::new(),
                            repository_access_workdirs: Vec::new(),
                        }),
                    },
                )
                .unwrap();
            assert!(result.is_none());
            assert!(preparation.is_some());
        }
        let pending = ManagedWorkdirOperationRecord {
            operation: ManagedWorkerWorkdirOperation {
                failure: None,
                runtime_observation: None,
                current_connection: None,
                workspace_id: TEST_WORKSPACE_ID.into(),
                request: ManagedWorkerWorkdirMutationRequest {
                    operation_id: "pending-connection-before-reserve".into(),
                    target: ManagedWorkerWorkdirTarget {
                        runtime_id: worker.runtime_id.clone(),
                        worker_id: worker.worker_id.clone(),
                    },
                    alias: "source".into(),
                    expected_connection: None,
                    desired: None,
                },
                state: ManagedWorkerWorkdirOperationState::Accepted,
            },
            source_namespace: "authenticated-manager".into(),
            runtime_request: runtime_api::WorkerWorkdirAttachmentsOperationRequest {
                request_id: "connection-runtime-child".into(),
                expected_generation: "observed-generation".into(),
                logical_workdir_attachments: Vec::new(),
            },
        };
        assert!(
            api.config_store
                .accept_managed_workdir_operation(&pending)
                .unwrap()
        );
        let before = execution.restore_operations.lock().unwrap().clone();
        let error = api.restore_workspace_worker(&worker, request).unwrap_err();
        assert!(
            matches!(error.error, Error::WorkdirAttachmentConflict(_)),
            "{error:?}"
        );
        assert_eq!(
            *execution.restore_operations.lock().unwrap(),
            before,
            "pending intent must be rejected before Restore effects, including an empty binding set"
        );
        assert_eq!(
            api.config_store
                .managed_workdir_operation(
                    TEST_WORKSPACE_ID,
                    &pending.source_namespace,
                    &pending.operation.request,
                )
                .unwrap(),
            Some(pending)
        );
    }
}

// Real embedded Runtime guard -> SQLite parent -> installed Status Tool.
// Substitute the Controller and the Tool's response transport. Signed caller
// and grant changes are covered in managed_workdirs_connected_tests.
#[tokio::test]
async fn managed_workdir_evidence_uses_embedded_receipts_without_settlement_or_redispatch() {
    use runtime_api::WorkerWorkdirRouteReservationOutcome::{Rejected, Reserved};
    use server_api::worker_workdirs::*;
    for (result, fail, checkpoint) in [
        (Rejected, false, "application_unknown"),
        (Rejected, false, "not_applied"),
        (Reserved, true, "applied_release_unconfirmed"),
        (Reserved, false, "applied_release_confirmed"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        init_clean_git_workspace(dir.path());
        let (api, execution) = test_api_with_recording_backend(dir.path()).await;
        let worker = create_restore_worker(&api).await;
        *execution.route_result.lock().unwrap() = Some(result);
        execution
            .fail_settlement
            .store(fail, std::sync::atomic::Ordering::SeqCst);
        let target = ManagedWorkerWorkdirTarget {
            runtime_id: worker.runtime_id.clone(),
            worker_id: worker.worker_id.clone(),
        };
        let request = ManagedWorkerWorkdirMutationRequest {
            operation_id: "change".into(),
            target: target.clone(),
            alias: "checkout".into(),
            desired: None,
            expected_connection: None,
        };
        let rejection_lost = checkpoint == "application_unknown";
        if rejection_lost {
            api.config_store.with_conn(|conn| {
                conn.execute_batch("CREATE TRIGGER reject_write BEFORE UPDATE OF state_json ON managed_worker_workdir_operations WHEN json_extract(NEW.state_json,'$.state')='failed' BEGIN SELECT RAISE(ABORT,'private-reject'); END;")?;
                Ok(())
            }).unwrap();
        }
        let mut saved = managed_workdirs::mutate_managed_worker_workdir(
            api.clone(),
            WorkerOperationContext::Backend,
            api.config_store.clone(),
            request.clone(),
        )
        .await
        .unwrap();
        let failure = saved.failure.take();
        if fail {
            assert_eq!(failure.unwrap().stage, ChangeStage::Settlement);
        } else {
            if result == Rejected {
                assert_eq!(
                    failure.unwrap().confirmed,
                    Some(RuntimeCheckpoint::ReservationRejected)
                );
            } else {
                assert!(failure.is_none());
            }
            api.runtime
                .stop_worker(
                    &worker,
                    WorkerLifecycleRequest {
                        stop_intent: None,
                        reason: None,
                    },
                )
                .unwrap();
        }
        *execution.route_result.lock().unwrap() = None;
        let query = WorkdirEvidenceRequest::Change {
            target,
            change_operation_id: request.operation_id.clone(),
        };
        let evidence =
            managed_workdirs::read_evidence(&api, &WorkerOperationContext::Backend, query.clone())
                .await
                .unwrap();
        let body = serde_json::to_string(&evidence).unwrap();
        assert!(!body.contains("private-") && !body.contains("generation"));
        let out = worker_remove_tool_test::consume_tool(
            worker::WorkspaceResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body,
            },
            "WorkerWorkdirStatus",
            serde_json::to_value(query).unwrap(),
        )
        .await
        .unwrap();
        let visible: Value = serde_json::from_str(out.content.as_deref().unwrap()).unwrap();
        let change = &visible["change"];
        assert_eq!(change["checkpoint"], checkpoint, "{visible}");
        if rejection_lost {
            assert_eq!(
                change["runtime_observation"]["checkpoint"],
                "reservation_rejected"
            );
        } else {
            assert!(change.get("runtime_observation").is_none());
        }
        assert!(change.get("failure").is_none());
        let status = managed_workdirs::managed_worker_workdir_status(
            &api,
            &WorkerOperationContext::Backend,
            api.config_store.clone(),
            request,
        )
        .await
        .unwrap();
        assert_eq!(status, Some(saved));
    }
}
