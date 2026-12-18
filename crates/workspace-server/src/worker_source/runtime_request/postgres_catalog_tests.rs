use tokio_postgres::{Config, config::Host};
use uuid::Uuid;

use super::pg_fixture::PgFixture;
use crate::{
    Error,
    auth::token_hash,
    hosts::merge_workspace_runtime_bindings,
    worker_source::runtime_request::postgres::{
        PgSession,
        catalog::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
    },
};

const CATALOG_ID: Uuid = Uuid::from_u128(1);

fn endpoint(config: &Config, catalog_id: Uuid) -> CatalogEndpoint<'_> {
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("fixture requires a private local socket");
    };
    CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id,
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn catalog_open_does_not_adopt_or_reinitialize() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let open = |mode| PostgresCatalog::open(endpoint(&config, CATALOG_ID), mode);
    assert!(matches!(
        open(OpenCatalog::Existing).await,
        Err(Error::Config(_))
    ));

    observer
        .client
        .batch_execute(
            "CREATE TABLE public.foreign_catalog (id INTEGER PRIMARY KEY);
                                   INSERT INTO public.foreign_catalog VALUES (17)",
        )
        .await
        .unwrap();
    assert!(matches!(
        open(OpenCatalog::InitializeEmpty).await,
        Err(Error::Config(_))
    ));
    let row = observer
        .client
        .query_one(
            "SELECT id, to_regnamespace('yoi_catalog') IS NULL FROM public.foreign_catalog",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i32>(0), 17);
    assert!(
        row.get::<_, bool>(1),
        "a rejected initialization must not create a schema"
    );
    observer
        .client
        .batch_execute("DROP TABLE public.foreign_catalog")
        .await
        .unwrap();

    let initialized = open(OpenCatalog::InitializeEmpty).await.unwrap();
    let setup = initialized
        .authority()
        .setup_new_hosting_admin("catalog_fixture")
        .await
        .unwrap();
    let user_id = setup.user.user_id;
    let digest = token_hash(&setup.initial_bearer.unwrap().access_token);
    drop(initialized);

    assert!(matches!(
        open(OpenCatalog::InitializeEmpty).await,
        Err(Error::Config(_))
    ));
    assert!(matches!(
        PostgresCatalog::open(endpoint(&config, Uuid::from_u128(2)), OpenCatalog::Existing).await,
        Err(Error::Config(_))
    ));
    let reopened = open(OpenCatalog::Existing).await.unwrap();
    assert!(
        reopened
            .authority()
            .is_hosting_admin(&user_id)
            .await
            .unwrap()
    );
    let row = observer.client.query_one(
        "SELECT user_id, last_used_at IS NULL FROM yoi_catalog.api_tokens WHERE token_hash = $1", &[&digest],
    ).await.unwrap();
    assert_eq!(row.get::<_, String>(0), user_id);
    assert!(row.get::<_, bool>(1), "opening does not record a token use");
    drop(reopened);

    observer
        .client
        .batch_execute("UPDATE yoi_catalog.catalog_identity SET schema_version = 2")
        .await
        .unwrap();
    assert!(matches!(
        open(OpenCatalog::Existing).await,
        Err(Error::Config(_))
    ));
    assert_eq!(
        observer
            .client
            .query_one(
                "SELECT schema_version FROM yoi_catalog.catalog_identity",
                &[]
            )
            .await
            .unwrap()
            .get::<_, i32>(0),
        2
    );
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn catalog_startup_queries_preserve_workspace_scope_and_surface_errors() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let catalog =
        PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::InitializeEmpty)
            .await
            .unwrap();
    let observer = PgSession::connect(&config).await.unwrap();
    assert!(catalog.list_workspaces().await.unwrap().is_empty());
    assert!(
        catalog
            .resumable_workspace_deletion_operation_ids()
            .await
            .unwrap()
            .is_empty()
    );
    observer.client.batch_execute(
        "SET search_path = yoi_catalog;
         INSERT INTO accounts VALUES ('owner', 'user', 'fixture-owner', 'Fixture', '1', '1');
         INSERT INTO workspaces VALUES
           ('workspace-b', 'B', 'active', '1', '1', 'owner'),
           ('workspace-a', 'A', 'active', '1', '1', 'owner');
         INSERT INTO workspace_runtime_bindings VALUES
           ('workspace-a', 'runtime', 'A', 'http://127.0.0.1:101', 'key', 'a', '1', 'workspace_identity', '1', '1', NULL),
           ('workspace-b', 'runtime', 'B', 'http://127.0.0.1:102', 'key', 'b', '1', 'workspace_identity', '1', '1', NULL),
           ('workspace-a', 'revoked', 'R', 'http://127.0.0.1:103', 'key', 'c', '1', 'workspace_identity', '1', '2', '2'),
           ('workspace-a', 'embedded-worker-runtime', 'Embedded', 'http://127.0.0.1:104', 'key', 'd', '1', 'workspace_identity', '1', '1', NULL);
         INSERT INTO workspace_deletion_operations
           (operation_id, request_fingerprint, workspace_id, workspace_display_name, workspace_updated_at,
            owner_account_id, actor_account_id, state, resource_counts_json, child_operation_ids_json,
            blockers_json, created_at, updated_at)
           VALUES ('second', 'fp2', 'workspace-a', 'A', '1', 'owner', 'owner', 'queued', '{}', '[]', '[]', '2', '2'),
                  ('first', 'fp1', 'workspace-b', 'B', '1', 'owner', 'owner', 'running', '{}', '[]', '[]', '1', '1'),
                  ('finished', 'fp3', 'deleted', 'Deleted', '1', 'owner', 'owner', 'succeeded', '{}', '[]', '[]', '0', '1');",
    ).await.unwrap();
    let workspaces = catalog.list_workspaces().await.unwrap();
    assert_eq!(
        workspaces
            .iter()
            .map(|w| w.workspace_id.as_str())
            .collect::<Vec<_>>(),
        ["workspace-a", "workspace-b"]
    );
    let mut sources = Vec::new();
    for workspace in workspaces {
        let bindings = catalog
            .list_startup_bindings(&workspace.workspace_id)
            .await
            .unwrap();
        merge_workspace_runtime_bindings(&mut sources, bindings).unwrap();
    }
    assert_eq!(sources.len(), 2);
    for (source, (workspace, url)) in sources.iter().zip([
        ("workspace-a", "http://127.0.0.1:101"),
        ("workspace-b", "http://127.0.0.1:102"),
    ]) {
        assert_eq!(source.workspace_id.as_deref(), Some(workspace));
        assert_eq!(source.runtime_id, "runtime");
        assert_eq!(source.base_url, url);
    }
    assert_eq!(
        catalog
            .resumable_workspace_deletion_operation_ids()
            .await
            .unwrap(),
        ["first", "second"]
    );
    observer
        .client
        .batch_execute("ALTER TABLE workspace_runtime_bindings RENAME TO unavailable_bindings")
        .await
        .unwrap();
    assert!(matches!(
        catalog.list_startup_bindings("workspace-a").await,
        Err(Error::DbExecutorUnavailable)
    ));
    observer
        .client
        .batch_execute("ALTER TABLE workspace_deletion_operations RENAME TO unavailable_deletions")
        .await
        .unwrap();
    assert!(matches!(
        catalog.resumable_workspace_deletion_operation_ids().await,
        Err(Error::DbExecutorUnavailable)
    ));
    fixture.stop();
}
