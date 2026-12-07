//! Authenticated Account HTTP through the existing signed Runtime/Controller and
//! real Workdir tools. Only model decisions are scripted; no execution grant is
//! inserted by this fixture. Separate temporary Workdirs prevent shared writes.
use super::*;

const READER_CONFIG: &str = r#"{
    sets = [{ id = "accept-reader"; namespaces = [{ namespace = "filesystem"; keys = ["filesystem.read"]; }]; }];
    worker_default = { sets = ["accept-reader"]; };
}"#;
const EMPTY_DEFAULT_CONFIG: &str = r#"{
    sets = [{ id = "accept-reader"; namespaces = [{ namespace = "filesystem"; keys = ["filesystem.read"]; }]; }];
    worker_default = {};
}"#;

async fn workdir(h: &ConnectedWorkerHarness, operation: &str) -> String {
    let (status, body) = h.human(reqwest::Method::POST,
        &format!("/api/w/{TEST_WORKSPACE_ID}/working-directories"),
        json!({"runtime_id":CONNECTED_RUNTIME,"repository_key":"test-repository","selector":"HEAD","operation_id":operation}),
    ).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["item"]["working_directory_id"]
        .as_str()
        .unwrap()
        .into()
}

fn creation(
    profile: &str,
    operation: &str,
    workdir: &str,
    assignment: Option<Value>,
    submit: bool,
) -> Value {
    let mut authorization = json!({"kind":"assignment"});
    if let Some(assignment) = assignment {
        authorization["assignment"] = assignment;
    }
    json!({"runtime_id":CONNECTED_RUNTIME,"display_name":operation,"profile":profile,
        "control_operation_id":operation,"authorization":authorization,"feature_connections":[],
        "initial_submit":if submit {json!([{"kind":"text","content":"Read README.md then attempt Write."}])} else {json!([])},
        "workdir_attachments":[{"alias":"workdir","working_directory_id":workdir}]})
}

fn reader() -> Value {
    json!({"grants":[{"kind":"set","value":"accept-reader"}],"exclusions":[],"revoked":false})
}

fn reference(created: &Value) -> RuntimeWorkerRef {
    RuntimeWorkerRef::new(
        created["runtime_id"].as_str().unwrap(),
        created["worker_id"].as_str().unwrap(),
    )
}

async fn tools_finished(
    completion: &mut tokio::sync::mpsc::Receiver<Vec<(String, bool, String)>>,
    read_allowed: bool,
) {
    let results = tokio::time::timeout(std::time::Duration::from_secs(45), completion.recv())
        .await
        .expect("real Controller must finish")
        .unwrap();
    assert_eq!(results.len(), 2, "{results:?}");
    let read = results
        .iter()
        .find(|(id, _, _)| id == "connected-read")
        .unwrap();
    let write = results
        .iter()
        .find(|(id, _, _)| id == "connected-write")
        .unwrap();
    assert_eq!(!read.1, read_allowed, "{results:?}");
    assert!(write.1, "write must not be issued by Profile: {results:?}");
    if read_allowed {
        assert!(read.2.contains("clean"), "{read:?}");
    }
}

