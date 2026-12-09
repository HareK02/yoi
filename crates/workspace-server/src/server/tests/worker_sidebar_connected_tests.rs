//! Opt-in real Browser/store/multiplexer joined to the signed Runtime, broker,
//! SQLite and Workspace WS fixture. Peripheral Web shell APIs alone are replaced.
//! Build Web, then select `cargo test -p yoi-workspace-server --lib
//! sidebar_web_connected -- --ignored`. No dedicated browser CI job exists yet.
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit Web build, Deno and installed Playwright Chromium required"]
async fn sidebar_web_connected_runtime_db_stream_and_reconnect() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert!(
        root.join("web/workspace/build/index.html").is_file(),
        "build Web first"
    );
    let f = LaunchFixture::new(true).await;
    connect_projection(&f).await;
    let mut create = f.payload("", "browser-observation", "builtin:companion", false);
    create["initial_submit"] = json!([]);
    let (status, reply) = f.post(TEST_WORKSPACE_ID, create).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let worker = RuntimeWorkerRef::new(&f.runtime_id, reply["worker_id"].as_str().unwrap());
    let control_api = f.api.clone();
    let backend = f.backend.clone();
    let control_worker = worker.clone();
    let sequence = Arc::new(AtomicU64::new(2));
    let router = owner_protocol_router(&f).route(
        "/t942-fixture/{state}",
        axum::routing::post(move |AxumPath(state): AxumPath<String>| {
            let api = control_api.clone();
            let backend = backend.clone();
            let worker = control_worker.clone();
            let sequence = sequence.clone();
            async move {
                match state.as_str() {
                    "running" | "idle" => {
                        let status = if state == "running" {
                            protocol::WorkerStatus::Running
                        } else {
                            protocol::WorkerStatus::Idle
                        };
                        backend.execution.publish_worker_state(
                            &worker,
                            protocol::WorkerStateSnapshot {
                                state_sequence: sequence.fetch_add(1, Ordering::SeqCst),
                                ..status.into()
                            },
                        );
                    }
                    "disconnect" => api
                        .runtime_subscription_broker
                        .unregister_runtime(&worker.runtime_id),
                    "reconnect" => {
                        let binding = api
                            .store
                            .get_workspace_runtime_binding(TEST_WORKSPACE_ID, &worker.runtime_id)
                            .await
                            .unwrap()
                            .unwrap();
                        let mut config = remote_runtime_config_from_binding(&binding).unwrap();
                        config.strict_public_egress = false;
                        config.workspace_authorization =
                            Some(crate::hosts::WorkspaceRuntimeAuthorization::new(
                                api.store.clone(),
                                api.signing_identities.clone(),
                                api.config.backend_base_url.clone().unwrap(),
                                binding,
                            ));
                        api.runtime_subscription_broker
                            .register_remote_runtime(config);
                        api.worker_projection
                            .attach_runtime(&api.runtime_subscription_broker, &worker.runtime_id)
                            .await
                            .unwrap();
                    }
                    _ => return StatusCode::BAD_REQUEST,
                }
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap()
    }));
    let artifact = tempfile::Builder::new()
        .prefix("connected-browser-")
        .tempdir_in(root.join("target/t942-evidence"))
        .unwrap()
        .keep();
    let output = tokio::process::Command::new("timeout")
        .current_dir(&root)
        .args([
            "--signal=TERM",
            "--kill-after=5s",
            "90s",
            "deno",
            "run",
            "--cached-only",
            "--config",
            "tools/web-ux/deno.json",
            "-A",
            "web/workspace/test/worker-observation-connected.ts",
        ])
        .arg(format!("http://{address}"))
        .arg(TEST_WORKSPACE_ID)
        .arg(&worker.runtime_id)
        .arg(&worker.worker_id)
        .arg(&artifact)
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(100), output).await;
    server.abort();
    let _ = server.await;
    f.api.worker_projection.shutdown_async().await;
    let output = output.expect("connected browser deadline").unwrap();
    std::fs::create_dir_all(&artifact).unwrap();
    std::fs::write(artifact.join("stdout.log"), &output.stdout).unwrap();
    std::fs::write(artifact.join("stderr.log"), &output.stderr).unwrap();
    assert!(
        output.status.success(),
        "connected browser failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("Connected Runtime/DB/Web/sidebar states: 6")
    );
    let saved = f
        .api
        .store
        .worker_registry_projection_snapshot(TEST_WORKSPACE_ID, 100)
        .unwrap();
    let saved = saved.iter().find(|r| r.registry.worker == worker).unwrap();
    assert_eq!(
        saved.observation.as_ref().unwrap().worker.state,
        SubscriptionWorkerState::Idle
    );
    assert_eq!(
        saved.observation.as_ref().unwrap().availability,
        SubscriptionWorkerAvailability::Observed
    );
}
