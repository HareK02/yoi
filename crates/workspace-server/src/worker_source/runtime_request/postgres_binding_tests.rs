//! Compare unwired PG key mutations with the existing SQLite store and observe
//! the PG transaction from independent sessions. No Host or removal fixture.

use super::{
    AUDIENCE, BACKEND_RESOURCE_FETCH_PERMISSION, ISSUER, LIMIT, NOW, PATH, PgFixture, PgSession,
    PostgresProofStore, RuntimeIdentityMaterial, RuntimeProofStorage, RuntimeRequestSourceSigner,
    ServerConfig, WORKSPACE, WorkspaceRecord, pid, request_body_digest, setup,
    verify_and_consume_proof, wait_for_blocker,
};
use crate::{
    Error,
    store::{
        SqliteWorkspaceStore, WorkspaceRuntimeAuthenticationMode, WorkspaceRuntimeBinding,
        WorkspaceRuntimeBindingAuditRecord, WorkspaceRuntimeBindingMutation as Mutation,
    },
};
use tokio::time::timeout;
use tokio_postgres::Client;

const OWNER: &str = "synthetic-owner";
const OTHER_ACTOR: &str = "another-synthetic-actor";

fn binding(identity: &RuntimeIdentityMaterial, at: &str) -> WorkspaceRuntimeBinding {
    WorkspaceRuntimeBinding {
        workspace_id: WORKSPACE.into(),
        runtime_id: ISSUER.into(),
        display_name: "Synthetic Runtime".into(),
        base_url: "https://runtime.test".into(),
        public_key: identity.public_key.clone(),
        public_key_fingerprint: String::new(),
        binding_id: String::new(),
        authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
        created_at: at.into(),
        updated_at: at.into(),
        revoked_at: None,
    }
}

async fn initialize(fixture: &PgFixture) -> PgSession {
    let observer = setup(fixture).await;
    observer
        .client
        .execute("INSERT INTO workspaces VALUES ($1)", &[&WORKSPACE])
        .await
        .unwrap();
    observer
        .client
        .execute(
            "INSERT INTO accounts VALUES ($1), ($2)",
            &[&OWNER, &OTHER_ACTOR],
        )
        .await
        .unwrap();
    observer
}

fn sqlite_contrast() -> SqliteWorkspaceStore {
    let sqlite = SqliteWorkspaceStore::in_memory().unwrap();
    sqlite.with_conn(|conn| {
        conn.execute_batch(
            "INSERT INTO accounts(account_id, kind, handle, display_name, created_at, updated_at)
             VALUES ('synthetic-owner', 'user', 'synthetic-owner', 'Synthetic', '1', '1');
             INSERT INTO workspaces(workspace_id, owner_account_id, display_name, state, created_at, updated_at)
             VALUES ('synthetic-workspace', 'synthetic-owner', 'Synthetic', 'active', '1', '1');",
        )?;
        Ok(())
    }).unwrap();
    sqlite
}

fn compare(
    mutation: Mutation,
    (pg_action, pg): (Mutation, WorkspaceRuntimeBinding),
    (sqlite_action, mut sqlite): (Mutation, WorkspaceRuntimeBinding),
) -> (String, String) {
    assert_eq!((pg_action, sqlite_action), (mutation, mutation));
    assert!(!pg.binding_id.is_empty() && !sqlite.binding_id.is_empty());
    let sqlite_id = std::mem::replace(&mut sqlite.binding_id, pg.binding_id.clone());
    assert_eq!(pg, sqlite);
    (pg.binding_id, sqlite_id)
}

