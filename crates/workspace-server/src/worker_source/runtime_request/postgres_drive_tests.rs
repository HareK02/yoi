//! Store-level ordering tests for the PG catalog and feature-local Drive.
//! The ignored tests use a private PostgreSQL 17 fixture and temporary native
//! storage; no Server/Runtime or HTTP authentication is under test.

use std::{sync::Mutex, time::Duration};

use feature_permissions::{
    NamespaceId, NamespacePermissions, PermissionAssignment, PermissionKey, PermissionReference,
};
use server_api::{
    ActorAuthMethod, WorkspaceCreateRequest, WorkspaceMemberAddRequest,
    WorkspaceMemberRemoveRequest, authorization::PermissionReferenceEncoding,
};
use tokio::{sync::oneshot, time::timeout};
use tokio_postgres::{Config, config::Host};
use uuid::Uuid;
use worker_runtime::identity::RuntimeWorkerRef;
use workspace_drive::{Mutation, RequestStatus};

use super::*;
use crate::{
    worker_source::runtime_request::{
        postgres::{
            PgSession,
            catalog::{CatalogEndpoint, OpenCatalog},
        },
        postgres_tests::pg_fixture::PgFixture,
    },
    workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore,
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

const REVOKE: &str = "owner-revoke";
const EFFECT: &str = "worker-create-folder";
const FOLDER: &str = "worker-folder";

struct CoreRevokeFixture {
    catalog: Arc<PostgresCatalog>,
    unbound: Arc<PostgresCatalog>,
    observer: PgSession,
    owner: RequestActor,
    workspace: String,
    grant: CoreWorkerExecutionGrant,
    source: ServerRuntimeSource,
    _data: tempfile::TempDir,
    _pg: PgFixture,
}

impl CoreRevokeFixture {
    async fn start() -> Self {
        let pg = PgFixture::start().await;
        let config = pg.config();
        let observer = PgSession::connect(&config).await.unwrap();
        let data = tempfile::tempdir().unwrap();
        let root = data.path().canonicalize().unwrap();
        std::fs::create_dir_all(feature_storage_root(&root)).unwrap();
        let mut catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::InitializeEmpty)
            .await
            .unwrap();
        let owner = setup_actor(&catalog, "core-revoke-owner").await;
        let workspace = catalog
            .create_workspace(
                WorkspaceCreateRequest {
                    display_name: "Core revocation fixture".into(),
                    operation_key: "create-workspace".into(),
                    repository: None,
                },
                owner.account_id.clone(),
                Arc::new(InMemoryWorkspaceSigningMaterialStore::default()),
            )
            .await
            .unwrap()
            .workspace
            .workspace_id;
        let runtime_id = "fixture-runtime";
        let binding_id = "fixture-binding";
        // Start at the verified-source boundary. Drive still checks this
        // binding and the registered Worker and grant in the product store.
        observer
            .client
            .execute(
                "INSERT INTO yoi_catalog.workspace_runtime_bindings
                 (workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
                  binding_id,authentication_mode,created_at,updated_at)
                 VALUES ($1,$2,'Test Runtime','http://fixture.invalid','unused','fixture-key',
                         $3,'workspace_identity','1','1')",
                &[&workspace, &runtime_id, &binding_id],
            )
            .await
            .unwrap();
        let grant = CoreWorkerExecutionGrant {
            grant_id: "fixture-core-grant".into(),
            workspace_id: workspace.clone(),
            creation_operation_id: "create-worker".into(),
            runtime_id: runtime_id.into(),
            worker_id: Uuid::now_v7().to_string(),
            profile: "builtin:coder".into(),
            profile_digest: "profile-fixture-digest".into(),
            assignment: PermissionAssignment {
                grants: vec![PermissionReference::Namespace(NamespacePermissions {
                    namespace: NamespaceId::parse("drive").unwrap(),
                    keys: vec![PermissionKey::parse("drive.create_folder").unwrap()],
                })],
                ..Default::default()
            },
            reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
            issuance_ceiling: None,
            source: CoreWorkerGrantSource::Account {
                account_id: owner.account_id.clone(),
            },
        };
        catalog
            .reserve_account_worker(&owner.account_id, &grant, "request", "create", None, None)
            .await
            .unwrap();
        let worker = RuntimeWorkerRef::new(runtime_id, &grant.worker_id);
        catalog
            .register_worker(
                &crate::store::WorkerRegistryRecord {
                    workspace_id: workspace.clone(),
                    worker: worker.clone(),
                    display_name: "Drive worker".into(),
                    profile: Some(grant.profile.clone()),
                    retention_state: "normal".into(),
                    transcript_ref: None,
                    session_ref: None,
                    summary_ref: None,
                    diagnostics_ref: None,
                    created_at: "1".into(),
                    updated_at: "1".into(),
                },
                "create",
            )
            .await
            .unwrap();
        catalog
            .complete_worker_create(&workspace, &worker, "create")
            .await
            .unwrap();
        let source = ServerRuntimeSource {
            runtime_id: runtime_id.into(),
            worker_id: Some(grant.worker_id.clone()),
            authentication_binding_id: binding_id.into(),
        };
        let unbound = Arc::new(
            PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
                .await
                .unwrap(),
        );
        catalog.bind_drive_storage(Some(root), true).await.unwrap();
        Self {
            catalog: Arc::new(catalog),
            unbound,
            observer,
            owner,
            workspace,
            grant,
            source,
            _data: data,
            _pg: pg,
        }
    }

    fn requests(&self) -> Vec<OperationAuthorizationRequest> {
        vec![OperationAuthorizationRequest {
            operation: "drive.create_folder".into(),
            resource: PermissionResource::Workspace {
                workspace_id: self.workspace.clone(),
            },
        }]
    }

    async fn worker_drive(&self) -> Drive {
        self.catalog
            .open_worker_drive(&self.workspace, &self.source, self.requests(), true)
            .await
            .unwrap()
    }

    async fn owner_drive(&self) -> Drive {
        self.catalog
            .open_authorized_drive(&self.workspace, &self.owner)
            .await
            .unwrap()
    }

    async fn revoke(&self, catalog: &Arc<PostgresCatalog>) -> Result<()> {
        catalog
            .revoke_core_worker_execution_grant(
                &self.workspace,
                &self.owner.account_id,
                &self.grant.grant_id,
                REVOKE,
            )
            .await
    }

    async fn assert_revocation_saved(&self, saved: bool) {
        let row = self
            .observer
            .client
            .query_one(
                "SELECT g.revoked, r.actor_account_id, r.grant_id
                   FROM yoi_catalog.core_worker_execution_grants g
                   LEFT JOIN yoi_catalog.core_worker_grant_revocations r
                     ON r.workspace_id=g.workspace_id AND r.operation_key=$3
                  WHERE g.workspace_id=$1 AND g.grant_id=$2",
                &[&self.workspace, &self.grant.grant_id, &REVOKE],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), if saved { 1 } else { 0 });
        assert_eq!(
            row.get::<_, Option<&str>>(1),
            saved.then_some(self.owner.account_id.as_str()),
        );
        assert_eq!(
            row.get::<_, Option<&str>>(2),
            saved.then_some(self.grant.grant_id.as_str()),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn core_revoke_cannot_overtake_confirmed_drive_publication() {
    let fixture = CoreRevokeFixture::start().await;
    assert!(matches!(
        fixture.revoke(&fixture.unbound).await,
        Err(Error::DbExecutorUnavailable)
    ));
    fixture.assert_revocation_saved(false).await;

    let drive = fixture.worker_drive().await;
    let parent = tokio::task::spawn_blocking({
        let drive = drive.clone();
        move || drive.root().unwrap().id
    })
    .await
    .unwrap();
    let (confirmed, reached) = oneshot::channel();
    let (resume, unblock) = oneshot::channel();
    let barrier = Mutex::new(Some((confirmed, unblock)));
    let catalog = fixture.catalog.clone();
    let workspace = fixture.workspace.clone();
    let source = fixture.source.clone();
    let requests = fixture.requests();
    let runtime = tokio::runtime::Handle::current();
    let drive = drive.with_publication_check(move || {
        // Use the real final PG authority read. Pause only after it returns,
        // with the native Drive commit still owned by the transaction.
        let subject = runtime
            .block_on(catalog.pool().transact(async |tx| {
                catalog
                    .check_policy_requests(tx, &workspace, &source, &requests, None, true, false)
                    .await
            }))
            .unwrap();
        assert_eq!(subject, None, "this fixture uses an Account-root Worker");
        let (confirmed, unblock) = barrier.lock().unwrap().take().unwrap();
        confirmed.send(()).unwrap();
        runtime
            .block_on(async { timeout(WAIT, unblock).await })
            .unwrap()
            .unwrap();
        Ok(())
    });
    let effect = tokio::task::spawn_blocking(move || {
        drive.mutate(
            EFFECT,
            "fixture-worker",
            Mutation::CreateFolder {
                parent,
                name: FOLDER.into(),
            },
        )
    });
    timeout(WAIT, reached).await.unwrap().unwrap();
    assert!(matches!(
        timeout(WAIT, fixture.revoke(&fixture.catalog))
            .await
            .unwrap(),
        Err(Error::DbExecutorUnavailable)
    ));
    fixture.assert_revocation_saved(false).await;
    resume.send(()).unwrap();
    let result = timeout(WAIT, effect).await.unwrap().unwrap().unwrap();
    assert_eq!(result.node.name, FOLDER);

    fixture.revoke(&fixture.catalog).await.unwrap();
    fixture.assert_revocation_saved(true).await;
    let owner_drive = fixture.owner_drive().await;
    assert!(matches!(
        tokio::task::spawn_blocking(move || owner_drive.request_status(EFFECT))
            .await
            .unwrap()
            .unwrap(),
        RequestStatus::Committed { result } if result.node.name == FOLDER
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn core_revoke_first_denies_drive_commit_and_replays_owner_receipt() {
    let fixture = CoreRevokeFixture::start().await;
    // A handle admitted before revocation does not carry authority into a
    // subsequent Drive transaction.
    let drive = fixture.worker_drive().await;
    let owner_drive = fixture.owner_drive().await;
    let parent = tokio::task::spawn_blocking({
        let drive = drive.clone();
        move || drive.root().unwrap().id
    })
    .await
    .unwrap();
    fixture.revoke(&fixture.catalog).await.unwrap();
    fixture.revoke(&fixture.catalog).await.unwrap();
    assert!(matches!(
        fixture.revoke(&fixture.unbound).await,
        Err(Error::DbExecutorUnavailable)
    ));
    assert!(matches!(
        fixture
            .catalog
            .revoke_core_worker_execution_grant(
                &fixture.workspace,
                &fixture.owner.account_id,
                "different-grant",
                REVOKE,
            )
            .await,
        Err(Error::InvalidInput(message)) if message.contains("reused with different input")
    ));
    fixture.assert_revocation_saved(true).await;

    tokio::task::spawn_blocking(move || {
        assert!(matches!(
            drive.mutate(
                EFFECT,
                "fixture-worker",
                Mutation::CreateFolder {
                    parent,
                    name: FOLDER.into(),
                },
            ),
            Err(workspace_drive::Error::Denied)
        ));
        assert!(matches!(
            owner_drive.request_status(EFFECT).unwrap(),
            RequestStatus::Uncommitted
        ));
        assert!(owner_drive.list(parent, None, 10).unwrap().nodes.is_empty());
    })
    .await
    .unwrap();
}
