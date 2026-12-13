//! Public owner creation -> signed Runtime -> standard Profile Controller -> real
//! Workdir tools. Only the model stream is scripted. The Subject provider's schema
//! is made unavailable in the isolated fixture; core storage/config stay real.
use super::super::core_worker_creation_tests::configure_worker_default;
use super::*;

#[path = "ordinary_account_acceptance_tests.rs"]
mod ordinary_account_acceptance;
#[path = "ordinary_unbound_acceptance_tests.rs"]
mod ordinary_unbound_acceptance;

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn account_default_runs_standard_profile_without_subject_provider_and_empty_stays_denied() {
    use worker_runtime::working_directory::WorkingDirectoryMaterializer;

    let (completed, mut completion) = tokio::sync::mpsc::channel(4);
    let harness = ConnectedWorkerHarness::start(ConnectedAuthorizationModel { completed }).await;
    let api = &harness.api;
    configure_worker_default(
        api,
        "configure-core-reader",
        r#"{
            sets = [{ id = "core-reader"; namespaces = [{ namespace = "filesystem"; keys = ["filesystem.read"]; }]; }];
            worker_default = { sets = ["core-reader"]; };
        }"#,
    );
    let (status, workdir) = harness.human(
        reqwest::Method::POST,
        &format!("/api/w/{TEST_WORKSPACE_ID}/working-directories"),
        json!({"runtime_id":CONNECTED_RUNTIME, "repository_key":"test-repository", "selector":"HEAD", "operation_id":"core-reader-workdir"}),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{workdir}");
    let workdir_id = workdir["item"]["working_directory_id"].as_str().unwrap();
    let materialization = harness
        .materializer
        .bind_working_directory(workdir_id, None)
        .unwrap();
    let readme = materialization.root().join("README.md");

    let subject_database = api
        .feature_storage
        .open(&api.subjektiv_registration)
        .unwrap();
    subject_database
        .with_connection(|conn| {
            let subjects: i64 =
                conn.query_row("SELECT count(*) FROM subjects", [], |row| row.get(0))?;
            assert_eq!(subjects, 0, "ordinary creation needs no dummy Subject");
            conn.execute_batch("ALTER TABLE store_scope RENAME TO unavailable_subject_scope")?;
            Ok(())
        })
        .unwrap();
    assert!(
        open_subjektiv_store(api).is_err(),
        "the Subject provider really is unavailable"
    );

    let path = format!("/api/w/{TEST_WORKSPACE_ID}/workers");
    let request = json!({
        "runtime_id":CONNECTED_RUNTIME, "display_name":"Core reader", "profile":"builtin:coder",
        "initial_submit":[{"kind":"text", "content":"Read README.md then attempt Write."}],
        "workdir_attachments":[{"alias":"workdir", "working_directory_id":workdir_id}],
        "control_operation_id":"core-reader-once", "feature_connections":[],
        "authorization":{"kind":"assignment"}
    });
    let (status, created) = harness
        .human(reqwest::Method::POST, &path, request.clone())
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{created}; Runtime: {:?}",
        harness.runtime_errors.lock().unwrap()
    );
    let worker = RuntimeWorkerRef::new(
        created["runtime_id"].as_str().unwrap(),
        created["worker_id"].as_str().unwrap(),
    );
    let saved = api
        .config_store
        .core_worker_execution_grant(TEST_WORKSPACE_ID, &worker.runtime_id, &worker.worker_id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.profile, "builtin:coder");
    assert!(matches!(
        &saved.source,
        server_api::authorization::CoreWorkerGrantSource::Account { .. }
    ));
    assert!(
        api.store
            .retained_worker_singleton_lease(TEST_WORKSPACE_ID, &worker)
            .unwrap()
            .is_none()
    );
    assert!(!subject_authorization::has_subject_authority(api, &worker).unwrap());
    // Completion must not add a Subject-storage dependency to an Account root.
    // The callback still uses the live checker; classification is not permission.
    let can_read = mr_publication::with_completion_authority(api, &worker, |authority| {
        subject_authorization::authorize_scope(
            authority,
            &worker,
            &server_api::authorization::OperationAuthorizationRequest {
                operation: "filesystem.read".into(),
                resource: server_api::authorization::PermissionResource::Workdir {
                    working_directory_id: workdir_id.into(),
                    path: "README.md".into(),
                    recursive: false,
                },
            },
        )
    })
    .expect("Account completion authority is independent of the unavailable Subject provider");
    assert!(can_read.is_some());
    let plugin_identity = subject_authorization::plugin_execution_identity(api, &worker).unwrap();
    assert_eq!(
        plugin_identity.principal_id,
        format!("worker:{}/{}", worker.runtime_id, worker.worker_id)
    );
    assert!(plugin_identity.delegation_id.is_none());
    let results = tokio::time::timeout(std::time::Duration::from_secs(45), completion.recv())
        .await
        .expect("real Controller completion")
        .unwrap();
    let read = results
        .iter()
        .find(|(id, _, _)| id == "connected-read")
        .unwrap();
    assert!(!read.1 && read.2.contains("clean"), "{read:?}");
    let write = results
        .iter()
        .find(|(id, _, _)| id == "connected-write")
        .unwrap();
    assert!(
        write.1,
        "standard Profile must not mint write authority: {write:?}"
    );
    assert_eq!(fs::read_to_string(&readme).unwrap(), "clean\n");
    for (operation, expected) in [
        ("filesystem.read", StatusCode::OK),
        ("filesystem.write", StatusCode::FORBIDDEN),
    ] {
        assert!(
            harness
                .authorizations
                .lock()
                .unwrap()
                .iter()
                .any(|(input, status)| { input["operation"] == operation && *status == expected }),
            "signed operation {operation} must reach its current Host check"
        );
    }

    configure_worker_default(api, "clear-core-default", "{ worker_default = {}; }");
    let (status, replay) = harness
        .human(reqwest::Method::POST, &path, request.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["worker_id"], created["worker_id"]);
    assert_eq!(
        api.config_store
            .core_worker_execution_grant(TEST_WORKSPACE_ID, &worker.runtime_id, &worker.worker_id,)
            .unwrap(),
        Some(saved.clone())
    );
    assert!(
        completion.try_recv().is_err(),
        "replay must not repeat initial Submit"
    );

    let (status, empty_workdir) = harness.human(
        reqwest::Method::POST,
        &format!("/api/w/{TEST_WORKSPACE_ID}/working-directories"),
        json!({"runtime_id":CONNECTED_RUNTIME, "repository_key":"test-repository", "selector":"HEAD", "operation_id":"core-empty-workdir"}),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{empty_workdir}");
    let mut empty = request;
    empty["workdir_attachments"][0]["working_directory_id"] =
        empty_workdir["item"]["working_directory_id"].clone();
    empty["display_name"] = json!("Explicit empty core reader");
    empty["control_operation_id"] = json!("core-empty-once");
    empty["authorization"] =
        json!({"kind":"assignment", "assignment":{"grants":[], "exclusions":[], "revoked":false}});
    let (status, empty_created) = harness.human(reqwest::Method::POST, &path, empty).await;
    assert_eq!(status, StatusCode::OK, "{empty_created}");
    let empty_results = tokio::time::timeout(std::time::Duration::from_secs(45), completion.recv())
        .await
        .expect("empty-grant Controller completion")
        .unwrap();
    assert_eq!(empty_results.len(), 2);
    assert!(
        empty_results.iter().all(|(_, is_error, _)| *is_error),
        "{empty_results:?}"
    );
    assert_eq!(fs::read_to_string(&readme).unwrap(), "clean\n");

    api.config_store
        .revoke_core_worker_execution_grant(
            TEST_WORKSPACE_ID,
            &test_owner_actor().account_id,
            &saved.grant_id,
            "revoke-core-reader",
        )
        .unwrap();
    let (status, denied) = connected_authorization_post(
        &harness.backend_url, &harness.identity, &worker, &authorization_path(),
        &json!({"operation":"filesystem.read", "resource":{"kind":"workdir", "working_directory_id":workdir_id, "path":"README.md", "recursive":false}}),
    ).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    assert_eq!(denied["authorization"]["classification"], "denied");
    assert_eq!(denied["authorization"]["verification"], "request_verified");
    assert!(denied["authorization"]["request_ref"].is_string());
    assert_eq!(
        api.config_store
            .core_worker_execution_grant(TEST_WORKSPACE_ID, &worker.runtime_id, &worker.worker_id,)
            .unwrap(),
        Some(saved)
    );
    assert!(open_subjektiv_store(api).is_err());
    subject_database
        .with_connection(|conn| {
            let subjects: i64 =
                conn.query_row("SELECT count(*) FROM subjects", [], |row| row.get(0))?;
            assert_eq!(subjects, 0);
            Ok(())
        })
        .unwrap();
}
