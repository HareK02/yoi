//! Compare unwired PG key mutations with the existing SQLite store and observe
//! the PG transaction from independent sessions. No Host or removal fixture.

use super::{
    AUDIENCE, BACKEND_RESOURCE_FETCH_PERMISSION, ISSUER, LIMIT, NOW, OWNER, OWNER_USER, PATH,
    PgFixture, PgSession, PostgresProofStore, RuntimeIdentityMaterial, RuntimeProofStorage,
    RuntimeRequestSourceSigner, ServerConfig, WORKSPACE, WorkspaceRecord, pid, request_body_digest,
    seed_user, seed_workspace, setup, verify_and_consume_proof, wait_for_blocker,
};
use crate::{
    Error,
    store::{
        ControlPlaneStore, SqliteWorkspaceStore, WorkspaceRuntimeAuthenticationMode,
        WorkspaceRuntimeBinding, WorkspaceRuntimeBindingAuditRecord,
        WorkspaceRuntimeBindingMutation as Mutation,
    },
};
use tokio::time::timeout;
use tokio_postgres::{Client, Transaction};

const OTHER_ACTOR: &str = "another-synthetic-actor";
const OTHER_USER: &str = "another-synthetic-user";

pub(super) fn actor(account: &str, user: &str) -> server_api::RequestActor {
    server_api::RequestActor {
        account_id: account.into(),
        user_id: user.into(),
        handle: user.into(),
        display_name: "Synthetic".into(),
        auth_method: server_api::ActorAuthMethod::ApiToken,
    }
}

pub(super) fn binding(identity: &RuntimeIdentityMaterial, at: &str) -> WorkspaceRuntimeBinding {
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
    seed_workspace(&observer.client).await;
    seed_user(&observer.client, OTHER_ACTOR, OTHER_USER).await;
    observer
}

