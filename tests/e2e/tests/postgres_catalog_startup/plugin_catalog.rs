//! Ordinary PostgreSQL startup and human Plugin catalog and data management.
use super::*;
use worker_runtime::auth::{
    BACKEND_RESOURCE_FETCH_PERMISSION, RUNTIME_REQUEST_SOURCE_PROOF_HEADER,
    RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
};

fn package(root: &Path, version: &str) -> Vec<u8> {
    use manifest::plugin::{
        PluginPackageLimits, PluginSourceKind, pack_plugin_package, read_plugin_directory,
    };
    let dir = root.join(format!("package-{version}"));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        include_str!("../../../../resources/plugin/templates/rust-component-tool/plugin.toml")
            .replace("0.1.0", version),
    )
    .unwrap();
    fs::write(
        dir.join("plugin.component.wasm"),
        include_bytes!("../../../../crates/plugin-pdk/tests/fixtures/tool-v2.component.wasm"),
    )
    .unwrap();
    let limits = PluginPackageLimits::default();
    pack_plugin_package(
        &read_plugin_directory(&dir, PluginSourceKind::Explicit, &limits).unwrap(),
        &limits,
    )
    .unwrap()
    .bytes
}

async fn json_response(request: RequestBuilder, expected: StatusCode) -> Value {
    let response = request.send().await.unwrap();
    let status = response.status();
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(status, expected, "{body}");
    body
}

#[track_caller]
fn assert_status(
    request: RequestBuilder,
    expected: StatusCode,
) -> impl std::future::Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        let response = request.send().await.unwrap();
        assert_eq!(
            response.status(),
            expected,
            "unexpected response at {caller}: {}",
            response.text().await.unwrap()
        );
    }
}

