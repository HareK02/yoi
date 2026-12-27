//! Ordinary PostgreSQL startup and human Plugin catalog management without a Runtime.
use super::*;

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
    let revoked = json_response(
        post(
            &format!("{installed}/revoke"),
            &json!({
                "artifact_digest":next["artifact"]["artifact_digest"], "operation_key":"revoke",
                "expected_last_operation":added["operation_id"],"reason":"retired package"
            }),
        ),
        StatusCode::OK,
    )
    .await;
    let removed = json_response(
        post(
            &format!("{installed}/uninstall"),
            &json!({
                "operation_key":"uninstall", "expected_last_operation":revoked["operation_id"]
            }),
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(removed["installation"]["uninstalled"], true);
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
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