fn sqlite_contrast() -> SqliteWorkspaceStore {
    let sqlite = SqliteWorkspaceStore::in_memory().unwrap();
    sqlite.with_conn(|conn| {
        conn.execute_batch(
            "INSERT INTO accounts(account_id, kind, handle, display_name, created_at, updated_at)
             VALUES ('synthetic-owner', 'user', 'synthetic-owner', 'Synthetic', '1', '1'),
                    ('another-synthetic-actor', 'user', 'another-synthetic-actor', 'Synthetic', '1', '1');
             INSERT INTO users(user_id, account_id, handle, display_name, created_at, updated_at)
             VALUES ('synthetic-owner-user', 'synthetic-owner', 'synthetic-owner-user', 'Synthetic', '1', '1'),
                    ('another-synthetic-user', 'another-synthetic-actor', 'another-synthetic-user', 'Synthetic', '1', '1');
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

pub(super) async fn read_audit(client: &Client) -> Vec<WorkspaceRuntimeBindingAuditRecord> {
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
        let owner = actor(OWNER, OWNER_USER);
        let first = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        let second = RuntimeIdentityMaterial::generate(ISSUER).unwrap();

        let created = compare(Mutation::Created,
            store.put_workspace_runtime_binding_key(binding(&first, "1"), None, &owner).await.unwrap(),
            sqlite.put_workspace_runtime_binding_key(binding(&first, "1"), None, OWNER).unwrap());
        assert_eq!(compare(Mutation::Unchanged,
            store.put_workspace_runtime_binding_key(binding(&first, "2"), None, &owner).await.unwrap(),
            sqlite.put_workspace_runtime_binding_key(binding(&first, "2"), None, OWNER).unwrap()), created);
        assert!(matches!(store.put_workspace_runtime_binding_key(binding(&first, "2"), Some("stale"), &owner).await,
            Err(Error::RuntimeBindingIdConflict { expected: Some(e), actual: Some(a) }) if e == "stale" && a == created.0));
        assert!(matches!(store.put_workspace_runtime_binding_key(binding(&second, "2"), None, &owner).await,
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
            &store, config.backend_base_url.as_deref(), proof, WORKSPACE, BACKEND_RESOURCE_FETCH_PERMISSION, "POST", PATH, &digest, &|| NOW,
        ).await;
        let initial_proof = issue(&first);
        assert!(verify(&initial_proof).await.is_ok());
        let replaced = compare(Mutation::Replaced,
            store.put_workspace_runtime_binding_key(binding(&second, "3"), Some(&created.0), &owner).await.unwrap(),
            sqlite.put_workspace_runtime_binding_key(binding(&second, "3"), Some(&created.1), OWNER).unwrap());
        assert_ne!(created.0, replaced.0);
        assert!(matches!(verify(&issue(&first)).await, Err(e) if e.reason == "invalid_signature"));
        let consume_before_revoke = issue(&second);
        assert!(verify(&consume_before_revoke).await.is_ok());
        let revoked = compare(Mutation::Revoked,
            store.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &replaced.0, &owner, "4").await.unwrap(),
            sqlite.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &replaced.1, OWNER, "4").unwrap());
        assert_ne!(replaced.0, revoked.0);
        assert_eq!(compare(Mutation::Unchanged,
            store.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &revoked.0, &owner, "5").await.unwrap(),
            sqlite.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &revoked.1, OWNER, "5").unwrap()), revoked);
        assert!(store.trusted_binding(WORKSPACE, ISSUER).await.unwrap().is_none());
        let fresh = issue(&second);
        assert!(matches!(verify(&fresh).await, Err(e) if e.reason == "runtime_trust_missing_or_revoked"));
        let mut duplicate = binding(&second, "5");
        duplicate.runtime_id = "other-runtime".into();
        assert!(matches!(store.put_workspace_runtime_binding_key(duplicate.clone(), None, &owner).await,
            Err(Error::RuntimeBindingFingerprintConflict { .. })));
        assert!(matches!(sqlite.put_workspace_runtime_binding_key(duplicate, None, OWNER),
            Err(Error::RuntimeBindingFingerprintConflict { .. })));
        let reactivated = compare(Mutation::Reactivated,
            store.put_workspace_runtime_binding_key(binding(&second, "6"), Some(&revoked.0), &owner).await.unwrap(),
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
        let owner = actor(OWNER, OWNER_USER);
        let (_, base) = winner.put_workspace_runtime_binding_key(binding(&first, "1"), None, &owner).await.unwrap();
        let winner_pid = winner.backend_pid().await.unwrap();
        let contender_pid = contender.backend_pid().await.unwrap();
        let held = holder.client.transaction().await.unwrap();
        held.query_one(
            "SELECT 1 FROM workspace_runtime_bindings WHERE workspace_id = $1 AND runtime_id = $2 FOR UPDATE",
            &[&WORKSPACE, &ISSUER],
        ).await.unwrap();
        let mut changing = Box::pin(winner.put_workspace_runtime_binding_key(binding(&second, "3"), Some(&base.binding_id), &owner));
        tokio::select! {
            result = &mut changing => panic!("change bypassed the binding lock: {result:?}"),
            () = wait_for_blocker(&observer.client, winner_pid, holder_pid, false) => {},
        }
        let mut competing = Box::pin(contender.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &base.binding_id, &owner, "4"));
        tokio::select! {
            result = &mut competing => panic!("same-generation operation did not wait: {result:?}"),
            () = wait_for_blocker(&observer.client, contender_pid, winner_pid, false) => {},
        }
        let mut other = binding(&third, "3");
        other.runtime_id = "independent-runtime".into();
        assert_eq!(independent.put_workspace_runtime_binding_key(other, None, &owner).await.unwrap().0, Mutation::Created);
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

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn key_mutations_require_the_current_eligible_owner_even_for_noops() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = initialize(&fixture).await;
        let client = &observer.client;
        let store = PostgresProofStore::new(fixture.config(), 1, LIMIT).unwrap();
        let sqlite = sqlite_contrast();
        let owner = actor(OWNER, OWNER_USER);
        let other = actor(OTHER_ACTOR, OTHER_USER);
        let wrong_user = actor(OWNER, OTHER_USER);
        let identity = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        assert!(
            sqlite
                .workspace_account_has_access(WORKSPACE, OWNER)
                .unwrap()
        );
        assert!(
            !sqlite
                .workspace_account_has_access(WORKSPACE, OTHER_ACTOR)
                .unwrap()
        );
        let (_, base) = store
            .put_workspace_runtime_binding_key(binding(&identity, "1"), None, &owner)
            .await
            .unwrap();

        // Membership alone can pass SQLite's access gate but not the owner
        // gate in the handler. PG needs no membership read for an owner-only
        // operation. Both non-owner and mismatched user are real FK targets.
        sqlite
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO workspace_members VALUES (?1, ?2, 'fixture-membership')",
                    [WORKSPACE, OTHER_ACTOR],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            sqlite
                .workspace_account_has_access(WORKSPACE, OTHER_ACTOR)
                .unwrap()
        );
        assert_ne!(
            sqlite
                .get_workspace(WORKSPACE)
                .await
                .unwrap()
                .unwrap()
                .owner_account_id,
            OTHER_ACTOR
        );
        for rejected in [
            &other,
            &wrong_user,
            &actor("missing-account", "missing-user"),
        ] {
            assert!(matches!(
                store
                    .put_workspace_runtime_binding_key(binding(&identity, "2"), None, rejected)
                    .await,
                Err(Error::WorkspacePermissionDenied(_))
            ));
            assert!(matches!(
                store
                    .revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, "stale", rejected, "2")
                    .await,
                Err(Error::WorkspacePermissionDenied(_))
            ));
        }

        let ineligible = [
            "UPDATE workspaces SET state = 'deleting' WHERE workspace_id = 'synthetic-workspace'",
            "UPDATE accounts SET kind = 'organization' WHERE account_id = 'synthetic-owner'",
            "INSERT INTO user_activations (user_id, issuance_id, code_hash, expires_at)
             VALUES ('synthetic-owner-user', 'synthetic-issuance', 'synthetic-hash', '2099')",
        ];
        let reset = [
            "UPDATE workspaces SET state = 'active' WHERE workspace_id = 'synthetic-workspace'",
            "UPDATE accounts SET kind = 'user' WHERE account_id = 'synthetic-owner'",
            "DELETE FROM user_activations WHERE user_id = 'synthetic-owner-user'",
        ];
        for (change, undo) in ineligible.into_iter().zip(reset) {
            client.batch_execute(change).await.unwrap();
            sqlite
                .with_conn(|conn| Ok(conn.execute_batch(change)?))
                .unwrap();
            assert!(
                !sqlite
                    .workspace_account_has_access(WORKSPACE, OWNER)
                    .unwrap()
            );
            assert!(matches!(
                store
                    .put_workspace_runtime_binding_key(binding(&identity, "2"), None, &owner)
                    .await,
                Err(Error::WorkspacePermissionDenied(_))
            ));
            assert!(matches!(
                store
                    .revoke_workspace_runtime_binding_key(
                        WORKSPACE,
                        ISSUER,
                        &base.binding_id,
                        &owner,
                        "2"
                    )
                    .await,
                Err(Error::WorkspacePermissionDenied(_))
            ));
            assert_eq!(observe_binding(client).await, (base.binding_id.clone(), 1));
            client.batch_execute(undo).await.unwrap();
            sqlite
                .with_conn(|conn| Ok(conn.execute_batch(undo)?))
                .unwrap();
        }
    })
    .await
    .expect("owner eligibility watchdog expired");
    fixture.stop();
}

