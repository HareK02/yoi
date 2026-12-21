//! Drive needs both the product Runtime observation and saved authority.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drive_write_requires_a_runtime_observation_as_well_as_saved_registration() {
    let data = ProcessFixture::new("worker-drive-runtime-observation").unwrap();
    let root = data.root().canonicalize().unwrap();
    let mut fixture = WorkerProduct::start_with_drive(true, Some(&root)).await;
    let server = fixture.serve();
    assert_eq!(ready(&server, &fixture.http).await, fixture.backend);
    let http = fixture.http.clone();
    let origin = fixture.backend.clone();
    let workspace = fixture.workspace.clone();
    let token = fixture.owner["access_token"].as_str().unwrap().to_owned();
    let base = format!("/api/w/{workspace}");
    let drive = format!("{base}/drive");
    let mut payload = account_create_payload("drive-exact-runtime");
    payload["authorization"]["assignment"]["grants"] = json!([
        {"kind":"namespace","value":{"namespace":"drive","keys":["drive.root","drive.create_text"]}}
    ]);
    let created = workspace_json(
        http.post(format!("{origin}{base}/workers"))
            .bearer_auth(&token)
            .json(&payload),
        StatusCode::OK,
    )
    .await;
    let worker = created["worker_id"].as_str().unwrap();
    let worker_ref = fixture
        .runtime
        .list_workers()
        .unwrap()
        .into_iter()
        .find(|w| w.worker_id.to_string() == worker)
        .unwrap()
        .worker_ref;
    let signer = RuntimeRequestSourceSigner::from_identity(&fixture.runtime_key);
    let request = |method: reqwest::Method, suffix: &str, body: Vec<u8>| {
        let target = format!("{drive}/{suffix}");
        let proof = signer
            .issue(
                &origin,
                &workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                method.as_str(),
                &target,
                &body,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        http.request(method, format!("{origin}{target}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .header("content-type", "application/json")
            .body(body)
    };
    let parent = workspace_json(
        request(reqwest::Method::GET, "root", vec![]),
        StatusCode::OK,
    )
    .await;
    let write = |id: &str| {
        request(reqwest::Method::POST, "mutate", serde_json::to_vec(&json!({
        "request_id":id, "mutation":{
            "operation":"create_text","parent":parent["entry"],"name":format!("{id}.txt"),
            "content_type":"text/plain","text":"Drive admission requires a Runtime observation"
        }
    })).unwrap())
    };

    fixture.stop_listener().await;
    assert_status(
        write("runtime-unavailable"),
        StatusCode::SERVICE_UNAVAILABLE,
        "Runtime observation is unavailable",
    )
    .await;
    fixture.restart_listener().await;
    // Only the private Runtime changes; retain the product's existing PG
    // registration and grant to model a stale observation at its boundary.
    let runtime = fixture.runtime.clone();
    tokio::time::timeout(
        WAIT,
        tokio::task::spawn_blocking(move || {
            assert_eq!(
                runtime.stop_worker(&worker_ref, None).unwrap().lifecycle,
                protocol::WorkerLifecycleState::Stopped
            );
            runtime.delete_worker(&worker_ref).unwrap();
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_status(
        write("runtime-worker-missing"),
        StatusCode::FORBIDDEN,
        "registered Worker is now missing in Runtime",
    )
    .await;
    assert!(fixture.db.query_one(
        "SELECT EXISTS (SELECT 1 FROM yoi_catalog.worker_registry WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3)",
        &[&workspace, &RUNTIME_ID, &worker],
    ).await.unwrap().get::<_, bool>(0));
    for id in ["runtime-unavailable", "runtime-worker-missing"] {
        let receipt = workspace_json(
            http.get(format!("{origin}{drive}/requests/{id}"))
                .bearer_auth(&token),
            StatusCode::OK,
        )
        .await;
        assert_eq!(receipt["state"], "uncommitted");
        assert!(receipt["response"].is_null());
    }
    server.shutdown().unwrap();
    fixture.finish().await;
}
