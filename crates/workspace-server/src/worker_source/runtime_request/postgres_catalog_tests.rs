//! Isolated catalog tests using the product PostgreSQL store and private
//! PostgreSQL 17 fixture (`.#postgresql-test`). Tests that use the server are
//! opt-in; no running product catalog or external Repository is needed.

#[path = "postgres_migration_tests.rs"]
mod migrations;

use tokio_postgres::{Config, GenericClient, config::Host};
use uuid::Uuid;

use super::pg_fixture::PgFixture;
use crate::{
    Error,
    auth::token_hash,
    worker_source::runtime_request::postgres::{
        PgSession,
        catalog::{CatalogEndpoint, OpenCatalog, PostgresCatalog, VERSION},
    },
};

const CATALOG_ID: Uuid = Uuid::from_u128(1);
const BOOTSTRAP_TABLES: [&str; 10] = [
    "workspaces",
    "repositories",
    "workspace_create_operations",
    "workspace_signing_identities",
    "workspace_signing_identity_audit",
    "subjektiv_memory_settings",
    "workspace_resource_key_counters",
    "workspace_config_trees",
    "workspace_config_entries",
    "workspace_config_tree_history",
];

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

    for unsupported in [4_i32, 11, i32::MAX] {
        observer
            .client
            .execute(
                "UPDATE yoi_catalog.catalog_identity SET schema_version = $1 WHERE singleton",
                &[&unsupported],
            )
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
                    &[],
                )
                .await
                .unwrap()
                .get::<_, i32>(0),
            unsupported
        );
    }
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
    let catalog = std::sync::Arc::new(catalog);
    let sources = crate::server::postgres_runtime_sources(catalog.clone())
        .await
        .unwrap();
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

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn workspace_bootstrap_rolls_back_atomically_and_replays_reserved_identity() {
    use std::sync::Arc;

    use server_api::{InitialRepositoryIntent, WorkspaceCreateRequest};

    use crate::workspace_signing_identity::FsWorkspaceSigningMaterialStore;

    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let catalog =
        PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::InitializeEmpty)
            .await
            .unwrap();
    let db = PgSession::connect(&config).await.unwrap();
    db.client.batch_execute(
        "SET search_path = yoi_catalog;
         INSERT INTO accounts VALUES
           ('owner', 'user', 'fixture-owner', 'Owner', '1', '1'),
           ('member', 'user', 'fixture-member', 'Member', '1', '1'),
           ('org', 'organization', 'fixture-org', 'Organization', '1', '1');
         INSERT INTO users VALUES
           ('owner-user', 'owner', 'fixture-owner', 'Owner', '1', '1'),
           ('member-user', 'member', 'fixture-member', 'Member', '1', '1');
         ALTER TABLE workspace_create_operations ADD CONSTRAINT injected_late_failure CHECK (FALSE);",
    ).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let materials = Arc::new(FsWorkspaceSigningMaterialStore::new(
        dir.path().join("keys"),
    ));
    let request = WorkspaceCreateRequest {
        display_name: "  Workspace A  ".into(),
        operation_key: "create-a".into(),
        repository: Some(InitialRepositoryIntent {
            repository_key: "first".into(),
            uri: "https://example.test/org/repo".into(),
            default_ref: None,
        }),
    };
    let create = async |catalog: &PostgresCatalog, request: WorkspaceCreateRequest, owner: &str| {
        catalog
            .create_workspace(request, owner.into(), materials.clone())
            .await
    };
    assert!(matches!(
        create(&catalog, request.clone(), "owner").await,
        Err(Error::DbExecutorUnavailable)
    ));
    for table in BOOTSTRAP_TABLES {
        let row = db
            .client
            .query_one(&format!("SELECT COUNT(*) FROM {table}"), &[])
            .await
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), 0, "partially published {table}");
    }
    let original_reservation = db.client.query_one(
        "SELECT workspace_id, key_id, private_material_ref, created_at, state, completed_at
         FROM workspace_signing_identity_provisioning_operations WHERE operation_key = 'workspace-create:create-a'",
        &[],
    ).await.unwrap();
    assert_eq!(original_reservation.get::<_, &str>(4), "pending");
    assert_eq!(original_reservation.get::<_, Option<String>>(5), None);
    db.client
        .batch_execute(
            "ALTER TABLE workspace_create_operations DROP CONSTRAINT injected_late_failure",
        )
        .await
        .unwrap();
    assert!(matches!(
        create(&catalog, request.clone(), "member").await,
        Err(Error::WorkspaceConfigConflict(_))
    ));

    let (one, two) = tokio::join!(
        create(&catalog, request.clone(), "owner"),
        create(&catalog, request.clone(), "owner"),
    );
    let one = one.unwrap();
    let two = two.unwrap();
    assert_ne!(one.replayed, two.replayed);
    assert_eq!(one.workspace, two.workspace);
    assert_eq!(
        one.workspace.workspace_id,
        original_reservation.get::<_, &str>(0)
    );
    assert_eq!(one.workspace.display_name, "Workspace A");
    assert_eq!(one.repository, two.repository);
    assert_eq!(
        one.repository.as_ref().unwrap().default_ref.as_deref(),
        Some("HEAD")
    );
    assert_eq!(one.request_fingerprint, two.request_fingerprint);
    let row = db.client.query_one(
        "SELECT key_id, private_material_ref, created_at, state, completed_at IS NOT NULL,
                (SELECT count(*) FROM workspace_signing_identity_audit),
                (SELECT count(*) FROM workspace_config_tree_history),
                (SELECT count(*) FROM workspace_config_entries),
                (SELECT count(*) FROM workspace_resource_key_counters WHERE next_sequence = 1),
                (SELECT language FROM subjektiv_memory_settings)
         FROM workspace_signing_identity_provisioning_operations WHERE operation_key = 'workspace-create:create-a'",
        &[],
    ).await.unwrap();
    for i in 0_usize..3 {
        assert_eq!(
            row.get::<_, &str>(i),
            original_reservation.get::<_, &str>(i + 1)
        );
    }
    assert_eq!(row.get::<_, &str>(3), "completed");
    assert!(row.get::<_, bool>(4));
    assert_eq!(row.get::<_, i64>(5), 1);
    assert_eq!(row.get::<_, i64>(6), 1);
    assert_eq!(row.get::<_, i64>(7), 1);
    assert_eq!(row.get::<_, i64>(8), 2);
    assert_eq!(row.get::<_, &str>(9), "English");
    db.client
        .execute(
            "UPDATE workspaces SET display_name = 'Current' WHERE workspace_id = $1",
            &[&one.workspace.workspace_id],
        )
        .await
        .unwrap();
    db.client
        .execute(
            "UPDATE repositories SET repository_key = 'renamed' WHERE workspace_id = $1",
            &[&one.workspace.workspace_id],
        )
        .await
        .unwrap();
    drop(catalog);
    let catalog = PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing)
        .await
        .unwrap();
    let replay = create(&catalog, request, "owner").await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.workspace.display_name, "Current");
    assert_eq!(replay.repository, None);

    let other_request = WorkspaceCreateRequest {
        display_name: "No initial Repository".into(),
        operation_key: "create-b".into(),
        repository: None,
    };
    let other = create(&catalog, other_request, "owner").await.unwrap();
    assert!(other.repository.is_none());
    assert!(
        catalog
            .list_visible_workspaces("member", 200)
            .await
            .unwrap()
            .is_empty()
    );
    db.client.execute(
        "INSERT INTO workspace_members (workspace_id, account_id, membership_key) VALUES ($1, 'member', 'grant')",
        &[&other.workspace.workspace_id],
    ).await.unwrap();
    db.client
        .execute(
            "UPDATE workspaces SET state = 'deleting' WHERE workspace_id = $1",
            &[&replay.workspace.workspace_id],
        )
        .await
        .unwrap();
    for account in ["owner", "member"] {
        assert_eq!(
            catalog.list_visible_workspaces(account, 0).await.unwrap(),
            [other.workspace.clone()]
        );
    }
    assert!(
        catalog
            .list_visible_workspaces("org", 200)
            .await
            .unwrap()
            .is_empty()
    );
    db.client
        .batch_execute(
            "INSERT INTO user_activations (user_id, issuance_id, code_hash, expires_at)
         VALUES ('member-user', 'fixture-activation', 'hash', 'future')",
        )
        .await
        .unwrap();
    assert!(
        catalog
            .list_visible_workspaces("member", 200)
            .await
            .unwrap()
            .is_empty()
    );
    fixture.stop();
}

