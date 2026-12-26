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

fn seed_plugins(db: &Connection, root: &Path, pin_state: &str) {
    use sha2::{Digest, Sha256};
    let bytes = b"bounded synthetic blob; not a permission declaration or executable";
    let hash: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let blobs = ServerConfig::server_data_root_for_data_dir(root).join("plugin-artifacts/blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    std::fs::write(blobs.join(&hash), bytes).unwrap();
    let digest = format!("sha256:{hash}");
    db.execute_batch("INSERT INTO plugin_installations VALUES ('workspace','installation','alias','pkg','operation',0);").unwrap();
    db.execute("INSERT INTO plugin_artifacts VALUES ('workspace','installation',?1,?1,'1',?2,'{ \"fixture\" : true }',0,NULL)",
        rusqlite::params![digest, bytes.len() as i64]).unwrap();
    db.execute("INSERT INTO plugin_references VALUES ('workspace','config','retained-owner','installation',?1)", [&digest]).unwrap();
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
            "consistent completed SSH evidence",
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
    let (_dir, path) = archive_with(|db| {
        db.execute_batch(&format!(r#"
            INSERT INTO repositories (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
                VALUES ('workspace','repo','main','git','fixture','{NOW}','{NOW}','local_path','/fixture','fp-source');
            INSERT INTO merge_requests VALUES ('workspace','mr','repo','feature','develop','{NOW}','{NOW}',
                '{{"kind":"implementation"}}');
            INSERT INTO merge_request_thread_events VALUES ('workspace','mr','old-comment',1,'comment',
                '{{"event_id":"old-comment","sequence":1,"body":"saved","author":null,"created_at":"{NOW}"}}',NULL,'{NOW}');
            INSERT INTO merge_request_ticket_relations VALUES ('workspace','mr','ticket','implements','{NOW}');
        "#)).unwrap();
    });
    let error = Snapshot::read(&path)
        .err()
        .expect("MR history remains excluded")
        .to_string();
    for table in [
        "merge_requests",
        "merge_request_thread_events",
        "merge_request_ticket_relations",
    ] {
        assert!(
            error.contains(&format!("unsupported nonempty SQLite table: {table}")),
            "{error}"
        );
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
    verify_workspace_with_placement(&path, endpoint(&config), None, Some(host.path()), &[])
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
