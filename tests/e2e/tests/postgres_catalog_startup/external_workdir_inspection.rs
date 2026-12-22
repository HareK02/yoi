//! Exercise the existing account-scoped GET through the normal yoi-server
//! binary with shared SQLite blocked. Seed durable state only; this is not a
//! provider WebSocket, attach, revoke, or cleanup end-to-end test.

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_selection_external_workdir_inspection_preserves_owner_and_history() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let (mut db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    let product = Product::with_selector(CatalogSelector::Product);
    let config = product.config("external-inspection.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let server = product.serve(&config, true);
    let url = ready(&server, &http).await;
    let owner = product.hosting_admin(&config, "external-inspection-owner");
    let owner_token = owner["access_token"].as_str().unwrap();
    let account = owner["user"]["account_id"].as_str().unwrap();
    let other = product.hosting_admin(&config, "external-inspection-member");
    let other_token = other["access_token"].as_str().unwrap();
    let workspace = workspace_json(
        http.post(format!("{url}{WORKSPACES}"))
            .bearer_auth(owner_token)
            .json(&json!({"operation_key":"external-ws","display_name":"External"})),
        StatusCode::CREATED,
    )
    .await;
    let workspace = workspace["workspace"]["workspace_id"].as_str().unwrap();
    let grant_route = format!("/api/w/{workspace}/external-workdir-grants/synthetic-grant");
    let tx = db.transaction().await.unwrap();
    tx.batch_execute("SET LOCAL search_path = yoi_catalog, pg_temp")
        .await
        .unwrap();
    tx.execute(
        "INSERT INTO external_workdir_grants
         (workspace_id,grant_id,workdir_id,provider_instance_id,display_name,permissions,created_by,
          created_at,generation,status,updated_at,session_credential_digest,reconnect_deadline_at,resource_owner)
         VALUES ($1,'synthetic-grant','external-fixture','fixture-provider','Fixture','read_only',$2,
                 '1',2,'offline','2','not-a-real-credential','2000-01-01T00:00:00Z','{\"state\":\"never_attached\"}')",
         &[&workspace, &account],
    ).await.unwrap();
    tx.execute(
        "INSERT INTO workdir_registry(workspace_id,workdir_id,source_kind,external_grant_id,
             materialization_status,cleanliness,created_at,updated_at)
         VALUES ($1,'external-fixture','external_grant','synthetic-grant','unknown','unknown','1','2')",
        &[&workspace],
    ).await.unwrap();
    tx.execute(
        "INSERT INTO external_workdir_connection_observations
         (workspace_id,grant_id,provider_instance_id,grant_generation,connection_generation,closed_reason,observed_at)
         VALUES ($1,'synthetic-grant','fixture-provider',1,1,'peer_closed','1'),
                ($1,'synthetic-grant','fixture-provider',2,3,'activation_failed','2'),
                ($1,'synthetic-grant','prior-provider',2,2,'heartbeat_timeout','2')",
        &[&workspace],
    ).await.unwrap();
    tx.commit().await.unwrap();

    let endpoint = format!("{url}{grant_route}");
    assert_eq!(
        http.get(&endpoint).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    workspace_json(
        http.get(&endpoint).bearer_auth(other_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    workspace_json(
        http.post(format!("{url}/api/w/{workspace}/members"))
            .bearer_auth(owner_token)
            .json(
                &json!({"operation_key":"add-member","expected_membership_change_key":null,
                "account_handle":"external-inspection-member"}),
            ),
        StatusCode::OK,
    )
    .await;
    let denied = workspace_json(
        http.get(&endpoint).bearer_auth(other_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert!(!denied.to_string().contains("fixture-provider"));
    let live = workspace_json(http.get(&endpoint).bearer_auth(owner_token), StatusCode::OK).await;
    assert_eq!(live["status"], "offline"); // An expired deadline is not a GET mutation.
    assert_eq!(live["working_directory_id"], "external-fixture");
    assert_eq!(
        live["connection_observations"],
        json!([
            {"grant_generation": 2, "connection_generation": 3, "closed_reason":"activation_failed", "failures": []}
        ])
    );
    assert!(!live.to_string().contains("not-a-real-credential"));

    let tx = db.transaction().await.unwrap();
    tx.batch_execute("SET LOCAL search_path = yoi_catalog, pg_temp")
        .await
        .unwrap();
    let mut retired = live;
    retired["status"] = json!("revoked");
    retired["cleanup_state"] = json!("completed");
    retired["connection_observations"] = json!([]);
    tx.execute(
        "INSERT INTO external_workdir_cleanup_receipts
          (workspace_id,grant_id,workdir_id,created_by,cleanup_document,response_json,connection_history_json,retired_at)
         VALUES ($1,'synthetic-grant','external-fixture',$2,'{\"request\":{\"grant_generation\":2}}',$3,
          '[{\"grant_generation\":1,\"connection_generation\":1,\"closed_reason\":\"peer_closed\"},
            {\"grant_generation\":2,\"connection_generation\":2,\"closed_reason\":\"revoke_acknowledged\"}]','3')",
        &[&workspace, &account, &retired.to_string()],
    ).await.unwrap();
    tx.execute(
        "DELETE FROM workdir_registry WHERE workspace_id=$1 AND workdir_id='external-fixture'",
        &[&workspace],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    server.shutdown().unwrap();
    let restarted = product.serve(&config, false);
    let endpoint = format!("{}{grant_route}", ready(&restarted, &http).await);
    workspace_json(
        http.get(&endpoint).bearer_auth(other_token),
        StatusCode::FORBIDDEN,
    )
    .await;
    let history =
        workspace_json(http.get(&endpoint).bearer_auth(owner_token), StatusCode::OK).await;
    retired["connection_observations"] = json!([
        {"grant_generation": 2, "connection_generation": 2, "closed_reason":"revoke_acknowledged", "failures": []}
    ]);
    assert_eq!(history, retired);
    restarted.shutdown().unwrap();
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
