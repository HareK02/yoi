//! Isolated catalog tests using the product PostgreSQL store and private
//! PostgreSQL 17 fixture (`.#postgresql-test`). Tests that use the server are
//! opt-in; no running product catalog or external Repository is needed.

use tokio_postgres::{Config, GenericClient, config::Host};
use uuid::Uuid;

use super::pg_fixture::PgFixture;
use crate::{
    Error,
    auth::token_hash,
    worker_source::runtime_request::postgres::{
        PgSession,
        catalog::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
    },
};

const CATALOG_ID: Uuid = Uuid::from_u128(1);
const BOOTSTRAP_TABLES: [&str; 12] = [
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
    "workspace_worker_retention_policies",
    "workspace_worker_retention_policy_snapshots",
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

    observer
        .client
        .batch_execute("UPDATE yoi_catalog.catalog_identity SET schema_version = 6")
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
        6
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
async fn catalog_refuses_retired_v2_without_modifying_it() {
    use super::{AUTHORITY_SCHEMA, PROOF_SCHEMA};

    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    db.batch_execute("CREATE SCHEMA yoi_catalog; SET search_path = yoi_catalog;")
        .await
        .unwrap();
    db.batch_execute(AUTHORITY_SCHEMA).await.unwrap();
    db.batch_execute(PROOF_SCHEMA).await.unwrap();
    db.batch_execute(include_str!("postgres_catalog_v1.sql"))
        .await
        .unwrap();
    db.batch_execute(include_str!("postgres_catalog_v2.sql"))
        .await
        .unwrap();
    db.execute(
        "INSERT INTO catalog_identity VALUES (TRUE, $1, 2)",
        &[&CATALOG_ID.to_string()],
    )
    .await
    .unwrap();
    db.batch_execute(
        "INSERT INTO accounts VALUES ('owner', 'user', 'fixture-owner', 'Fixture', '1', '1');
         INSERT INTO workspaces VALUES ('v2-workspace', 'V2', 'active', '1', '1', 'owner');",
    )
    .await
    .unwrap();

    assert!(matches!(
        PostgresCatalog::open(endpoint(&config, Uuid::from_u128(2)), OpenCatalog::Existing).await,
        Err(Error::Config(_))
    ));
    let version_and_new_table = async || {
        let row = db.query_one(
            "SELECT schema_version, to_regclass('yoi_catalog.typed_tickets') IS NOT NULL FROM catalog_identity",
            &[],
        ).await.unwrap();
        (row.get::<_, i32>(0), row.get::<_, bool>(1))
    };
    assert_eq!(version_and_new_table().await, (2, false));
    let open = PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    assert!(matches!(open.await, Err(Error::Config(_))));
    assert_eq!(version_and_new_table().await, (2, false));
    assert_eq!(
        db.query_one(
            "SELECT display_name FROM workspaces WHERE workspace_id='v2-workspace'",
            &[]
        )
        .await
        .unwrap()
        .get::<_, String>(0),
        "V2"
    );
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
async fn v3_upgrade_keeps_workspace_and_rolls_back_both_steps_on_late_ddl_failure() {
    use super::{AUTHORITY_SCHEMA, PROOF_SCHEMA};

    let mut fixture = PgFixture::start().await;
    let config = fixture.config();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    db.batch_execute("CREATE SCHEMA yoi_catalog; SET search_path = yoi_catalog,pg_temp;")
        .await
        .unwrap();
    for schema in [
        AUTHORITY_SCHEMA,
        PROOF_SCHEMA,
        include_str!("postgres_catalog_v1.sql"),
        include_str!("postgres_catalog_v2.sql"),
        include_str!("postgres_catalog_v3.sql"),
    ] {
        db.batch_execute(schema).await.unwrap();
    }
    db.execute(
        "INSERT INTO catalog_identity VALUES (TRUE, $1, 3)",
        &[&CATALOG_ID.to_string()],
    )
    .await
    .unwrap();
    db.batch_execute(
        "INSERT INTO accounts VALUES ('owner','user','v3-owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('existing','Retained Workspace','active','1','1','owner');
         INSERT INTO workspace_resource_key_counters VALUES ('existing','ticket',1);
         CREATE TABLE workspace_worker_retention_policies (fixture_blocker BOOL);",
    )
    .await
    .unwrap();
    let open = || PostgresCatalog::open(endpoint(&config, CATALOG_ID), OpenCatalog::Existing);
    let observe = async || {
        let row = db
            .query_one(
                "SELECT schema_version,
                    to_regclass('yoi_catalog.typed_ticket_content_changes') IS NOT NULL,
                    to_regclass('yoi_catalog.workspace_worker_retention_policy_snapshots') IS NOT NULL,
                    (SELECT next_sequence FROM workspace_resource_key_counters
                     WHERE workspace_id='existing' AND resource_kind='ticket')
             FROM catalog_identity",
                &[],
            )
            .await
            .unwrap();
        (
            row.get::<_, i32>(0),
            row.get::<_, bool>(1),
            row.get::<_, bool>(2),
            row.get::<_, i64>(3),
        )
    };
    assert!(matches!(open().await, Err(Error::DbExecutorUnavailable)));
    assert_eq!(observe().await, (3, false, false, 1));
    db.batch_execute("DROP TABLE workspace_worker_retention_policies")
        .await
        .unwrap();
    let catalog = open().await.unwrap();
    assert_eq!(observe().await, (5, true, true, 1));
    assert_eq!(
        catalog.list_workspaces().await.unwrap()[0].display_name,
        "Retained Workspace"
    );
    fixture.stop();
}
