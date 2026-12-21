//! Contrast a lost authority read in the HTTP suite with a transport cut
//! after this same check returned success inside a real Drive transaction.

use std::{sync::Mutex, time::Duration};

use server_api::{ActorAuthMethod, WorkspaceMemberAddRequest, WorkspaceMemberRemoveRequest};
use tokio::{sync::oneshot, time::timeout};
use tokio_postgres::{Config, config::Host};
use uuid::Uuid;
use workspace_drive::Mutation;

use super::*;
use crate::worker_source::runtime_request::{
    postgres::{
        PgSession,
        catalog::{CatalogEndpoint, OpenCatalog},
    },
    postgres_tests::pg_fixture::PgFixture,
};

const WAIT: Duration = Duration::from_secs(12);
const SCOPE: &str = "drive-effect-test";

fn endpoint(config: &Config) -> CatalogEndpoint<'_> {
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        unreachable!()
    };
    CatalogEndpoint {
        socket_dir,
        port: config.get_ports()[0],
        database: config.get_dbname().unwrap(),
        user: config.get_user().unwrap(),
        catalog_id: Uuid::from_u128(1),
    }
}

async fn setup_actor(catalog: &PostgresCatalog, handle: &str) -> RequestActor {
    let user = catalog
        .setup_hosting_admin(handle, true)
        .await
        .unwrap()
        .user;
    RequestActor {
        account_id: user.account_id,
        user_id: user.user_id,
        handle: user.handle,
        display_name: user.display_name,
        auth_method: ActorAuthMethod::ApiToken,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn drive_confirmed_authority_orders_revocation_and_storage_deletion_after_disconnect() {
    let mut fixture = PgFixture::start().await;
    let pg = fixture.config();
    let observer = PgSession::connect(&pg).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let data_root = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(feature_storage_root(&data_root)).unwrap();
    let mut primary = PostgresCatalog::open(endpoint(&pg), OpenCatalog::InitializeEmpty)
        .await
        .unwrap();
    let owner = setup_actor(&primary, "effect-owner").await;
    let member = setup_actor(&primary, "effect-member").await;
    observer.client.execute("INSERT INTO yoi_catalog.workspaces (workspace_id, owner_account_id, display_name, state, created_at, updated_at)
        VALUES ($1,$2,'Drive effect','active','1','1')", &[&SCOPE, &owner.account_id]).await.unwrap();
    primary
        .add_workspace_member(
            SCOPE,
            &owner,
            &WorkspaceMemberAddRequest {
                operation_key: "add".into(),
                account_handle: member.handle.clone(),
                expected_membership_change_key: None,
            },
        )
        .await
        .unwrap();
    let unbound = Arc::new(
        PostgresCatalog::open(endpoint(&pg), OpenCatalog::Existing)
            .await
            .unwrap(),
    );
    primary
        .bind_drive_storage(Some(data_root.clone()), true)
        .await
        .unwrap();
    let primary = Arc::new(primary);
    let mut second = PostgresCatalog::open(endpoint(&pg), OpenCatalog::Existing)
        .await
        .unwrap();
    second
        .bind_drive_storage(Some(data_root.clone()), false)
        .await
        .unwrap();
    let second = Arc::new(second);
    let drive = primary.open_authorized_drive(SCOPE, &member).await.unwrap();
    let root = tokio::task::spawn_blocking({
        let drive = drive.clone();
        move || drive.root().unwrap().id
    })
    .await
    .unwrap();
    let removal = |key: &str| WorkspaceMemberRemoveRequest {
        operation_key: key.into(),
        expected_membership_key: "add".into(),
    };
    assert!(matches!(
        unbound
            .remove_workspace_member(SCOPE, &owner, &member.account_id, &removal("unbound"))
            .await,
        Err(Error::DbExecutorUnavailable)
    ));

    let (confirmed, reached) = oneshot::channel();
    let confirmed = Mutex::new(Some(confirmed));
    let (release, unblock) = oneshot::channel();
    let unblock = Mutex::new(Some(unblock));
    let authority = primary.clone();
    let actor = member.clone();
    let runtime = tokio::runtime::Handle::current();
    let in_flight = drive.with_publication_check(move || {
        authority.check_drive_effect(SCOPE, &actor, &runtime)?;
        confirmed.lock().unwrap().take().unwrap().send(()).unwrap();
        runtime.block_on(async {
            timeout(WAIT, unblock.lock().unwrap().take().unwrap())
                .await
                .unwrap()
                .unwrap()
        });
        Ok(())
    });
    let mutation = tokio::task::spawn_blocking(move || {
        in_flight.mutate(
            "commit-after-confirmation",
            "effect-member",
            Mutation::CreateFolder {
                parent: root,
                name: "confirmed".into(),
            },
        )
    });
    timeout(WAIT, reached).await.unwrap().unwrap();
    // Only the fixture's product sessions are disconnected, not the observer.
    let cut = observer.client.query("SELECT pg_terminate_backend(pid,2000) FROM pg_stat_activity
        WHERE datname=current_database() AND backend_type='client backend' AND pid<>pg_backend_pid()", &[]).await.unwrap();
    assert!(!cut.is_empty() && cut.iter().all(|row| row.get::<_, bool>(0)));
    assert!(matches!(
        second
            .remove_workspace_member(
                SCOPE,
                &owner,
                &member.account_id,
                &removal("while-confirmed")
            )
            .await,
        Err(Error::DbExecutorUnavailable)
    ));

    let legacy_db = ServerConfig::server_database_path_for_data_dir(&data_root);
    let independent = crate::FeatureStorage::for_server_database(&legacy_db)
        .unwrap()
        .workspace(SCOPE)
        .unwrap();
    let before = independent.lifecycle_observation();
    let deleting = tokio::task::spawn_blocking({
        let independent = independent.clone();
        move || independent.delete()
    });
    timeout(WAIT, async {
        while independent
            .lifecycle_observation()
            .since(before)
            .lock_attempts
            == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!deleting.is_finished());
    let db_file = feature_storage_root(&data_root)
        .join(SCOPE)
        .join("features/workspace-drive.sqlite");
    let local =
        rusqlite::Connection::open_with_flags(db_file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let receipts: i64 = local
        .query_row(
            "SELECT count(*) FROM drive_receipts WHERE request_id='commit-after-confirmation'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        receipts, 0,
        "the writer has not published while the check is paused"
    );
    drop(local);

    release.send(()).unwrap();
    assert_eq!(
        timeout(WAIT, mutation)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .node
            .name,
        "confirmed"
    );
    timeout(WAIT, deleting).await.unwrap().unwrap().unwrap();
    assert!(
        second
            .remove_workspace_member(SCOPE, &owner, &member.account_id, &removal("after-effect"))
            .await
            .is_ok()
    );
    assert!(
        tokio::task::spawn_blocking(move || drive.root())
            .await
            .unwrap()
            .is_err()
    );
    fixture.stop();
}
