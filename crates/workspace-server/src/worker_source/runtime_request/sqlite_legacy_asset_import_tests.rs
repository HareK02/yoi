use super::*;
use tokio_postgres::error::SqlState;

const RECEIPTS: &str = "INSERT INTO repositories (workspace_id,repository_id,repository_key,kind,uri,created_at,updated_at,source_kind,source_uri,source_fingerprint)
    VALUES ('workspace','repo-id','repo','git','ssh://invalid/repo','t0','t1','ssh','ssh://invalid/repo','source-fp'),
           ('also-rehearsal','other-repo','repo','git','ssh://invalid/other','t0','t1','ssh','ssh://invalid/other','other-fp');
    INSERT INTO workdir_create_operations
    (workspace_id,operation_id,request_fingerprint,repository_id,resolved_runtime_id,
     config_projection_digest,working_directory_id,state,created_at,updated_at)
    VALUES ('workspace','archived','frozen-request','repo-id','former-runtime','config',
            'old-workdir','succeeded','t0','t1'),
           ('also-rehearsal','archived','other-request','other-repo','embedded-worker-runtime','config',
            'other-workdir','pending','t0','t1');";
const ARCHIVE: &str = r#"INSERT INTO workdir_create_legacy_ssh_archives VALUES
    ('workspace','archived','{ "state": "succeeded", "credential_id": "gone-key" }',
     '[ { "ordinal": 0, "credential_id": "gone-key" } ]');"#;

#[test]
fn legacy_asset_archives_reject_unsafe_workdir_receipts_before_target_access() {
    for inconsistent in [
        "UPDATE workdir_create_operations SET state='pending' WHERE workspace_id='workspace';",
        "UPDATE workdir_create_operations SET failure='conflict' WHERE workspace_id='workspace';",
        "UPDATE workdir_create_operations SET host_trust_id='active' WHERE workspace_id='workspace';",
        "INSERT INTO workdir_create_credential_candidates
          VALUES ('workspace','archived',0,'primary','key-id','fp');",
    ] {
        let (_dir, path) = archive(&format!("{RECEIPTS}{inconsistent}{ARCHIVE}"));
        let before = std::fs::read(&path).unwrap();
        let error = Snapshot::read(&path).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("completed nonauthorizing Workdir create receipt"),
            "{error}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn legacy_asset_archives_reconcile_after_postgres_restart_without_authority() {
    let (_dir, path) = archive(&format!(
        "{RECEIPTS}{ARCHIVE}{}",
        r#"INSERT INTO ticket_objective_origins VALUES ('workspace','retired-obj','ticket','O-5','open','a','b');
        INSERT INTO typed_ticket_resources VALUES ('workspace','ticket','Design/概要','行1'||char(0)||char(10)||'行2','text/plain','t0','t2');
        INSERT INTO ticket_objective_link_origins VALUES
            ('workspace','retired-obj','historic-child','part','t1','related_existing_parent','old-parent','superseded-key'),
            ('workspace','retired-obj','historic-child','member','t2','related_multiple',NULL,NULL);
        INSERT INTO artifacts VALUES ('workspace','same-id','legacy-note','file:///not-read',NULL,NULL,4294967298,'記録','t2',
            'account','historic-author','Author','user','old-signer','ticket','retired-obj','ticket','ticket:-1',
            'runtime','removed-worker','Worker','repo-id','legacy','saved-origin');
        INSERT INTO artifacts (workspace_id,artifact_id,kind,uri,created_at,created_by_kind,created_by_key,created_by_display)
            VALUES ('also-rehearsal','same-id','legacy-note','file:///also-not-read','t1','account','other','Other');"#,
    ));
    let original = std::fs::read(&path).unwrap();
    let mut fixture = pg_fixture::PgFixture::start().await;
    let config = fixture.config();
    PostgresCatalog::import_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    fixture.restart().await;
    let catalog = PostgresCatalog::open(endpoint(&config), OpenCatalog::Existing)
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&path, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);

    let (db, connection) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    db.batch_execute("SET search_path=yoi_catalog")
        .await
        .unwrap();
    let account: String = db
        .query_one(
            "SELECT owner_account_id FROM workspaces WHERE workspace_id='workspace'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let receipt = catalog
        .load_workdir_create("workspace", &account, "archived")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt.state, "succeeded");
    assert_eq!(receipt.request_fingerprint, "frozen-request");
    assert!(receipt.credential_candidates.is_empty());
    assert!(receipt.host_trust_id.is_none() && receipt.repository_access_mode.is_none());
    for (sql, code) in [
        (
            "UPDATE workdir_create_operations SET state='pending' WHERE workspace_id='workspace'",
            SqlState::CHECK_VIOLATION,
        ),
        (
            "UPDATE workdir_create_operations SET credential_id='gone-key' WHERE workspace_id='workspace'",
            SqlState::CHECK_VIOLATION,
        ),
        (
            "INSERT INTO workdir_create_credential_candidates VALUES ('workspace','archived',0,'primary','gone-key','fp')",
            SqlState::CHECK_VIOLATION,
        ),
        (
            "INSERT INTO workdir_create_legacy_ssh_archives VALUES ('also-rehearsal','archived','{}','[]')",
            SqlState::CHECK_VIOLATION,
        ),
        (
            "UPDATE workdir_create_legacy_ssh_archives SET candidates_json='[]'",
            SqlState::CHECK_VIOLATION,
        ),
        (
            "DELETE FROM ticket_objective_link_origins",
            SqlState::CHECK_VIOLATION,
        ),
        (
            "DELETE FROM repositories WHERE repository_id='repo-id'",
            SqlState::FOREIGN_KEY_VIOLATION,
        ),
    ] {
        let error = db.execute(sql, &[]).await.unwrap_err();
        assert_eq!(error.code(), Some(&code), "{sql}: {error}");
    }
    assert_eq!(db.execute("UPDATE workdir_create_operations SET updated_at='next' WHERE workspace_id='also-rehearsal'", &[]).await.unwrap(), 1);
    for name in [
        "typed_ticket_artifacts",
        "typed_ticket_parent_links",
        "typed_ticket_relations",
        "workdir_registry",
    ] {
        assert_eq!(
            db.query_one(&format!("SELECT count(*) FROM {name}"), &[])
                .await
                .unwrap()
                .get::<_, i64>(0),
            0,
            "{name}"
        );
    }
    drop(catalog);
    drop(db);
    driver.abort();
    fixture.stop();
}