async fn workspace_replay_snapshot(db: &impl GenericClient) -> Vec<(&'static str, String)> {
    let mut snapshot = Vec::new();
    for table in BOOTSTRAP_TABLES.into_iter().chain([
        "workspace_signing_identity_provisioning_operations",
        "workspace_members",
    ]) {
        let row = db
            .query_one(
                &format!(
                    "SELECT COALESCE(jsonb_agg(to_jsonb(r) ORDER BY to_jsonb(r)), '[]'::jsonb)::text
                     FROM {table} r"
                ),
                &[],
            )
            .await
            .unwrap();
        snapshot.push((table, row.get(0)));
    }
    snapshot
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn workspace_create_replay_rechecks_access_after_workspace_lock_wait() {
    use std::sync::Arc;

    use server_api::{InitialRepositoryIntent, WorkspaceCreateRequest};

    use super::{activation::wait_in_statement, pid};
    use crate::workspace_signing_identity::InMemoryWorkspaceSigningMaterialStore;

    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let catalog =
        PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::InitializeEmpty)
            .await
            .unwrap();
    let db = PgSession::connect(&config).await.unwrap();
    db.client
        .batch_execute(
            "SET search_path = yoi_catalog;
         INSERT INTO accounts VALUES
           ('creator', 'user', 'fixture-creator', 'Creator', '1', '1'),
           ('successor', 'user', 'fixture-successor', 'Successor', '1', '1');
         INSERT INTO users VALUES
           ('creator-user', 'creator', 'fixture-creator', 'Creator', '1', '1'),
           ('successor-user', 'successor', 'fixture-successor', 'Successor', '1', '1');",
        )
        .await
        .unwrap();
    let materials = Arc::new(InMemoryWorkspaceSigningMaterialStore::default());
    let request = WorkspaceCreateRequest {
        operation_key: "replay-current-access".into(),
        display_name: "Original".into(),
        repository: Some(InitialRepositoryIntent {
            repository_key: "first".into(),
            uri: "https://example.test/org/repo".into(),
            default_ref: None,
        }),
    };
    let replay = || catalog.create_workspace(request.clone(), "creator".into(), materials.clone());
    let created = replay().await.unwrap();
    assert!(!created.replayed);
    let id = &created.workspace.workspace_id;
    let initial_time = db.client.query_one(
        "SELECT created_at, provisioned_at, updated_at FROM workspace_signing_identities WHERE workspace_id = $1",
        &[id],
    ).await.unwrap();
    for i in 0_usize..3 {
        assert_eq!(
            initial_time.get::<_, &str>(i),
            created.workspace.created_at.as_str()
        );
    }

    let mut gate = PgSession::connect(&config).await.unwrap();
    gate.client
        .batch_execute("SET search_path = yoi_catalog")
        .await
        .unwrap();
    let gate_pid = pid(&gate.client).await;
    let deny_after = async |gate: &mut tokio_postgres::Client, update: &str| {
        let waiter = catalog.authority().backend_pid().await.unwrap();
        let tx = gate.transaction().await.unwrap();
        assert_eq!(tx.execute(update, &[id]).await.unwrap(), 1);
        let before = workspace_replay_snapshot(&tx).await;
        let replay = replay();
        tokio::pin!(replay);
        tokio::select! {
            _ = &mut replay => panic!("create replay bypassed the Workspace lock"),
            () = wait_in_statement(&db.client, waiter, gate_pid, "%FROM workspaces%FOR SHARE%") => {},
        }
        tx.commit().await.unwrap();
        assert!(matches!(
            replay.await,
            Err(Error::WorkspacePermissionDenied(_))
        ));
        let after = workspace_replay_snapshot(&db.client).await;
        for ((table, before), (_, after)) in before.into_iter().zip(after) {
            assert!(before == after, "denied replay changed {table}");
        }
    };
    // Synthetic authority changes only: no transfer or deletion workflow.
    deny_after(&mut gate.client, "UPDATE workspaces SET owner_account_id = 'successor', display_name = 'Current' WHERE workspace_id = $1").await;

    // The original caller can still replay if explicitly granted membership.
    db.client.execute("INSERT INTO workspace_members (workspace_id, account_id, membership_key) VALUES ($1, 'creator', 'fixture-grant')", &[id]).await.unwrap();
    db.client
        .execute(
            "UPDATE repositories SET default_ref = 'refs/heads/current' WHERE workspace_id = $1",
            &[id],
        )
        .await
        .unwrap();
    let current = replay().await.unwrap();
    assert!(current.replayed);
    assert_eq!(&current.workspace.workspace_id, id);
    assert_eq!(current.workspace.owner_account_id, "successor");
    assert_eq!(current.workspace.display_name, "Current");
    assert_eq!(
        current.repository.unwrap().default_ref.as_deref(),
        Some("refs/heads/current")
    );

    deny_after(
        &mut gate.client,
        "UPDATE workspaces SET state = 'deleting' WHERE workspace_id = $1",
    )
    .await;
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn workspace_bootstrap_rechecks_owner_after_material_preparation() {
    use std::sync::{Arc, Mutex, mpsc};

    use server_api::WorkspaceCreateRequest;
    use tokio::{sync::oneshot, time::timeout};

    use crate::{
        Result,
        workspace_signing_identity::{
            InMemoryWorkspaceSigningMaterialStore, WorkspaceSigningMaterialStore,
            WorkspaceSigningPrivateMaterial,
        },
    };

    struct PauseMaterialLoad {
        inner: InMemoryWorkspaceSigningMaterialStore,
        signal: Mutex<Option<oneshot::Sender<()>>>,
        resume: Mutex<mpsc::Receiver<()>>,
    }

    impl WorkspaceSigningMaterialStore for PauseMaterialLoad {
        fn load(&self, material_ref: &str) -> Result<Option<WorkspaceSigningPrivateMaterial>> {
            if let Some(signal) = self.signal.lock().unwrap().take() {
                signal.send(()).unwrap();
                self.resume.lock().unwrap().recv().unwrap();
            }
            self.inner.load(material_ref)
        }

        fn put_if_absent(
            &self,
            material_ref: &str,
            material: &WorkspaceSigningPrivateMaterial,
        ) -> Result<WorkspaceSigningPrivateMaterial> {
            self.inner.put_if_absent(material_ref, material)
        }

        fn delete(&self, material_ref: &str) -> Result<()> {
            self.inner.delete(material_ref)
        }
    }

    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let catalog =
        PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::InitializeEmpty)
            .await
            .unwrap();
    let db = PgSession::connect(&config).await.unwrap();
    db.client
        .batch_execute(
            "SET search_path = yoi_catalog;
         INSERT INTO accounts VALUES ('owner', 'user', 'fixture-owner', 'Owner', '1', '1');
         INSERT INTO users VALUES ('owner-user', 'owner', 'fixture-owner', 'Owner', '1', '1');",
        )
        .await
        .unwrap();
    let (hit, wait) = oneshot::channel();
    let (release, resume) = mpsc::channel();
    let materials = Arc::new(PauseMaterialLoad {
        inner: InMemoryWorkspaceSigningMaterialStore::default(),
        signal: Mutex::new(Some(hit)),
        resume: Mutex::new(resume),
    });
    let make_pending = async move {
        timeout(std::time::Duration::from_secs(10), wait)
            .await
            .unwrap()
            .unwrap();
        db.client
            .batch_execute(
                "INSERT INTO user_activations (user_id, issuance_id, code_hash, expires_at)
             VALUES ('owner-user', 'fixture-activation', 'hash', 'future')",
            )
            .await
            .unwrap();
        release.send(()).unwrap();
    };
    let request = WorkspaceCreateRequest {
        operation_key: "owner-became-pending".into(),
        display_name: "Workspace".into(),
        repository: None,
    };
    let (result, ()) = tokio::join!(
        catalog.create_workspace(request, "owner".into(), materials),
        make_pending,
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        crate::auth::auth_error(
            "activation_required",
            "a pending account cannot own a Workspace"
        )
        .to_string(),
    );
    assert!(catalog.list_workspaces().await.unwrap().is_empty());
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn account_worker_reservation_registration_replacement_and_revocation() {
    use crate::store::WorkerRegistryRecord;
    use server_api::authorization::{
        CoreWorkerExecutionGrant, CoreWorkerGrantSource, PermissionReferenceEncoding,
    };
    use worker_runtime::identity::RuntimeWorkerRef;

    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let catalog = std::sync::Arc::new(
        PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::InitializeEmpty)
            .await
            .unwrap(),
    );
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    db.batch_execute("SET search_path = yoi_catalog,pg_temp;
        INSERT INTO accounts VALUES ('owner','user','owner','Owner','1','1'), ('other','user','other','Other','1','1');
        INSERT INTO workspaces VALUES ('worker-space','Workspace','active','1','1','owner');").await.unwrap();
    let new_grant = |op: &str| CoreWorkerExecutionGrant {
        grant_id: format!("grant-{op}"),
        workspace_id: "worker-space".into(),
        creation_operation_id: op.into(),
        runtime_id: "runtime".into(),
        worker_id: Uuid::now_v7().to_string(),
        profile: "builtin:coder".into(),
        profile_digest: "profile-fixture-digest".into(),
        assignment: Default::default(),
        reference_encoding: PermissionReferenceEncoding::FeatureSetsV2,
        issuance_ceiling: None,
        source: CoreWorkerGrantSource::Account {
            account_id: "owner".into(),
        },
    };
    let first = new_grant("first");
    let second = new_grant("second");
    let reserve = async |grant: &CoreWorkerExecutionGrant,
                         previous: Option<&crate::store::WorkerSingletonLease>| {
        catalog
            .reserve_account_worker(
                "owner",
                grant,
                "req",
                "create",
                Some("the-singleton"),
                previous,
            )
            .await
    };
    let old = reserve(&first, None).await.unwrap().singleton.unwrap();
    assert_eq!(old.generation, 1);
    assert_eq!(reserve(&first, None).await.unwrap().singleton.unwrap(), old);
    assert!(
        reserve(&second, Some(&old)).await.is_err(),
        "live owner cannot be displaced"
    );
    let record = WorkerRegistryRecord {
        workspace_id: first.workspace_id.clone(),
        worker: old.worker.clone(),
        display_name: "Worker 1".into(),
        profile: Some(first.profile.clone()),
        retention_state: "normal".into(),
        transcript_ref: None,
        session_ref: None,
        summary_ref: None,
        diagnostics_ref: None,
        created_at: "1".into(),
        updated_at: "1".into(),
    };
    assert!(
        catalog
            .complete_worker_create(&first.workspace_id, &old.worker, "create")
            .await
            .is_err()
    );
    catalog.register_worker(&record, "create").await.unwrap();
    catalog
        .complete_worker_create(&first.workspace_id, &old.worker, "create")
        .await
        .unwrap();
    catalog
        .remove_worker(&first.workspace_id, &old.worker, "create")
        .await
        .unwrap();
    assert!(catalog.register_worker(&record, "create").await.is_err());
    assert!(reserve(&first, None).await.is_err());
    let current = reserve(&second, Some(&old))
        .await
        .unwrap()
        .singleton
        .unwrap();
    assert_eq!(current.generation, 2);
    assert_eq!(
        current.worker,
        RuntimeWorkerRef::new(&second.runtime_id, &second.worker_id)
    );
    assert!(
        catalog
            .revoke_core_worker_execution_grant(
                &second.workspace_id,
                "other",
                &second.grant_id,
                "decision"
            )
            .await
            .is_err()
    );
    for _ in 0..2 {
        catalog
            .revoke_core_worker_execution_grant(
                &second.workspace_id,
                "owner",
                &second.grant_id,
                "decision",
            )
            .await
            .unwrap();
    }
    assert!(
        catalog
            .revoke_core_worker_execution_grant(
                &first.workspace_id,
                "owner",
                &first.grant_id,
                "decision"
            )
            .await
            .is_err()
    );
    assert!(
        reserve(&second, Some(&old)).await.is_err(),
        "allocation replay must not reissue a revoked grant"
    );
    let row = db
        .query_one(
            "SELECT (SELECT count(*) FROM worker_registry),
        (SELECT count(*) FROM worker_create_reservations WHERE state='removed'),
        (SELECT count(*) FROM core_worker_execution_grants WHERE revoked=1),
        (SELECT count(*) FROM core_worker_grant_revocations)",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (0..4).map(|idx| row.get::<_, i64>(idx)).collect::<Vec<_>>(),
        [0, 1, 2, 1]
    );
    fixture.stop();
}

async fn seed_v13_catalog(db: &impl GenericClient) {
    use super::{AUTHORITY_SCHEMA, PROOF_SCHEMA};

    db.batch_execute("CREATE SCHEMA yoi_catalog; SET search_path = yoi_catalog,pg_temp;")
        .await
        .unwrap();
    for schema in [
        AUTHORITY_SCHEMA,
        PROOF_SCHEMA,
        include_str!("postgres_catalog_v1.sql"),
        include_str!("postgres_catalog_v2.sql"),
        include_str!("postgres_catalog_v3.sql"),
        include_str!("postgres_catalog_v4.sql"),
        include_str!("postgres_catalog_v5.sql"),
        include_str!("postgres_catalog_v6.sql"),
        include_str!("postgres_catalog_v7.sql"),
        include_str!("postgres_catalog_v8.sql"),
        include_str!("postgres_workdir_schema.sql"),
        include_str!("postgres_catalog_v10.sql"),
        include_str!("postgres_catalog_v11.sql"),
        include_str!("postgres_subject_policy.sql"),
        include_str!("postgres_feature_worker_launch.sql"),
        include_str!("postgres_subject_lifecycle.sql"),
        include_str!("postgres_subject_plugin_read.sql"),
        include_str!("postgres_catalog_v12.sql"),
        include_str!("postgres_catalog_v13.sql"),
    ] {
        db.batch_execute(schema).await.unwrap();
    }
    db.execute(
        "INSERT INTO catalog_identity VALUES (TRUE, $1, 13)",
        &[&CATALOG_ID.to_string()],
    )
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn adopted_v14_upgrade_preserves_ticket_receipts() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    migrations::seed_supported_catalog(db, 14).await;
    db.batch_execute(
        "INSERT INTO workspace_tag_operations
             (workspace_id,operation_key,kind,target_id,input_json,source_context_json,before_json,result_json,at)
         VALUES ('existing','tag-op','create','tag-id','{ \"name\": \"Migration\" }','{}','null','{ \"tag_id\": \"tag-id\" }','1');
         INSERT INTO typed_ticket_parent_operations
             (workspace_id,operation_key,ticket_id,input_json,before_json,result_json,source_context_json,at)
         VALUES ('existing','parent-op','child','{ \"parent\": null }','{}','{ \"parent\": null }','{}','2');",
    )
    .await
    .unwrap();
    let receipts = async || {
        db.query_one(
            "SELECT jsonb_build_array(to_jsonb(t),to_jsonb(p))::text
             FROM workspace_tag_operations t CROSS JOIN typed_ticket_parent_operations p
             WHERE t.operation_key='tag-op' AND p.operation_key='parent-op'",
            &[],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let retained = receipts().await;

    let catalog = PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing)
        .await
        .unwrap();
    assert_eq!(receipts().await, retained);
    catalog
        .require_no_unsettled_runtime_recovery(true)
        .await
        .unwrap();
    let row = db
        .query_one("SELECT schema_version FROM catalog_identity", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, i32>(0), VERSION);
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn worker_observations_keep_last_sample_without_changing_authority() {
    use protocol::subscription::{
        SubscriptionEventPayload, SubscriptionSnapshot, SubscriptionWorkdirId, SubscriptionWorker,
        SubscriptionWorkerAvailability::{Observed, Unavailable},
        SubscriptionWorkerId, SubscriptionWorkerState, SubscriptionWorkerWorkdirAttachment,
    };

    use crate::{
        runtime_subscription::{BrokerSubscriptionEvent, observation_fixture},
        store::WorkspaceRuntimeBinding,
    };

    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let catalog =
        PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::InitializeEmpty)
            .await
            .unwrap();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    db.batch_execute(
        "SET search_path = yoi_catalog,pg_temp;
         INSERT INTO accounts VALUES
             ('owner','user','fixture-owner','Owner','1','1'),
             ('outsider','user','fixture-outsider','Outsider','1','1');
         INSERT INTO workspaces VALUES ('worker-space','Workspace','active','1','1','owner');
         INSERT INTO workspace_runtime_bindings VALUES
             ('worker-space','runtime','Fixture','http://127.0.0.1:101','fixture-key',
              'fixture-fingerprint','binding-1','workspace_identity','1','1',NULL);
         INSERT INTO worker_registry
             (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
             VALUES ('worker-space','runtime','fixture-worker','Catalog Worker','normal','1','1');
         INSERT INTO core_worker_execution_grants
             (workspace_id,grant_id,creation_operation_id,runtime_id,worker_id,grant_json,revoked)
             VALUES ('worker-space','fixture-grant','fixture-op','runtime','fixture-worker','{}',1);
         INSERT INTO core_worker_grant_revocations VALUES
             ('worker-space','fixture-revocation','owner','fixture-grant');",
    )
    .await
    .unwrap();
    let authority_rows = async || {
        db.query_one(
            "SELECT jsonb_build_array(
                 (SELECT jsonb_agg(to_jsonb(g) ORDER BY to_jsonb(g)) FROM core_worker_execution_grants g),
                 (SELECT jsonb_agg(to_jsonb(r) ORDER BY to_jsonb(r)) FROM core_worker_grant_revocations r),
                 (SELECT count(*) FROM worker_workdir_links))::text",
            &[],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let before = authority_rows().await;
    let selected = async || {
        let mut bindings = catalog.list_startup_bindings("worker-space").await.unwrap();
        assert_eq!(bindings.len(), 1);
        bindings.pop().unwrap()
    };
    let project = async |binding: &WorkspaceRuntimeBinding| {
        let mut rows = catalog
            .list_worker_observations("worker-space", "owner", Some(binding), 10)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        rows.pop().unwrap().observation
    };
    let stored = async || {
        let row = db
            .query_one(
                "SELECT availability, worker_json, observed_at FROM legacy_worker_registry_observations",
                &[],
            )
            .await
            .unwrap();
        (
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2),
        )
    };
    let old = selected().await;
    assert!(project(&old).await.is_none());
    let sample = SubscriptionWorker {
        restore_observation_token: Some("fixture-token".into()),
        worker_id: SubscriptionWorkerId::new("fixture-worker").unwrap(),
        runtime_id: None,
        resource_key: None,
        availability: Observed,
        worker_state: None,
        lifecycle: None,
        state: SubscriptionWorkerState::Running,
        has_running_internal_workers: false,
        workspace_id: None,
        display_name: Some("Last Runtime Worker".into()),
        profile: None,
        job: None,
        workdir_attachments: vec![SubscriptionWorkerWorkdirAttachment {
            alias: "src".into(),
            repository_id: None,
            repository_key: None,
            working_directory_id: SubscriptionWorkdirId::new("fixture-workdir").unwrap(),
        }],
    };
    let upsert = || BrokerSubscriptionEvent::Event {
        payload: SubscriptionEventPayload::WorkerUpserted {
            worker: sample.clone(),
        },
    };
    let disconnect = || BrokerSubscriptionEvent::Disconnected {
        message: "fixture disconnect".into(),
    };
    let mut delivery = observation_fixture::Fixture::new();
    let (ready, status) = tokio::sync::watch::channel::<
        Option<crate::runtime_subscription::ObservationFreshness>,
    >(None);
    let snapshot = |worker| BrokerSubscriptionEvent::Snapshot {
        snapshot: SubscriptionSnapshot::Workers {
            workers: vec![worker],
        },
        method_lease: None,
    };
    let current_summary = async || {
        let lease = status.borrow().clone();
        let selected = lease
            .as_ref()
            .filter(|lease| lease.is_current())
            .map(|_| &old);
        let rows = catalog
            .list_worker_observations("worker-space", "owner", selected, 10)
            .await
            .unwrap();
        crate::server::worker_summary_from_projection(&rows[0]).unwrap()
    };
    delivery.send(snapshot(sample.clone()));
    let first = delivery.subscription.recv_observation().await;
    assert!(first.is_some());
    // A received complete snapshot does not enable reads before commit.
    assert!(status.borrow().is_none());
    catalog
        .apply_worker_observation_delivery(&old, first, &ready)
        .await
        .unwrap();
    let current = current_summary().await;
    assert_eq!(current.state, "running");
    assert_eq!(
        current.restore_observation_token.as_deref(),
        Some("fixture-token")
    );

    let before_gap = stored().await;
    let mut stale_delta = sample.clone();
    stale_delta.restore_observation_token = Some("buffered-stale-token".into());
    delivery.fill_and_disconnect(BrokerSubscriptionEvent::Event {
        payload: SubscriptionEventPayload::WorkerUpserted {
            worker: stale_delta,
        },
    });
    // Even before the writer drains/reacts, a lost delivery invalidates the
    // previously committed lease. The exact saved observation hasn't changed.
    assert!(!status.borrow().as_ref().unwrap().is_current());
    assert_eq!(stored().await, before_gap);
    let unavailable = current_summary().await;
    assert_eq!(unavailable.state, "unavailable");
    assert!(unavailable.worker_state.is_none());
    assert!(unavailable.restore_observation_token.is_none());
    let gap = delivery.subscription.recv_observation().await;
    assert!(gap.is_none());
    catalog
        .apply_worker_observation_delivery(&old, gap, &ready)
        .await
        .unwrap();
    assert_eq!(stored().await.1, before_gap.1);
    assert_eq!(stored().await.0, "unavailable");

    delivery.restart_offline();
    use futures::FutureExt as _;
    assert!(
        delivery
            .subscription
            .recv_observation()
            .now_or_never()
            .is_none()
    );
    assert_eq!(current_summary().await.state, "unavailable");
    assert_eq!(stored().await.1, before_gap.1);

    // The reconnect delivers a new full snapshot, not a replay of the abandoned queue.
    delivery.send(snapshot(sample.clone()));
    let recovered = delivery.subscription.recv_observation().await;
    assert!(recovered.is_some());
    assert_eq!(current_summary().await.state, "unavailable");
    catalog
        .apply_worker_observation_delivery(&old, recovered, &ready)
        .await
        .unwrap();
    let current = current_summary().await;
    assert_eq!(current.state, "running");
    assert_eq!(
        current.restore_observation_token.as_deref(),
        Some("fixture-token")
    );
    let mut last_worker = sample.clone();
    last_worker.runtime_id = Some(old.runtime_id.clone());
    let first_observation = stored().await;
    assert_eq!(first_observation.0, "observed");
    assert_eq!(
        first_observation.1,
        serde_json::to_string(&last_worker).unwrap()
    );
    let current = project(&old).await.unwrap();
    assert_eq!(current.availability, Observed);
    assert_eq!(current.worker, last_worker);
    assert_eq!(current.observed_at, first_observation.2);
    assert_eq!(
        authority_rows().await,
        before,
        "a current sample is not authority"
    );
    assert!(matches!(
        catalog
            .list_worker_observations("worker-space", "outsider", Some(&old), 10)
            .await,
        Err(Error::WorkspacePermissionDenied(_))
    ));

    // Change only the synthetic binding generation. Stale reads downgrade freshness
    // without changing the stored sample; stale events cannot update it at all.
    db.batch_execute("UPDATE workspace_runtime_bindings SET binding_id='binding-2'")
        .await
        .unwrap();
    let mut historical = last_worker.clone();
    historical.availability = Unavailable;
    let stale = project(&old).await.unwrap();
    assert_eq!(stale.availability, Unavailable);
    assert_eq!(stale.worker, historical);
    assert_eq!(stale.observed_at, first_observation.2);
    assert!(matches!(
        catalog.apply_worker_registry_observation_event(&old, disconnect()).await,
        Err(Error::UnknownRuntime(runtime)) if runtime == old.runtime_id
    ));
    assert_eq!(stored().await, first_observation);

    let new = selected().await;
    catalog
        .apply_worker_registry_observation_event(&new, upsert())
        .await
        .unwrap();
    catalog
        .apply_worker_registry_observation_event(&new, disconnect())
        .await
        .unwrap();
    let last = stored().await;
    assert_eq!(last.0, "unavailable");
    assert_eq!(last.1, first_observation.1);
    let disconnected = project(&new).await.unwrap();
    assert_eq!(disconnected.availability, Unavailable);
    assert_eq!(disconnected.worker, historical);
    assert_eq!(disconnected.observed_at, last.2);
    catalog
        .apply_worker_registry_observation_event(&new, disconnect())
        .await
        .unwrap();
    assert_eq!(
        stored().await,
        last,
        "repeated disconnect does not rewrite history"
    );
    assert_eq!(
        authority_rows().await,
        before,
        "samples are not grants or links"
    );
    fixture.stop();
}
#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn v14_upgrade_rolls_back_external_workdir_schema_and_preserves_catalog_data() {
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_v13_catalog(db).await;
    db.batch_execute(include_str!("postgres_catalog_v14.sql"))
        .await
        .unwrap();
    db.execute(
        "UPDATE catalog_identity SET schema_version = 14 WHERE singleton",
        &[],
    )
    .await
    .unwrap();
    db.batch_execute(
        "INSERT INTO accounts VALUES ('owner','user','fixture-owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('existing','Retained Workspace','active','1','1','owner');
         INSERT INTO workspace_resource_key_counters VALUES ('existing','ticket',11);
         INSERT INTO worker_mutation_source_proof_jtis VALUES ('existing','runtime','retained-jti',12345,'1');
         INSERT INTO legacy_drive_grant_allocator VALUES (TRUE, 73);
         INSERT INTO worker_registry
             (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
         VALUES ('existing','runtime','fixture-worker','Retained Worker','normal','1','1');",
    )
    .await
    .unwrap();
    db.batch_execute(
        "INSERT INTO user_notifications (workspace_id,account_id,source_domain,source_event_id,target_json,at)
             VALUES ('existing','owner','ticket','retained-event','{}','1');
         INSERT INTO repositories
             (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
             VALUES ('existing','repo','repo','git','https://example.test/repo','1','1','url','https://example.test/repo','fixture-fingerprint');
         INSERT INTO workdir_registry
             (workspace_id,workdir_id,source_kind,runtime_id,repository_id,materialization_status,cleanliness,created_at,updated_at)
             VALUES ('existing','fixture-workdir','repository','runtime','repo','present','clean','1','2');
         INSERT INTO worker_workdir_links
             (workspace_id,runtime_id,worker_id,workdir_id,alias,linked_at,unlinked_at,connection_id,capabilities)
             VALUES ('existing','runtime','fixture-worker','fixture-workdir','src','1','2','former-link','read_only');",
    )
    .await
    .unwrap();
    let snapshot = async || {
        db.query_one(
            "SELECT jsonb_build_array(to_jsonb(n),to_jsonb(c),to_jsonb(w),to_jsonb(l),
               (SELECT next_sequence FROM workspace_resource_key_counters
                WHERE workspace_id='existing' AND resource_kind='ticket'),
               (SELECT expires_at FROM worker_mutation_source_proof_jtis
                WHERE workspace_id='existing' AND runtime_id='runtime' AND jti='retained-jti'),
               (SELECT sqlite_high_watermark FROM legacy_drive_grant_allocator)
             )::text
             FROM user_notifications n JOIN user_notification_changes c ON c.notification_id=n.id
             JOIN workdir_registry w ON w.workspace_id=n.workspace_id
             JOIN worker_workdir_links l ON (l.workspace_id,l.workdir_id)=(w.workspace_id,w.workdir_id)
             WHERE n.source_event_id='retained-event' AND w.workdir_id='fixture-workdir'",
            &[],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let retained = snapshot().await;
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    // A dangling external row was representable before v17. Do not invent
    // grant authority for it; failing the new FK must roll back v15-v17.
    db.batch_execute(
        "INSERT INTO workdir_registry
             (workspace_id,workdir_id,source_kind,external_grant_id,materialization_status,cleanliness,created_at,updated_at)
         VALUES ('existing','dangling','external_grant','no-grant','unknown','unknown','1','1')",
    )
    .await
    .unwrap();
    assert!(matches!(open().await, Err(Error::DbExecutorUnavailable)));
    let rollback = db
        .query_one(
            "SELECT schema_version,
                    to_regclass('yoi_catalog.workspace_tag_operations') IS NOT NULL,
                    to_regclass('yoi_catalog.typed_ticket_parent_operations') IS NOT NULL,
                    EXISTS (SELECT 1 FROM pg_attribute
                        WHERE attrelid = 'worker_removal_operations'::regclass
                          AND attname='dispatch_phase' AND NOT attisdropped),
                    to_regclass('yoi_catalog.external_workdir_grants') IS NULL,
                    EXISTS (SELECT 1 FROM workdir_registry WHERE workdir_id='dangling')
             FROM catalog_identity",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rollback.get::<_, i32>(0), 14);
    assert!((1..=5).all(|idx| rollback.get::<_, bool>(idx)));
    assert_eq!(snapshot().await, retained);
    db.batch_execute("DELETE FROM workdir_registry WHERE workdir_id='dangling'")
        .await
        .unwrap();
    drop(open().await.unwrap());
    let catalog = open().await.unwrap();
    assert_eq!(
        catalog.list_workspaces().await.unwrap()[0].workspace_id,
        "existing"
    );
    assert_eq!(snapshot().await, retained);
    let row = db
        .query_one(
            "SELECT schema_version,
                    (SELECT count(*) FROM core_worker_launch_bindings),
                    (SELECT count(*) FROM legacy_worker_registry_observations),
                    (SELECT count(*) FROM worker_workdir_links WHERE unlinked_at IS NULL)
             FROM catalog_identity",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i32>(0), VERSION);
    assert!((1..4).all(|idx| row.get::<_, i64>(idx) == 0));
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn v14_upgrade_installs_external_workdir_authority_on_shared_tables() {
    use super::{activation::wait_in_statement, pid};
    use tokio_postgres::error::SqlState;

    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    seed_v13_catalog(db).await;
    db.batch_execute(include_str!("postgres_catalog_v14.sql"))
        .await
        .unwrap();
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    db.execute(
        "UPDATE catalog_identity SET schema_version = $1 WHERE singleton",
        &[&VERSION],
    )
    .await
    .unwrap();
    assert!(matches!(open().await, Err(Error::Config(_))));
    db.batch_execute("UPDATE catalog_identity SET schema_version=14 WHERE singleton")
        .await
        .unwrap();
    drop(open().await.unwrap());
    drop(open().await.unwrap());
    assert_eq!(
        db.query_one("SELECT schema_version FROM catalog_identity", &[])
            .await
            .unwrap()
            .get::<_, i32>(0),
        VERSION
    );

    db.batch_execute(
        "INSERT INTO accounts VALUES ('owner','user','fixture-owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('existing','Workspace','active','1','1','owner');
         INSERT INTO worker_registry (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
           VALUES ('existing','runtime','worker','Worker','normal','1','1');",
    )
    .await
    .unwrap();
    let grant = "INSERT INTO external_workdir_grants
           (workspace_id,grant_id,workdir_id,provider_instance_id,display_name,permissions,created_by,
            generation,status,created_at,updated_at,session_credential_digest,reconnect_deadline_at,resource_owner)
         VALUES ('existing','g','w','provider','External','read_only','owner',1,'offline','1','1',
                 'fixture-digest','future','{\"state\":\"never_attached\"}')";
    let registry = "INSERT INTO workdir_registry
           (workspace_id,workdir_id,source_kind,external_grant_id,materialization_status,cleanliness,created_at,updated_at)
         VALUES ('existing','w','external_grant','g','unknown','unknown','1','1')";
    let expect_rejection = async |statement: &str, code: &SqlState| {
        let error = db.batch_execute(statement).await.unwrap_err();
        assert_eq!(error.code(), Some(code), "{error}");
    };
    expect_rejection(grant, &SqlState::FOREIGN_KEY_VIOLATION).await;
    expect_rejection(registry, &SqlState::FOREIGN_KEY_VIOLATION).await;
    let other_registry = registry.replace("'w'", "'other-workdir'");
    expect_rejection(
        &format!("{grant}; {registry}; {other_registry}"),
        &SqlState::FOREIGN_KEY_VIOLATION,
    )
    .await;
    db.batch_execute(&format!("{grant}; {registry}"))
        .await
        .unwrap();

    let observations = "INSERT INTO external_workdir_connection_observations
          (workspace_id,grant_id,provider_instance_id,grant_generation,connection_generation,closed_reason,observed_at)
        VALUES ('existing','g','provider',1,1,'peer_closed','2'),
               ('existing','g','provider',1,2,'activation_failed','2')";
    db.batch_execute(observations).await.unwrap();
    expect_rejection(
        &observations.replace("activation_failed", "peer_closed"),
        &SqlState::CHECK_VIOLATION,
    )
    .await;
    expect_rejection(
        "UPDATE external_workdir_connection_observations SET observed_at='3'",
        &SqlState::CHECK_VIOLATION,
    )
    .await;
    db.batch_execute("UPDATE external_workdir_grants SET generation=2")
        .await
        .unwrap();

    // Exercise the shared low-level write shape, including the managed
    // insert/upsert and reactivation of a previously detached row.
    let link = "INSERT INTO worker_workdir_links
          (workspace_id,runtime_id,worker_id,workdir_id,alias,linked_at,connection_id,capabilities)
        VALUES ('existing','runtime','worker','w','alias','2','connection-1','read_only')
        ON CONFLICT (workspace_id,runtime_id,worker_id,workdir_id,alias) DO UPDATE SET
            connection_id=excluded.connection_id, unlinked_at=NULL
        WHERE worker_workdir_links.unlinked_at IS NOT NULL";
    let detach = "UPDATE worker_workdir_links SET unlinked_at='3'";
    let owner = async || {
        db.query_one(
            "SELECT resource_owner::jsonb #>> '{target,connection_id}',
                    resource_owner::jsonb #>> '{target,worker,worker_id}',
                    resource_owner::jsonb #>> '{target,worker,runtime_id}',
                    resource_owner::jsonb #>> '{target,alias}',
                    session_credential_digest, reconnect_deadline_at
             FROM external_workdir_grants",
            &[],
        )
        .await
        .unwrap()
    };
    db.batch_execute(link).await.unwrap();
    assert_eq!(owner().await.get::<_, &str>(0), "connection-1");
    db.batch_execute(detach).await.unwrap();
    assert_eq!(owner().await.get::<_, &str>(0), "connection-1");
    db.batch_execute(&link.replace("connection-1", "connection-2"))
        .await
        .unwrap();
    db.batch_execute("UPDATE worker_workdir_links SET connection_id='connection-3'")
        .await
        .unwrap();
    let retained = owner().await;
    for (i, expected) in [
        "connection-3",
        "worker",
        "runtime",
        "alias",
        "fixture-digest",
        "future",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(retained.get::<_, &str>(i), expected);
    }

    let mut gate = PgSession::connect(&config).await.unwrap();
    let gate_pid = pid(&gate.client).await;
    let waiter = PgSession::connect(&config).await.unwrap();
    let waiter_pid = pid(&waiter.client).await;
    for client in [&gate.client, &waiter.client] {
        client
            .batch_execute("SET search_path = yoi_catalog,pg_temp")
            .await
            .unwrap();
    }
    // Updating an active link (even only capabilities) must wait for and
    // recheck an uncommitted terminal transition, not just read its snapshot.
    let tx = gate.client.transaction().await.unwrap();
    tx.batch_execute(
        "UPDATE external_workdir_grants SET status='revoked', cleanup_state='completed'",
    )
    .await
    .unwrap();
    let change = waiter
        .client
        .batch_execute("UPDATE worker_workdir_links SET capabilities='all'");
    tokio::pin!(change);
    tokio::select! {
        result = &mut change => panic!("active link update did not wait for revocation: {result:?}"),
        () = wait_in_statement(db, waiter_pid, gate_pid, "UPDATE worker_workdir_links%") => {},
    }
    tx.commit().await.unwrap();
    assert_eq!(
        change.await.unwrap_err().code(),
        Some(&SqlState::CHECK_VIOLATION)
    );
    assert_eq!(owner().await.get::<_, &str>(0), "connection-3");
    db.batch_execute(detach).await.unwrap();
    expect_rejection(link, &SqlState::CHECK_VIOLATION).await;

    let receipt = "INSERT INTO external_workdir_cleanup_receipts
          (workspace_id,grant_id,workdir_id,created_by,cleanup_document,response_json,connection_history_json,retired_at)
        VALUES ('existing','g','w','owner','{}','{}','[]','4')";
    expect_rejection(receipt, &SqlState::CHECK_VIOLATION).await;
    db.batch_execute(&format!(
        "{receipt}; DELETE FROM workdir_registry WHERE workdir_id='w'"
    ))
    .await
    .unwrap();
    let row = db
        .query_one(
            "SELECT (SELECT count(*) FROM external_workdir_grants),
                    (SELECT count(*) FROM external_workdir_connection_observations),
                    (SELECT count(*) FROM worker_workdir_links),
                    (SELECT count(*) FROM external_workdir_cleanup_receipts)",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        std::array::from_fn::<_, 4, _>(|i| row.get::<_, i64>(i)),
        [0, 0, 0, 1]
    );
    expect_rejection(
        &grant.replace("'w'", "'other-workdir'"),
        &SqlState::CHECK_VIOLATION,
    )
    .await;
    expect_rejection(
        &grant.replace("'g'", "'other-grant'"),
        &SqlState::CHECK_VIOLATION,
    )
    .await;
    expect_rejection(registry, &SqlState::CHECK_VIOLATION).await;

    // Receipt replay/import and new registration serialize even with no live
    // row to lock. The waiting writer must see the newly committed receipt.
    let tx = gate.client.transaction().await.unwrap();
    tx.batch_execute(
        &receipt
            .replace("'w'", "'race-workdir'")
            .replace("'g'", "'race-grant'"),
    )
    .await
    .unwrap();
    let raced_registry = registry.replace("'w'", "'race-workdir'");
    let create = waiter.client.batch_execute(&raced_registry);
    tokio::pin!(create);
    tokio::select! {
        result = &mut create => panic!("registry insert did not wait for retirement: {result:?}"),
        () = wait_in_statement(db, waiter_pid, gate_pid, "INSERT INTO workdir_registry%") => {},
    }
    tx.commit().await.unwrap();
    assert_eq!(
        create.await.unwrap_err().code(),
        Some(&SqlState::CHECK_VIOLATION)
    );
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn v15_and_v16_catalogs_upgrade_to_v17_external_workdir() {
    // Genuine v15 catalog (MR storage applied, marker 15): startup must apply
    // the v16 implementation-result schema and then the v17 external schema.
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    migrations::seed_supported_catalog(db, 15).await;
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    drop(open().await.unwrap());
    let shape = db
        .query_one(
            "SELECT schema_version,
                    to_regclass('yoi_catalog.merge_request_source_observations') IS NOT NULL,
                    to_regclass('yoi_catalog.ticket_implementation_results') IS NOT NULL,
                    to_regclass('yoi_catalog.external_workdir_grants') IS NOT NULL
             FROM catalog_identity",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            shape.get::<_, i32>(0),
            shape.get::<_, bool>(1),
            shape.get::<_, bool>(2),
            shape.get::<_, bool>(3)
        ),
        (VERSION, true, true, true)
    );
    // Out-of-range marker must be refused without modification.
    db.execute(
        "UPDATE catalog_identity SET schema_version = $1 WHERE singleton",
        &[&(VERSION + 1)],
    )
    .await
    .unwrap();
    assert!(matches!(open().await, Err(Error::Config(_))));
    assert_eq!(
        db.query_one("SELECT schema_version FROM catalog_identity", &[])
            .await
            .unwrap()
            .get::<_, i32>(0),
        VERSION + 1
    );
    fixture.stop();

    // Genuine v16 catalog (implementation results applied, marker 16):
    // startup must apply only the v17 external schema on top.
    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    migrations::seed_supported_catalog(db, 15).await;
    db.batch_execute(include_str!("postgres_implementation_result.sql"))
        .await
        .unwrap();
    db.execute(
        "UPDATE catalog_identity SET schema_version = 16 WHERE singleton",
        &[],
    )
    .await
    .unwrap();
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    drop(open().await.unwrap());
    let shape = db
        .query_one(
            "SELECT schema_version,
                    to_regclass('yoi_catalog.ticket_implementation_results') IS NOT NULL,
                    to_regclass('yoi_catalog.external_workdir_grants') IS NOT NULL,
                    to_regclass('yoi_catalog.external_workdir_worker_launch_links') IS NOT NULL
             FROM catalog_identity",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            shape.get::<_, i32>(0),
            shape.get::<_, bool>(1),
            shape.get::<_, bool>(2),
            shape.get::<_, bool>(3)
        ),
        (VERSION, true, true, true)
    );
    fixture.stop();
}
