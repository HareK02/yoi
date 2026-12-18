//! Real PostgreSQL tests at the verified-credential store boundary. The gates
//! stall product statements on separate connections, not test-only code paths.

use super::*;
use crate::{
    auth::{RequestActor, token_hash},
    store::{ActivationCodeIssue, PasskeyCredentialRecord, WorkspaceRuntimeBindingMutation},
};
use binding::{actor, binding};

const ADMIN_ACCOUNT: &str = "synthetic-admin-account";
const ADMIN_USER: &str = "synthetic-admin-user";
const HANDLE: &str = "synthetic-person";

async fn seed_admin(client: &Client) -> RequestActor {
    seed_user(client, ADMIN_ACCOUNT, ADMIN_USER).await;
    client
        .execute(
            "INSERT INTO hosting_administrators(user_id,created_at) VALUES($1,'1')",
            &[&ADMIN_USER],
        )
        .await
        .unwrap();
    actor(ADMIN_ACCOUNT, ADMIN_USER)
}

fn credential(issued: &ActivationCodeIssue, id: &str) -> PasskeyCredentialRecord {
    PasskeyCredentialRecord {
        credential_id: id.into(),
        user_id: issued.user.user_id.clone(),
        public_key_cose: "synthetic-verified-key".into(),
        transports_json: None,
        sign_count: 0,
        created_at: "2026-01-01T00:00:00Z".into(),
        last_used_at: None,
    }
}

async fn observe_activation(client: &Client, user: &str) -> (i64, i64, i64) {
    let row = client.query_one(
        "SELECT (SELECT count(*) FROM user_activations WHERE user_id=$1),
                (SELECT count(*) FROM passkey_credentials WHERE user_id=$1),
                (SELECT count(*) FROM passkey_metadata JOIN passkey_credentials USING(credential_id)
                  WHERE user_id=$1 AND key_reference ~ '^[0-9a-f]{32}$' AND normal_login_verified_at IS NULL)",
        &[&user],
    ).await.unwrap();
    (row.get(0), row.get(1), row.get(2))
}

fn auth_code<T>(result: crate::Result<T>, expected: &str) {
    match result {
        Err(Error::RuntimeOperationFailed { code, .. }) => assert_eq!(code, expected),
        Err(error) => panic!("unexpected failure: {error}"),
        Ok(_) => panic!("expected denial: {expected}"),
    }
}

