use super::*;
use crate::{
    plugin_settings::tests::package_with_schema,
    worker_source::runtime_request::{
        postgres::{
            PgSession,
            catalog::{CatalogEndpoint, OpenCatalog},
        },
        postgres_tests::pg_fixture::PgFixture,
    },
    workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore,
};

struct Fixture {
    db: PgSession,
    catalog: PostgresCatalog,
    owner: RequestActor,
    member: RequestActor,
    workspace: String,
    other: String,
    _data: tempfile::TempDir,
    _pg: PgFixture,
}

impl Fixture {
    async fn new() -> Self {
        let pg = PgFixture::start().await;
        let config = pg.config();
        let [tokio_postgres::config::Host::Unix(socket_dir)] = config.get_hosts() else {
            panic!("fixture requires a private local socket");
        };
        let data = tempfile::tempdir().unwrap();
        let root = data.path().canonicalize().unwrap();
        std::fs::create_dir_all(super::super::catalog::feature_storage_root(&root)).unwrap();
        let catalog = PostgresCatalog::open_for_serve(
            CatalogEndpoint {
                socket_dir,
                port: config.get_ports()[0],
                database: config.get_dbname().unwrap(),
                user: config.get_user().unwrap(),
                catalog_id: uuid::Uuid::from_u128(1),
            },
            OpenCatalog::InitializeEmpty,
            Some(root),
        )
        .await
        .unwrap();
        let db = PgSession::connect(&config).await.unwrap();
        db.client
            .batch_execute("SET search_path=yoi_catalog")
            .await
            .unwrap();
        db.client
            .batch_execute(
                "INSERT INTO accounts VALUES ('owner','user','owner','Owner','1','1'),
                                         ('member','user','member','Member','1','1');
             INSERT INTO users VALUES ('owner-user','owner','owner','Owner','1','1'),
                                      ('member-user','member','member','Member','1','1');",
            )
            .await
            .unwrap();
        let signing = std::sync::Arc::new(InMemoryWorkspaceSigningMaterialStore::default());
        let create = async |key: &str| {
            catalog
                .create_workspace(
                    server_api::WorkspaceCreateRequest {
                        display_name: key.into(),
                        operation_key: key.into(),
                        repository: None,
                    },
                    "owner".into(),
                    signing.clone(),
                )
                .await
                .unwrap()
                .workspace
                .workspace_id
        };
        let workspace = create("catalog-one").await;
        let other = create("catalog-two").await;
        db.client.execute(
            "INSERT INTO workspace_members(workspace_id,account_id,membership_key) VALUES($1,'member','grant')",
            &[&workspace],
        ).await.unwrap();
        let actor = |account: &str| RequestActor {
            account_id: account.into(),
            user_id: format!("{account}-user"),
            handle: account.into(),
            display_name: account.into(),
            auth_method: server_api::ActorAuthMethod::BrowserSession,
        };
        Self {
            db,
            catalog,
            owner: actor("owner"),
            member: actor("member"),
            workspace,
            other,
            _data: data,
            _pg: pg,
        }
    }
}

fn package(version: &str) -> Vec<u8> {
    package_with_schema(version, "{ mode = String; }")
}

