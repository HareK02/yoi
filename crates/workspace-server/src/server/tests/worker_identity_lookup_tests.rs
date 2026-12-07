//! Signed self-inventory through the real router, ingress proof verification and
//! isolated SQLite. The configured remote Runtime has no HTTP server: inventory
//! must use the verified source and Server records, never call back to the sender.
//! Ordinary workspace-server lib suite; no live service or operational data.
use super::*;

async fn inventory_fixture() -> (
    ManualCoderAssignmentFixture,
    worker_runtime::auth::RuntimeIdentityMaterial,
    tokio::net::TcpListener,
) {
    let mut fixture = manual_worker_assignment_fixture().await;
    let identity =
        worker_runtime::auth::RuntimeIdentityMaterial::generate(&fixture.worker.runtime_id)
            .unwrap();
    configure_runtime_request_auth(&mut fixture.api, &identity, &fixture.worker.runtime_id);
    // Keep the port reserved, but never accept or serve requests. A callback would
    // exhaust the remote client's deadline instead of making inventory succeed.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    fixture.api.runtime.register_or_replace(
        RemoteWorkerRuntime::new(
            RemoteRuntimeConfig {
                runtime_id: fixture.worker.runtime_id.clone(),
                workspace_id: Some(TEST_WORKSPACE_ID.into()),
                display_name: "unserved Runtime".into(),
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                bearer_token: Some(TEST_RUNTIME_HTTP_TOKEN.into()),
                workspace_authorization: None,
                strict_public_egress: false,
                cached_worker_creation_available: true,
                cached_os: "linux".into(),
                cached_arch: "x86_64".into(),
                cached_status: "active".into(),
                timeout: std::time::Duration::from_millis(250),
            },
            TEST_WORKSPACE_ID.into(),
            "http://127.0.0.1:1".into(),
        )
        .unwrap(),
    );
    (fixture, identity, listener)
}

#[tokio::test]
async fn self_inventory_uses_registered_or_reserved_identity_without_runtime_callback() {
    let (fixture, identity, _unserved_runtime) = inventory_fixture().await;
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-attachments");
    let reservation = SqliteWorkspaceStore::open_for_test(&fixture.api.config.database_path)
        .unwrap()
        .reserve_worker_create(
            TEST_WORKSPACE_ID,
            &fixture.worker.runtime_id,
            "inventory-startup",
            "sha256:inventory-startup",
            None,
        )
        .unwrap();
    let reserved_id = reservation.worker_id.to_string();
    for (worker_id, registered) in [(&fixture.worker.worker_id, true), (&reserved_id, false)] {
        let response = build_router(fixture.api.clone())
            .oneshot(runtime_source_request(
                &identity,
                Some(worker_id),
                "GET",
                &path,
                Vec::new(),
            ))
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 16384).await.unwrap();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let inventory: server_api::CurrentWorkerWorkdirAttachmentListResponse =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(inventory.workspace_id, TEST_WORKSPACE_ID);
        let expected = fixture
            .api
            .store
            .list_worker_workdir_links(
                TEST_WORKSPACE_ID,
                &RuntimeWorkerRef::new(&fixture.worker.runtime_id, worker_id),
            )
            .unwrap();
        assert_eq!(inventory.items.len(), expected.len());
        for link in expected {
            assert!(
                inventory
                    .items
                    .iter()
                    .any(|item| item.connection_id == link.connection_id
                        && item.alias == link.alias
                        && item.working_directory_id == link.workdir_id
                        && item.capabilities == link.capabilities)
            );
        }
        if registered {
            assert!(!inventory.items.is_empty());
        } else {
            assert!(inventory.items.is_empty());
            assert!(
                fixture
                    .api
                    .store
                    .get_worker_registry(
                        TEST_WORKSPACE_ID,
                        &RuntimeWorkerRef::new(&fixture.worker.runtime_id, worker_id),
                    )
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[tokio::test]
async fn self_inventory_rejects_unverified_mismatched_and_replayed_sources() {
    let (fixture, identity, _unserved_runtime) = inventory_fixture().await;
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/workers/self/workdir-attachments");
    let other_key =
        worker_runtime::auth::RuntimeIdentityMaterial::generate(&fixture.worker.runtime_id)
            .unwrap();
    let unknown_worker = WorkerId::now_v7().to_string();
    for case in [
        "unsigned",
        "signature",
        "no_worker",
        "unknown_worker",
        "forged_hint",
        "workspace",
    ] {
        let mut request = runtime_source_request(
            if case == "signature" {
                &other_key
            } else {
                &identity
            },
            match case {
                "no_worker" => None,
                "unknown_worker" => Some(&unknown_worker),
                _ => Some(&fixture.worker.worker_id),
            },
            "GET",
            &path,
            Vec::new(),
        );
        match case {
            "unsigned" => {
                request
                    .headers_mut()
                    .remove(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER);
                request.headers_mut().insert(
                    "x-yoi-runtime-id",
                    fixture.worker.runtime_id.parse().unwrap(),
                );
                request
                    .headers_mut()
                    .insert("x-yoi-worker-id", fixture.worker.worker_id.parse().unwrap());
            }
            "forged_hint" => {
                request
                    .headers_mut()
                    .insert("x-yoi-worker-id", unknown_worker.parse().unwrap());
            }
            "workspace" => {
                let proof =
                    worker_runtime::auth::RuntimeRequestSourceSigner::from_identity(&identity)
                        .issue(
                            "server-test",
                            "other-workspace",
                            Some(&fixture.worker.worker_id),
                            worker_runtime::auth::WORKSPACE_REQUEST_PERMISSION,
                            "GET",
                            &path,
                            &[],
                            i64::try_from(worker_runtime::auth::unix_now_seconds()).unwrap(),
                            30,
                        )
                        .unwrap();
                request.headers_mut().insert(
                    worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
                    proof.parse().unwrap(),
                );
            }
            _ => {}
        }
        let response = build_router(fixture.api.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 16384).await.unwrap();
        assert_eq!(
            status,
            if matches!(
                case,
                "unsigned" | "signature" | "unknown_worker" | "workspace"
            ) {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::FORBIDDEN
            },
            "{case}: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(!String::from_utf8_lossy(&bytes).contains(&fixture.main_workdir_id));
    }
    let request = runtime_source_request(
        &identity,
        Some(&fixture.worker.worker_id),
        "GET",
        &path,
        Vec::new(),
    );
    let headers = request.headers().clone();
    assert_eq!(
        build_router(fixture.api.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let mut replay = Request::builder().uri(&path).body(Body::empty()).unwrap();
    *replay.headers_mut() = headers;
    assert_eq!(
        build_router(fixture.api.clone())
            .oneshot(replay)
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}
