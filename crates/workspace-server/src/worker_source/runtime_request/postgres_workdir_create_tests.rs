//! Direct storage test: pre-resolution PG fixture, not a product startup test.

use super::*;
use crate::worker_source::runtime_request::{
    postgres::PgSession, postgres_tests::pg_fixture::PgFixture,
};

// Only the old columns touched by these helpers. This fixture is not a catalog
// migration and does not exercise initialization or convert a legacy archive.
const SCHEMA: &str = "
CREATE TABLE workdir_create_operations (
    workspace_id TEXT NOT NULL, operation_id TEXT NOT NULL,
    request_fingerprint TEXT NOT NULL, repository_id TEXT NOT NULL, selector TEXT,
    requested_runtime_id TEXT, resolved_runtime_id TEXT NOT NULL,
    config_projection_digest TEXT NOT NULL, source_kind TEXT, source_uri TEXT,
    source_fingerprint TEXT, credential_id TEXT, credential_fingerprint TEXT,
    host_trust_id TEXT, host_trust_fingerprint TEXT, repository_access_mode TEXT,
    working_directory_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'succeeded', 'failed')),
    failure TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_id), UNIQUE (workspace_id, working_directory_id)
);
CREATE TABLE workdir_create_credential_candidates (
    workspace_id TEXT NOT NULL, operation_id TEXT NOT NULL,
    ordinal BIGINT NOT NULL CHECK (ordinal >= 0 AND ordinal < 2),
    role TEXT NOT NULL CHECK (role IN ('primary', 'workspace_default_fallback')),
    credential_id TEXT NOT NULL CHECK (length(credential_id) BETWEEN 1 AND 128),
    credential_fingerprint TEXT NOT NULL CHECK (length(credential_fingerprint) > 0),
    PRIMARY KEY (workspace_id, operation_id, ordinal),
    UNIQUE (workspace_id, operation_id, ordinal, credential_id, credential_fingerprint),
    UNIQUE (workspace_id, operation_id, role),
    UNIQUE (workspace_id, operation_id, credential_id),
    FOREIGN KEY (workspace_id, operation_id)
        REFERENCES workdir_create_operations(workspace_id, operation_id) ON DELETE CASCADE
);";

fn intent(workdir_id: &str) -> WorkdirCreateOperationRecord {
    WorkdirCreateOperationRecord {
        workspace_id: "synthetic".into(),
        operation_id: "create-op".into(),
        request_fingerprint: "frozen-input".into(),
        repository_id: "repo".into(),
        selector: Some("develop".into()),
        requested_runtime_id: None,
        resolved_runtime_id: "runtime".into(),
        config_projection_digest: "frozen-config".into(),
        source_kind: None,
        source_uri: None,
        source_fingerprint: None,
        credential_id: None,
        credential_fingerprint: None,
        host_trust_id: None,
        host_trust_fingerprint: None,
        repository_access_mode: None,
        working_directory_id: workdir_id.into(),
        state: "pending".into(),
        failure: None,
        created_at: "1".into(),
        updated_at: "1".into(),
        credential_candidates: vec![],
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL 17 in PATH; provisions a private socket cluster"]
async fn workdir_create_reservation_race_returns_one_saved_identity() {
    let mut fixture = PgFixture::start().await;
    let pg = fixture.config();
    let mut first = PgSession::connect(&pg).await.unwrap();
    let mut second = PgSession::connect(&pg).await.unwrap();
    first.client.batch_execute(SCHEMA).await.unwrap();
    let first_intent = intent("first");
    let second_intent = intent("second");
    let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            save(&mut first.client, &first_intent),
            save(&mut second.client, &second_intent),
        )
    })
    .await
    .expect("both reservations must settle");
    assert_ne!(a.1, b.1);
    assert_eq!(a.0.working_directory_id, b.0.working_directory_id);
    let saved = &if a.1 { first_intent } else { second_intent };
    assert_eq!(a.0.working_directory_id, saved.working_directory_id);

    // A third connection sees the committed reservation, not execution evidence.
    let mut observer = PgSession::connect(&pg).await.unwrap();
    let tx = observer.client.transaction().await.unwrap();
    let loaded = load_create(&tx, "synthetic", "create-op")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.working_directory_id, saved.working_directory_id);
    assert_eq!(loaded.state, "pending");
    assert_eq!(loaded.source_fingerprint, None);
    assert_eq!(loaded.requested_runtime_id, None);
    let mut conflict = intent("another");
    conflict.request_fingerprint = "changed".into();
    assert!(matches!(
        reserve_create(&tx, &conflict).await,
        Err(Error::InvalidInput(_))
    ));
    tx.rollback().await.unwrap();

    let mut interrupted = intent("rolled-back");
    interrupted.operation_id = "interrupted-op".into();
    let tx = first.client.transaction().await.unwrap();
    assert!(reserve_create(&tx, &interrupted).await.unwrap().1);
    tx.rollback().await.unwrap();
    let tx = observer.client.transaction().await.unwrap();
    assert!(
        load_create(&tx, "synthetic", "interrupted-op")
            .await
            .unwrap()
            .is_none()
    );
    tx.commit().await.unwrap();
    fixture.stop();
}

async fn save(
    client: &mut tokio_postgres::Client,
    record: &WorkdirCreateOperationRecord,
) -> (WorkdirCreateOperationRecord, bool) {
    let tx = client.transaction().await.unwrap();
    let saved = reserve_create(&tx, record).await.unwrap();
    tx.commit().await.unwrap();
    saved
}