fn permission_denied<T>(result: crate::Result<T>) {
    assert!(
        matches!(result, Err(Error::WorkspacePermissionDenied(message)) if message.starts_with("hosting_admin_required:"))
    );
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn activation_authority_lockout_and_atomic_state() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = setup(&fixture).await;
        let client = &observer.client;
        let admin = seed_admin(client).await;
        let pg = fixture.config();
        // Each contender must reach the database, not the pool's admission limit.
        let store = PostgresProofStore::new(pg.clone(), 6, LIMIT).unwrap();
        let wrong_actor = actor(ADMIN_ACCOUNT, "wrong-user");
        permission_denied(store.create_provisional_user(&wrong_actor, HANDLE).await);
        auth_code(store.create_provisional_user(&admin, "invalid handle!").await, "invalid_handle");
        client.batch_execute("CREATE FUNCTION suppress_activation_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END; $$;
            CREATE TRIGGER suppress_activation_insert BEFORE INSERT ON user_activations FOR EACH ROW EXECUTE FUNCTION suppress_activation_insert();").await.unwrap();
        auth_code(store.create_provisional_user(&admin, "rolled-back-person").await, "activation_code_invalid");
        assert!(!client.query_one("SELECT EXISTS(SELECT 1 FROM accounts WHERE handle='rolled-back-person')
            OR EXISTS(SELECT 1 FROM users WHERE handle='rolled-back-person')", &[]).await.unwrap().get::<_,bool>(0));
        client.batch_execute("DROP TRIGGER suppress_activation_insert ON user_activations").await.unwrap();
        let (left, right) = tokio::join!(
            store.create_provisional_user(&admin, " Synthetic-Person "),
            store.create_provisional_user(&admin, HANDLE),
        );
        let issued = match (left, right) {
            (Ok(issued), other) | (other, Ok(issued)) => { auth_code(other, "auth_handle_exists"); issued }
            _ => panic!("one new issuance must succeed"),
        };
        let user = &issued.user.user_id;
        assert_eq!(issued.user.handle, HANDLE);
        assert_eq!(observe_activation(client, user).await, (1,0,0));
        assert!(client.query_one(
            "SELECT code_hash=$2 AND expires_at=$3 AND failed_attempts=0 FROM user_activations WHERE user_id=$1",
            &[user,&token_hash(&issued.code),&issued.expires_at],
        ).await.unwrap().get::<_,bool>(0));
        permission_denied(store.reissue_activation_code(&wrong_actor, HANDLE).await);
        permission_denied(store.reissue_activation_code(&wrong_actor, "absent").await);
        permission_denied(store.create_provisional_user(&actor(&issued.user.account_id, user), "third").await);
        let other = store.create_provisional_user(&admin, "other-person").await.unwrap();
        let target = store.verify_activation_code(HANDLE, &issued.code).await.unwrap();
        assert!(store.verify_activation_code(HANDLE, &issued.code).await.unwrap() == target);
        let (a,b,c,d,e,f) = tokio::join!(
            store.verify_activation_code(HANDLE, "wrong"), store.verify_activation_code(HANDLE, "wrong"),
            store.verify_activation_code(HANDLE, "wrong"), store.verify_activation_code(HANDLE, "wrong"),
            store.verify_activation_code(HANDLE, "wrong"), store.verify_activation_code(HANDLE, "wrong"),
        );
        for result in [a,b,c,d,e,f] { auth_code(result, "activation_code_invalid"); }
        let row = client.query_one("SELECT failed_attempts FROM user_activations WHERE user_id=$1", &[user]).await.unwrap();
        assert_eq!(row.get::<_,i32>(0),5);
        let key = credential(&issued, "synthetic-shared-credential");
        auth_code(store.verify_activation_code(HANDLE, &issued.code).await, "activation_code_invalid");
        auth_code(store.complete_account_activation(&target, &key).await, "activation_code_invalid");
        let renewed = store.reissue_activation_code(&admin, HANDLE).await.unwrap();
        let renewed_target = store.verify_activation_code(HANDLE, &renewed.code).await.unwrap();
        auth_code(store.complete_account_activation(&target, &key).await, "activation_code_invalid");
        auth_code(store.complete_account_activation(&renewed_target, &credential(&other, "other-id")).await, "passkey_target_mismatch");
        client.execute("UPDATE user_activations SET expires_at='2000-01-01T00:00:00Z' WHERE user_id=$1", &[user]).await.unwrap();
        auth_code(store.complete_account_activation(&renewed_target, &key).await, "activation_code_invalid");
        auth_code(store.verify_activation_code(HANDLE, "wrong").await, "activation_code_invalid");
        assert_eq!(client.query_one("SELECT failed_attempts FROM user_activations WHERE user_id=$1", &[user]).await.unwrap().get::<_,i32>(0),0);
        let fresh = store.reissue_activation_code(&admin, HANDLE).await.unwrap();
        let fresh_target = store.verify_activation_code(HANDLE, &fresh.code).await.unwrap();
        client.batch_execute("CREATE FUNCTION suppress_pending_delete() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END; $$;
            CREATE TRIGGER suppress_pending_delete BEFORE DELETE ON user_activations FOR EACH ROW EXECUTE FUNCTION suppress_pending_delete();").await.unwrap();
        auth_code(store.complete_account_activation(&fresh_target, &key).await, "activation_code_invalid");
        assert_eq!(observe_activation(client, user).await, (1,0,0));
        client.batch_execute("DROP TRIGGER suppress_pending_delete ON user_activations").await.unwrap();
        store.complete_account_activation(&fresh_target, &key).await.unwrap();
        assert_eq!(observe_activation(client, user).await, (0,1,1));
        let other_target = store.verify_activation_code("other-person", &other.code).await.unwrap();
        assert!(matches!(store.complete_account_activation(&other_target, &credential(&other, &key.credential_id)).await,
            Err(Error::Store(_))));
        assert_eq!(observe_activation(client, &other.user.user_id).await, (1,0,0));
        assert_eq!(observe_activation(client, user).await, (0,1,1));
        client.execute("DELETE FROM hosting_administrators WHERE user_id=$1", &[&ADMIN_USER]).await.unwrap();
        permission_denied(store.reissue_activation_code(&admin, "other-person").await);
        assert!(store.verify_activation_code("other-person", &other.code).await.unwrap() == other_target);
    }).await.expect("activation authority watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn activation_completion_then_reissue_cannot_restore_pending() {
    race(false).await;
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn activation_reissue_then_completion_rejects_old_issuance() {
    race(true).await;
}

async fn race(reissue_first: bool) {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = setup(&fixture).await;
        let client = &observer.client;
        let admin = seed_admin(client).await;
        let pg = fixture.config();
        let complete_store = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let reissue_store = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let issued = complete_store.create_provisional_user(&admin, HANDLE).await.unwrap();
        let target = complete_store.verify_activation_code(HANDLE, &issued.code).await.unwrap();
        let key = credential(&issued, "synthetic-race-key");
        let user = &issued.user.user_id;
        let mut blocker = PgSession::connect(&pg).await.unwrap();
        let gate_pid = pid(&blocker.client).await;
        let complete_pid = complete_store.backend_pid().await.unwrap();
        let reissue_pid = reissue_store.backend_pid().await.unwrap();
        let gate = blocker.client.transaction().await.unwrap();
        let mut complete = Box::pin(complete_store.complete_account_activation(&target, &key));
        let mut reissue = Box::pin(reissue_store.reissue_activation_code(&admin, HANDLE));
        if reissue_first {
            gate.query_one("SELECT 1 FROM user_activations WHERE user_id=$1 FOR NO KEY UPDATE", &[user]).await.unwrap();
            tokio::select! {
                _ = &mut reissue => panic!("reissue did not wait at the pending-row update"),
                () = wait_in_statement(client, reissue_pid, gate_pid, "UPDATE user_activations%") => {},
            }
            tokio::select! {
                _ = &mut complete => panic!("completion bypassed the reissue fence"),
                () = wait_in_statement(client, complete_pid, reissue_pid, "%FOR NO KEY UPDATE") => {},
            }
            assert_eq!(observe_activation(client, user).await,(1,0,0));
            gate.rollback().await.unwrap();
            let (new_issue, complete_result) = tokio::join!(reissue, complete);
            let new_issue = new_issue.unwrap();
            auth_code(complete_result,"activation_code_invalid");
            assert_eq!(observe_activation(client, user).await,(1,0,0));
            assert!(client.query_one("SELECT code_hash=$2 AND failed_attempts=0 FROM user_activations WHERE user_id=$1", &[user,&token_hash(&new_issue.code)]).await.unwrap().get::<_,bool>(0));
            let current = complete_store.verify_activation_code(HANDLE, &new_issue.code).await.unwrap();
            assert!(current != target);
        } else {
            gate.batch_execute("LOCK TABLE passkey_metadata IN SHARE MODE").await.unwrap();
            tokio::select! {
                _ = &mut complete => panic!("completion did not wait at credential metadata"),
                () = wait_in_statement(client, complete_pid, gate_pid, "INSERT INTO passkey_credentials%") => {},
            }
            tokio::select! {
                _ = &mut reissue => panic!("reissue bypassed the completion fence"),
                () = wait_in_statement(client, reissue_pid, complete_pid, "%FOR NO KEY UPDATE") => {},
            }
            assert_eq!(observe_activation(client, user).await,(1,0,0));
            gate.rollback().await.unwrap();
            let (complete_result, reissue_result) = tokio::join!(complete, reissue);
            complete_result.unwrap();
            auth_code(reissue_result,"activation_code_invalid");
            assert_eq!(observe_activation(client, user).await,(0,1,1));
        }
    }).await.expect("activation race watchdog expired");
    fixture.stop();
}

pub(super) async fn wait_in_statement(client: &Client, waiter: i32, blocker: i32, pattern: &str) {
    wait_for_blocker(client, waiter, blocker, false).await;
    assert!(
        client
            .query_one(
                "SELECT query LIKE $2 FROM pg_stat_activity WHERE pid=$1",
                &[&waiter, &pattern]
            )
            .await
            .unwrap()
            .get::<_, bool>(0)
    );
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn activation_and_runtime_binding_observe_same_owner_state() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = setup(&fixture).await;
        let client = &observer.client;
        let admin = seed_admin(client).await;
        let pg = fixture.config();
        let activation = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let runtime = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let issued = activation.create_provisional_user(&admin, HANDLE).await.unwrap();
        // A previously assigned synthetic owner is still ineligible while pending.
        client.execute("INSERT INTO workspaces(workspace_id,display_name,state,created_at,updated_at,owner_account_id)
            VALUES ($1,'Synthetic','active','1','1',$2)", &[&WORKSPACE,&issued.user.account_id]).await.unwrap();
        let owner = actor(&issued.user.account_id, &issued.user.user_id);
        let identity = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
        assert!(matches!(runtime.put_workspace_runtime_binding_key(binding(&identity,"1"), None, &owner).await,
            Err(Error::WorkspacePermissionDenied(_))));
        let target = activation.verify_activation_code(HANDLE,&issued.code).await.unwrap();
        let key = credential(&issued,"synthetic-owner-key");
        let mut blocker = PgSession::connect(&pg).await.unwrap();
        let gate_pid = pid(&blocker.client).await;
        let activation_pid = activation.backend_pid().await.unwrap();
        let runtime_pid = runtime.backend_pid().await.unwrap();
        let gate = blocker.client.transaction().await.unwrap();
        gate.batch_execute("LOCK TABLE passkey_metadata IN SHARE MODE").await.unwrap();
        let mut complete = Box::pin(activation.complete_account_activation(&target, &key));
        tokio::select! {
            _ = &mut complete => panic!("completion did not block on metadata"),
            () = wait_in_statement(client, activation_pid, gate_pid, "INSERT INTO passkey_credentials%") => {},
        }
        let mut register = Box::pin(runtime.put_workspace_runtime_binding_key(binding(&identity,"2"),None,&owner));
        tokio::select! {
            _ = &mut register => panic!("registration did not wait for the current owner state"),
            () = wait_in_statement(client, runtime_pid, activation_pid, "%FOR SHARE") => {},
        }
        assert_eq!(observe_activation(client,&issued.user.user_id).await,(1,0,0));
        assert_eq!(binding::read_audit(client).await.len(),0);
        gate.rollback().await.unwrap();
        let (done, registered) = tokio::join!(complete, register);
        done.unwrap();
        assert_eq!(registered.unwrap().0,WorkspaceRuntimeBindingMutation::Created);
        assert_eq!(observe_activation(client,&issued.user.user_id).await,(0,1,1));
        assert_eq!(binding::read_audit(client).await.len(),1);
    }).await.expect("activation Runtime integration watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn activation_reissue_denies_admin_revoked_while_waiting_for_target() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = setup(&fixture).await;
        let client = &observer.client;
        seed_user(client, ADMIN_ACCOUNT, ADMIN_USER).await;
        let admin = actor(ADMIN_ACCOUNT, ADMIN_USER);
        let pg = fixture.config();
        let store = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        assert!(!store.is_hosting_admin(ADMIN_USER).await.unwrap());
        let setup = store.setup_existing_hosting_admin(ADMIN_USER).await.unwrap();
        assert_eq!(setup.user.account_id, ADMIN_ACCOUNT);
        assert!(setup.initial_bearer.is_none());
        assert!(store.is_hosting_admin(ADMIN_USER).await.unwrap());
        let issued = store.create_provisional_user(&admin, HANDLE).await.unwrap();
        auth_code(store.setup_existing_hosting_admin(HANDLE).await, "activation_required");
        let user = &issued.user.user_id;
        assert_eq!(client.execute("UPDATE user_activations SET failed_attempts=2 WHERE user_id=$1", &[user]).await.unwrap(), 1);
        async fn pending(client: &Client, user: &str) -> (String, String, String, i32) {
            let r = client.query_one("SELECT issuance_id,code_hash,expires_at,failed_attempts FROM user_activations WHERE user_id=$1", &[&user]).await.unwrap();
            (r.get(0),r.get(1),r.get(2),r.get(3))
        }
        let before = pending(client,user).await;
        let mut blocker = PgSession::connect(&pg).await.unwrap();
        let gate_pid = pid(&blocker.client).await;
        let waiter_pid = store.backend_pid().await.unwrap();
        let gate = blocker.client.transaction().await.unwrap();
        gate.query_one("SELECT 1 FROM users WHERE user_id=$1 FOR NO KEY UPDATE", &[user]).await.unwrap();
        let mut reissue = Box::pin(store.reissue_activation_code(&admin, HANDLE));
        tokio::select! {
            _ = &mut reissue => panic!("reissue did not reach the target lock after its preflight"),
            () = wait_in_statement(client, waiter_pid, gate_pid, "%AND handle=$3 FOR NO KEY UPDATE") => {},
        }
        // Fixture-only change: there is no product revoke-admin entry point.
        // Autocommit on a third connection completes before the gate opens.
        assert_eq!(client.execute("DELETE FROM hosting_administrators WHERE user_id=$1", &[&ADMIN_USER]).await.unwrap(), 1);
        assert_eq!(pending(client,user).await, before);
        gate.rollback().await.unwrap();
        permission_denied(reissue.await);
        assert_eq!(pending(client,user).await, before);
        assert_eq!(observe_activation(client,user).await,(1,0,0));
        assert!(!store.is_hosting_admin(ADMIN_USER).await.unwrap());
    }).await.expect("admin revocation watchdog expired");
    fixture.stop();
}
