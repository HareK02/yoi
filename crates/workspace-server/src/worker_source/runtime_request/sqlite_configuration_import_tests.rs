use std::fs;

use config_source::{ConfigContentType, ConfigTreeChange, VirtualPath};
use content_history::{Object, ObjectId};
use feature_permissions::WorkspaceId;
use server_api::{
    ConfigurationPublicationOutcome as Outcome, ConfigurationPublicationStage as Stage,
};

use super::*;
use crate::{
    config_adoption::{self, ConfigurationAdoptionRequest, ConfigurationAdoptionResult},
    config_publication::PublicationIdentity,
    config_source::{ConfigCommitRequest, MAIN_CONFIG_ENTRYPOINT},
    configuration_failure::{
        ConfigurationFailureOperation as Operation, ConfigurationFailureReason as Reason,
    },
};

const WORKSPACE: &str = "workspace";

fn configuration_archive() -> (
    tempfile::TempDir,
    PathBuf,
    String,
    ConfigurationAdoptionRequest,
    ConfigurationAdoptionResult,
    ConfigurationAdoptionResult,
) {
    let (dir, archive) = archive("");
    let source = dir.path().join("source.db");
    let store = SqliteWorkspaceStore::open(&source).unwrap();
    let owner: String = store
        .with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT owner_account_id FROM workspaces WHERE workspace_id='workspace'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let schema = crate::server::builtin_workspace_config_schema_registry()
        .compose()
        .unwrap();
    store
        .ensure_workspace_config_materialized_with_schema(WORKSPACE, "t0", schema.clone())
        .unwrap();
    let registry = worker::feature::permissions::builtin_permission_registry(
        WorkspaceId::parse(WORKSPACE).unwrap(),
    )
    .unwrap();
    let host = registry.host();
    let current = store.configuration_current(WORKSPACE, &owner).unwrap();
    let request = ConfigurationAdoptionRequest {
        operation_id: "adopt-original".into(),
        expected_head: current.history_head,
        expected_catalog_digest: config_adoption::catalog_digest(host).unwrap(),
        source: ConfigCommitRequest {
            base_digest: current.state.snapshot.digest,
            entrypoints: vec![VirtualPath::parse(MAIN_CONFIG_ENTRYPOINT).unwrap()],
            changes: vec![ConfigTreeChange::Create {
                path: VirtualPath::parse("fixture.txt").unwrap(),
                content: "元の設定 material".into(),
                content_type: ConfigContentType::Text,
            }],
        },
    };
    let first = store
        .adopt_configuration(WORKSPACE, &owner, &request, schema.clone(), host)
        .unwrap();
    store
        .record_configuration_publication(
            &PublicationIdentity {
                request_fingerprint: config_adoption::request_fingerprint(
                    WORKSPACE, &owner, &request,
                )
                .unwrap(),
                receipt: first.clone(),
            },
            Stage::Dispatch,
            None,
            None,
            Outcome::Observed,
            None,
        )
        .unwrap();
    let mut follow = request.clone();
    follow.operation_id = "adopt-follow".into();
    follow.expected_head = Some(first.history_head.clone());
    follow
        .source
        .base_digest
        .clone_from(&first.state.snapshot.digest);
    follow.source.changes.clear();
    let latest = store
        .adopt_configuration(WORKSPACE, &owner, &follow, schema, host)
        .unwrap();
    assert_ne!(first.history_head, latest.history_head);
    drop(store);
    let db = Connection::open(source).unwrap();
    fs::remove_file(&archive).unwrap();
    // Deduplicated bytes may be privately prepared in a second Workspace
    // without being reachable there. Keep the exact boundary during import.
    let blob = Object::Blob("元の設定 material".as_bytes().to_vec());
    let ObjectId::Blob(hash) = blob.id() else {
        unreachable!()
    };
    db.execute(
        "INSERT INTO content_scopes(workspace,target) VALUES('also-rehearsal','configuration')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO content_scope_objects VALUES('also-rehearsal','configuration',1,?1)",
        [hash.as_bytes().as_slice()],
    )
    .unwrap();
    db.execute("VACUUM main INTO ?1", [archive.to_str().unwrap()])
        .unwrap();
    (dir, archive, owner, request, first, latest)
}

