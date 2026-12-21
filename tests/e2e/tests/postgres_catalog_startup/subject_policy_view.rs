//! Isolated PostgreSQL HTTP policy read. The native Subject is provisioned via
//! the existing Feature store only while the product is stopped; this test
//! neither seeds an authorization grant nor purports to test Subject launch.
use super::*;
use yoi_workspace_server::{
    FeatureStorage,
    subjektiv::{SubjectRole, SubjektivStore},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_subject_policy_view_rechecks_membership_and_native_subject() {
    let mut pg = PgFixture::start().await;
    let product = Product::new();
    let config = product.config("subject-policy.toml", &pg.config(), CATALOG_ID);
    let storage_fixture = ProcessFixture::new("subject-native-storage").unwrap();
    let data = storage_fixture.root().canonicalize().unwrap();
    let native_files = data.join("server/feature-storage");
    fs::create_dir_all(&native_files).unwrap();
    Product::set_drive_root(&config, &data);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let first = product.serve(&config, true);
    let url = ready(&first, &http).await;
    let owner = product.hosting_admin(&config, "subject-policy-owner");
    let member = product.hosting_admin(&config, "subject-policy-member");
    let outsider = product.hosting_admin(&config, "subject-policy-outsider");
    let owner = owner["access_token"].as_str().unwrap();
    let member_token = member["access_token"].as_str().unwrap();
    let outsider = outsider["access_token"].as_str().unwrap();
    let saved = workspace_json(
        http.post(format!("{url}{WORKSPACES}"))
            .bearer_auth(owner)
            .json(&json!({"operation_key":"subject-workspace","display_name":"Subject workspace"})),
        StatusCode::CREATED,
    )
    .await;
    let workspace = saved["workspace"]["workspace_id"].as_str().unwrap();
    let member_scope = format!("/api/w/{workspace}/members");
    workspace_json(http.post(format!("{url}{member_scope}")).bearer_auth(owner)
        .json(&json!({"operation_key":"grant-membership","expected_membership_change_key":null,"account_handle":"subject-policy-member"})), StatusCode::OK).await;
    first.shutdown().unwrap();
    let subject = {
        let scope = FeatureStorage::new(native_files)
            .workspace(workspace)
            .unwrap();
        let registration = SubjektivStore::register(&scope).unwrap();
        SubjektivStore::open(&scope, &registration)
            .unwrap()
            .create_subject(SubjectRole::new("test-role").unwrap())
            .unwrap()
            .id
    };
    let scope = format!("/api/w/{workspace}/subjektiv/subjects");
    let mut observed = None;
    for _ in 0..2 {
        let server = product.serve(&config, false);
        let url = ready(&server, &http).await;
        let policy = format!("{url}{scope}/{subject}/permission-policy");
        let owner_view = workspace_json(http.get(&policy).bearer_auth(owner), StatusCode::OK).await;
        assert_eq!(owner_view["policy"], Value::Null);
        assert_eq!(owner_view["change_id"], Value::Null);
        assert_eq!(owner_view["can_manage"], true);
        if let Some(prior) = &observed {
            assert_eq!(&owner_view, prior);
        }
        observed = Some(owner_view);
        let member_view =
            workspace_json(http.get(&policy).bearer_auth(member_token), StatusCode::OK).await;
        assert_eq!(member_view["can_manage"], false);
        workspace_json(
            http.get(&policy).bearer_auth(outsider),
            StatusCode::FORBIDDEN,
        )
        .await;
        workspace_json(
            http.get(&policy)
                .bearer_auth(owner)
                .header("x-yoi-worker-id", "fixture"),
            StatusCode::FORBIDDEN,
        )
        .await;
        workspace_json(
            http.get(format!("{url}{scope}/missing/permission-policy"))
                .bearer_auth(owner),
            StatusCode::NOT_FOUND,
        )
        .await;
        assert!(!data.join("server/server.db").exists());
        server.shutdown().unwrap();
    }
    storage_fixture.cleanup().unwrap();
    pg.stop();
    product.finish();
}
