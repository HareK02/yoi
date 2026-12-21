use super::*;
use worker_runtime::auth::{
    BACKEND_RESOURCE_FETCH_PERMISSION, RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
    RuntimeIdentityMaterial, RuntimeRequestSourceSigner, decode_runtime_request_source_claims,
};

#[cfg(not(feature = "postgres-catalog-validation"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_signed_runtime_config_uses_current_authority() {
    signed_runtime_config_uses_current_authority(CatalogSelector::Product).await;
}

#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_signed_runtime_config_uses_current_postgres_authority() {
    signed_runtime_config_uses_current_authority(CatalogSelector::Validation).await;
}

async fn signed_runtime_config_uses_current_authority(selector: CatalogSelector) {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (mut db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let (observer, connection) = pg_config.connect(NoTls).await.unwrap();
    let observer_driver = tokio::spawn(connection);
    for session in [&db, &observer] {
        session
            .batch_execute("SET statement_timeout = '5s'")
            .await
            .unwrap();
    }
    let product = Product::with_selector(selector);
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let server = product.serve(&config, true);
    let audience = ready(&server, &http).await;
    let owner = product.hosting_admin(&config, "proof-owner");
    let token = owner["access_token"].as_str().unwrap();
    let workspace = workspace_json(
        http.post(format!("{audience}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({"operation_key":"host-auth", "display_name":"Host authorization"})),
        StatusCode::CREATED,
    )
    .await;
    let workspace_id = workspace["workspace"]["workspace_id"].as_str().unwrap();
    let runtime = RuntimeIdentityMaterial::generate("catalog-proof-runtime").unwrap();
    let path = format!("/api/w/{workspace_id}/runtime-config?profile=builtin%3Acoder");
    let endpoint = format!("{audience}{path}");
    let issue_at = |worker, aud: &str, workspace: &str, issued_at| {
        RuntimeRequestSourceSigner::from_identity(&runtime)
            .issue(
                aud,
                workspace,
                worker,
                BACKEND_RESOURCE_FETCH_PERMISSION,
                "GET",
                &path,
                b"",
                issued_at,
                60,
            )
            .unwrap()
    };
    let issue_for = |worker, aud: &str, workspace: &str| {
        issue_at(worker, aud, workspace, chrono::Utc::now().timestamp())
    };
    let issue = |worker, aud: &str| issue_for(worker, aud, workspace_id);
    let send_at = |aud: &str, proof: &str| {
        http.get(format!("{aud}{path}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
    };
    let send = |proof: &str| send_at(&audience, proof);
    let consumed = async |proof: &str| {
        let jti = decode_runtime_request_source_claims(proof).unwrap().jti;
        let rows = observer
            .query(
                "SELECT workspace_id, runtime_id FROM yoi_catalog.worker_mutation_source_proof_jtis
                 WHERE jti=$1",
                &[&jti],
            )
            .await
            .unwrap();
        for row in &rows {
            assert_eq!(row.get::<_, &str>(0), workspace_id);
            assert_eq!(row.get::<_, &str>(1), runtime.identity_id);
        }
        rows.len()
    };
    assert_eq!(
        http.get(&endpoint)
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let unregistered = issue(None, &audience);
    assert_eq!(
        send(&unregistered).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(consumed(&unregistered).await, 0);

    let (binding_id, _origin_socket) = match selector {
        CatalogSelector::Product => {
            // Reserve the port through restart, without ever listening on it.
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let origin = format!("http://{}", socket.local_addr().unwrap());
            let register = |bearer: &str| {
                http.post(format!("{audience}/api/w/{workspace_id}/runtimes"))
                    .bearer_auth(bearer)
                    .json(&json!({"endpoint": origin, "public_bundle": {
                        "identity_id": runtime.identity_id, "public_key": runtime.public_key
                    }}))
            };
            let outsider = product.hosting_admin(&config, "proof-outsider");
            assert_eq!(
                register(outsider["access_token"].as_str().unwrap())
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
            let resource = workspace_json(register(token), StatusCode::CREATED).await;
            assert_eq!(resource["runtime_id"], runtime.identity_id);
            assert_eq!(resource["status"], "unavailable");
            assert_eq!(resource["source"]["status"], "reserved");
            assert_eq!(resource["worker_creation_available"], false);
            let binding_id = resource["management"]["binding"]["binding_id"]
                .as_str()
                .unwrap()
                .to_owned();
            (binding_id, Some(socket))
        }
        #[cfg(feature = "postgres-catalog-validation")]
        CatalogSelector::Validation => {
            // Keep the validation-only startup refusal for an unsupported origin.
            db.execute(
                "INSERT INTO yoi_catalog.workspace_runtime_bindings
                 (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
                  binding_id,authentication_mode,created_at,updated_at)
                 VALUES ($1,$2,'Fixture','https://runtime.invalid',$3,'fixture-key','generation-1',
                         'workspace_identity','1','1')",
                &[&workspace_id, &runtime.identity_id, &runtime.public_key],
            )
            .await
            .unwrap();
            ("generation-1".to_owned(), None)
        }
    };
    for proof in [
        issue(None, "http://wrong.invalid"),
        issue_for(None, &audience, "wrong-workspace"),
        issue_at(
            None,
            &audience,
            workspace_id,
            chrono::Utc::now().timestamp() - 300,
        ),
    ] {
        assert_eq!(
            send(&proof).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(consumed(&proof).await, 0);
    }
    assert_eq!(
        send(&issue(Some("not-a-registered-worker"), &audience))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let wrong_target = issue(None, &audience);
    assert_eq!(
        http.get(format!("{endpoint}&extra=true"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, &wrong_target)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(consumed(&wrong_target).await, 0);

    // The only duplicate is deliberate: one fresh synthetic proof, two consumers.
    let correct_path_proof = issue(None, &audience);
    let (one, two) = tokio::join!(
        send(&correct_path_proof).send(),
        send(&correct_path_proof).send()
    );
    let (one, two) = (one.unwrap(), two.unwrap());
    let (accepted, rejected) = if one.status() == StatusCode::OK {
        (one, two)
    } else {
        (two, one)
    };
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    if accepted.status() != StatusCode::OK {
        let status = accepted.status();
        let error: Value = accepted.json().await.unwrap();
        panic!("expected Runtime Config bundle, got {status}: {error}");
    }
    let etag = accepted.headers()["etag"].to_str().unwrap().to_owned();
    let body: Value = accepted.json().await.unwrap();
    assert_eq!(body["metadata"]["workspace_id"], workspace_id);
    assert!(
        body["metadata"]["digest"]
            .as_str()
            .is_some_and(|digest| !digest.is_empty())
    );
    assert_eq!(
        send(&issue(None, &audience))
            .header("if-none-match", &etag)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(consumed(&correct_path_proof).await, 1);

    let tickets = format!("{audience}/api/w/{workspace_id}/tickets");
    let ticket = workspace_json(
        http.post(&tickets).bearer_auth(token).json(&json!({
            "title": "Independent Ticket", "body": "Initial body", "kind": "task",
            "priority": "P2", "labels": [], "risk_flags": [], "targets": []
        })),
        StatusCode::OK,
    )
    .await;
    let ticket_id = ticket["id"].as_str().unwrap();
    let ticket_key = ticket["resource_key"].as_str().unwrap();

    // Pin a single replay key until PostgreSQL confirms a product backend is
    // blocked on it. A normal Ticket edit must commit before it is released.
    let pending_proof = issue(None, &audience);
    let claims = decode_runtime_request_source_claims(&pending_proof).unwrap();
    let tx = db.transaction().await.unwrap();
    let pid: i32 = tx
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    tx.execute(
        "INSERT INTO yoi_catalog.worker_mutation_source_proof_jtis VALUES ($1,$2,$3,0,'fixture')",
        &[&workspace_id, &runtime.identity_id, &claims.jti],
    )
    .await
    .unwrap();
    let pending = tokio::spawn(send(&pending_proof).send());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let waiting: bool = observer.query_one("SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                WHERE $1 = ANY(pg_blocking_pids(pid)) AND query LIKE '%INSERT INTO worker_mutation_source_proof_jtis%')",
                &[&pid]).await.unwrap().get(0);
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }).await.expect("signed request did not reach the replay write");
    tokio::time::timeout(Duration::from_secs(3), async {
        let edited = workspace_json(
            http.patch(format!("{tickets}/{ticket_key}/item")).bearer_auth(token)
                .json(&json!({"title": "Edited during JTI wait"})),
            StatusCode::OK,
        ).await;
        assert_eq!(edited["meta"]["title"], "Edited during JTI wait");
        assert_eq!(
            observer
                .query_one(
                    "SELECT title FROM yoi_catalog.typed_tickets WHERE workspace_id = $1 AND ticket_id = $2",
                    &[&workspace_id, &ticket_id],
                )
                .await
                .unwrap()
                .get::<_, String>(0),
            "Edited during JTI wait"
        );
        assert!(!pending.is_finished());
    }).await.expect("independent Ticket write was not observed before unlocking the replay key");

    let pending_status =
        match selector {
            CatalogSelector::Product => StatusCode::OK,
            #[cfg(feature = "postgres-catalog-validation")]
            CatalogSelector::Validation => {
                // Same key but a different binding generation: only the protected
                // recheck can refuse after the signature has already been checked.
                observer.execute(
                "UPDATE yoi_catalog.workspace_runtime_bindings SET binding_id='generation-2'
                 WHERE workspace_id=$1 AND runtime_id=$2",
                &[&workspace_id, &runtime.identity_id],
            ).await.unwrap();
                StatusCode::FORBIDDEN
            }
        };
    tx.rollback().await.unwrap();
    assert_eq!(pending.await.unwrap().unwrap().status(), pending_status);
    assert_eq!(consumed(&pending_proof).await, 1);
    assert_eq!(
        send(&issue(None, &audience)).send().await.unwrap().status(),
        StatusCode::OK
    );

    // Simulate failures at each authority boundary, not only before routing.
    for (table, jti_committed) in [
        ("workspace_runtime_bindings", 0),
        ("worker_mutation_source_proof_jtis", 0),
        ("workspace_config_entries", 1),
    ] {
        db.batch_execute(&format!(
            "ALTER TABLE yoi_catalog.{table} RENAME TO unavailable_authority"
        ))
        .await
        .unwrap();
        let proof = issue(None, &audience);
        let response = send(&proof).send().await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{table}"
        );
        db.batch_execute(&format!(
            "ALTER TABLE yoi_catalog.unavailable_authority RENAME TO {table}"
        ))
        .await
        .unwrap();
        assert_eq!(consumed(&proof).await, jti_committed, "{table}");
    }
    let (server, audience) = match selector {
        CatalogSelector::Product => {
            server.shutdown().unwrap();
            let restarted = product.serve(&config, false);
            let reopened = ready(&restarted, &http).await;
            let proof = issue(None, &reopened);
            assert_eq!(
                send_at(&reopened, &proof).send().await.unwrap().status(),
                StatusCode::OK
            );
            assert_eq!(consumed(&proof).await, 1);
            let revoked = workspace_json(
                http.delete(format!(
                    "{reopened}/api/w/{workspace_id}/runtimes/{}/trust-key",
                    runtime.identity_id
                ))
                .bearer_auth(token)
                .json(&json!({"expected_binding_id": binding_id})),
                StatusCode::OK,
            )
            .await;
            assert_eq!(revoked["trust_key"]["status"], "revoked");
            (restarted, reopened)
        }
        #[cfg(feature = "postgres-catalog-validation")]
        CatalogSelector::Validation => {
            product.refused(
                product.serve(&config, false),
                "PostgreSQL Workspace Runtime startup is not available",
            );
            db.execute(
                "UPDATE yoi_catalog.workspace_runtime_bindings SET revoked_at='2', binding_id='generation-3'
                 WHERE workspace_id=$1 AND runtime_id=$2",
                &[&workspace_id, &runtime.identity_id],
            )
            .await
            .unwrap();
            (server, audience)
        }
    };
    let revoked = issue(None, &audience);
    assert_eq!(
        send_at(&audience, &revoked)
            .header("if-none-match", &etag)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(consumed(&revoked).await, 0);
    assert_eq!(consumed(&correct_path_proof).await, 1);
    server.shutdown().unwrap();

    #[cfg(feature = "postgres-catalog-validation")]
    if selector == CatalogSelector::Validation {
        let restarted = product.serve(&config, false);
        let reopened = ready(&restarted, &http).await;
        assert_eq!(
            send_at(&reopened, &issue(None, &reopened))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        restarted.shutdown().unwrap();
    }
    drop(observer);
    drop(db);
    driver.abort();
    observer_driver.abort();
    pg.stop();
    product.finish();
}

// Only enrollment is seeded: requests go through the real Server process and
// the Runtime product HTTP router/verification, not a fake ping responder.
#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_postgres_startup_uses_signed_ping_to_isolated_runtime() {
    product_postgres_isolated_runtime_startup(false).await;
}

#[cfg(feature = "postgres-catalog-validation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_rejects_unrepresentable_imported_runtime_origin_before_cas() {
    product_postgres_isolated_runtime_startup(true).await;
}

#[cfg(feature = "postgres-catalog-validation")]
async fn product_postgres_isolated_runtime_startup(replace_imported: bool) {
    use worker_runtime::http_server::{
        WorkspaceRuntimeHttpAuth, serve_runtime_http_with_workspace_auth_shutdown,
    };
    use worker_runtime::workspace_issuer::{
        InMemoryWorkspaceClaimReplayProtection, WorkspaceCapabilityVerifier,
        WorkspaceIssuerTrustRecord, WorkspaceIssuerTrustState,
    };

    let pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("catalog.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let server = product.serve(&config, true);
    let backend = ready(&server, &http).await;
    let owner = product.hosting_admin(&config, "runtime-start-owner");
    let workspace = workspace_json(
        http.post(format!("{backend}{WORKSPACES}"))
            .bearer_auth(owner["access_token"].as_str().unwrap())
            .json(&json!({"operation_key":"runtime-start", "display_name":"Runtime startup"})),
        StatusCode::CREATED,
    )
    .await;
    let workspace = workspace["workspace"]["workspace_id"].as_str().unwrap();
    let identity = db
        .query_one(
            "SELECT key_id, public_key, public_key_fingerprint
           FROM yoi_catalog.workspace_signing_identities WHERE workspace_id=$1",
            &[&workspace],
        )
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    let runtime_id = "catalog-isolated-runtime";
    let runtime_key = RuntimeIdentityMaterial::generate(runtime_id).unwrap();
    let runtime = worker_runtime::Runtime::new_memory();
    runtime.bind_runtime_identity(runtime_id).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap();
    let verifier = WorkspaceCapabilityVerifier::new(
        vec![WorkspaceIssuerTrustRecord {
            workspace_id: workspace.into(),
            backend_url: backend.clone(),
            key_id: identity.get(0),
            algorithm: "ed25519".into(),
            public_key: identity.get(1),
            public_key_fingerprint: identity.get(2),
            trust_id: uuid::Uuid::now_v7().to_string(),
            state: WorkspaceIssuerTrustState::Active,
            registered_at_unix: now,
            updated_at_unix: now,
        }],
        std::sync::Arc::new(InMemoryWorkspaceClaimReplayProtection::default()),
    )
    .unwrap();
    let (shutdown, stopped) = tokio::sync::oneshot::channel();
    let runtime_task = tokio::spawn(serve_runtime_http_with_workspace_auth_shutdown(
        runtime,
        listener,
        None,
        WorkspaceRuntimeHttpAuth {
            verifier,
            runtime_id: runtime_id.into(),
        },
        async {
            let _ = stopped.await;
        },
    ));
    let runtime_url = format!("http://{endpoint}");
    assert!(
        !http
            .get(format!("{runtime_url}/v1/ping"))
            .header("x-yoi-workspace-id", workspace)
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    // The previous key is only an imported fact; startup verifies the actual
    // successor with the key submitted by the Workspace Owner below.
    let archived_key = if replace_imported {
        RuntimeIdentityMaterial::generate(runtime_id).unwrap()
    } else {
        runtime_key.clone()
    };
    db.execute(
        "INSERT INTO yoi_catalog.workspace_runtime_bindings
         (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
          binding_id,authentication_mode,created_at,updated_at)
         VALUES ($1,$2,'Isolated Runtime',$3,$4,$5,'generation-1',
                 'workspace_identity','1','1')",
        &[
            &workspace,
            &runtime_id,
            &runtime_url,
            &archived_key.public_key,
            &yoi_workspace_server::workspace_signing_identity::public_key_fingerprint(
                &archived_key.public_key,
            )
            .unwrap(),
        ],
    )
    .await
    .unwrap();
    if replace_imported {
        db.execute(
            "INSERT INTO yoi_catalog.legacy_workspace_runtime_bindings VALUES ($1,$2,FALSE)",
            &[&workspace, &runtime_id],
        )
        .await
        .unwrap();
        let snapshot = || async {
            db.query_one("SELECT jsonb_build_array(to_jsonb(b),to_jsonb(l),
                (SELECT count(*) FROM yoi_catalog.workspace_runtime_binding_audit a
                 WHERE a.workspace_id=b.workspace_id AND a.runtime_id=b.runtime_id))::text
                FROM yoi_catalog.workspace_runtime_bindings b JOIN yoi_catalog.legacy_workspace_runtime_bindings l
                USING (workspace_id,runtime_id) WHERE b.workspace_id=$1 AND b.runtime_id=$2", &[&workspace, &runtime_id])
                .await.unwrap().get::<_, String>(0)
        };
        let frozen = snapshot().await;
        let register = |origin| {
            http.post(format!("{backend}/api/w/{workspace}/runtimes"))
                .bearer_auth(owner["access_token"].as_str().unwrap())
                .json(
                    &json!({"endpoint":origin,"expected_binding_id":"generation-1",
                "public_bundle":{"identity_id":runtime_id,"public_key":runtime_key.public_key}}),
                )
        };
        for origin in [
            "http://127.0.0.1",
            "http://127.0.0.1:80",
            "http://[::1]:80",
            "http://127.0.0.1:0",
        ] {
            let response = register(origin).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{origin}");
            assert_eq!(
                snapshot().await,
                frozen,
                "rejection must not consume the historical generation"
            );
        }
        let accepted: server_api::WorkspaceRuntimeResource = serde_json::from_value(
            workspace_json(register(runtime_url.as_str()), StatusCode::OK).await,
        )
        .unwrap();
        let generation = accepted.management.binding.unwrap().binding_id;
        assert_ne!(generation, "generation-1");
        let saved = db.query_one("SELECT b.binding_id,b.base_url,l.reauthorized,
            (SELECT count(*) FROM yoi_catalog.workspace_runtime_binding_audit a
             WHERE a.workspace_id=b.workspace_id AND a.runtime_id=b.runtime_id AND a.binding_id=b.binding_id)
            FROM yoi_catalog.workspace_runtime_bindings b JOIN yoi_catalog.legacy_workspace_runtime_bindings l
            USING (workspace_id,runtime_id) WHERE b.workspace_id=$1 AND b.runtime_id=$2", &[&workspace, &runtime_id]).await.unwrap();
        assert_eq!(saved.get::<_, &str>(0), generation);
        assert_eq!(saved.get::<_, &str>(1), runtime_url);
        assert!(saved.get::<_, bool>(2));
        assert_eq!(saved.get::<_, i64>(3), 1);
    }
    server.shutdown().unwrap();
    product.refused(
        product.serve(&config, false),
        "PostgreSQL Workspace Runtime startup is not available",
    );
    let base = fs::read_to_string(&config).unwrap();
    let addr = backend.strip_prefix("http://").unwrap();
    let restart = || {
        product.command(&[
            "serve",
            "--listen",
            addr,
            "--catalog-validation",
            config.to_str().unwrap(),
        ])
    };
    fs::write(&config, format!("{base}\nisolated_runtime = {addr:?}\n")).unwrap();
    product.refused(
        restart(),
        "PostgreSQL Workspace Runtime startup is not available",
    );
    fs::write(
        &config,
        format!("{base}\nisolated_runtime = {:?}\n", endpoint.to_string()),
    )
    .unwrap();
    let restarted = restart();
    assert_eq!(ready(&restarted, &http).await, backend);
    restarted.shutdown().unwrap();
    db.execute("UPDATE yoi_catalog.workspace_signing_identities SET private_material_ref=$2 WHERE workspace_id=$1",
        &[&workspace, &format!("workspace-signing/{workspace}/WK-missing")]).await.unwrap();
    product.refused(restart(), "PostgreSQL Runtime startup ping failed");
    let _ = shutdown.send(());
    tokio::time::timeout(WAIT, runtime_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(db);
    driver.abort();
}
