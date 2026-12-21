//! Compare the saved initialization contract using actual SQLite-written
//! columns. Copying them here is test setup, not a product import path.
use super::*;
use crate::{
    SqliteWorkspaceStore,
    server::subjektiv_worker_initialization::fixture_subject_initialization,
    store::{ControlPlaneStore, WorkspaceRecord},
    worker_source::runtime_request::{
        postgres::{
            PgSession,
            catalog::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
        },
        postgres_tests::pg_fixture::PgFixture,
    },
};
use tokio_postgres::config::Host;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn existing_initialization_binding_has_sqlite_replay_and_retention_semantics() {
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("fixture requires a private local socket")
    };
    let pg_store = PostgresCatalog::open(
        CatalogEndpoint {
            socket_dir,
            port: config.get_ports()[0],
            database: config.get_dbname().unwrap(),
            user: config.get_user().unwrap(),
            catalog_id: Uuid::from_u128(1),
        },
        OpenCatalog::InitializeEmpty,
    )
    .await
    .unwrap();
    let db = PgSession::connect(&config).await.unwrap();
    db.client.batch_execute(
        "SET search_path = yoi_catalog;
         INSERT INTO accounts VALUES ('owner-account','user','owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('workspace-a','Workspace','active','1','1','owner-account');",
    ).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let old_store = SqliteWorkspaceStore::open_api_fixture(dir.path().join("old.db")).unwrap();
    let workspace = "workspace-a";
    let runtime = "runtime-a";
    let allocation = "manual:original";
    let request = "original-input";
    let data = fixture_subject_initialization(workspace, "subject-a").unwrap();
    old_store
        .upsert_workspace(&WorkspaceRecord {
            workspace_id: workspace.into(),
            owner_account_id: "owner-account".into(),
            display_name: "Workspace".into(),
            state: "active".into(),
            created_at: "1".into(),
            updated_at: "1".into(),
        })
        .await
        .unwrap();
    let reservation = old_store
        .reserve_worker_create_with_initialization(
            workspace, runtime, allocation, request, None, &data,
        )
        .unwrap();
    let worker = RuntimeWorkerRef::new(runtime, reservation.worker_id.to_string());
    let (binding, raw, language): (String, String, String) = old_store
        .with_conn(|conn| {
            Ok(conn.query_row(
            "SELECT initialization_binding, feature_initialization_json, subjektiv_memory_language
             FROM worker_create_reservations WHERE workspace_id=?1 AND allocation_key=?2",
            rusqlite::params![workspace, allocation],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?)
        })
        .unwrap();
    db.client.execute(
        "INSERT INTO worker_create_reservations (workspace_id,allocation_key,worker_id,runtime_id,
           create_fingerprint,state,created_at,updated_at,request_fingerprint,
           initialization_binding,feature_initialization_json,subjektiv_memory_language)
         VALUES ($1,$2,$3,$4,$5,'reserved','1','1',$6,$7,$8,$9)",
        &[&workspace, &allocation, &worker.worker_id, &runtime, &reservation.create_fingerprint,
          &request, &binding, &raw, &language],
    ).await.unwrap();
    let operation = "original";
    let alias = "reuse-original";
    let profile = "builtin:async-chat";
    let bundle = super::tests::frozen_bundle();
    pg_store
        .pool()
        .transact(async |tx| {
            bind_feature_worker_operation(
                tx,
                workspace,
                operation,
                "full-input",
                allocation,
                profile,
                &bundle,
            )
            .await?;
            bind_feature_worker_operation(
                tx,
                workspace,
                alias,
                "alias-input",
                allocation,
                profile,
                &bundle,
            )
            .await
        })
        .await
        .unwrap();
    let replay = async |operation, caller| {
        pg_store
            .pool()
            .transact(async |tx| {
                saved_feature_worker_launch(tx, workspace, operation, caller).await
            })
            .await
    };
    for (operation, caller) in [(operation, "full-input"), (alias, "alias-input")] {
        let saved = replay(operation, caller).await.unwrap().unwrap();
        assert_eq!(saved.profile.allocation_key, allocation);
        assert_eq!(saved.profile.profile, profile);
        assert_eq!(saved.profile.bundle, bundle);
        assert_eq!(saved.initialization, data);
    }
    assert!(
        matches!(replay(alias, "full-input").await, Err(Error::RepositoryConflict(ref reason)) if reason.contains("different full input"))
    );
    assert!(replay("absent", "full-input").await.unwrap().is_none());
    let read = async |allocation| {
        pg_store
            .pool()
            .transact(async |tx| {
                saved_worker_feature_initialization(tx, workspace, allocation).await
            })
            .await
    };
    let origin = async |worker: &RuntimeWorkerRef| {
        pg_store
            .pool()
            .transact(async |tx| worker_feature_initializations(tx, workspace, worker).await)
            .await
    };
    assert_eq!(read(allocation).await.unwrap(), Some(data.clone()));
    assert_eq!(
        read(allocation).await.unwrap(),
        old_store
            .saved_worker_feature_initialization(workspace, allocation)
            .unwrap()
    );
    assert_eq!(read("manual:absent").await.unwrap(), None);
    assert_eq!(
        origin(&RuntimeWorkerRef::new("other-runtime", &worker.worker_id))
            .await
            .unwrap(),
        None
    );
    for (expression, label) in [
        (
            "feature_initialization_json=NULL",
            "legacy_initialization_missing",
        ),
        ("feature_initialization_json='[]'", "does not bind"),
        ("subjektiv_memory_language='changed'", "does not bind"),
        ("initialization_binding=NULL", "does not bind"),
    ] {
        let update =
            format!("UPDATE worker_create_reservations SET {expression} WHERE allocation_key=$1");
        db.client.execute(&update, &[&allocation]).await.unwrap();
        old_store
            .with_conn(|conn| {
                conn.execute(&update, [allocation])?;
                Ok(())
            })
            .unwrap();
        let old = old_store
            .saved_worker_feature_initialization(workspace, allocation)
            .unwrap_err();
        let new = read(allocation).await.unwrap_err();
        assert!(matches!(new, Error::RepositoryConflict(ref reason) if reason.contains(label)));
        assert_eq!(old.to_string(), new.to_string());
        assert_eq!(
            replay(alias, "alias-input").await.unwrap_err().to_string(),
            new.to_string()
        );
        assert_eq!(
            old_store
                .worker_feature_initializations(workspace, &worker)
                .map_err(|e| e.to_string()),
            origin(&worker).await.map_err(|e| e.to_string())
        );
        let restore = "UPDATE worker_create_reservations SET initialization_binding=$1,feature_initialization_json=$2,subjektiv_memory_language=$3 WHERE allocation_key=$4";
        db.client
            .execute(restore, &[&binding, &raw, &language, &allocation])
            .await
            .unwrap();
        old_store
            .with_conn(|conn| {
                conn.execute(
                    restore,
                    rusqlite::params![binding, raw, language, allocation],
                )?;
                Ok(())
            })
            .unwrap();
    }
    let remove = "UPDATE worker_create_reservations SET state='removed' WHERE allocation_key=$1";
    db.client.execute(remove, &[&allocation]).await.unwrap();
    old_store
        .with_conn(|conn| {
            conn.execute(remove, [allocation])?;
            Ok(())
        })
        .unwrap();
    assert!(
        matches!(read(allocation).await, Err(Error::RepositoryConflict(ref reason)) if reason.contains("terminally removed"))
    );
    assert!(
        matches!(old_store.saved_worker_feature_initialization(workspace, allocation), Err(Error::RepositoryConflict(ref reason)) if reason.contains("terminally removed"))
    );
    assert!(
        matches!(replay(alias, "alias-input").await, Err(Error::RepositoryConflict(ref reason)) if reason.contains("terminally removed"))
    );
    assert_eq!(origin(&worker).await.unwrap(), Some(data.clone()));
    assert_eq!(
        old_store
            .worker_feature_initializations(workspace, &worker)
            .unwrap(),
        Some(data)
    );
    drop(db);
    drop(pg_store);
    pg.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn subject_reservation_seals_empty_plan_and_replay_does_not_follow_successor() {
    use crate::worker_source::runtime_request::postgres::worker_lifecycle::allocate_worker_key;

    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let [Host::Unix(socket_dir)] = config.get_hosts() else {
        panic!("fixture requires a private local socket")
    };
    let catalog = PostgresCatalog::open(
        CatalogEndpoint {
            socket_dir,
            port: config.get_ports()[0],
            database: config.get_dbname().unwrap(),
            user: config.get_user().unwrap(),
            catalog_id: Uuid::from_u128(1),
        },
        OpenCatalog::InitializeEmpty,
    )
    .await
    .unwrap();
    let observer = PgSession::connect(&config).await.unwrap();
    let db = &observer.client;
    db.batch_execute(
        "SET search_path = yoi_catalog;
         INSERT INTO accounts VALUES ('owner-account','user','owner','Owner','1','1');
         INSERT INTO workspaces VALUES ('workspace-a','Workspace','active','1','1','owner-account');
         INSERT INTO subjektiv_memory_settings (workspace_id,language,created_at,updated_at)
         VALUES ('workspace-a','en','1','1');",
    )
    .await
    .unwrap();
    let workspace = "workspace-a";
    let runtime = "runtime-a";
    let subject = "subject-a";
    let key = subjektiv::subject_worker_singleton_key(subject).unwrap();
    let worker_id = WorkerId::now_v7();
    let worker = RuntimeWorkerRef::new(runtime, worker_id.to_string());
    let settings = manifest::SubjektivMemorySettingsSnapshot {
        workspace_id: workspace.into(),
        language: "en".into(),
    };
    let initialization = fixture_subject_initialization(workspace, subject).unwrap();
    let bundle = super::tests::frozen_bundle();
    let input = SubjectFeatureLaunchInput {
        operation: "first",
        caller_fingerprint: "caller-input",
        request_fingerprint: "bound-input",
        profile: "builtin:async-chat",
        bundle: &bundle,
        initialization: &initialization,
    };
    let initialization_json = serde_json::to_string(&initialization).unwrap();
    let fingerprint = crate::store::bound_worker_create_fingerprint(
        input.request_fingerprint,
        workspace,
        Some(&settings),
        &initialization_json,
    );
    let new = NewSubjectFeatureReservation {
        runtime,
        worker_id,
        singleton_key: &key,
        create_fingerprint: &fingerprint,
        memory_settings: &settings,
    };
    let replay = async |caller| {
        catalog
            .pool()
            .transact(async |tx| {
                read_subject_feature_launch_replay(tx, workspace, &key, input.operation, caller)
                    .await
            })
            .await
    };
    assert!(matches!(
        replay(input.caller_fingerprint).await.unwrap(),
        SubjectFeatureLaunchReplay::Missing
    ));
    let lease = catalog
        .pool()
        .transact(async |tx| {
            lock_worker_authority(tx, workspace, &worker.worker_id).await?;
            allocate_worker_key(tx, workspace, &worker).await?;
            let reserved = reserve_new_subject_feature_launch(tx, workspace, &new, &input).await?;
            Ok(reserved.singleton.unwrap())
        })
        .await
        .unwrap();
    let plan: Option<String> = db
        .query_one(
            "SELECT plan_id FROM worker_plugin_launches
             WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3",
            &[&workspace, &runtime, &worker.worker_id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(plan, None);
    assert!(matches!(
        replay(input.caller_fingerprint).await.unwrap(),
        SubjectFeatureLaunchReplay::Unresolved
    ));
    assert!(matches!(
        replay("changed-input").await.unwrap_err(),
        Error::RepositoryConflict(_)
    ));
    let owner = WorkerManagementOwnerConnection {
        allocation_key: "manual:first".into(),
        owner_key: key.clone(),
        owner_generation: lease.generation,
        controller: worker.clone(),
    };
    let require_owner = async |owner: &WorkerManagementOwnerConnection| {
        catalog
            .pool()
            .transact(async |tx| require_subject_management_owner(tx, workspace, owner).await)
            .await
    };
    assert_eq!(require_owner(&owner).await.unwrap(), lease);
    let wrong_allocation = WorkerManagementOwnerConnection {
        allocation_key: "manual:alias".into(),
        ..owner.clone()
    };
    assert!(matches!(
        require_owner(&wrong_allocation).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));

    // The product completion boundary consumes an observed Runtime registration.
    // Here it is supplied by the fixture; no Runtime is launched in this test.
    catalog
        .register_worker(
            &crate::store::WorkerRegistryRecord {
                workspace_id: workspace.into(),
                worker: worker.clone(),
                display_name: "Subject".into(),
                profile: Some(input.profile.into()),
                retention_state: "normal".into(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            },
            &fingerprint,
        )
        .await
        .unwrap();
    catalog
        .complete_worker_create(workspace, &worker, &fingerprint)
        .await
        .unwrap();
    let SubjectFeatureLaunchReplay::Current(saved) =
        replay(input.caller_fingerprint).await.unwrap()
    else {
        panic!("completed evidence did not resolve to the original lease")
    };
    assert_eq!(saved.reservation.singleton, Some(lease));
    assert_eq!(saved.reservation.feature_initialization, initialization);
    assert_eq!(saved.profile.bundle, bundle);
    db.execute(
        "UPDATE worker_singleton_owners SET generation=2
         WHERE workspace_id=$1 AND singleton_key=$2",
        &[&workspace, &key],
    )
    .await
    .unwrap();
    assert!(matches!(
        require_owner(&owner).await,
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(matches!(
        replay(input.caller_fingerprint).await.unwrap(),
        SubjectFeatureLaunchReplay::Unresolved
    ));
    drop(observer);
    drop(catalog);
    pg.stop();
}
