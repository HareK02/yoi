//! Product bootstrap and restart with the catalog's regular policy store.
//! The legacy policy store never had a public policy settings HTTP endpoint.

use super::{
    CATALOG_ID, Client, Config, Host, NoTls, PgFixture, Product, StatusCode, WAIT, WORKSPACES,
    json, ready, workspace_json,
};
use worker_runtime::retention::DiagnosticsDisposition;
use yoi_workspace_server::{
    Error,
    retention::{
        ArchiveRetention, MetadataDisposition, WorkerRetentionError, WorkerRetentionPolicyUpdate,
    },
    worker_source::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
};

fn endpoint(config: &Config) -> CatalogEndpoint<'_> {
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("fixture requires a private socket");
    };
    CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id: CATALOG_ID.parse().unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_worker_retention_cas_keeps_pinned_policy_across_restart() {
    let mut pg = PgFixture::start().await;
    let pg_config = pg.config();
    let product = Product::new();
    let config = product.config("retention.toml", &pg_config, CATALOG_ID);
    let http = Client::builder().timeout(WAIT).no_proxy().build().unwrap();
    let first = product.serve(&config, true);
    let url = ready(&first, &http).await;
    let owner = product.hosting_admin(&config, "retention-owner");
    let member = product.hosting_admin(&config, "retention-member");
    let owner_account = owner["user"]["account_id"].as_str().unwrap();
    let member_account = member["user"]["account_id"].as_str().unwrap();
    let token = owner["access_token"].as_str().unwrap();
    let request = json!({"operation_key":"retention-init", "display_name":"Retention policy"});
    let created = workspace_json(
        http.post(format!("{url}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&request),
        StatusCode::CREATED,
    )
    .await;
    let workspace = created["workspace"]["workspace_id"].as_str().unwrap();
    let catalog = PostgresCatalog::open(endpoint(&pg_config), OpenCatalog::Existing)
        .await
        .unwrap();
    let current = catalog
        .worker_retention_policy(workspace, owner_account)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.updated_at, current.created_at);
    // Exact digest identity shared with the SQLite product's conservative seed.
    assert_eq!(
        current.policy_digest,
        "sha256:30d45d5d58a10dadf95c3bf831e589ea10c81dc76da9575bfd9fb13942b3d198"
    );
    let pin = catalog
        .worker_retention_policy_snapshot(
            workspace,
            owner_account,
            &current.policy_id,
            &current.policy_digest,
        )
        .await
        .unwrap()
        .unwrap();

    let (db, connection) = pg_config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.execute(
        "INSERT INTO yoi_catalog.workspace_members(workspace_id, account_id, membership_key) VALUES ($1,$2,'member-grant')",
        &[&workspace, &member_account],
    ).await.unwrap();
    let update = WorkerRetentionPolicyUpdate {
        metadata_disposition: MetadataDisposition::Purge,
        diagnostics_disposition: DiagnosticsDisposition::Retain,
        diagnostics_retention_seconds: Some(1234),
        archive_retention: ArchiveRetention::ForSeconds {
            seconds: 4_294_967_297,
        },
        ..pin.policy.clone()
    };
    assert!(matches!(
        catalog
            .worker_retention_policy(workspace, member_account)
            .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(matches!(
        catalog
            .worker_retention_policy_snapshot(
                workspace,
                member_account,
                &current.policy_id,
                &current.policy_digest
            )
            .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(matches!(
        catalog
            .update_worker_retention_policy(
                workspace,
                member_account,
                &current.policy_digest,
                &update
            )
            .await,
        Err(WorkerRetentionError::Store(
            Error::WorkspacePermissionDenied(_)
        ))
    ));

    db.batch_execute(
        "ALTER TABLE yoi_catalog.workspace_worker_retention_policies
                      ADD CONSTRAINT late_policy_fault CHECK (false) NOT VALID",
    )
    .await
    .unwrap();
    assert!(matches!(
        catalog
            .update_worker_retention_policy(
                workspace,
                owner_account,
                &current.policy_digest,
                &update
            )
            .await,
        Err(WorkerRetentionError::Store(Error::DbExecutorUnavailable))
    ));
    db.batch_execute("ALTER TABLE yoi_catalog.workspace_worker_retention_policies DROP CONSTRAINT late_policy_fault").await.unwrap();
    let snapshots = async || -> i64 {
        db.query_one("SELECT count(*) FROM yoi_catalog.workspace_worker_retention_policy_snapshots WHERE workspace_id=$1", &[&workspace])
            .await.unwrap().get(0)
    };
    assert_eq!(snapshots().await, 1);
    let invalid = WorkerRetentionPolicyUpdate {
        diagnostics_retention_seconds: None,
        ..update.clone()
    };
    assert!(matches!(
        catalog
            .update_worker_retention_policy(
                workspace,
                owner_account,
                &current.policy_digest,
                &invalid
            )
            .await,
        Err(WorkerRetentionError::Invalid(_))
    ));
    assert_eq!(snapshots().await, 1);
    let rival = WorkerRetentionPolicyUpdate {
        policy_id: "rival-policy".into(),
        ..pin.policy.clone()
    };
    let (one, two) = tokio::join!(
        catalog.update_worker_retention_policy(
            workspace,
            owner_account,
            &current.policy_digest,
            &update
        ),
        catalog.update_worker_retention_policy(
            workspace,
            owner_account,
            &current.policy_digest,
            &rival
        ),
    );
    let (winner, loser) = match (one, two) {
        (Ok(one), Err(two)) | (Err(two), Ok(one)) => (one, two),
        other => panic!("one CAS should win: {other:?}"),
    };
    assert!(
        matches!(loser, WorkerRetentionError::PolicyDigestConflict { expected, actual }
        if expected == current.policy_digest && actual == winner.policy_digest)
    );
    assert_eq!(snapshots().await, 2);
    let finite = catalog
        .update_worker_retention_policy(workspace, owner_account, &winner.policy_digest, &update)
        .await
        .unwrap();
    assert_eq!(finite.archive_retention, update.archive_retention);
    assert_eq!(
        finite.diagnostics_disposition,
        update.diagnostics_disposition
    );
    assert_eq!(
        finite.diagnostics_retention_seconds,
        update.diagnostics_retention_seconds
    );
    let snap_count = snapshots().await;
    let identical = catalog
        .update_worker_retention_policy(workspace, owner_account, &finite.policy_digest, &update)
        .await
        .unwrap();
    assert_eq!(identical.policy_digest, finite.policy_digest);
    assert_eq!(identical.created_at, finite.created_at);
    assert_eq!(snapshots().await, snap_count);

    first.shutdown().unwrap();
    drop(catalog);
    let second = product.serve(&config, false);
    let url = ready(&second, &http).await;
    let replay = workspace_json(
        http.post(format!("{url}{WORKSPACES}"))
            .bearer_auth(token)
            .json(&request),
        StatusCode::OK,
    )
    .await;
    assert_eq!(replay["replayed"], true);
    let catalog = PostgresCatalog::open(endpoint(&pg_config), OpenCatalog::Existing)
        .await
        .unwrap();
    assert_eq!(
        catalog
            .worker_retention_policy(workspace, owner_account)
            .await
            .unwrap(),
        Some(identical)
    );
    assert_eq!(
        catalog
            .worker_retention_policy_snapshot(
                workspace,
                owner_account,
                &current.policy_id,
                &current.policy_digest,
            )
            .await
            .unwrap(),
        Some(pin)
    );
    assert!(
        catalog
            .worker_retention_policy_snapshot(
                workspace,
                owner_account,
                &current.policy_id,
                "missing-digest",
            )
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(snapshots().await, snap_count);
    db.execute(
        "UPDATE yoi_catalog.workspaces SET owner_account_id = $1 WHERE workspace_id=$2",
        &[&member_account, &workspace],
    )
    .await
    .unwrap();
    assert!(matches!(
        catalog
            .update_worker_retention_policy(
                workspace,
                owner_account,
                &finite.policy_digest,
                &update
            )
            .await,
        Err(WorkerRetentionError::Store(
            Error::WorkspacePermissionDenied(_)
        ))
    ));
    assert_eq!(snapshots().await, snap_count);
    second.shutdown().unwrap();
    drop(catalog);
    drop(db);
    driver.abort();
    pg.stop();
    product.finish();
}
