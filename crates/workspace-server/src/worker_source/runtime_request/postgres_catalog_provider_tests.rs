//! Exercise real dedicated provider admission on a private PostgreSQL 17 fixture.
//! Drive E2E covers loading the expectation from the transfer record and WS
//! activation. Set the observed expectation directly here to order a same-socket
//! database replacement before dedicated admission without a test hook or race.

use super::super::{PgDatabaseIdentity, PgSession};
use super::*;
use crate::{
    store::ExternalWorkdirGrantRecord,
    worker_source::runtime_request::postgres_tests::pg_fixture::PgFixture,
};
use tokio_postgres::config::Host;

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution and a private socket fixture"]
async fn dedicated_provider_connection_rejects_same_socket_logical_restore() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("fixture must have one private Unix socket directory");
    };
    let socket_identity = directory_identity(socket_dir).unwrap();
    let endpoint = CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id: Uuid::from_u128(1),
    };
    let mut catalog = PostgresCatalog::open(endpoint, OpenCatalog::InitializeEmpty)
        .await
        .unwrap();
    let observer = PgSession::connect(&config).await.unwrap();
    let physical_database = PgDatabaseIdentity::observe(&observer.client).await.unwrap();
    drop(observer);
    catalog.authority.0.physical_database = Some(physical_database);

    // Only the grant identity is an input to dedicated advisory-lock admission;
    // grant creation and activation are tested through the public Server route.
    let grant = ExternalWorkdirGrantRecord {
        grant_id: "fixture-grant".into(),
        workspace_id: "fixture-workspace".into(),
        workdir_id: "fixture-workdir".into(),
        provider_instance_id: "fixture-provider".into(),
        display_name: "Fixture".into(),
        permissions: "read_only".into(),
        created_by: "fixture-account".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        expires_at: None,
        session_credential_digest: None,
        reconnect_deadline_at: None,
        generation: 1,
        status: "pending".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    };
    let backup = fixture.backup();
    fixture
        .start_logical_replacement(&backup, async || {})
        .await;
    assert_eq!(directory_identity(socket_dir).unwrap(), socket_identity);
    assert_eq!(fixture.config(), config);
    let observer = PgSession::connect(&endpoint.connection_config().unwrap())
        .await
        .unwrap();
    check_catalog(&observer.client, &endpoint.catalog_id.to_string())
        .await
        .unwrap();
    assert_ne!(
        PgDatabaseIdentity::observe(&observer.client).await.unwrap(),
        physical_database
    );
    assert!(matches!(
        catalog.try_external_provider_ownership(&grant).await,
        Err(Error::DbExecutorUnavailable)
    ));
    drop(observer);

    fixture.restart_original().await;
    let owner = catalog
        .try_external_provider_ownership(&grant)
        .await
        .unwrap()
        .unwrap();
    owner.release().await;
    fixture.stop();
}
