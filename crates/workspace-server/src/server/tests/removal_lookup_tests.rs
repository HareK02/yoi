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
    freeze: AtomicUsize,
    deletes: AtomicUsize,
    other: AtomicUsize,
}

#[tokio::test]
async fn remote_worker_remove_contradictory_success_is_an_invalid_observation() {
    // Reject both wrong targets and wrong statuses. Send it over loopback
    // so the generated client and Runtime forwarder precede the installed Tool.
    let worker = WorkerId::now_v7().to_string();
    for (status, body) in [
        (
            200,
            json!({"removed":true,"runtime_id":"fixture-runtime","worker_id":WorkerId::now_v7().to_string()}),
        ),
        (
            202,
            json!({"removed":false,"runtime_id":"private-canary","worker_id":worker,"operation_id":"saved-removal","state":"waiting","phase":"input_handoff","cause":"job_pending"}),
        ),
        (
            202,
            json!({"removed":true,"runtime_id":"fixture-runtime","worker_id":worker}),
        ),
        (
            200,
            json!({
                "removed":false,"runtime_id":"fixture-runtime","worker_id":worker,
                "operation_id":"private-canary","state":"waiting","phase":"input_handoff",
                "cause":"job_pending"
            }),
        ),
    ] {
        let response = worker_remove_tool_test::remote(worker::WorkspaceResponse {
            status,
            content_type: Some("application/json".into()),
            body: body.to_string(),
        })
        .await
        .unwrap();
        assert_eq!(response.status, status);
        let agen::tool::ToolError::ExecutionFailure(output) =
            worker_remove_tool_test::consume_for(response, "fixture-runtime", &worker)
                .await
                .unwrap_err()
        else {
            panic!("expected a typed observation failure for HTTP {status}")
        };
        let report: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(report["boundary"], "observation", "HTTP {status}");
        assert_eq!(
            report["failure"]["reason"], "invalid_response",
            "HTTP {status}"
        );
        assert!(!format!("{output:?}").contains("private-canary"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn worker_remove_lookup_distinguishes_missing_unobserved_and_denied() {
    exercise_removal(Scenario::Lookup).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn worker_remove_runtime_refusal_preserves_link_and_historical_evidence() {
    exercise_removal(Scenario::Conflict).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn detach_store_failure_reaches_tool_and_cleanup_with_saved_plan() {
    exercise_removal(Scenario::Detach).await;
}

#[derive(Clone, Copy)]
enum Scenario {
    Lookup,
    Conflict,
    Detach,
}

async fn exercise_removal(scenario: Scenario) {
    let provide_inventory = !matches!(scenario, Scenario::Lookup);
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
    let source = seed_test_orchestrator_as_owner(
        &api,
        &[("worker", &["worker.remove", "worker.workdir_connections"])],
    )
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
        move |request: axum::extract::Request| {
            let (calls, path, worker) = (calls.clone(), path.clone(), worker.clone());
            let mode = index.load(SeqCst);
            async move {
                let method = request.method().clone();
                let uri = request.uri().clone();
                if method == axum::http::Method::POST
                    && uri.path() == format!("{path}/retention/freeze")
                {
                    calls.freeze.fetch_add(1, SeqCst);
                    if matches!(scenario, Scenario::Conflict) {
                        let problem = runtime_api::control_failure::control_problem(
                            Cause::RecordingExecutionUnconfirmed,
                        ).unwrap();
                        return Response::builder()
                            .status(problem.status)
                            .header("content-type", problem.content_type)
                            .body(axum::body::Body::from(problem.body.to_vec()))
                            .unwrap();
                    }
                    let bytes = axum::body::to_bytes(request.into_body(), 64 * 1024).await.unwrap();
                    let expected: runtime_api::WorkerRetentionExecutionRequest =
                        serde_json::from_slice(&bytes).unwrap();
                    return Json(runtime_api::WorkerRemovalFreeze {
                        operation_id: expected.operation_id,
                        input_fingerprint: expected.input_fingerprint,
                        workspace_id: expected.workspace_id,
                        source_runtime_id: expected.source_runtime_id,
                        worker_id: expected.worker_id,
                        members: vec![runtime_api::WorkerRemovalSessionMember {
                            session_id: session_store::new_session_id(),
                            active_segment_id: None,
                            materialized: false,
                            end: Default::default(),
                            descriptors: Vec::new(),
                        }],
                    }).into_response();
                }
                if method == axum::http::Method::DELETE {
                    calls.deletes.fetch_add(1, SeqCst);
                    return StatusCode::BAD_REQUEST.into_response();
                }
                if method == axum::http::Method::GET
                    && uri.path() == format!("{path}/retention/inventory")
                {
                    calls.inventory.fetch_add(1, SeqCst);
                    if provide_inventory {
                        return Json(json!({"worker_id":path.rsplit('/').next().unwrap(),"workspace_id":TEST_WORKSPACE_ID,"runtime_id":"runtime-test", "session_id":null,"segment_ids":[],"session_bytes":0,"diagnostics_bytes":0})).into_response();
                    }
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
    if provide_inventory {
        api.store
            .create_worker_control_grant(&WorkerControlGrantRecord {
                workspace_id: TEST_WORKSPACE_ID.into(),
                grant_id: "grant-removal-lookup".into(),
                controller: source.clone(),
                subject: target.clone(),
                relation: "spawned".into(),
                origin: "test".into(),
                permissions: vec!["remove".into(), "workdir_connections".into()],
                operation_id: "removal-lookup".into(),
                created_at: now_registry_timestamp(),
                revoked_at: None,
            })
            .unwrap();
        index.store(100, SeqCst);
        if matches!(scenario, Scenario::Detach) {
            detach_store(&api, &source, &target, remove, &candidate).await;
        } else {
            managed_conflict(&api, &source, &target, remove).await;
        }
        assert!(calls.freeze.load(SeqCst) >= 1);
        assert_eq!(calls.deletes.load(SeqCst), 0);
        assert_eq!(calls.other.load(SeqCst), 0);
        server.abort();
        return;
    }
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
    let cleanup_cases = [
        (0, Cause::WorkerMissing),
        (1, Cause::InvalidResponse),
        (9, Cause::InvalidResponse),
    ];
    for (offset, (mode, expected)) in cleanup_cases.into_iter().enumerate() {
        index.store(mode, SeqCst);
        let error = WorkerRemovalService::new(&api)
            .execute_cleanup_removal(&candidate, false)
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

// Only the external Runtime is simulated. The saved journal, fences, plan,
// caller checks and error projections (including the generated client) are real.
async fn managed_conflict(
    api: &WorkspaceApi,
    source: &RuntimeWorkerRef,
    target: &RuntimeWorkerRef,
    remove: impl Fn() -> worker::WorkspaceResponse,
) {
    use server_api::worker_workdirs::{
        ChangeCheckpoint, ManagedWorkerWorkdirTarget, RemovalCheckpoint, WorkdirEvidenceRequest,
    };
    seed_cleanup_workdir(api, "refused-dir", "present", "clean");
    let link = api
        .store
        .attach_worker_workdir(&WorkerWorkdirLinkRecord {
            connection_id: String::new(),
            workspace_id: TEST_WORKSPACE_ID.into(),
            worker: target.clone(),
            workdir_id: "refused-dir".into(),
            alias: "source".into(),
            capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            linked_at: now_registry_timestamp(),
            unlinked_at: None,
        })
        .unwrap();
    let context = WorkerOperationContext::WorkerControl {
        controller: source.clone(),
    };
    let identity = ManagedWorkerWorkdirTarget {
        runtime_id: target.runtime_id.clone(),
        worker_id: target.worker_id.clone(),
    };
    let request = json!({"operation_id":"private-change", "target":identity, "alias":"source", "expected_connection":null, "desired":null});
    let child = json!({"request_id":"private-binding","expected_generation":"secret-generation","logical_workdir_attachments":[]});
    let namespace = serde_json::to_string(&protocol::AuthenticatedInputSource::Worker {
        runtime_id: source.runtime_id.clone(),
        worker_id: source.worker_id.clone(),
    })
    .unwrap();
    api.config_store.with_conn(|conn| {
        conn.execute("INSERT INTO managed_worker_workdir_operations(workspace_id,operation_id,source_namespace,request_json,runtime_request_json,state_json) VALUES (?1,'private-change',?2,?3,?4,?5)",
            rusqlite::params![TEST_WORKSPACE_ID, namespace,request.to_string(),child.to_string(),json!({"state":"settling","connection":null}).to_string()])?;
        Ok(())
    }).unwrap();
    let response = remove();
    let remote = worker_remove_tool_test::remote(response.clone())
        .await
        .unwrap();
    for result in [response, remote] {
        let error_contract::DecodeFailure::Known(problem) =
            error_contract::problem::decode_problem_details::<Cause>(
                result.body.as_bytes(),
                result.status,
                result.content_type.as_deref().unwrap_or(""),
                &server_api::control_failure::ControlBoundary,
                error_contract::Budget::new(16384, 16384),
            )
        else {
            panic!("expected a typed Runtime freeze refusal: {result:?}");
        };
        assert_eq!(*problem.facts().cause(), Cause::RemovalBlocked);
        assert!(!result.body.contains("private-"));
    }
    let saved = api
        .config_store
        .recover_worker_removal_plan(TEST_WORKSPACE_ID, target)
        .unwrap()
        .unwrap();
    let operation_id = saved.operation_id;
    assert_eq!(
        api.store
            .list_worker_workdir_links(TEST_WORKSPACE_ID, target)
            .unwrap(),
        vec![link]
    );
    assert!(
        api.store
            .get_worker_registry(TEST_WORKSPACE_ID, target)
            .unwrap()
            .is_some()
    );
    let check = |req| managed_workdirs::read_evidence(api, &context, req);
    let current = check(WorkdirEvidenceRequest::Removal {
        target: identity.clone(),
        removal_operation_id: operation_id.clone(),
        correlation: None,
    })
    .await
    .unwrap();
    assert!(current.change.is_none());
    let removal = current.removal.unwrap();
    assert_eq!(removal.plan, RemovalCheckpoint::Executing);
    assert!(removal.recorded_conflict.is_none());
    let legacy_correlation = "01968f08-2122-7000-8000-000000000002";
    api.config_store.with_conn(|conn| {
        conn.execute(
            "INSERT INTO worker_retention_audit_events(event_id,operation_id,workspace_id,event_kind,detail,created_at)
             VALUES(?1,?2,?3,'managed_workdir_conflict',?4,?5)",
            rusqlite::params![legacy_correlation,operation_id,TEST_WORKSPACE_ID,
                json!({"stage":"prepare", "change_operation_id":"private-change"}).to_string(),now_registry_timestamp()],
        )?;
        Ok(())
    }).unwrap();
    let query = WorkdirEvidenceRequest::Removal {
        target: identity.clone(),
        removal_operation_id: operation_id.clone(),
        correlation: Some(legacy_correlation.into()),
    };
    let saved = check(query.clone()).await.unwrap();
    let body = serde_json::to_string(&saved).unwrap();
    assert!(!body.contains("private-binding") && !body.contains("secret-generation"));
    let removal = saved.removal.unwrap();
    assert_eq!(removal.plan, RemovalCheckpoint::Executing);
    assert_eq!(
        removal.recorded_conflict.unwrap().correlation,
        legacy_correlation
    );
    let change = saved.change.unwrap();
    assert_eq!(change.change_operation_id, "private-change");
    assert_eq!(
        change.checkpoint,
        ChangeCheckpoint::AppliedReleaseUnconfirmed
    );
    let by_change = WorkdirEvidenceRequest::Change {
        target: identity,
        change_operation_id: change.change_operation_id.clone(),
    };
    assert_eq!(check(by_change.clone()).await.unwrap().change, Some(change));
    let set_state = |state: Value| {
        api.config_store.with_conn(|conn| {
        conn.execute("UPDATE managed_worker_workdir_operations SET state_json=?1 WHERE workspace_id=?2 AND operation_id='private-change'",rusqlite::params![state.to_string(),TEST_WORKSPACE_ID])?;
        Ok(())
    }).unwrap()
    };
    for (state, expected) in [
        (
            json!({"state":"applied","connection":null}),
            ChangeCheckpoint::AppliedReleaseConfirmed,
        ),
        (
            json!({"state":"failed","reason":"secret"}),
            ChangeCheckpoint::NotApplied,
        ),
        (
            json!({"state":"unknown","reason":"secret"}),
            ChangeCheckpoint::ApplicationUnknown,
        ),
        (
            json!({"state":"accepted"}),
            ChangeCheckpoint::AcceptedApplicationUnconfirmed,
        ),
    ] {
        set_state(state);
        let linked = check(query.clone()).await.unwrap().change.unwrap();
        assert_eq!(linked.checkpoint, expected);
        assert!(
            linked.runtime_observation.is_none(),
            "removal references never probe a Runtime child"
        );
    }
    api.config_store.with_conn(|conn| {
        conn.execute("UPDATE managed_worker_workdir_operations SET source_namespace='other-owner' WHERE workspace_id=?1",[TEST_WORKSPACE_ID])?;
        Ok(())
    }).unwrap();
    let redacted = check(query.clone()).await.unwrap();
    assert!(redacted.change.is_none() && redacted.removal.is_some());
    assert!(check(by_change).await.unwrap().change.is_none());
    api.store
        .revoke_worker_control_grant(
            TEST_WORKSPACE_ID,
            "grant-removal-lookup",
            &now_registry_timestamp(),
        )
        .unwrap();
    assert!(check(query).await.is_err());
}

async fn detach_store(
    api: &WorkspaceApi,
    source: &RuntimeWorkerRef,
    target: &RuntimeWorkerRef,
    remove: impl Fn() -> worker::WorkspaceResponse,
    candidate: &server_api::CleanupWorkerCandidate,
) {
    use protocol::control_failure::RemovalConflictStage;
    seed_cleanup_workdir(api, "fixture-dir", "present", "clean");
    api.store
        .attach_worker_workdir(&WorkerWorkdirLinkRecord {
            connection_id: String::new(),
            workspace_id: TEST_WORKSPACE_ID.into(),
            worker: target.clone(),
            workdir_id: "fixture-dir".into(),
            alias: "source".into(),
            capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            linked_at: now_registry_timestamp(),
            unlinked_at: None,
        })
        .unwrap();
    api.config_store.with_conn(|conn| {
        conn.execute_batch("CREATE TRIGGER fail_fixture_detach BEFORE UPDATE OF unlinked_at ON worker_workdir_links BEGIN SELECT RAISE(ABORT,'private-detach'); END;")?;
        Ok(())
    }).unwrap();
    let response = remove();
    assert_eq!(response.status, 503, "{response:?}");
    let attempt = removal_attempt(&response).expect("typed detach failure");
    assert_eq!(attempt.stage, RemovalConflictStage::Detach);
    assert_eq!(attempt.cause, Cause::RemovalStoreUnavailable);
    assert_eq!(attempt.worker_id.to_string(), target.worker_id);
    let remote = worker_remove_tool_test::remote(response.clone())
        .await
        .unwrap();
    for result in [response, remote] {
        assert_eq!(removal_attempt(&result), Some(attempt.clone()));
        assert!(!result.body.contains("private-detach"));
        let agen::tool::ToolError::ExecutionFailure(output) =
            worker_remove_tool_test::consume_for(result, &target.runtime_id, &target.worker_id)
                .await
                .unwrap_err()
        else {
            panic!("expected Tool failure")
        };
        let report: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
        assert_eq!(report["boundary"], "observation");
        let failure = &report["failure"];
        assert_eq!(failure["reason"], "removal_store_unavailable");
        assert_eq!(failure["context"]["operations"][0]["stage"], "detach");
        assert_eq!(
            failure["context"]["operations"][0]["operation_ref"],
            attempt.operation_id
        );
    }
    use server_api::worker_workdirs::{
        ManagedWorkerWorkdirTarget, RemovalCheckpoint, WorkdirEvidenceRequest,
    };
    let evidence = managed_workdirs::read_evidence(
        api,
        &WorkerOperationContext::WorkerControl {
            controller: source.clone(),
        },
        WorkdirEvidenceRequest::Removal {
            target: ManagedWorkerWorkdirTarget {
                runtime_id: target.runtime_id.clone(),
                worker_id: target.worker_id.clone(),
            },
            removal_operation_id: attempt.operation_id.clone(),
            correlation: attempt.correlation.map(|id| id.to_string()),
        },
    )
    .await
    .unwrap();
    let saved = evidence.removal.unwrap();
    assert_eq!(saved.plan, RemovalCheckpoint::Failed);
    assert_eq!(saved.removal_operation_id, attempt.operation_id);
    assert!(saved.recorded_conflict.is_none() && evidence.change.is_none());
    let mut resume = candidate.clone();
    resume.removal_operation_id = Some(attempt.operation_id.clone());
    let error = WorkerRemovalService::new(api)
        .execute_cleanup_removal(&resume, false)
        .await
        .unwrap_err()
        .into_repository_api_error();
    let problem = api_macros::HttpError::custom_response(&error).unwrap();
    let browser = server_api::removal_lookup::decode_attempt(
        &problem.body,
        problem.status,
        problem.content_type,
    )
    .expect("cleanup must preserve detach evidence");
    assert_eq!(browser.operation_id, attempt.operation_id);
    assert_eq!(browser.cause, attempt.cause);
    assert_eq!(browser.stage, attempt.stage);
    assert_ne!(browser.correlation, attempt.correlation);
    api.config_store.with_conn(|conn| {
        let category: String = conn.query_row("SELECT failure_category FROM worker_removal_operations WHERE operation_id=?1 AND state='failed'", [&attempt.operation_id],|row| row.get(0))?;
        assert_eq!(category,"workdir_attachment_release_failed");
        Ok(())
    }).unwrap();
}