async fn seed_plugin_data(
    db: &mut tokio_postgres::Client,
    workspace: &str,
    installation: &str,
    artifact: &str,
) {
    // Seed only the retained data that would have been created by a Plugin
    // invocation. The installation, lifecycle commands and purge use HTTP.
    let tx = db.transaction().await.unwrap();
    tx.batch_execute("SET LOCAL search_path = yoi_catalog, pg_temp")
        .await
        .unwrap();
    let fingerprint = format!("sha256:{}", "a".repeat(64));
    tx.execute(
        "INSERT INTO plugin_execution_plans
         (workspace_id,plan_id,actor,operation_key,fingerprint,plan_json,pin_state)
         VALUES ($1,'fixture-plan','fixture','retained-plan',$2,'{}','released')",
        &[&workspace, &fingerprint],
    )
    .await
    .unwrap();
    // The mutation key survives retention, but its result body has expired.
    tx.execute(
        "INSERT INTO plugin_invocations
         (workspace_id,invocation_id,plan_id,plan_fingerprint,installation_id,runtime_id,worker_id,
          execution_json,consumer_key,consumer_json,created_at_ms,expires_at_ms,expired)
         VALUES ($1,'fixture-invocation','fixture-plan',$2,$3,'fixture-runtime','fixture-worker',
                 $4,$5,$6,1,2,TRUE)",
        &[
            &workspace,
            &fingerprint,
            &installation,
            &json!({"runtime_id":"fixture-runtime","worker_id":"fixture-worker",
                     "principal_id":"worker:fixture-runtime/fixture-worker"})
            .to_string(),
            &json!(["tool_call", "fixture-call"]).to_string(),
            &serde_json::to_string(&server_api::PluginConsumer::ToolCall {
                tool_call_id: "fixture-call".into(),
                tool_name: "example_echo".into(),
            })
            .unwrap(),
        ],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO yoi_catalog.plugin_data_cells
         (workspace_id,installation_id,ticket_id,collection,schema_id,schema_version,cell_key,last_write,value_json)
         VALUES ($1,$2,'retained-ticket','notes','note','1','live','fixture-put','{\"note\":\"private\"}'),
                ($1,$2,'retained-ticket','notes','note','1','deleted','fixture-delete',NULL)",
        &[&workspace, &installation],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO yoi_catalog.plugin_data_cursors
         (workspace_id,installation_id,cursor_token,namespace_digest,after_key,expires_at_ms)
         VALUES ($1,$2,'pdc-' || repeat('a',64),'sha256:' || repeat('b',64),'deleted',$3)",
        &[
            &workspace,
            &installation,
            &(chrono::Utc::now().timestamp_millis() + 600_000),
        ],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO yoi_catalog.plugin_data_receipts
         (workspace_id,invocation_id,operation_key,namespace_json,fingerprint,mutation_id,result_digest)
         VALUES ($1,'fixture-invocation','fixture-put',$2,'sha256:' || repeat('c',64),
                 'fixture-put','sha256:' || repeat('d',64))",
        &[&workspace, &json!({"installation_id": installation}).to_string()],
    )
    .await
    .unwrap();
    tx.execute(
        "INSERT INTO yoi_catalog.plugin_references (workspace_id,kind,owner,installation_id,artifact_digest)
         VALUES ($1,'data','fixture-data',$2,$3)",
        &[&workspace, &installation, &artifact],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
}

async fn assert_runtime_cannot_manage_plugin_data(
    http: &Client,
    url: &str,
    workspace: &str,
    token: &str,
    state_path: &str,
    purge_path: &str,
    purge: &Value,
) {
    let runtime = RuntimeIdentityMaterial::generate("plugin-data-proof-runtime").unwrap();
    // Register a real identity against a reserved local port; no Runtime process
    // or network calls to an external endpoint are needed for signed requests.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let registration = json_response(
        http.post(format!("{url}/api/w/{workspace}/runtimes"))
            .bearer_auth(token)
            .json(&json!({
                "endpoint": format!("http://{}", socket.local_addr().unwrap()),
                "public_bundle": {
                    "identity_id": runtime.identity_id,
                    "public_key": runtime.public_key,
                },
            })),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(registration["runtime_id"], runtime.identity_id);
    let signer = RuntimeRequestSourceSigner::from_identity(&runtime);
    let signed = |method: reqwest::Method, path: &str, body: Vec<u8>| {
        let proof = signer
            .issue(
                url,
                workspace,
                None,
                BACKEND_RESOURCE_FETCH_PERMISSION,
                method.as_str(),
                path,
                &body,
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        let request = http
            .request(method, format!("{url}{path}"))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof);
        if body.is_empty() {
            request
        } else {
            request
                .header("content-type", "application/json")
                .body(body)
        }
    };
    // The registered signer can fetch Runtime config, so the rejection is not
    // caused by an unregistered identity or malformed proof fixture.
    let config = format!("/api/w/{workspace}/runtime-config?profile=builtin%3Acoder");
    assert_status(
        signed(reqwest::Method::GET, &config, vec![]),
        StatusCode::OK,
    )
    .await;
    for request in [
        signed(reqwest::Method::GET, state_path, vec![]),
        signed(
            reqwest::Method::POST,
            purge_path,
            serde_json::to_vec(purge).unwrap(),
        ),
    ] {
        let response = request.send().await.unwrap();
        assert!(
            matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
            ),
            "Runtime proof must not authorize human Plugin data management: {}",
            response.status()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_plugin_catalog_replays_operations_after_pg_and_server_restart() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let product = Product::with_selector(CatalogSelector::Product);
    let config = product.config("plugin-catalog.toml", &pg_config, CATALOG_ID);
    let root = product.fixture.root().join("plugin-host");
    fs::create_dir_all(root.join("server/feature-storage")).unwrap();
    Product::set_drive_root(&config, &root.canonicalize().unwrap());
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let first = product.serve(&config, true);
    let url = ready(&first, &http).await;
    let owner = product.hosting_admin(&config, "plugin-owner");
    let token = owner["access_token"].as_str().unwrap();
    let outsider = product.hosting_admin(&config, "plugin-outsider");
    let other_token = outsider["access_token"].as_str().unwrap();
    let workspace = json_response(
        http.post(format!("{url}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&json!({
                "operation_key":"product-plugin-ws", "display_name":"Plugin fixture"
            })),
        StatusCode::CREATED,
    )
    .await;
    let workspace = workspace["workspace"]["workspace_id"].as_str().unwrap();
    let base = format!("{url}/api/w/{workspace}");
    json_response(
        http.get(format!("{base}/plugins")),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    json_response(
        http.get(format!("{base}/plugins")).bearer_auth(other_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    let upload = |version: &str| {
        http.post(format!("{base}/plugin-uploads"))
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(package(product.fixture.root(), version))
    };
    let candidate = json_response(upload("0.1.0"), StatusCode::OK).await;
    let install =
        json!({"upload_id": candidate["upload_id"], "operation_key":"install", "alias":"tool"});
    let post = |path: &str, payload: &Value| http.post(path).bearer_auth(token).json(payload);
    let plugins = format!("{base}/plugins");
    let (a, b) = tokio::join!(
        json_response(post(&plugins, &install), StatusCode::OK),
        json_response(post(&plugins, &install), StatusCode::OK),
    );
    assert_eq!(a, b);
    let operation = a["operation_id"].as_str().unwrap();
    let id = a["installation"]["installation_id"].as_str().unwrap();
    let installed = format!("{plugins}/{id}");
    let next = json_response(upload("0.2.0"), StatusCode::OK).await;
    let added = json_response(post(&format!("{installed}/artifacts"), &json!({
        "upload_id":next["upload_id"],"operation_key":"add","expected_last_operation":operation
    })), StatusCode::OK).await;
    let (mut db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let first_digest = candidate["artifact"]["artifact_digest"].as_str().unwrap();
    seed_plugin_data(&mut db, workspace, id, first_digest).await;

    let state_path = format!("/api/w/{workspace}/plugins/{id}/data-state");
    let purge_path = format!("/api/w/{workspace}/plugins/{id}/data-purge");
    let state_url = format!("{url}{state_path}");
    let purge_url = format!("{url}{purge_path}");
    let state = || http.get(&state_url).bearer_auth(token);
    let revoke = format!("{installed}/revoke");
    assert_status(state(), StatusCode::CONFLICT).await;
    let revoked = json_response(
        post(
            &revoke,
            &json!({
                "artifact_digest":next["artifact"]["artifact_digest"], "operation_key":"revoke-next",
                "expected_last_operation":added["operation_id"],"reason":"retired package"
            }),
        ),
        StatusCode::OK,
    )
    .await;
    // Revoking one artifact is insufficient while another is still live.
    assert_status(state(), StatusCode::CONFLICT).await;
    let revoked = json_response(
        post(
            &revoke,
            &json!({
                "artifact_digest":first_digest, "operation_key":"revoke-first",
                "expected_last_operation":revoked["operation_id"],"reason":"retired package"
            }),
        ),
        StatusCode::OK,
    )
    .await;
    let observed = json_response(state(), StatusCode::OK).await;
    assert_eq!(
        observed["installation_last_operation"],
        revoked["operation_id"]
    );
    assert_eq!(observed["cell_count"], 2);
    let digest = observed["cells_digest"].as_str().unwrap();
    assert!(digest.starts_with("sha256:") && digest.len() == 71);
    assert_eq!(
        observed.as_object().unwrap().len(),
        3,
        "data-state must return only the snapshot, not cell contents"
    );
    let purge = json!({"operation_key":"purge", "expected":observed});

    assert_status(http.get(&state_url), StatusCode::UNAUTHORIZED).await;
    assert_status(http.post(&purge_url).json(&purge), StatusCode::UNAUTHORIZED).await;
    // A Workspace member can read the installation but cannot observe or purge data.
    let member_account = outsider["user"]["account_id"].as_str().unwrap();
    db.execute(
        "INSERT INTO yoi_catalog.workspace_members (workspace_id,account_id,membership_key)
         VALUES ($1,$2,'plugin-data-member')",
        &[&workspace, &member_account],
    )
    .await
    .unwrap();
    assert_status(
        http.get(&installed).bearer_auth(other_token),
        StatusCode::OK,
    )
    .await;
    assert_status(
        http.get(&state_url).bearer_auth(other_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        http.post(&purge_url).bearer_auth(other_token).json(&purge),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_runtime_cannot_manage_plugin_data(
        &http,
        &url,
        workspace,
        token,
        &state_path,
        &purge_path,
        &purge,
    )
    .await;

    let uninstall_url = format!("{installed}/uninstall");
    let uninstall = json!({
        "operation_key":"uninstall", "expected_last_operation":revoked["operation_id"]
    });
    assert_status(post(&uninstall_url, &uninstall), StatusCode::CONFLICT).await;
    db.execute(
        "INSERT INTO yoi_catalog.plugin_references (workspace_id,kind,owner,installation_id,artifact_digest)
         VALUES ($1,'config','fixture-config',$2,$3)",
        &[&workspace, &id, &first_digest],
    )
    .await
    .unwrap();

    let mut changed = purge.clone();
    changed["expected"]["cells_digest"] = json!(format!("sha256:{}", "0".repeat(64)));
    assert_status(post(&purge_url, &changed), StatusCode::CONFLICT).await;
    assert_eq!(json_response(state(), StatusCode::OK).await, observed);
    let (receipt, duplicate) = tokio::join!(
        json_response(post(&purge_url, &purge), StatusCode::OK),
        json_response(post(&purge_url, &purge), StatusCode::OK),
    );
    assert_eq!(receipt, duplicate);
    assert!(
        receipt["purge_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(receipt["observed"], observed);
    // Reusing the key with a different expectation is not an exact replay.
    assert_status(post(&purge_url, &changed), StatusCode::CONFLICT).await;
    let mut stale = purge.clone();
    stale["operation_key"] = json!("new-key-same-preimage");
    assert_status(post(&purge_url, &stale), StatusCode::CONFLICT).await;
    assert_status(
        http.post(&purge_url).bearer_auth(other_token).json(&purge),
        StatusCode::FORBIDDEN,
    )
    .await;
    let empty = json_response(state(), StatusCode::OK).await;
    assert_eq!(empty["cell_count"], 0);
    assert_ne!(empty["cells_digest"], observed["cells_digest"]);
    assert_eq!(
        empty["installation_last_operation"],
        observed["installation_last_operation"]
    );

    let retained = db.query_one(
        "SELECT (SELECT count(*) FROM yoi_catalog.plugin_data_cells WHERE workspace_id=$1 AND installation_id=$2),
                (SELECT count(*) FROM yoi_catalog.plugin_data_cursors WHERE workspace_id=$1 AND installation_id=$2),
                (SELECT count(*) FROM yoi_catalog.plugin_references WHERE workspace_id=$1 AND installation_id=$2 AND kind='data'),
                (SELECT count(*) FROM yoi_catalog.plugin_references WHERE workspace_id=$1 AND installation_id=$2 AND kind='config'),
                (SELECT count(*) FROM yoi_catalog.plugin_data_receipts WHERE workspace_id=$1 AND invocation_id='fixture-invocation'),
                (SELECT count(*) FROM yoi_catalog.plugin_data_purges WHERE workspace_id=$1 AND installation_id=$2)",
        &[&workspace, &id],
    ).await.unwrap();
    let counts: [i64; 6] = std::array::from_fn(|idx| retained.get(idx));
    assert_eq!(counts, [0, 0, 0, 1, 1, 1]);
    // Purge must not release the independent config holder.
    assert_status(post(&uninstall_url, &uninstall), StatusCode::CONFLICT).await;
    assert_eq!(
        db.execute(
            "DELETE FROM yoi_catalog.plugin_references
         WHERE workspace_id=$1 AND installation_id=$2 AND kind='config' AND owner='fixture-config'",
            &[&workspace, &id],
        )
        .await
        .unwrap(),
        1
    );
    let removed = json_response(post(&uninstall_url, &uninstall), StatusCode::OK).await;
    assert_eq!(removed["installation"]["uninstalled"], true);
    assert_status(state(), StatusCode::CONFLICT).await;
    let new_purge = json!({"operation_key":"after-uninstall", "expected":empty});
    assert_status(post(&purge_url, &new_purge), StatusCode::CONFLICT).await;
    assert_eq!(
        json_response(post(&purge_url, &purge), StatusCode::OK).await,
        receipt
    );
    assert_eq!(
        db.execute(
            "UPDATE yoi_catalog.plugin_uploads SET expires_at=0 WHERE workspace_id=$1",
            &[&workspace]
        )
        .await
        .unwrap(),
        2
    );
    first.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.restart().await;
    let second = product.serve(&config, false);
    let url = ready(&second, &http).await;
    let base = format!("{url}/api/w/{workspace}");
    let plugins = format!("{base}/plugins");
    assert_eq!(
        json_response(post(&plugins, &install), StatusCode::OK).await,
        a
    );
    assert_eq!(
        json_response(post(&format!("{url}{purge_path}"), &purge), StatusCode::OK).await,
        receipt
    );
    assert_eq!(
        json_response(
            http.get(format!("{base}/plugin-operations/{operation}"))
                .bearer_auth(token),
            StatusCode::OK
        )
        .await,
        a
    );
    assert_eq!(
        json_response(
            http.get(format!("{plugins}/{id}")).bearer_auth(token),
            StatusCode::OK
        )
        .await,
        removed["installation"]
    );
    let mut summary = removed["installation"].clone();
    summary
        .as_object_mut()
        .unwrap()
        .remove("artifacts")
        .unwrap();
    assert_eq!(
        json_response(http.get(&plugins).bearer_auth(token), StatusCode::OK).await["installations"],
        json!([summary])
    );
    second.shutdown().unwrap();
    pg.stop();
    product.finish();
}