#[derive(Clone, Copy, Debug)]
enum AuthorityChange {
    Owner,
    Activation,
}

impl AuthorityChange {
    async fn stage(self, tx: &Transaction<'_>) {
        let changed = match self {
            Self::Owner => {
                tx.execute(
                    "UPDATE workspaces SET owner_account_id = $2 WHERE workspace_id = $1",
                    &[&WORKSPACE, &OTHER_ACTOR],
                )
                .await
            }
            // Synthetic insertion into the real schema exercises the write
            // fence without adding an active-to-pending product operation.
            Self::Activation => {
                tx.execute(
                    "INSERT INTO user_activations (user_id, issuance_id, code_hash, expires_at)
                 VALUES ($1, 'synthetic-issuance', 'synthetic-hash', '2099')",
                    &[&OWNER_USER],
                )
                .await
            }
        }
        .unwrap();
        assert_eq!(changed, 1);
    }

    async fn observed(self, client: &Client) -> bool {
        match self {
            Self::Owner => client
                .query_one(
                    "SELECT owner_account_id = $2 FROM workspaces WHERE workspace_id = $1",
                    &[&WORKSPACE, &OTHER_ACTOR],
                )
                .await
                .unwrap()
                .get(0),
            Self::Activation => client
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM user_activations WHERE user_id = $1)",
                    &[&OWNER_USER],
                )
                .await
                .unwrap()
                .get(0),
        }
    }

    async fn reset(self, client: &Client) {
        match self {
            Self::Owner => {
                client
                    .execute(
                        "UPDATE workspaces SET owner_account_id = $2 WHERE workspace_id = $1",
                        &[&WORKSPACE, &OWNER],
                    )
                    .await
            }
            Self::Activation => {
                client
                    .execute(
                        "DELETE FROM user_activations WHERE user_id = $1",
                        &[&OWNER_USER],
                    )
                    .await
            }
        }
        .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn preceding_authority_commit_defeats_stale_registration() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = initialize(&fixture).await;
        let client = &observer.client;
        let pg = fixture.config();
        let store = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let mut writer = PgSession::connect(&pg).await.unwrap();
        let writer_pid = pid(&writer.client).await;
        let owner = actor(OWNER, OWNER_USER);
        let identity = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        let (_, base) = store.put_workspace_runtime_binding_key(binding(&identity, "1"), None, &owner).await.unwrap();
        let baseline_audit = read_audit(client).await;
        for change in [AuthorityChange::Owner, AuthorityChange::Activation] {
            let store_pid = store.backend_pid().await.unwrap();
            let tx = writer.client.transaction().await.unwrap();
            change.stage(&tx).await;
            let mut proposal = binding(&identity, "2");
            proposal.display_name = "Unauthorized replacement".into();
            let mut mutation = Box::pin(store.put_workspace_runtime_binding_key(proposal, Some(&base.binding_id), &owner));
            tokio::select! {
                _ = &mut mutation => panic!("registration bypassed the competing {change:?} transaction"),
                () = wait_for_blocker(client, store_pid, writer_pid, false) => {},
            }
            assert!(!change.observed(client).await);
            tx.commit().await.unwrap();
            assert!(matches!(mutation.await, Err(Error::WorkspacePermissionDenied(_))));
            assert!(change.observed(client).await);
            assert_eq!(observe_binding(client).await, (base.binding_id.clone(), 1));
            assert_eq!(read_audit(client).await, baseline_audit);
            change.reset(client).await;
        }
    }).await.expect("preceding authority commit watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn registration_already_admitted_orders_later_authority_commits() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = initialize(&fixture).await;
        let client = &observer.client;
        let pg = fixture.config();
        let store = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let mut holder = PgSession::connect(&pg).await.unwrap();
        let mut writer = PgSession::connect(&pg).await.unwrap();
        let holder_pid = pid(&holder.client).await;
        let writer_pid = pid(&writer.client).await;
        let owner = actor(OWNER, OWNER_USER);
        let identity = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        let (_, mut current) = store.put_workspace_runtime_binding_key(binding(&identity, "1"), None, &owner).await.unwrap();
        for (index, change) in [AuthorityChange::Owner, AuthorityChange::Activation].into_iter().enumerate() {
            let store_pid = store.backend_pid().await.unwrap();
            let hold = holder.client.transaction().await.unwrap();
            hold.batch_execute("LOCK TABLE workspace_runtime_binding_audit IN SHARE MODE").await.unwrap();
            let mut proposal = binding(&identity, if index == 0 { "2" } else { "3" });
            proposal.display_name = format!("Replacement {index}");
            let mut mutation = Box::pin(store.put_workspace_runtime_binding_key(proposal, Some(&current.binding_id), &owner));
            tokio::select! {
                _ = &mut mutation => panic!("registration did not wait at audit"),
                () = wait_for_audit_insert(client, store_pid, holder_pid) => {},
            }
            let tx = writer.client.transaction().await.unwrap();
            let mut writer_stage = Box::pin(change.stage(&tx));
            tokio::select! {
                () = &mut writer_stage => panic!("{change:?} bypassed the registration's authority lock"),
                () = wait_for_blocker(client, writer_pid, store_pid, false) => {},
            }
            assert!(!change.observed(client).await);
            assert_eq!(observe_binding(client).await, (current.binding_id.clone(), 1 + index as i64));
            hold.rollback().await.unwrap();
            let (result, new) = mutation.await.unwrap();
            assert_eq!(result, Mutation::Replaced);
            writer_stage.await;
            assert!(!change.observed(client).await);
            assert_eq!(observe_binding(client).await, (new.binding_id.clone(), 2 + index as i64));
            tx.commit().await.unwrap();
            assert!(change.observed(client).await);
            assert!(matches!(store.revoke_workspace_runtime_binding_key(WORKSPACE, ISSUER, &new.binding_id, &owner, "4").await,
                Err(Error::WorkspacePermissionDenied(_))));
            assert_eq!(observe_binding(client).await, (new.binding_id.clone(), 2 + index as i64));
            change.reset(client).await;
            current = new;
        }
    }).await.expect("later authority commit watchdog expired");
    fixture.stop();
}