async fn read_audit(client: &Client) -> Vec<WorkspaceRuntimeBindingAuditRecord> {
    client
        .query(
            "SELECT actor_account_id, action, old_fingerprint, new_fingerprint, binding_id, at
         FROM workspace_runtime_binding_audit WHERE workspace_id = $1 AND runtime_id = $2
         ORDER BY at DESC, binding_id DESC",
            &[&WORKSPACE, &ISSUER],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|row| WorkspaceRuntimeBindingAuditRecord {
            workspace_id: WORKSPACE.into(),
            runtime_id: ISSUER.into(),
            actor_account_id: row.get(0),
            action: row.get(1),
            old_fingerprint: row.get(2),
            new_fingerprint: row.get(3),
            binding_id: row.get(4),
            at: row.get(5),
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn key_mutations_match_sqlite_and_preserve_consumed_proofs() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = initialize(&fixture).await;
        let store = PostgresProofStore::new(fixture.config(), 1, LIMIT).unwrap();
        let sqlite = sqlite_contrast();
        let first = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        let second = RuntimeIdentityMaterial::generate(ISSUER).unwrap();

        let created = compare(Mutation::Created,
            store.put_workspace_runtime_binding_key(binding(&first, "1"), None, OWNER).await.unwrap(),
            sqlite.put_workspace_runtime_binding_key(binding(&first, "1"), None, OWNER).unwrap());
        assert_eq!(compare(Mutation::Unchanged,
            store.put_workspace_runtime_binding_key(binding(&first, "2"), None, OWNER).await.unwrap(),
            sqlite.put_workspace_runtime_binding_key(binding(&first, "2"), None, OWNER).unwrap()), created);
        assert!(matches!(store.put_workspace_runtime_binding_key(binding(&first, "2"), Some("stale"), OWNER).await,
            Err(Error::RuntimeBindingIdConflict { expected: Some(e), actual: Some(a) }) if e == "stale" && a == created.0));
        assert!(matches!(store.put_workspace_runtime_binding_key(binding(&second, "2"), None, OWNER).await,
            Err(Error::RuntimeBindingIdConflict { expected: None, actual: Some(a) }) if a == created.0));

        let mut config = ServerConfig::local_dev(".", WorkspaceRecord {
            workspace_id: WORKSPACE.into(), owner_account_id: OWNER.into(), display_name: "Synthetic".into(),
            state: "active".into(), created_at: "1".into(), updated_at: "1".into(),
        });
        config.backend_base_url = Some(AUDIENCE.into());
        let issue = |identity: &RuntimeIdentityMaterial| RuntimeRequestSourceSigner::from_identity(identity).issue(
            AUDIENCE, WORKSPACE, None, BACKEND_RESOURCE_FETCH_PERMISSION, "POST", PATH, b"{}", NOW, 30,
        ).unwrap();
        let digest = request_body_digest(b"{}");
        let verify = async |proof: &str| verify_and_consume_proof(
            &store, &config, proof, WORKSPACE, BACKEND_RESOURCE_FETCH_PERMISSION, "POST", PATH, &digest, &|| NOW,
        ).await;
        let initial_proof = issue(&first);
        assert!(verify(&initial_proof).await.is_ok());
        let replaced = compare(Mutation::Replaced,
            store.put_workspace_runtime_binding_key(binding(&second, "3"), Some(&created.0), OWNER).await.unwrap(),
            sqlite.put_workspace_runtime_binding_key(binding(&second, "3"), Some(&created.1), OWNER).unwrap());
        assert_ne!(created.0, replaced.0);
        assert!(matches!(verify(&issue(&first)).await, Err(e) if e.reason == "invalid_signature"));
        let consume_before_revoke = issue(&second);
        assert!(verify(&consume_before_revoke).await.is_ok());
        let revoked = compare(Mutation::Revoked,
            store.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &replaced.0, OWNER, "4").await.unwrap(),
            sqlite.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &replaced.1, OWNER, "4").unwrap());
        assert_ne!(replaced.0, revoked.0);
        assert_eq!(compare(Mutation::Unchanged,
            store.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &revoked.0, OWNER, "5").await.unwrap(),
            sqlite.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &revoked.1, OWNER, "5").unwrap()), revoked);
        assert!(store.trusted_binding(WORKSPACE, ISSUER).await.unwrap().is_none());
        let fresh = issue(&second);
        assert!(matches!(verify(&fresh).await, Err(e) if e.reason == "runtime_trust_missing_or_revoked"));
        let mut duplicate = binding(&second, "5");
        duplicate.runtime_id = "other-runtime".into();
        assert!(matches!(store.put_workspace_runtime_binding_key(duplicate.clone(), None, OWNER).await,
            Err(Error::RuntimeBindingFingerprintConflict { .. })));
        assert!(matches!(sqlite.put_workspace_runtime_binding_key(duplicate, None, OWNER),
            Err(Error::RuntimeBindingFingerprintConflict { .. })));
        let reactivated = compare(Mutation::Reactivated,
            store.put_workspace_runtime_binding_key(binding(&second, "6"), Some(&revoked.0), OWNER).await.unwrap(),
            sqlite.put_workspace_runtime_binding_key(binding(&second, "6"), Some(&revoked.1), OWNER).unwrap());
        assert_ne!(revoked.0, reactivated.0);
        assert!(matches!(verify(&consume_before_revoke).await, Err(e) if e.reason == "replay"));
        assert!(verify(&fresh).await.is_ok());

        let pg_audit = read_audit(&observer.client).await;
        let mut sqlite_audit = sqlite.list_workspace_runtime_binding_audit(WORKSPACE, ISSUER, 50).unwrap();
        assert_eq!(pg_audit.len(), 4);
        assert_eq!(sqlite_audit.len(), 4);
        for ((pg_row, sqlite_row), (pg_id, sqlite_id)) in pg_audit.iter().zip(&mut sqlite_audit)
            .zip([reactivated, revoked, replaced, created]) {
            assert_eq!(pg_row.binding_id, pg_id);
            assert_eq!(sqlite_row.binding_id, sqlite_id);
            sqlite_row.binding_id = pg_id;
        }
        assert_eq!(pg_audit, sqlite_audit);
        let rows: i64 = observer.client.query_one(
            "SELECT count(*) FROM worker_mutation_source_proof_jtis WHERE workspace_id = $1 AND runtime_id = $2 AND expires_at = $3",
            &[&WORKSPACE, &ISSUER, &(NOW + 30)],
        ).await.unwrap().get(0);
        assert_eq!(rows, 3);
        assert_eq!(store.prune_expired((NOW + 30) as u64, 10).await.unwrap(), 0);
        assert_eq!(store.prune_expired((NOW + 31) as u64, 10).await.unwrap(), 3);
    }).await.expect("binding lifecycle watchdog expired");
    fixture.stop();
}

