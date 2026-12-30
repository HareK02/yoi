use super::*;
use crate::{ServerConfig, auth::token_hash};

const NOW: &str = "2026-01-01T00:00:00Z";
const PLAN: &str = include_str!("../../../../plugin-plan/src/fixtures/canonical-plan.json");
const PLAN_FINGERPRINT: &str =
    "sha256:00ee15d79098f4afa137da5d4b0b9b78acde48a6157fdda0f3327d8c122bd889";

fn seed(db: &Connection) {
    db.execute_batch(&format!(r#"
        INSERT INTO accounts VALUES ('pending-account','user','pending','Pending','{NOW}','{NOW}');
        INSERT INTO users VALUES ('pending-user','pending-account','pending','Pending','{NOW}','{NOW}');
        INSERT INTO user_activations VALUES ('pending-user','old-issuance','fixture-digest','{NOW}',5);
        INSERT INTO passkey_credentials SELECT 'passkey',user_id,'fixture-public-key','[ "usb" ]',69,'{NOW}',NULL
          FROM users WHERE handle='rehearsal-admin';
        UPDATE passkey_metadata SET key_reference='old-reference',normal_login_verified_at='{NOW}';
        INSERT INTO workspace_deletion_operations SELECT 'deleted-op','fingerprint','gone','Old Workspace',
          '{NOW}',account_id,account_id,'succeeded',
          '{{"workers":1,"workdirs":0,"repositories":0,"runtime_bindings":0,"secrets":0,"artifacts":0}}',
          '[ "prior-child" ]','[]',NULL,'{NOW}','{NOW}','{NOW}' FROM users WHERE handle='rehearsal-admin';
        {WORKDIR_CREATE_HISTORY}
        UPDATE workdir_create_operations SET credential_id='primary',credential_fingerprint='fp-primary',
           host_trust_id='trust',host_trust_fingerprint='fp-trust',repository_access_mode='read_only',
           source_kind='ssh',source_fingerprint='source-fp',source_uri='ssh://example.invalid/repo';
        INSERT INTO workdir_create_credential_candidates VALUES
          ('workspace','create',0,'primary','primary','fp-primary'),
          ('workspace','create',1,'workspace_default_fallback','fallback','fp-fallback');
    "#)).unwrap();
    for (id, handle, expires, revoked_at) in [
        ("live", "rehearsal-admin", "2099-01-01T00:00:00Z", None),
        (
            "revoked",
            "rehearsal-admin",
            "2099-01-01T00:00:00Z",
            Some(NOW),
        ),
        ("expired", "rehearsal-admin", NOW, None),
        ("pending", "pending", "2099-01-01T00:00:00Z", None),
    ] {
        assert_eq!(db.execute("INSERT INTO browser_sessions SELECT ?1,?2,user_id,?3,?4,?5 FROM users WHERE handle=?6",
            rusqlite::params![id,token_hash(id),NOW,expires,revoked_at,handle]).unwrap(), 1);
    }
}

fn upload_actor(db: &Connection) -> String {
    db.query_row(
        "SELECT json_array(account_id,user_id) FROM users WHERE handle='rehearsal-admin'",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn seed_plugins(db: &Connection, root: &Path, pin_state: &str) {
    let store = SqliteWorkspaceStore::open(db.path().unwrap()).unwrap();
    let root = ServerConfig::server_data_root_for_data_dir(root).join("plugin-artifacts");
    let actor = upload_actor(db);
    let upload = store
        .plugin_upload(
            &root,
            "workspace",
            &actor,
            &crate::plugin_settings::tests::package_with_schema("0.1.0", "{ mode = String; }"),
        )
        .unwrap();
    let installed = store
        .plugin_install(
            "workspace",
            &actor,
            &server_api::PluginInstallRequest {
                upload_id: upload.upload_id,
                alias: "fixture".into(),
                operation_key: "fixture-install".into(),
            },
        )
        .unwrap();
    db.execute(
        "INSERT INTO plugin_references VALUES ('workspace','config','retained-owner',?1,?2)",
        rusqlite::params![
            installed.installation.installation_id,
            upload.artifact.artifact_digest
        ],
    )
    .unwrap();
    // The isolated fixture never grants a Plugin namespace: only the fixed
    // workspace-config owner can select current permission declarations.
    db.execute("INSERT INTO plugin_execution_plans VALUES ('workspace','pep-fixture','actor','operation',?1,?2,?3)",
        [PLAN_FINGERPRINT, PLAN, pin_state]).unwrap();
}

#[test]
fn remaining_preflight_preserves_fences_instead_of_repairing_history() {
    for (fault, reason) in [
        (
            "DELETE FROM passkey_metadata",
            "SQLite passkey counter or saved metadata",
        ),
        (
            "UPDATE workspace_deletion_operations SET state='running'",
            "not consistent completed history",
        ),
        (
            "UPDATE workdir_create_operations SET state='failed'",
            "missing its exact key retention",
        ),
    ] {
        let (_dir, path) = archive_with(|db| {
            seed(db);
            db.execute_batch(fault).unwrap();
        });
        let error = Snapshot::read(&path)
            .err()
            .expect("must reject the archive");
        assert!(error.to_string().contains(reason), "{reason}: {error}");
    }
    let host = tempfile::tempdir().unwrap();
    let (_dir, path) = archive_with(|db| seed_plugins(db, host.path(), "released"));
    let error = Snapshot::read(&path)
        .err()
        .expect("a backup does not carry blob placement");
    assert!(error.to_string().contains("verified original Host bytes"));

    let (_dir, path) = archive_with(|db| seed_plugins(db, host.path(), "pending"));
    let error = Snapshot::read_with_subjects_and_placement(&path, &[], Some(host.path()))
        .err()
        .expect("pending Plugin plans must not be admitted");
    assert!(
        error
            .to_string()
            .contains("pending SQLite Plugin execution")
    );
}

#[test]
fn plugin_management_preflight_rejects_inconsistent_live_uploads_and_receipts() {
    use crate::plugin_settings::tests::package_with_schema;
    use server_api::{PluginAddArtifactRequest, PluginInstallRequest};

    let host = tempfile::tempdir().unwrap();
    let placement =
        ServerConfig::server_data_root_for_data_dir(host.path()).join("plugin-artifacts");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("source.db");
    let initial = archive_at(&dir, &file, |_| {});
    let store = SqliteWorkspaceStore::open(&file).unwrap();
    let actor = store.with_conn(|db| Ok(upload_actor(db))).unwrap();
    let publish = |version| {
        store
            .plugin_upload(
                &placement,
                "workspace",
                &actor,
                &package_with_schema(version, "{ mode = String; }"),
            )
            .unwrap()
    };
    let upload = publish("0.1.0");
    let second_upload = publish("0.2.0");
    // Even with the same contents and actor, the unused IDs cannot witness
    // exact replay of the two originally committed requests.
    let duplicate_add = publish("0.2.0");
    let duplicate_install = publish("0.1.0");
    let install = store
        .plugin_install(
            "workspace",
            &actor,
            &PluginInstallRequest {
                upload_id: upload.upload_id.clone(),
                alias: "fixture".into(),
                operation_key: "install".into(),
            },
        )
        .unwrap();
    let installation = &install.installation.installation_id;
    let add = store
        .plugin_add_artifact(
            "workspace",
            &actor,
            installation,
            &PluginAddArtifactRequest {
                upload_id: second_upload.upload_id.clone(),
                expected_last_operation: install.operation_id.clone(),
                operation_key: "add".into(),
            },
        )
        .unwrap();
    drop(store);
    std::fs::remove_file(&initial).unwrap();
    let db = Connection::open(&file).unwrap();
    db.execute("VACUUM main INTO ?1", [initial.to_str().unwrap()])
        .unwrap();
    Snapshot::read_with_subjects_and_placement(&initial, &[], Some(host.path())).unwrap();
    for (index, (fault, id, reason)) in [
        ("UPDATE plugin_uploads SET metadata_json=json_set(metadata_json,'$.version','9.9.9') WHERE upload_id=?1", &duplicate_add.upload_id, "does not match verified original Host bytes"),
        ("UPDATE plugin_uploads SET actor=json_array(json_extract(actor,'$[0]'),'absent-user') WHERE upload_id=?1", &duplicate_install.upload_id, "actor is not a retained user"),
        ("DELETE FROM plugin_operations WHERE operation_id=?1", &add.operation_id, "inconsistent SQLite Plugin management evidence"),
        ("UPDATE plugin_operations SET result_json=json_set(result_json,'$.installation.alias','wrong') WHERE operation_id=?1", &add.operation_id, "inconsistent SQLite Plugin management evidence"),
        ("DELETE FROM plugin_uploads WHERE upload_id=?1", &second_upload.upload_id, "missing exact upload replay evidence"),
        ("DELETE FROM plugin_uploads WHERE upload_id=?1", &upload.upload_id, "missing exact upload replay evidence"),
        ("UPDATE plugin_artifacts SET version='9.9.9' WHERE artifact_digest=?1", &second_upload.artifact.artifact_digest, "SQLite Plugin artifact metadata disagrees"),
        ("UPDATE plugin_artifacts SET artifact_size=artifact_size+1 WHERE artifact_digest=?1", &second_upload.artifact.artifact_digest, "SQLite Plugin artifact metadata disagrees"),
        ("UPDATE plugin_artifacts SET package_digest='sha256:' || printf('%064d',0) WHERE artifact_digest=?1", &second_upload.artifact.artifact_digest, "SQLite Plugin artifact metadata disagrees"),
        ("UPDATE plugin_artifacts SET artifact_digest='sha256:' || printf('%064d',0) WHERE artifact_digest=?1", &second_upload.artifact.artifact_digest, "SQLite Plugin artifact metadata disagrees"),
        ("UPDATE plugin_artifacts SET metadata_json=json_set(metadata_json,'$.package_id','other') WHERE artifact_digest=?1", &second_upload.artifact.artifact_digest, "SQLite Plugin artifact metadata disagrees"),
    ].into_iter().enumerate() {
        let case = dir.path().join(format!("case-{index}.db"));
        std::fs::copy(&initial, &case).unwrap();
        let altered = Connection::open(&case).unwrap();
        assert_eq!(altered.execute(fault, [id]).unwrap(), 1);
        drop(altered);
        let output = dir.path().join(format!("archive-{index}.db"));
        let altered = Connection::open(&case).unwrap();
        altered.execute("VACUUM main INTO ?1", [output.to_str().unwrap()]).unwrap();
        drop(altered);
        let before = std::fs::read(&output).unwrap();
        let error = Snapshot::read_with_subjects_and_placement(&output, &[], Some(host.path())).err().expect("inconsistent archive admitted");
        assert!(error.to_string().contains(reason), "{reason}: {error}");
        assert_eq!(std::fs::read(&output).unwrap(), before);
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn remaining_import_reconciles_original_facts_and_keeps_admission_fences() {
    let host = tempfile::tempdir().unwrap();
    let (_dir, path) = archive_with(|db| {
        seed(db);
        seed_plugins(db, host.path(), "released");
    });
    let saved = std::fs::read(&path).unwrap();
    if let Some(copy) = std::env::var_os("YOI_REMAINING_IMPORT_TEST_ARCHIVE") {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(copy)
            .unwrap()
            .write_all(&saved)
            .unwrap();
    }
    let state = Snapshot::read_with_subjects_and_placement(&path, &[], Some(host.path())).unwrap();
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    let (observer, driver) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(driver);

    let error = state
        .import(endpoint(&config), async |tx| {
            tx.execute(
                "UPDATE yoi_catalog.passkey_metadata SET key_reference='changed'",
                &[],
            )
            .await
            .map_err(unavailable)?;
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("passkey_metadata"));
    assert!(
        !observer
            .query_one("SELECT to_regnamespace('yoi_catalog') IS NOT NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );

    state
        .import(endpoint(&config), async |_| Ok(()))
        .await
        .unwrap();
    verify_workspace_with_placement(&path, endpoint(&config), None, Some(host.path()), &[], None)
        .await
        .unwrap();
    let pg = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    for (id, allowed) in [
        ("live", true),
        ("revoked", false),
        ("expired", false),
        ("pending", false),
    ] {
        assert_eq!(
            pg.resolve_request_actor(None, Some(id.into()))
                .await
                .unwrap()
                .is_some(),
            allowed
        );
    }
    let owner = pg
        .resolve_request_actor(None, Some("live".into()))
        .await
        .unwrap()
        .unwrap();
    let workdir = pg
        .load_workdir_create("workspace", &owner.account_id, "create")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(workdir.credential_candidates.len(), 2);
    assert_eq!(workdir.credential_candidates[1].credential_id, "fallback");
    assert!(
        pg.resumable_workspace_deletion_operation_ids()
            .await
            .unwrap()
            .is_empty()
    );
    observer.batch_execute("SET search_path=yoi_catalog;
        INSERT INTO passkey_credentials (credential_id,user_id,public_key_cose,created_at)
        SELECT 'fixture-new',user_id,'fixture-public-key','fixture-time' FROM users WHERE handle='rehearsal-admin';").await.unwrap();
    let row = observer.query_one("SELECT key_reference, normal_login_verified_at FROM passkey_metadata WHERE credential_id='fixture-new'", &[]).await.unwrap();
    assert!(!row.get::<_, String>(0).is_empty());
    assert_eq!(row.get::<_, Option<String>>(1), None);
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    drop(pg);
    drop(observer);
    driver.await.unwrap().unwrap();
    fixture.stop();
}