#[test]
fn configuration_archive_rejects_inconsistent_content_scope_and_receipts() {
    let (_dir, archive, _, _, _, _) = configuration_archive();
    Snapshot::read(&archive).unwrap();
    let db = Connection::open(&archive).unwrap();
    db.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    for (fault, expected) in [
        (
            "UPDATE content_objects SET bytes=X'00' WHERE kind=1",
            "invalid canonical configuration content",
        ),
        (
            "DELETE FROM content_reachable WHERE kind=3",
            "reachable objects differ",
        ),
        (
            "INSERT INTO content_reachable SELECT * FROM content_scope_objects WHERE workspace='also-rehearsal'",
            "reachable objects differ",
        ),
        (
            "DELETE FROM content_reachable WHERE kind=1; DELETE FROM content_scope_objects WHERE kind=1 AND workspace='workspace'",
            "requires an object outside its scope",
        ),
        (
            "UPDATE content_scopes SET erased=1 WHERE workspace='also-rehearsal'",
            "erased configuration scope still owns content",
        ),
        (
            "DROP TRIGGER workspace_configuration_receipts_no_delete; DELETE FROM workspace_configuration_receipts WHERE operation_id='adopt-follow'",
            "history lacks a matching operation receipt",
        ),
        (
            "DROP TRIGGER workspace_configuration_receipts_no_update; UPDATE workspace_configuration_receipts SET result_json=json_set(result_json,'$.workspace_id','also-rehearsal')",
            "receipt does not match its retained adoption",
        ),
    ] {
        db.execute_batch("BEGIN").unwrap();
        db.execute_batch(fault).unwrap();
        let error = super::super::configuration::validate(&db)
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{error}");
        db.execute_batch("ROLLBACK").unwrap();
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn configuration_archive_retains_history_and_admission_after_postgres_restart() {
    let (dir, archive, owner, request, first, latest) = configuration_archive();
    let archive_bytes = fs::read(&archive).unwrap();
    let mut pg = pg_fixture::PgFixture::start().await;
    let config = pg.config();
    let (observer, conn) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(conn);
    let visible_sql = "SELECT to_regnamespace('yoi_catalog') IS NOT NULL";
    let snapshot = Snapshot::read(&archive).unwrap();
    let rolled_back = snapshot
        .import(endpoint(&config), async |tx| {
            assert!(
                !observer
                    .query_one(visible_sql, &[])
                    .await
                    .unwrap()
                    .get::<_, bool>(0)
            );
            assert_eq!(
                tx.execute(
                    "DELETE FROM yoi_catalog.content_reachable WHERE kind=3",
                    &[]
                )
                .await
                .unwrap(),
                2
            );
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(
        rolled_back
            .to_string()
            .contains("comparison mismatch in content_reachable"),
        "{rolled_back}"
    );
    assert!(
        !observer
            .query_one(visible_sql, &[])
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
    drop(observer);
    driver.await.unwrap().unwrap();

    PostgresCatalog::import_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    PostgresCatalog::verify_synthetic_sqlite_workspace(&archive, endpoint(&config))
        .await
        .unwrap();
    assert_eq!(fs::read(&archive).unwrap(), archive_bytes);
    fs::rename(&archive, archive.with_extension("parked")).unwrap();
    fs::rename(
        dir.path().join("source.db"),
        dir.path().join("source.parked"),
    )
    .unwrap();
    pg.restart().await;
    let catalog = PostgresCatalog::open_for_serve(endpoint(&config), OpenCatalog::Existing, None)
        .await
        .unwrap();
    let (current, host) = catalog
        .configuration_current(WORKSPACE, &owner, Operation::Source)
        .await
        .unwrap();
    assert_eq!(
        current.history_head.as_deref(),
        Some(latest.history_head.as_str())
    );
    assert_eq!(current.state, latest.state);
    let saved = catalog
        .configuration_publication(WORKSPACE, &owner, &request.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.identity.receipt, first);
    assert_eq!(saved.observations.len(), 1);
    assert_eq!(saved.observations[0].stage, Stage::Dispatch);
    assert_eq!(saved.observations[0].outcome, Outcome::Observed);
    assert!(
        catalog
            .configuration_publication(WORKSPACE, "not-owner", &request.operation_id)
            .await
            .is_err()
    );

    // Replayed imported operations never become fresh publication attempts.
    let (left, right) = tokio::join!(
        catalog.adopt_configuration(WORKSPACE, &owner, &request),
        catalog.adopt_configuration(WORKSPACE, &owner, &request)
    );
    for result in [left, right] {
        let (identity, fresh) = result.unwrap();
        assert!(!fresh);
        assert_eq!(identity.receipt, first);
    }
    let mut next = request.clone();
    next.expected_head = current.history_head;
    next.expected_catalog_digest = config_adoption::catalog_digest(&host).unwrap();
    next.source.base_digest = current.state.snapshot.digest;
    next.source.changes.clear();
    assert!(
        matches!(catalog.adopt_configuration(WORKSPACE, &owner, &next).await,
        Err(Error::Configuration(failure)) if failure.details().reason == Reason::RequestIdentityConflict)
    );
    next.operation_id = "adopt-new".into();
    let (left, right) = tokio::join!(
        catalog.adopt_configuration(WORKSPACE, &owner, &next),
        catalog.adopt_configuration(WORKSPACE, &owner, &next)
    );
    let (left, left_fresh) = left.unwrap();
    let (right, right_fresh) = right.unwrap();
    assert_ne!(left_fresh, right_fresh);
    assert_eq!(left.receipt, right.receipt);
    assert_ne!(left.receipt.history_head, latest.history_head);
    assert_eq!(left.receipt.state, latest.state);

    let (observer, conn) = config.connect(NoTls).await.unwrap();
    let driver = tokio::spawn(conn);
    let row = observer
        .query_one(
            "SELECT
        nextval('yoi_catalog.typed_ticket_service_outbox_sequence_seq'),
        (SELECT count(*) FROM yoi_catalog.workspace_configuration_receipts),
        (SELECT count(*) FROM yoi_catalog.content_reachable WHERE workspace='also-rehearsal'),
        (SELECT count(*) FROM yoi_catalog.content_scope_objects WHERE workspace='also-rehearsal')",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, i64>(2),
            row.get::<_, i64>(3)
        ),
        (11, 3, 0, 1)
    );
    drop(observer);
    driver.await.unwrap().unwrap();
    pg.stop();
}