async fn observe_binding(client: &Client) -> (String, i64) {
    let row = client
        .query_one(
            "SELECT binding_id, (SELECT count(*) FROM workspace_runtime_binding_audit a
            WHERE (a.workspace_id,a.runtime_id) = (b.workspace_id,b.runtime_id))
         FROM workspace_runtime_bindings b WHERE workspace_id = $1 AND runtime_id = $2",
            &[&WORKSPACE, &ISSUER],
        )
        .await
        .unwrap();
    (row.get(0), row.get(1))
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn concurrent_key_updates_publish_one_generation_with_its_audit() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = initialize(&fixture).await;
        let pg = fixture.config();
        let winner = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let contender = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let independent = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let mut holder = PgSession::connect(&pg).await.unwrap();
        let holder_pid = pid(&holder.client).await;
        let first = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        let second = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        let third = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        let (_, base) = winner.put_workspace_runtime_binding_key(binding(&first, "1"), None, OWNER).await.unwrap();
        // The audit's real FK rejects a missing actor after the UPDATE. The
        // independent observation must still see the old binding and audit.
        assert!(matches!(winner.put_workspace_runtime_binding_key(binding(&second, "2"), Some(&base.binding_id), "missing-actor").await,
            Err(Error::DbExecutorUnavailable)));
        assert_eq!(observe_binding(&observer.client).await, (base.binding_id.clone(), 1));
        let winner_pid = winner.backend_pid().await.unwrap();
        let contender_pid = contender.backend_pid().await.unwrap();
        let held = holder.client.transaction().await.unwrap();
        held.query_one("SELECT account_id FROM accounts WHERE account_id = $1 FOR UPDATE", &[&OWNER]).await.unwrap();
        let mut changing = Box::pin(winner.put_workspace_runtime_binding_key(binding(&second, "3"), Some(&base.binding_id), OWNER));
        tokio::select! {
            result = &mut changing => panic!("change bypassed the audit FK wait: {result:?}"),
            () = wait_for_blocker(&observer.client, winner_pid, holder_pid, false) => {},
        }
        let mut competing = Box::pin(contender.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &base.binding_id, OWNER, "4"));
        tokio::select! {
            result = &mut competing => panic!("same-generation operation did not wait: {result:?}"),
            () = wait_for_blocker(&observer.client, contender_pid, winner_pid, false) => {},
        }
        let mut other = binding(&third, "3");
        other.runtime_id = "independent-runtime".into();
        assert_eq!(independent.put_workspace_runtime_binding_key(other, None, OTHER_ACTOR).await.unwrap().0, Mutation::Created);
        assert_eq!(observe_binding(&observer.client).await, (base.binding_id.clone(), 1));
        held.rollback().await.unwrap();
        let (action, current) = changing.await.unwrap();
        assert_eq!(action, Mutation::Replaced);
        assert_ne!(base.binding_id, current.binding_id);
        assert!(matches!(competing.await, Err(Error::RuntimeBindingIdConflict { expected: Some(e), actual: Some(a) })
            if e == base.binding_id && a == current.binding_id));
        assert_eq!(observe_binding(&observer.client).await, (current.binding_id.clone(), 2));
        let audit = read_audit(&observer.client).await;
        assert_eq!((&audit[0].binding_id, audit[0].action.as_str()), (&current.binding_id, "replaced"));
    }).await.expect("binding contention watchdog expired");
    fixture.stop();
}
