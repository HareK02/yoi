//! Historical Drive grant HTTP routes on the isolated product Server. Seed old
//! rows explicitly: the product cannot issue these grants. No content API or
//! feature-local SQLite file is part of this audit fixture.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_drive_grant_audit_preserves_scope_conflicts_and_restart() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::new();
    let config = product.config("drive-audit.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let child = product.serve(&config, true);
    let url = ready(&child, &http).await;
    let owner = product.hosting_admin(&config, "audit-owner");
    let owner_token = owner["access_token"].as_str().unwrap();
    let owner_account = owner["user"]["account_id"].as_str().unwrap();
    let outsider = product.hosting_admin(&config, "audit-other");
    let outsider_token = outsider["access_token"].as_str().unwrap();
    let outsider_account = outsider["user"]["account_id"].as_str().unwrap();
    db.batch_execute("SET search_path=yoi_catalog,pg_temp;")
        .await
        .unwrap();
    db.execute("INSERT INTO workspaces VALUES ('audit-w','Audit','active','1','1',$1), ('other-w','Other','active','1','1',$2)",
        &[&owner_account, &outsider_account]).await.unwrap();
    db.batch_execute("INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
        VALUES ('audit-w','remote','worker-2','Fixture','normal','1','1');
        INSERT INTO workspace_drive_grants (workspace_id,grant_id,runtime_id,worker_id,access,created_by,created_at)
        VALUES ('audit-w',3,'remote','worker-1','read_write','historical-actor','1'),
               ('audit-w',41,'remote','worker-2','read_only','historical-actor','1'),
               ('other-w',42,'remote','worker-2','read_only','historical-actor','1');").await.unwrap();
    let path = "/api/w/audit-w/drive/grants";
    let route = format!("{url}{path}");
    let page = workspace_json(
        http.get(format!("{route}?limit=1"))
            .bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(page["next_after"], "3");
    assert_eq!(page["grants"].as_array().unwrap().len(), 1);
    assert_eq!(page["grants"][0]["created_by"], "historical-actor");
    assert_eq!(page["grants"][0]["access"], "read_write");
    let tail = workspace_json(
        http.get(format!("{route}?after=3&limit=1"))
            .bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert!(tail["next_after"].is_null());
    assert_eq!(tail["grants"][0]["grant_id"], "41");
    assert_eq!(tail["grants"].as_array().unwrap().len(), 1);
    for request in [
        http.get(&route).bearer_auth(outsider_token),
        http.get(&route),
        http.get(&route)
            .bearer_auth(owner_token)
            .header("x-yoi-worker-id", "worker-1"),
    ] {
        workspace_json(request, StatusCode::FORBIDDEN).await;
    }
    workspace_json(
        http.post(&route).bearer_auth(owner_token).json(&json!({
            "runtime_id":"remote", "worker_id":"worker-2", "access":"read_only"
        })),
        StatusCode::BAD_REQUEST,
    )
    .await;
    workspace_json(
        http.delete(format!("{route}/42")).bearer_auth(owner_token),
        StatusCode::NOT_FOUND,
    )
    .await;
    workspace_json(
        http.get(format!("{route}?after=03"))
            .bearer_auth(owner_token),
        StatusCode::BAD_REQUEST,
    )
    .await;

    db.batch_execute(
        "ALTER TABLE workspace_drive_grants ADD CONSTRAINT fixture_no_revoke CHECK (NOT revoked)",
    )
    .await
    .unwrap();
    workspace_json(
        http.delete(format!("{route}/3")).bearer_auth(owner_token),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert!(
        !db.query_one(
            "SELECT revoked FROM workspace_drive_grants WHERE grant_id=3",
            &[]
        )
        .await
        .unwrap()
        .get::<_, bool>(0)
    );
    // Worker deletion and its audit revocation must also roll back together.
    let delete_worker =
        "DELETE FROM worker_registry WHERE workspace_id='audit-w' AND worker_id='worker-2'";
    assert!(db.execute(delete_worker, &[]).await.is_err());
    assert!(db.query_one("SELECT EXISTS(SELECT 1 FROM worker_registry WHERE workspace_id='audit-w' AND worker_id='worker-2')", &[]).await.unwrap().get::<_, bool>(0));
    db.batch_execute("ALTER TABLE workspace_drive_grants DROP CONSTRAINT fixture_no_revoke")
        .await
        .unwrap();
    // Browser-cookie mutation remains disabled, so use the same owner's bearer
    // concurrently; the audit transaction must retain the first timestamp.
    let revoke = || {
        workspace_json(
            http.delete(format!("{route}/3")).bearer_auth(owner_token),
            StatusCode::OK,
        )
    };
    let (first, second) = tokio::join!(revoke(), revoke());
    assert_eq!(first, second);
    assert_eq!(first["revoked"], true);
    assert_eq!(first["revoked_by"], owner_account);
    assert_eq!(db.execute(delete_worker, &[]).await.unwrap(), 1);
    let untouched: bool = db
        .query_one(
            "SELECT NOT revoked FROM workspace_drive_grants WHERE grant_id=42",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(untouched);

    child.shutdown().unwrap();
    let restarted = product.serve(&config, false);
    let url = ready(&restarted, &http).await;
    let page = workspace_json(
        http.get(format!("{url}{path}")).bearer_auth(owner_token),
        StatusCode::OK,
    )
    .await;
    assert_eq!(page["grants"][0], first);
    assert_eq!(page["grants"][1]["grant_id"], "41");
    assert_eq!(page["grants"][1]["revoked_by"], "server:worker-removal");
    assert!(page["grants"][1]["revoked_at"].is_string());
    assert_eq!(page["grants"].as_array().unwrap().len(), 2);
    assert!(product.sqlite_barrier.is_file());
    restarted.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