async fn wait_for_audit_insert(client: &Client, waiter: i32, blocker: i32) {
    wait_for_blocker(client, waiter, blocker, false).await;
    assert!(client.query_one(
        "SELECT query LIKE 'INSERT INTO workspace_runtime_binding_audit%' FROM pg_stat_activity WHERE pid = $1",
        &[&waiter],
    ).await.unwrap().get::<_, bool>(0), "blocked statement must be the actual audit INSERT");
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn cancelling_audit_insert_preserves_original_binding_and_history() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = initialize(&fixture).await;
        let client = &observer.client;
        let pg = fixture.config();
        let store = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let mut holder = PgSession::connect(&pg).await.unwrap();
        let holder_pid = pid(&holder.client).await;
        let owner = actor(OWNER, OWNER_USER);
        let identity = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        let new_key = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        let (_, base) = store.put_workspace_runtime_binding_key(binding(&identity, "1"), None, &owner).await.unwrap();
        let baseline_audit = read_audit(client).await;
        let store_pid = store.backend_pid().await.unwrap();
        let held = holder.client.transaction().await.unwrap();
        held.batch_execute("LOCK TABLE workspace_runtime_binding_audit IN SHARE MODE").await.unwrap();
        let mut mutation = Box::pin(store.put_workspace_runtime_binding_key(binding(&new_key, "2"), Some(&base.binding_id), &owner));
        tokio::select! {
            _ = &mut mutation => panic!("replacement did not wait at audit"),
            () = wait_for_audit_insert(client, store_pid, holder_pid) => {},
        }
        assert_eq!(observe_binding(client).await, (base.binding_id.clone(), 1));
        assert_eq!(read_audit(client).await, baseline_audit);
        drop(mutation);
        held.rollback().await.unwrap();
        timeout(LIMIT, async {
            while client.query_opt("SELECT 1 FROM pg_stat_activity WHERE pid = $1", &[&store_pid]).await.unwrap().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("cancelled binding backend did not retire");
        assert_eq!(observe_binding(client).await, (base.binding_id.clone(), 1));
        assert_eq!(read_audit(client).await, baseline_audit);
        let row = client.query_one(
            "SELECT public_key, updated_at FROM workspace_runtime_bindings WHERE workspace_id = $1 AND runtime_id = $2",
            &[&WORKSPACE, &ISSUER],
        ).await.unwrap();
        assert_eq!(row.get::<_, String>(0), base.public_key);
        assert_eq!(row.get::<_, String>(1), base.updated_at);
        assert_ne!(store.backend_pid().await.unwrap(), store_pid);
    }).await.expect("audit cancellation watchdog expired");
    fixture.stop();
}
