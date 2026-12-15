//! Real removal admission, generated Runtime GET and installed Tool. The only
//! Runtime HTTP peer is loopback; count all dispatches, never execute retention.
use super::*;
use crate::hosts::{RemoteRuntimeConfig, RemoteWorkerRuntime};
use protocol::control_failure::RuntimeControlCause as Cause;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

#[derive(Default)]
struct Calls {
    lookup: AtomicUsize,
    inventory: AtomicUsize,
    deletes: AtomicUsize,
    other: AtomicUsize,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn worker_remove_lookup_distinguishes_missing_unobserved_and_denied() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_server_config(temp.path());
    let store = Arc::new(test_control_store(&config));
    seed_test_registered_workspace(store.as_ref(), &config)
        .await
        .unwrap();
    let dispatcher = Arc::new(
        crate::worker_source::EmbeddedServerWorkerMutationDispatcher::new(
            config.clone(),
            store.clone(),
        ),
    );
    let api = WorkspaceApi::new_with_execution_backend_and_broker(
        config,
        store,
        Arc::new(DeterministicExecutionBackend::default()),
        BackendResourceBroker::default(),
        HostExecutors::default(),
        Some(dispatcher.clone()),
    )
    .await
    .unwrap();
    let source = seed_test_orchestrator_as_owner(&api, &[("worker", &["worker.remove"])])
        .worker
        .unwrap();
    let source = RuntimeWorkerRef::new(&source.runtime_id, &source.worker_id);
    let forwarder = worker_runtime::worker_source::RuntimeWorkerMutationForwarder::embedded(
        &source.runtime_id,
        worker_runtime::RuntimeWorkspaceScope::new(TEST_WORKSPACE_ID, "embedded-backend"),
        &source.worker_id,
        dispatcher,
    );
    let target = RuntimeWorkerRef::new("runtime-test", WorkerId::now_v7().to_string());
    register_test_runtime(&api, &target.runtime_id).await;
    let now = now_registry_timestamp();
    api.store
        .upsert_worker_registry(&WorkerRegistryRecord {
            workspace_id: TEST_WORKSPACE_ID.into(),
            worker: target.clone(),
            display_name: "lookup".into(),
            profile: None,
            retention_state: "normal".into(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: now.clone(),
            updated_at: now,
        })
        .unwrap();
    let calls = Arc::new(Calls::default());
    let index = Arc::new(AtomicUsize::new(0));
    let worker = json!({"worker": {
        "worker_ref":{"worker_id":target.worker_id},"worker_id":target.worker_id,
        "status":"stopped","lifecycle":"stopped","execution_metadata_available":true,
        "workspace_id":TEST_WORKSPACE_ID,"profile":{"kind":"builtin","value":"coder"},
        "profile_source":{"id":"fixture","digest":"digest","size_bytes":0,
        "source_graph":{"source_count":0,"total_source_bytes":0,"entrypoints":{},"import_count":0}}
    }})
    .to_string();
    const FOREIGN_SCOPE: &str = "private-canary-other-workspace";
    let router = axum::Router::new().fallback({
        let calls = calls.clone();
        let index = index.clone();
        let path = format!("/v1/workers/{}", target.worker_id);
        move |method: axum::http::Method, uri: axum::http::Uri| {
            let (calls, path, worker) = (calls.clone(), path.clone(), worker.clone());
            let mode = index.load(SeqCst);
            async move {
                if method == axum::http::Method::DELETE {
                    calls.deletes.fetch_add(1, SeqCst);
                    return StatusCode::BAD_REQUEST.into_response();
                }
                if method == axum::http::Method::GET
                    && uri.path() == format!("{path}/retention/inventory")
                {
                    calls.inventory.fetch_add(1, SeqCst);
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                if method != axum::http::Method::GET || uri.path() != path {
                    calls.other.fetch_add(1, SeqCst);
                    return StatusCode::BAD_REQUEST.into_response();
                }
                calls.lookup.fetch_add(1, SeqCst);
                let public = r#"{"error":{"code":"changed","message":"private-canary"}}"#;
                let mut detail: Value = serde_json::from_str(&worker).unwrap();
                if mode == 6 || mode == 7 {
                    let other = json!(WorkerId::now_v7().to_string());
                    detail["worker"]["worker_ref"]["worker_id"] = other.clone();
                    if mode == 6 {
                        detail["worker"]["worker_id"] = other;
                    }
                } else if mode == 8 {
                    detail["worker"]["execution_metadata_available"] = json!(false);
                } else if mode == 9 || mode == 10 {
                    detail["worker"]["workspace_id"] = json!(FOREIGN_SCOPE);
                    if mode == 10 {
                        detail["worker"]["status"] = json!("running");
                        detail["worker"]["lifecycle"] = json!("active");
                    }
                } else if mode == 11 {
                    detail["worker"]
                        .as_object_mut()
                        .unwrap()
                        .remove("workspace_id");
                } else if mode == 12 {
                    detail["worker"]["lifecycle"] = json!("restoring");
                } else if mode == 13 {
                    detail["worker"]["lifecycle"] = json!("active");
                } else if mode == 14 {
                    detail["worker"]["lifecycle"] = json!("recovery_required");
                } else if mode == 15 {
                    detail["worker"]["status"] = json!("running");
                } else if mode == 16 {
                    use workdir::management_failure::{
                        WorkdirManagementFailure, WorkdirManagementOperation,
                        WorkdirManagementReason,
                    };
                    let problem = runtime_api::management_failure::management_problem(
                        WorkdirManagementFailure {
                            operation: WorkdirManagementOperation::Cleanup,
                            reason: WorkdirManagementReason::NotFound,
                        },
                    )
                    .unwrap();
                    assert_eq!(problem.status, 404);
                    return Response::builder()
                        .status(problem.status)
                        .header("content-type", problem.content_type)
                        .body(axum::body::Body::from(problem.body.to_vec()))
                        .unwrap();
                } else if matches!(mode, 17..=19) {
                    if mode != 19 {
                        detail["worker"]["observation"] =
                            json!(runtime_api::WorkerObservationState::Current {
                                state_sequence: 1
                            });
                    }
                    if mode != 18 {
                        detail["worker"]["worker_state"] = json!(protocol::WorkerStateSnapshot {
                            state_sequence: 1,
                            state: protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                                protocol::WorkerRunState::Running
                            )),
                            ..protocol::WorkerStateSnapshot::initial()
                        });
                    }
                    if mode == 18 {
                        detail["worker"]["lifecycle"] = json!("not_started");
                    }
                }
                if let Some(cause) = match mode {
                    20 => Some(Cause::RemovalHeld),
                    21 => Some(Cause::StopTerminatedPersistenceFailed),
                    22 => Some(Cause::PersistenceFailed),
                    23 => Some(Cause::PersistenceOutcomeUnknown),
                    _ => None,
                } {
                    let problem = runtime_api::control_failure::control_problem(cause).unwrap();
                    return Response::builder()
                        .status(problem.status)
                        .header("content-type", problem.content_type)
                        .body(axum::body::Body::from(problem.body.to_vec()))
                        .unwrap();
                }
                let worker = detail.to_string();
                let (status, media, body) = match mode {
                    0 => (404, "application/json", public),
                    1 => (404, "text/html", "<html>private-canary</html>"),
                    2 => (404, "application/json", "{"),
                    3 => return std::future::pending().await,
                    4 => (503, "application/json", public),
                    5 => (403, "application/json", public),
                    _ => (200, "application/json", worker.as_str()),
                };
                Response::builder()
                    .status(status)
                    .header("content-type", media)
                    .body(axum::body::Body::from(body.to_owned()))
                    .unwrap()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    api.runtime.register_or_replace(
        RemoteWorkerRuntime::new(
            RemoteRuntimeConfig::new(&target.runtime_id, "lookup", url, Some("fixture".into()))
                .with_timeout(std::time::Duration::from_millis(750)),
            TEST_WORKSPACE_ID.into(),
            "http://127.0.0.1:8787".into(),
        )
        .unwrap(),
    );
    let remove = || {
        forwarder
            .execute_worker_remove(&target.runtime_id, &target.worker_id, "lookup regression")
            .unwrap()
    };
    let denied = remove();
    assert_eq!(denied.status, 404, "{denied:?}");
    assert!(removal_lookup_failure(&denied).is_none());
    assert!(!denied.body.contains(&target.worker_id));
    assert!(!denied.body.contains("target_lookup"));
    assert_eq!(calls.lookup.load(SeqCst), 0);
    seed_worker_control_grant(&api, &source, &target, "removal-lookup");
    let failures = [
        Cause::WorkerMissing,
        Cause::InvalidResponse,
        Cause::InvalidResponse,
        Cause::TimedOut,
        Cause::RemoteRejected,
        Cause::AuthorizationFailed,
        Cause::InvalidResponse,
        Cause::InvalidResponse,
        Cause::ExecutionUnavailable,
        Cause::InvalidResponse,
        Cause::InvalidResponse,
        Cause::InvalidResponse,
        Cause::ExecutionUnavailable,
        Cause::InvalidResponse,
        Cause::ExecutionUnavailable,
        Cause::InvalidResponse,
        Cause::InvalidResponse, // A Workdir NotFound is not Worker absence.
        Cause::InvalidResponse, // Stopped with current running snapshot.
        Cause::InvalidResponse, // NotStarted claiming a current execution.
        Cause::InvalidResponse, // Stopped with a stray controller snapshot.
        Cause::InvalidResponse, // A GET cannot establish a removal hold.
        Cause::InvalidResponse, // Nor can it prove termination.
        Cause::PersistenceFailed,
        Cause::PersistenceOutcomeUnknown,
    ];
    for (mode, expected) in failures.into_iter().enumerate() {
        index.store(mode, SeqCst);
        let response = remove();
        let lookup =
            removal_lookup_failure(&response).unwrap_or_else(|| panic!("{mode}: {response:?}"));
        assert_eq!(lookup.cause, expected, "{mode}");
        let remote = worker_remove_tool_test::remote(response.clone())
            .await
            .unwrap();
        assert_eq!(removal_lookup_failure(&remote), Some(lookup));
        for result in [response, remote] {
            assert!(!result.body.contains(FOREIGN_SCOPE));
            assert!(!result.body.contains(Cause::RemovalHeld.explanation()));
            assert!(
                !result
                    .body
                    .contains(Cause::StopTerminatedPersistenceFailed.explanation())
            );
            let agen::tool::ToolError::ExecutionFailure(output) =
                worker_remove_tool_test::consume(result).await.unwrap_err()
            else {
                panic!("expected lookup failure")
            };
            assert!(!format!("{output:?}").contains("private-canary"));
            let report: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
            assert_eq!(report["boundary"], "observation");
            assert_eq!(report["failure"]["reason"], expected.reason());
            let context = &report["failure"]["context"];
            assert_eq!(context["operations"][0]["stage"], "target_lookup");
            assert!(context["operations"][0]["operation_ref"].is_null());
            assert_eq!(context["correlation"], lookup.correlation.to_string());
        }
        assert!(
            api.store
                .recover_worker_removal_plan(TEST_WORKSPACE_ID, &target)
                .unwrap()
                .is_none()
        );
        assert_eq!(calls.lookup.load(SeqCst), mode + 1);
        assert_eq!(calls.inventory.load(SeqCst), 0);
        assert_eq!(calls.deletes.load(SeqCst), 0);
        assert_eq!(calls.other.load(SeqCst), 0);
    }

    // Only the retention owner can attest a pre-dispatch hold.
    let held = WorkerRemovalFailure::before_retention_response(
        crate::retention::WorkerRetentionError::Blocked(vec![
            crate::retention::WorkerRemovalBlocker::Hold,
        ]),
    )
    .ok()
    .expect("retention hold response");
    assert!(removal_lookup_failure(&held).is_none());
    worker_remove_tool_test::assert_rejection(held, "removal_held").await;

    // Browser cleanup has a different HTTP adapter from WorkerRemove. Exercise
    // the same lookup with a resolved candidate, not a saved operation retry.
    let candidate = server_api::CleanupWorkerCandidate {
        target_id: "lookup-target".into(),
        action: server_api::CleanupTargetKind::WorkerDelete,
        worker_id: api
            .store
            .worker_resource_key(TEST_WORKSPACE_ID, &target)
            .unwrap()
            .unwrap(),
        runtime_worker_id: target.worker_id.clone(),
        runtime_id: target.runtime_id.clone(),
        removal_operation_id: None,
        reason: "lookup regression".into(),
        blocking_reason: None,
        pinned: false,
        retention_state: "normal".into(),
        linked_workdir_ids: vec![],
        running_linked: false,
        estimated_reclaim_bytes: None,
    };
    let cleanup_cases = [
        (0, Cause::WorkerMissing),
        (1, Cause::InvalidResponse),
        (9, Cause::InvalidResponse),
    ];
    for (offset, (mode, expected)) in cleanup_cases.into_iter().enumerate() {
        index.store(mode, SeqCst);
        let error = WorkerRemovalService::new(&api)
            .execute_cleanup_removal(&candidate)
            .await
            .unwrap_err()
            .into_repository_api_error();
        let projected = api_macros::HttpError::custom_response(&error).unwrap();
        let lookup = server_api::removal_lookup::decode(
            projected.body.as_ref(),
            projected.status,
            projected.content_type,
        )
        .unwrap();
        assert_eq!(lookup.cause, expected);
        assert_eq!(Some(lookup), error.removal_lookup);
        assert!(!String::from_utf8_lossy(projected.body.as_ref()).contains("private-canary"));
        assert_eq!(calls.lookup.load(SeqCst), failures.len() + offset + 1);
        assert_eq!(calls.inventory.load(SeqCst), 0);
        assert_eq!(calls.deletes.load(SeqCst), 0);
        assert_eq!(calls.other.load(SeqCst), 0);
    }

    let total_lookups = failures.len() + cleanup_cases.len() + 1;
    index.store(failures.len(), SeqCst);
    let found = remove();
    assert_eq!(calls.inventory.load(SeqCst), 1, "{found:?}");
    assert_eq!(found.status, 503);
    assert!(removal_lookup_failure(&found).is_none());
    assert_eq!(calls.lookup.load(SeqCst), total_lookups);
    assert_eq!(calls.deletes.load(SeqCst), 0);
    assert_eq!(calls.other.load(SeqCst), 0);
    assert!(
        api.store
            .get_worker_registry(TEST_WORKSPACE_ID, &target)
            .unwrap()
            .is_some()
    );
    assert!(
        api.store
            .recover_worker_removal_plan(TEST_WORKSPACE_ID, &target)
            .unwrap()
            .is_none()
    );
    assert!(
        api.store
            .revoke_worker_control_grant(
                TEST_WORKSPACE_ID,
                "grant-removal-lookup",
                &now_registry_timestamp(),
            )
            .unwrap()
    );
    let revoked = remove();
    assert_eq!(revoked.status, denied.status);
    assert_eq!(revoked.body, denied.body);
    assert_eq!(calls.lookup.load(SeqCst), total_lookups);
    assert_eq!(calls.inventory.load(SeqCst), 1);
    assert_eq!(calls.deletes.load(SeqCst), 0);
    assert_eq!(calls.other.load(SeqCst), 0);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn removal_lookup_legacy_cutover_preserves_observation_before_replacement_job() {
    let temp = tempfile::tempdir().unwrap();
    let (api, _execution) = test_api_with_recording_backend(temp.path()).await;
    register_test_runtime(&api, "runtime-test").await;
    let subject = open_subjektiv_store(&api)
        .unwrap()
        .create_subject(crate::subjektiv::SubjectRole::new("lookup-cutover").unwrap())
        .unwrap();
    let key = format!("{SUBJEKTIV_CONSOLIDATION_SINGLETON_PREFIX}{}", subject.id);
    let db = SqliteWorkspaceStore::open_for_test(&api.config.database_path).unwrap();
    let reservation = db
        .reserve_worker_create(
            TEST_WORKSPACE_ID,
            "runtime-test",
            "lookup-cutover",
            &"f".repeat(64),
            Some(&key),
        )
        .unwrap();
    let target = RuntimeWorkerRef::new("runtime-test", reservation.worker_id.to_string());
    let calls = Arc::new(Calls::default());
    let router=axum::Router::new().fallback({
        let calls=calls.clone();
        let path=format!("/v1/workers/{}",target.worker_id);
        let detail=json!({"worker": {
            "worker_ref":{"worker_id":target.worker_id},"worker_id":target.worker_id,
            "status":"stopped","lifecycle":"stopped","execution_metadata_available":true,
            "workspace_id":TEST_WORKSPACE_ID,"profile":{"kind":"builtin","value":SUBJEKTIV_MEMORY_CONSOLIDATION_PROFILE},
            "profile_source":{"id":"fixture","digest":"digest","size_bytes":0,
            "source_graph":{"source_count":0,"total_source_bytes":0,"entrypoints":{},"import_count":0}}
        }});
        move |method: axum::http::Method, uri:axum::http::Uri| {
            let (calls,path,detail)=(calls.clone(),path.clone(),detail.clone());
            async move {
                if method != axum::http::Method::GET || uri.path()!=path {
                    calls.other.fetch_add(1,SeqCst);
                    return StatusCode::BAD_REQUEST.into_response();
                }
                if calls.lookup.fetch_add(1,SeqCst)<2 {return Json(detail).into_response();}
                (StatusCode::NOT_FOUND,axum::response::Html("private-canary")).into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    api.runtime.register_or_replace(
        RemoteWorkerRuntime::new(
            RemoteRuntimeConfig::new("runtime-test", "lookup", url, Some("fixture".into())),
            TEST_WORKSPACE_ID.into(),
            "http://127.0.0.1:8787".into(),
        )
        .unwrap(),
    );
    let job_count = || {
        db.with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM backend_jobs WHERE workspace_id=?1",
                [TEST_WORKSPACE_ID],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap()
    };
    let before = job_count();
    let error = start_subjektiv_staging_consolidation(
        api.clone(),
        &subject.id,
        None,
        MemoryConsolidateStagingOperation { force: true },
    )
    .await
    .err()
    .expect("lookup must stop cutover");
    assert_eq!(calls.lookup.load(SeqCst), 3, "{}", error.error);
    let error = error.into_repository_api_error();
    let problem = api_macros::HttpError::custom_response(&error).unwrap();
    let lookup = server_api::removal_lookup::decode(
        problem.body.as_ref(),
        problem.status,
        problem.content_type,
    )
    .unwrap();
    assert_eq!(lookup.cause, Cause::InvalidResponse);
    let text = String::from_utf8(problem.body.to_vec()).unwrap();
    assert!(!text.contains("private-canary") && !text.contains("rejected"));
    assert_eq!(calls.other.load(SeqCst), 0);
    assert_eq!(job_count(), before);
    assert!(
        api.store
            .recover_worker_removal_plan(TEST_WORKSPACE_ID, &target)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        api.store
            .current_worker_singleton_owner(TEST_WORKSPACE_ID, &key)
            .unwrap()
            .unwrap()
            .worker,
        target
    );
    peer.abort();
}

#[tokio::test]
async fn removal_lookup_generated_consolidation_client_preserves_problem() {
    let lookup = server_api::removal_lookup::RemovalLookup::new(Cause::TimedOut);
    let router = axum::Router::new().route(
        "/api/w/{workspace_id}/subjektiv/consolidation",
        axum::routing::post(move || async move {
            let problem = server_api::removal_lookup::problem(lookup);
            Response::builder()
                .status(problem.status)
                .header("content-type", problem.content_type)
                .body(axum::body::Body::from(problem.body.to_vec()))
                .unwrap()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = server_api::ServerApiClient::with_client(
        origin.as_str().try_into().unwrap(),
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap(),
    );
    let result = client
        .subjektiv_memory_consolidation(
            TEST_WORKSPACE_ID.into(),
            server_api::MemoryConsolidateStagingRequest { force: false },
        )
        .await;
    peer.abort();
    let Err(server_api::client_support::ClientError::Public { status, error }) = result else {
        panic!("expected the generated client to retain the typed lookup problem");
    };
    assert_eq!(status, 504);
    assert_eq!(error.removal_lookup, Some(lookup));
}