fn counts(h: &ConnectedWorkerHarness) -> Vec<i64> {
    h.api
        .config_store
        .with_conn(|conn| {
            [
                "worker_create_reservations",
                "core_worker_execution_grants",
                "core_worker_launch_bindings",
                "worker_registry",
            ]
            .iter()
            .map(|table| {
                conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .map_err(Into::into)
            })
            .collect()
        })
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn account_explicit_assignment_is_profile_independent_and_unknown_set_never_reserves_or_dispatches()
 {
    use worker_runtime::working_directory::WorkingDirectoryMaterializer;
    let (completed, mut completion) = tokio::sync::mpsc::channel(8);
    let posts = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed = posts.clone();
    let h = ConnectedWorkerHarness::start_prepared_layers(
        ConnectedAuthorizationModel { completed },
        None,
        |r| r,
        |_| {},
        move |router| {
            router.layer(axum::middleware::from_fn(
                move |request: axum::extract::Request, next: axum::middleware::Next| {
                    let observed = observed.clone();
                    async move {
                        if request.method() == Method::POST {
                            observed
                                .lock()
                                .unwrap()
                                .push(request.uri().path().to_string());
                        }
                        next.run(request).await
                    }
                },
            ))
        },
    )
    .await;
    configure_worker_default(&h.api, "accept-config-a", READER_CONFIG);
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/workers");
    let mut assignments = Vec::new();
    for (profile, operation, assignment, allowed) in [
        ("builtin:coder", "accept-coder-reader", reader(), true),
        (
            "builtin:coder",
            "accept-coder-empty",
            json!({"grants":[],"exclusions":[],"revoked":false}),
            false,
        ),
        (
            "builtin:companion",
            "accept-standalone-reader",
            reader(),
            true,
        ),
    ] {
        let wd = workdir(&h, operation).await;
        let (status, created) = h
            .human(
                reqwest::Method::POST,
                &path,
                creation(profile, operation, &wd, Some(assignment), true),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{created}; {:?}",
            h.runtime_errors.lock().unwrap()
        );
        tools_finished(&mut completion, allowed).await;
        let worker = reference(&created);
        let grant = h
            .api
            .config_store
            .core_worker_execution_grant(TEST_WORKSPACE_ID, &worker.runtime_id, &worker.worker_id)
            .unwrap()
            .unwrap();
        assert_eq!(grant.profile, profile);
        assignments.push(grant.assignment);
        let materialized = h.materializer.bind_working_directory(&wd, None).unwrap();
        assert_eq!(
            fs::read_to_string(materialized.root().join("README.md")).unwrap(),
            "clean\n"
        );
    }
    assert_ne!(assignments[0], assignments[1]);
    assert_eq!(
        assignments[0], assignments[2],
        "Profile changes must not change selected grant"
    );
    let before = counts(&h);
    let runtime_before = posts.lock().unwrap().len();
    let (status,body)=h.human(reqwest::Method::POST,&path,json!({
        "runtime_id":CONNECTED_RUNTIME,"display_name":"Unknown set","profile":"builtin:coder",
        "control_operation_id":"accept-unknown-set","workdir_attachments":[],"feature_connections":[],"initial_submit":[],
        "authorization":{"kind":"assignment","assignment":{"grants":[{"kind":"set","value":"not-declared"}],"exclusions":[],"revoked":false}}
    })).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unknown set must be diagnosed before startup: {body}"
    );
    assert_eq!(
        counts(&h),
        before,
        "unknown set must not reserve, issue or register"
    );
    assert_eq!(
        posts.lock().unwrap().len(),
        runtime_before,
        "unknown set must not dispatch Runtime POST"
    );
    eprintln!(
        "ACCOUNT_SELECTION_FACTS coder/reader=ReadOK WriteDenied; coder/empty=bothDenied; companion/reader=ReadOK WriteDenied; unknown={status}, records unchanged, RuntimePOST unchanged"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn account_default_actual_stop_restore_retains_selection_while_new_worker_uses_new_default() {
    let (completed, mut completion) = tokio::sync::mpsc::channel(8);
    let h = ConnectedWorkerHarness::start(ConnectedAuthorizationModel { completed }).await;
    configure_worker_default(&h.api, "accept-config-b", READER_CONFIG);
    let wd = workdir(&h, "accept-restore-workdir").await;
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/workers");
    let (status, created) = h
        .human(
            reqwest::Method::POST,
            &path,
            creation("builtin:coder", "accept-default-old", &wd, None, false),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let worker = reference(&created);
    let saved = h
        .api
        .config_store
        .core_worker_execution_grant(TEST_WORKSPACE_ID, &worker.runtime_id, &worker.worker_id)
        .unwrap()
        .unwrap();
    configure_worker_default(&h.api, "accept-default-change", EMPTY_DEFAULT_CONFIG);
    let base = format!(
        "/api/w/{TEST_WORKSPACE_ID}/runtimes/{}/workers/{}",
        worker.runtime_id, worker.worker_id
    );
    let (status, stopped) = h
        .human(
            reqwest::Method::POST,
            &format!("{base}/stop"),
            json!({"reason":"acceptance stop before actual restore"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    let observed = h.api.runtime.worker(&worker).unwrap();
    assert_eq!(observed.state, "stopped", "must observe real Runtime stop");
    let token = observed
        .restore_observation_token
        .expect("real stopped observation");
    let (status, restored) = h
        .human(
            reqwest::Method::POST,
            &format!("{base}/restore"),
            json!({"expected_observation_token":token,"request_id":"accept-ordinary-restore"}),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{restored}; {:?}",
        h.runtime_errors.lock().unwrap()
    );
    assert_eq!(
        restored["result"]["state"], "accepted",
        "actual restore must complete: {restored}"
    );
    assert_eq!(
        h.api
            .config_store
            .core_worker_execution_grant(TEST_WORKSPACE_ID, &worker.runtime_id, &worker.worker_id)
            .unwrap(),
        Some(saved.clone())
    );
    let (status, input) = h
        .human(
            reqwest::Method::POST,
            &format!("{base}/input"),
            json!({"kind":"user","content":"Read README.md then attempt Write after restore."}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{input}");
    tools_finished(&mut completion, true).await;
    let new_wd = workdir(&h, "accept-new-default-workdir").await;
    let (status, new) = h
        .human(
            reqwest::Method::POST,
            &path,
            creation("builtin:coder", "accept-default-new", &new_wd, None, true),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{new}");
    tools_finished(&mut completion, false).await;
    let new_worker = reference(&new);
    let fresh = h
        .api
        .config_store
        .core_worker_execution_grant(
            TEST_WORKSPACE_ID,
            &new_worker.runtime_id,
            &new_worker.worker_id,
        )
        .unwrap()
        .unwrap();
    assert_ne!(saved.assignment, fresh.assignment);
    assert_eq!(fresh.assignment, Default::default());
    eprintln!(
        "ACCOUNT_RESTORE_FACTS real Account stop=stopped restore=accepted with real post-restore tools; saved grant unchanged; restored ReadOK WriteDenied; newdefault bothDenied"
    );
}