#[tokio::test]
#[ignore = "requires pinned PostgreSQL 17; use the isolated PostgreSQL test fixture"]
async fn postgres_plugin_catalog_replays_history_and_retains_pins() {
    let f = Fixture::new().await;
    let store = &f.catalog;
    let ws = &f.workspace;
    let actor = &f.owner;
    let upload = store
        .plugin_upload(ws, actor, package("0.1.0"))
        .await
        .unwrap();
    let install = PluginInstallRequest {
        upload_id: upload.upload_id,
        alias: "echo".into(),
        operation_key: "install".into(),
    };
    assert!(matches!(
        store.plugin_install(ws, &f.member, &install).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    let (first, same) = tokio::join!(
        store.plugin_install(ws, actor, &install),
        store.plugin_install(ws, actor, &install)
    );
    let first = first.unwrap();
    assert_eq!(same.unwrap(), first);
    let installation = &first.installation.installation_id;
    let changed = PluginInstallRequest {
        alias: "changed".into(),
        ..install.clone()
    };
    assert!(matches!(
        store.plugin_install(ws, actor, &changed).await,
        Err(Error::PluginCatalog(PluginCatalogError::Conflict))
    ));
    assert_eq!(
        store
            .plugin_show(ws, &f.member, installation)
            .await
            .unwrap(),
        first.installation
    );
    assert!(matches!(
        store.plugin_show(&f.other, &f.member, installation).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    let upload = store
        .plugin_upload(ws, actor, package("0.2.0"))
        .await
        .unwrap();
    let add = PluginAddArtifactRequest {
        upload_id: upload.upload_id,
        expected_last_operation: first.operation_id.clone(),
        operation_key: "add".into(),
    };
    let added = store
        .plugin_add_artifact(ws, actor, installation, &add)
        .await
        .unwrap();
    assert_eq!(added.installation.artifacts.len(), 2);
    let revoked_digest = &first.installation.artifacts[0].artifact_digest;
    f.db.client
        .execute(
            "INSERT INTO plugin_references VALUES($1,'config','workspace-config',$2,$3)",
            &[&ws, &installation, &revoked_digest],
        )
        .await
        .unwrap();
    let revoke = PluginRevokeRequest {
        expected_last_operation: added.operation_id,
        artifact_digest: revoked_digest.clone(),
        reason: "retired".into(),
        operation_key: "revoke".into(),
    };
    let revoked = store
        .plugin_revoke(ws, actor, installation, &revoke)
        .await
        .unwrap();
    assert_eq!(
        revoked
            .installation
            .artifacts
            .iter()
            .find(|a| &a.artifact_digest == revoked_digest)
            .unwrap()
            .revocation_reason
            .as_deref(),
        Some("retired")
    );
    let uninstall = PluginUninstallRequest {
        expected_last_operation: revoked.operation_id,
        operation_key: "uninstall".into(),
    };
    assert!(matches!(
        store
            .plugin_uninstall(ws, actor, installation, &uninstall)
            .await,
        Err(Error::PluginCatalog(PluginCatalogError::Referenced))
    ));
    f.db.client
        .execute(
            "DELETE FROM plugin_references WHERE workspace_id=$1 AND owner='workspace-config'",
            &[&ws],
        )
        .await
        .unwrap();
    let retired = store
        .plugin_uninstall(ws, actor, installation, &uninstall)
        .await
        .unwrap();
    assert!(retired.installation.uninstalled);
    assert_eq!(retired.installation.artifacts.len(), 2);
    f.db.client
        .execute(
            "UPDATE plugin_uploads SET expires_at=1 WHERE workspace_id=$1",
            &[&ws],
        )
        .await
        .unwrap();
    std::fs::remove_dir_all(store.plugin_catalog_root().unwrap().join("blobs")).unwrap();
    assert_eq!(
        store.plugin_install(ws, actor, &install).await.unwrap(),
        first
    );
    assert_eq!(
        store
            .plugin_uninstall(ws, actor, installation, &uninstall)
            .await
            .unwrap(),
        retired
    );
    assert_eq!(
        store
            .plugin_operation(ws, &f.member, &first.operation_id)
            .await
            .unwrap(),
        first
    );
    f.db.client
        .execute(
            "DELETE FROM workspace_members WHERE workspace_id=$1 AND account_id='member'",
            &[&ws],
        )
        .await
        .unwrap();
    assert!(matches!(
        store
            .plugin_operation(ws, &f.member, &first.operation_id)
            .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));

    let bytes = package("0.3.0");
    let upload = store.plugin_upload(ws, actor, bytes.clone()).await.unwrap();
    let blob = store
        .plugin_catalog_root()
        .unwrap()
        .join("blobs")
        .join(&upload.artifact.artifact_digest[7..]);
    std::fs::remove_file(blob).unwrap();
    let new_install = PluginInstallRequest {
        alias: install.alias.clone(),
        upload_id: upload.upload_id,
        operation_key: "install-after-retirement".into(),
    };
    assert!(matches!(
        store.plugin_install(ws, actor, &new_install).await,
        Err(Error::PluginCatalog(PluginCatalogError::Unavailable))
    ));
    // Republishing identical bytes does not rewrite the original upload; the
    // failed install did not save a decision or consume its operation key.
    store.plugin_upload(ws, actor, bytes).await.unwrap();
    let new_install = store.plugin_install(ws, actor, &new_install).await.unwrap();
    let page = store
        .plugin_list(
            ws,
            actor,
            &PluginListRequest {
                limit: Some(1),
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(page.installations.len(), 1);
    let cursor = page.next_cursor.unwrap();
    let next = store
        .plugin_list(
            ws,
            actor,
            &PluginListRequest {
                limit: Some(1),
                cursor: Some(cursor.clone()),
            },
        )
        .await
        .unwrap();
    let ids = [
        page.installations[0].installation_id.as_str(),
        next.installations[0].installation_id.as_str(),
    ];
    assert!(ids.contains(&installation.as_str()));
    assert!(ids.contains(&new_install.installation.installation_id.as_str()));
    assert!(next.next_cursor.is_none());
    assert!(matches!(
        store
            .plugin_list(
                &f.other,
                actor,
                &PluginListRequest {
                    limit: None,
                    cursor: Some(cursor)
                }
            )
            .await,
        Err(Error::PluginCatalog(PluginCatalogError::Invalid))
    ));
}

#[tokio::test]
#[ignore = "requires pinned PostgreSQL 17; use the isolated PostgreSQL test fixture"]
async fn postgres_plugin_catalog_caps_are_workspace_scoped() {
    let mut f = Fixture::new().await;
    let ws = &f.workspace;
    let bytes = package("0.1.0");
    f.catalog
        .plugin_upload(ws, &f.owner, bytes.clone())
        .await
        .unwrap();
    // Seed all except one slot with rows that use the same verified immutable
    // artifact; cap behavior should not depend on writing 32 specimen files.
    f.db.client.execute(
        "INSERT INTO plugin_uploads
         SELECT workspace_id,'fixture-' || n,actor,expires_at,artifact_digest,artifact_size,metadata_json
         FROM plugin_uploads CROSS JOIN generate_series(1::bigint,$2) n WHERE workspace_id=$1",
        &[&ws, &(MAX_ACTOR_UPLOADS - 2)],
    ).await.unwrap();
    let tx = f.db.client.transaction().await.unwrap();
    lock_catalog(&tx, ws).await.unwrap();
    // This call must commit while the other workspace holds its catalog lock.
    f.catalog
        .plugin_upload(&f.other, &f.owner, bytes.clone())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (one, two) = tokio::join!(
        f.catalog.plugin_upload(ws, &f.owner, bytes.clone()),
        f.catalog.plugin_upload(ws, &f.owner, bytes)
    );
    assert!(matches!(
        (one, two),
        (Ok(_), Err(Error::PluginCatalog(PluginCatalogError::Quota)))
            | (Err(Error::PluginCatalog(PluginCatalogError::Quota)), Ok(_))
    ));
}

#[path = "postgres_plugin_send_tests.rs"]
mod send;

#[path = "postgres_plugin_begin_tests.rs"]
mod begin;
