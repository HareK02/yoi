use std::{fs, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use server_api::{
    GenerateRepositorySshCredentialRequest, PutRepositorySshHostTrustRequest,
    RotateRepositorySshCredentialRequest,
};
use ssh_key::{LineEnding, PrivateKey, private::Ed25519Keypair};
use tower::ServiceExt;

use super::*;
use crate::{
    ServerConfig,
    auth::token_hash,
    config_source::WorkspaceConfigSchemaProvider,
    repository_access::{RepositoryAccessConfigSchemaProvider, RepositorySecretService},
    server::{CatalogLaunch, postgres_flow_test_router},
};

async fn request(
    app: &Router,
    method: &str,
    suffix: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(format!(
                    "/api/w/workspace/settings/repository-access/{suffix}"
                ))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[test]
fn repository_ssh_archive_rejects_lost_or_contradictory_receipts() {
    const DELETED_CREDENTIAL: &str = "INSERT INTO repository_secret_audit_events VALUES
        ('workspace','create-audit','credential_created','deleted','create-op','owner','t0'),
        ('workspace','delete-audit','credential_deleted','deleted','delete-op','owner','t1');
        INSERT INTO repository_secret_operations VALUES
        ('workspace','delete-op','delete-intent','credential','deleted','delete-op','t1');";
    for contradiction in [
        "",
        "INSERT INTO repository_secret_operations VALUES
         ('also-rehearsal','create-op','intent','credential','deleted','create-op','t0');",
        "INSERT INTO repository_secret_operations VALUES
         ('workspace','create-op','intent','host_trust','deleted','create-op','t0');",
        "INSERT INTO repository_secret_operations VALUES
         ('workspace','create-op','intent','credential','other','create-op','t0');",
    ] {
        let (_dir, archive) = archive(&format!("{DELETED_CREDENTIAL}{contradiction}"));
        assert!(
            Snapshot::read(&archive)
                .err()
                .unwrap()
                .to_string()
                .contains("audit lacks a matching operation receipt")
        );
    }

    // Valid version and resource identity, but a corrupt result identifier.
    for (seed, expected) in [
        (
            "INSERT INTO repository_ssh_credentials VALUES
          ('workspace','key','key','ssh-ed25519','fp','create-op','active','t0',NULL);
          INSERT INTO repository_ssh_credential_keys VALUES
          ('workspace','key','create-op','ssh-ed25519','fp','t0');
          INSERT INTO repository_secret_operations VALUES
          ('workspace','create-op','intent','credential','key','other-op','t0');",
            "credential lacks a matching current version or operation",
        ),
        (
            "INSERT INTO repository_ssh_host_trusts VALUES
          ('workspace','host','example.test',22,'ssh-ed25519','key','fp','create-op','t0','t0');
          INSERT INTO repository_ssh_host_trust_keys VALUES
          ('workspace','host','create-op','example.test',22,'ssh-ed25519','key','fp','t0');
          INSERT INTO repository_secret_operations VALUES
          ('workspace','create-op','intent','host_trust','host','other-op','t0');",
            "host trust lacks a matching current version or operation",
        ),
    ] {
        let (_dir, archive) = archive(seed);
        assert!(
            Snapshot::read(&archive)
                .err()
                .unwrap()
                .to_string()
                .contains(expected)
        );
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn repository_ssh_archive_keeps_current_keys_and_exact_operation_fence_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let source = ServerConfig::server_database_path_for_data_dir(&root);
    fs::create_dir_all(source.parent().unwrap().join("feature-storage")).unwrap();
    let archive = archive_at(&dir, &source, |db| {
        db.execute_batch(
            "INSERT INTO accounts VALUES ('next-owner','user','next-owner','New Owner','t0','t0');
             INSERT INTO users VALUES ('next-user','next-owner','next-user','New Owner','t0','t0');",
        ).unwrap();
        for (token, handle) in [("old-token", "rehearsal-admin"), ("new-token", "next-user")] {
            let inserted = db
                .execute(
                    "INSERT INTO api_tokens(token_id,token_hash,user_id,label,created_at)
                 SELECT ?1,?2,user_id,'fixture','t0' FROM users WHERE handle=?3",
                    rusqlite::params![token, token_hash(token), handle],
                )
                .unwrap();
            assert_eq!(inserted, 1);
        }
    });
    fs::remove_file(&archive).unwrap();
    let store = Arc::new(SqliteWorkspaceStore::open(&source).unwrap());
    let schema =
        config_source::WorkspaceConfigSchemaBundle::compose([RepositoryAccessConfigSchemaProvider
            .contribution()
            .unwrap()])
        .unwrap();
    store
        .ensure_workspace_config_materialized_with_schema("workspace", "t0", schema)
        .unwrap();
    let ssh = RepositorySecretService::open(store, &source).unwrap();
    let generate = GenerateRepositorySshCredentialRequest {
        operation_id: "existing-credential".into(),
        credential_id: "key".into(),
        name: "Old SSH key".into(),
    };
    ssh.generate_credential("workspace", generate.clone(), "owner")
        .unwrap();
    let before = ssh
        .credential_public_key("workspace", "key")
        .unwrap()
        .unwrap();
    let trust = PutRepositorySshHostTrustRequest {
        operation_id: "existing-trust".into(),
        host_trust_id: "trusted".into(),
        hostname: "repository.example.test".into(),
        port: 2222,
        host_key: before.public_key.clone(),
        expected_fingerprint: None,
    };
    ssh.put_host_trust("workspace", trust, "owner").unwrap();
    let zip = || {
        Connection::open(&source)
            .unwrap()
            .execute("VACUUM main INTO ?1", [archive.to_str().unwrap()])
            .unwrap();
    };
    let db = Connection::open(&source).unwrap();
    // A retained operation may lack replayable preconditions; never repair them
    // from a new request, and never create the deleted credential from history.
    db.execute_batch(
        "INSERT INTO repository_secret_operations VALUES
          ('workspace','old-unknown','old-fingerprint','credential','deleted','old-unknown','t0');
         INSERT INTO repository_secret_legacy_receipts VALUES
          ('workspace','old-unknown','old-fingerprint','credential','deleted',7,'t0',NULL,NULL,NULL,NULL);
         INSERT INTO repository_secret_audit_events VALUES
          ('workspace','deletion-audit','credential_deleted','deleted','old-unknown','owner','t0');",
    ).unwrap();
    zip();
    assert!(
        Snapshot::read(&archive)
            .err()
            .unwrap()
            .to_string()
            .contains("original Host secret master key")
    );
    let missing = tempfile::tempdir().unwrap();
    assert!(
        Snapshot::read_with_subjects_and_placement(&archive, &[], Some(missing.path()))
            .err()
            .unwrap()
            .to_string()
            .contains("original Host secret master key")
    );
    assert!(!ServerConfig::server_data_root_for_data_dir(missing.path()).exists());
    fs::remove_file(&archive).unwrap();
    db.execute(
        "UPDATE repository_ssh_credentials SET current_operation_id='old-unknown'",
        [],
    )
    .unwrap();
    zip();
    assert!(
        Snapshot::read_with_subjects_and_placement(&archive, &[], Some(&root))
            .err()
            .unwrap()
            .to_string()
            .contains("matching current version or operation")
    );
    fs::remove_file(&archive).unwrap();
    db.execute(
        "UPDATE repository_ssh_credentials SET current_operation_id='existing-credential'",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO repositories
           (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
         VALUES ('workspace','repo','repo','git','ssh://git@repository.example.test/repo','t0','t0',
                 'ssh','ssh://git@repository.example.test/repo','fixture')",
        [],
    ).unwrap();
    db.execute(
        "INSERT INTO workdir_create_operations
           (workspace_id,operation_id,request_fingerprint,repository_id,resolved_runtime_id,
            config_projection_digest,working_directory_id,state,created_at,updated_at,source_kind)
         VALUES ('workspace','uncertain-ssh','intent','repo','external','config','dir','pending','t0','t0','ssh')",
        [],
    ).unwrap();
    zip();
    assert!(
        Snapshot::read_with_subjects_and_placement(&archive, &[], Some(&root))
            .err()
            .unwrap()
            .to_string()
            .contains("pending SQLite Repository SSH Workdir create")
    );
    fs::remove_file(&archive).unwrap();
    db.execute(
        "UPDATE workdir_create_operations SET source_uri='ssh://git@repository.example.test/repo',
            source_fingerprint='fixture', credential_id='key', credential_fingerprint=?1,
            host_trust_id='trusted', host_trust_fingerprint=?1, repository_access_mode='read_only'
         WHERE operation_id='uncertain-ssh'",
        [&before.public_key_fingerprint],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workdir_create_credential_candidates VALUES
            ('workspace','uncertain-ssh',0,'primary','key',?1)",
        [&before.public_key_fingerprint],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workdir_create_credential_retentions VALUES
            ('workspace','uncertain-ssh',0,'key',?1,'existing-credential')",
        [&before.public_key_fingerprint],
    )
    .unwrap();
    drop(db);
    // A is retained, but rotation makes B the current key. A must remain
    // verifiable independently of the valid B and the current pointer.
    let rotated_key = PrivateKey::from(Ed25519Keypair::from_seed(&[207; 32]));
    ssh.rotate_credential(
        "workspace",
        "key",
        RotateRepositorySshCredentialRequest {
            operation_id: "rotated-credential".into(),
            expected_public_key_fingerprint: before.public_key_fingerprint.clone(),
            private_key: rotated_key.to_openssh(LineEnding::LF).unwrap().to_string(),
            passphrase: None,
        },
        "owner",
    )
    .unwrap();
    let current = ssh
        .credential_public_key("workspace", "key")
        .unwrap()
        .unwrap();
    assert_ne!(
        current.public_key_fingerprint,
        before.public_key_fingerprint
    );
    drop(ssh);
    zip();
    for statement in [
        "DELETE FROM server_secret_objects WHERE operation_id='existing-credential' AND purpose='private_key'",
        "UPDATE server_secret_objects SET ciphertext=zeroblob(length(ciphertext)) WHERE operation_id='existing-credential' AND purpose='private_key'",
    ] {
        let invalid = tempfile::tempdir().unwrap();
        let broken = invalid.path().join("broken.db");
        fs::copy(&archive, &broken).unwrap();
        let db = Connection::open(&broken).unwrap();
        assert_eq!(db.execute(statement, []).unwrap(), 1);
        drop(db);
        let error = Snapshot::read_with_subjects_and_placement(&broken, &[], Some(&root))
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("current or retained key version could not be verified"),
            "{error}"
        );
    }
    let original_archive = fs::read(&archive).unwrap();

    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let ep = endpoint(&config);
    let snapshot = Snapshot::read_with_subjects_and_placement(&archive, &[], Some(&root)).unwrap();
    let (observer, conn) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(conn);
    let rolled_back = snapshot
        .import(endpoint(&config), async |tx| {
            let visible = observer
                .query_one("SELECT to_regnamespace('yoi_catalog') IS NOT NULL", &[])
                .await
                .unwrap()
                .get::<_, bool>(0);
            assert!(!visible);
            tx.execute(
                "UPDATE yoi_catalog.repository_secret_legacy_receipts SET legacy_result_counter=9",
                &[],
            )
            .await
            .unwrap();
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(
        rolled_back
            .to_string()
            .contains("repository_secret_legacy_receipts"),
        "{rolled_back}"
    );
    assert!(
        !observer
            .query_one("SELECT to_regnamespace('yoi_catalog') IS NOT NULL", &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    PostgresCatalog::import_synthetic_sqlite_workspace_with_subjects(
        &archive,
        endpoint(&config),
        &root,
        &[],
    )
    .await
    .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace_with_subjects(&archive, ep, &root, &[])
        .await
        .unwrap();
    assert_eq!(fs::read(&archive).unwrap(), original_archive);
    drop(observer);
    driver.await.unwrap().unwrap();

    fs::rename(&source, source.with_extension("parked")).unwrap();
    fs::rename(&archive, archive.with_extension("parked")).unwrap();
    pg.restart().await;
    let catalog = PostgresCatalog::open_for_serve(
        endpoint(&config),
        OpenCatalog::Existing,
        Some(root.clone()),
    )
    .await
    .unwrap();
    let app =
        postgres_flow_test_router(CatalogLaunch::postgres(catalog, root.join("signers"), None))
            .await;
    let key_path = "credentials/key/public-key";
    let (status, public_key) = request(&app, "GET", key_path, "old-token", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{public_key}");
    assert_eq!(public_key, serde_json::to_value(&current).unwrap());
    let (status, trust) =
        request(&app, "GET", "host-trusts/trusted", "old-token", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{trust}");
    assert_eq!(trust["port"], 2222);
    assert_eq!(trust["fingerprint"], before.public_key_fingerprint);

    let (mut observer, conn) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(conn);
    let key_held = observer
        .query_one(
            "SELECT credential_operation_id, credential_fingerprint
         FROM yoi_catalog.workdir_create_credential_retentions WHERE operation_id='uncertain-ssh'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(key_held.get::<_, &str>(0), "existing-credential");
    assert_eq!(key_held.get::<_, &str>(1), before.public_key_fingerprint);
    observer
        .batch_execute("SET search_path = yoi_catalog, pg_temp")
        .await
        .unwrap();
    use tokio_postgres::error::SqlState;
    // When a parent cascades into sealed objects, either fence can reject
    // first. The order of internal FK and secret-row triggers is not required.
    let parent_fences = &[SqlState::FOREIGN_KEY_VIOLATION, SqlState::CHECK_VIOLATION][..];
    for (sql, allowed) in [
        (
            "DELETE FROM repository_ssh_credential_keys WHERE operation_id='existing-credential'",
            parent_fences,
        ),
        (
            "DELETE FROM repository_ssh_credentials WHERE credential_id='key'",
            parent_fences,
        ),
        (
            "DELETE FROM workdir_create_operations WHERE operation_id='uncertain-ssh'",
            &[SqlState::FOREIGN_KEY_VIOLATION],
        ),
        (
            "UPDATE workdir_create_operations SET state='succeeded' WHERE operation_id='uncertain-ssh'",
            &[SqlState::CHECK_VIOLATION],
        ),
        (
            "DELETE FROM workdir_create_credential_retentions WHERE operation_id='uncertain-ssh'",
            &[SqlState::CHECK_VIOLATION],
        ),
        (
            "DELETE FROM server_secret_objects WHERE operation_id='existing-credential' AND purpose='private_key'",
            &[SqlState::CHECK_VIOLATION],
        ),
        (
            "UPDATE server_secret_objects SET ciphertext='different'::bytea WHERE operation_id='existing-credential'",
            &[SqlState::CHECK_VIOLATION],
        ),
        (
            "INSERT INTO server_secret_objects SELECT workspace_id,secret_id,operation_id,'passphrase',encryption_algorithm,nonce,ciphertext,created_at FROM server_secret_objects WHERE operation_id='existing-credential'",
            &[SqlState::CHECK_VIOLATION],
        ),
    ] {
        let error = observer.execute(sql, &[]).await.unwrap_err();
        assert!(
            error.code().is_some_and(|code| allowed.contains(code)),
            "{sql}: {error:?}"
        );
    }
    let tx = observer.transaction().await.unwrap();
    assert_eq!(
        tx.execute(
            "DELETE FROM server_secret_objects WHERE operation_id='rotated-credential'",
            &[]
        )
        .await
        .unwrap(),
        1
    );
    tx.rollback().await.unwrap();
    // The SSH cluster uses caller operation IDs, not a sequence. Check that
    // the shared import still resumes above the archive's outbox high-water mark.
    let next: i64 = observer
        .query_one(
            "SELECT nextval('yoi_catalog.typed_ticket_service_outbox_sequence_seq')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(next, 11);
    observer.execute("UPDATE yoi_catalog.workspaces SET owner_account_id='next-owner' WHERE workspace_id='workspace'", &[]).await.unwrap();
    let generation = "credentials/generate";
    let replay = serde_json::to_value(generate).unwrap();
    assert_eq!(
        request(&app, "GET", key_path, "old-token", Value::Null)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&app, "POST", generation, "old-token", replay.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (first, second) = tokio::join!(
        request(&app, "POST", generation, "new-token", replay.clone()),
        request(&app, "POST", generation, "new-token", replay.clone()),
    );
    assert_eq!(first.0, StatusCode::CREATED, "{}", first.1);
    assert_eq!(first, second);
    let mut changed = replay;
    changed["name"] = json!("Changed intent");
    assert_eq!(
        request(&app, "POST", generation, "new-token", changed)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let unknown =
        json!({"operation_id":"old-unknown","credential_id":"deleted","name":"Never recreate"});
    assert_eq!(
        request(&app, "POST", generation, "new-token", unknown)
            .await
            .0,
        StatusCode::CONFLICT
    );
    let fresh = json!({"operation_id":"fresh","credential_id":"new-key","name":"New key on PG"});
    assert_eq!(
        request(&app, "POST", generation, "new-token", fresh)
            .await
            .0,
        StatusCode::CREATED
    );
    let counts: (i64, i64, i64, i64) = {
        let row = observer
            .query_one(
                "SELECT (SELECT count(*) FROM yoi_catalog.repository_secret_operations),
                    (SELECT count(*) FROM yoi_catalog.repository_ssh_credentials),
                    (SELECT count(*) FROM yoi_catalog.server_secret_objects),
                    (SELECT count(*) FROM yoi_catalog.repository_secret_audit_events)",
                &[],
            )
            .await
            .unwrap();
        (row.get(0), row.get(1), row.get(2), row.get(3))
    };
    assert_eq!(counts, (5, 2, 3, 5));
    assert!(!source.exists());
    drop(app);
    drop(observer);
    driver.await.unwrap().unwrap();
    pg.stop();
}
