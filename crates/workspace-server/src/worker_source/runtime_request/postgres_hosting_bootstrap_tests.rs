//! Trusted host setup against the shared catalog on isolated PostgreSQL.

use super::*;
use crate::{auth, store::HostingAdminSetup};

const HANDLE: &str = "synthetic-hosting-admin";
const CONFLICT: &str = "hosting-admin --create-user requires a new handle; no credentials issued";

async fn counts(client: &Client) -> (i64, i64, i64, i64) {
    let row = client
        .query_one(
            "SELECT (SELECT count(*) FROM accounts), (SELECT count(*) FROM users),
                (SELECT count(*) FROM hosting_administrators), (SELECT count(*) FROM api_tokens)",
            &[],
        )
        .await
        .unwrap();
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

async fn assert_bundle(client: &Client, setup: &HostingAdminSetup, handle: &str) {
    let bearer = setup
        .initial_bearer
        .as_ref()
        .expect("new user requires a bearer");
    assert_eq!(setup.user.handle, handle);
    assert!(bearer.access_token.starts_with("yoi_api_"));
    assert!(!auth::is_expired(&bearer.expires_at));
    let row = client.query_one(
        "SELECT t.created_at, t.expires_at
           FROM api_tokens t JOIN hosting_administrators h USING(user_id)
           JOIN users u USING(user_id) JOIN accounts a USING(account_id)
          WHERE u.user_id=$1 AND a.account_id=$2 AND a.kind='user'
            AND u.handle=$3 AND a.handle=u.handle AND a.display_name=$3 AND u.display_name=$3
            AND t.token_hash=$4 AND t.revoked_at IS NULL AND t.last_used_at IS NULL
            AND t.label='initial hosting administrator passkey setup'
            AND t.created_at=h.created_at AND t.created_at=u.created_at AND t.created_at=a.created_at
            AND NOT EXISTS(SELECT 1 FROM user_activations p WHERE p.user_id=u.user_id)",
        &[&setup.user.user_id, &setup.user.account_id, &handle, &auth::token_hash(&bearer.access_token)],
    ).await.expect("four committed records must be associated by identity and token hash");
    let created: &str = row.get(0);
    let expires: &str = row.get(1);
    assert_eq!(expires, bearer.expires_at);
    let parse = |s| chrono::DateTime::parse_from_rfc3339(s).unwrap();
    assert_eq!(
        parse(expires) - parse(created),
        chrono::Duration::minutes(15)
    );
    let contains_secret: bool = client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM api_tokens t WHERE strpos(to_jsonb(t)::text, $1) > 0)",
            &[&bearer.access_token],
        )
        .await
        .expect("check token rows for cleartext without returning it")
        .get(0);
    assert!(
        !contains_secret,
        "the bearer must not be stored in cleartext"
    );
}

fn assert_conflict(result: crate::Result<HostingAdminSetup>) {
    assert!(matches!(result, Err(Error::Store(message)) if message == CONFLICT));
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn hosting_bootstrap_grants_only_hosting_and_existing_selection_mints_nothing() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = setup(&fixture).await;
        let client = &observer.client;
        let store = PostgresProofStore::new(fixture.config(), 1, LIMIT).unwrap();
        assert!(matches!(
            store.setup_existing_hosting_admin(HANDLE).await,
            Err(Error::Store(_))
        ));
        assert_eq!(counts(client).await, (0, 0, 0, 0));
        let created = store
            .setup_new_hosting_admin("  Synthetic-Hosting-Admin  ")
            .await
            .unwrap();
        assert_bundle(client, &created, HANDLE).await;
        assert_eq!(counts(client).await, (1, 1, 1, 1));
        assert!(store.is_hosting_admin(&created.user.user_id).await.unwrap());
        assert_conflict(store.setup_new_hosting_admin(HANDLE).await);
        let selected = store.setup_existing_hosting_admin(HANDLE).await.unwrap();
        assert_eq!(selected.user.user_id, created.user.user_id);
        assert!(selected.initial_bearer.is_none());
        assert_eq!(counts(client).await, (1, 1, 1, 1));
        assert_bundle(client, &created, HANDLE).await;

        seed_workspace(client).await;
        assert!(!store.is_hosting_admin(OWNER_USER).await.unwrap());
        assert!(
            !store
                .workspace_user_has_access(WORKSPACE, &created.user.account_id)
                .await
                .unwrap()
        );
        let existing = store
            .setup_existing_hosting_admin(OWNER_USER)
            .await
            .unwrap();
        assert_eq!(existing.user.account_id, OWNER);
        assert!(existing.initial_bearer.is_none());
        assert_eq!(counts(client).await, (2, 2, 2, 1));
    })
    .await
    .expect("hosting setup watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn hosting_bootstrap_rolls_back_and_redacts_unrelated_storage_failures() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = setup(&fixture).await;
        let client = &observer.client;
        let store = PostgresProofStore::new(fixture.config(), 1, LIMIT).unwrap();
        client
            .batch_execute(
                "CREATE FUNCTION fail_bootstrap() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF TG_TABLE_NAME = 'api_tokens' THEN
                     RAISE unique_violation USING CONSTRAINT = 'api_tokens_token_hash_key',
                         DETAIL = 'synthetic token constraint detail';
                 END IF;
                 IF EXISTS (SELECT 1 FROM api_tokens WHERE user_id=NEW.user_id) THEN
                     RAISE check_violation USING DETAIL = 'synthetic grant constraint detail';
                 END IF;
                 RETURN NEW;
             END; $$;
             CREATE TRIGGER fail_token BEFORE INSERT ON api_tokens
                FOR EACH ROW EXECUTE FUNCTION fail_bootstrap();
             CREATE TRIGGER fail_grant BEFORE INSERT ON hosting_administrators
                FOR EACH ROW EXECUTE FUNCTION fail_bootstrap();",
            )
            .await
            .unwrap();
        assert!(matches!(
            store
                .setup_new_hosting_admin("synthetic-token-failure")
                .await,
            Err(Error::DbExecutorUnavailable)
        ));
        assert_eq!(counts(client).await, (0, 0, 0, 0));
        client
            .batch_execute("DROP TRIGGER fail_token ON api_tokens")
            .await
            .unwrap();
        assert!(matches!(
            store
                .setup_new_hosting_admin("synthetic-grant-failure")
                .await,
            Err(Error::DbExecutorUnavailable)
        ));
        assert_eq!(counts(client).await, (0, 0, 0, 0));
    })
    .await
    .expect("hosting rollback watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn hosting_bootstrap_same_normalized_handle_has_one_winner_without_blocking_other_handles() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let mut observer = setup(&fixture).await;
        let pg = fixture.config();
        let first = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let second = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let independent = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let witness = PgSession::connect(&pg).await.unwrap();
        let client = &witness.client;
        let first_pid = first.backend_pid().await.unwrap();
        let second_pid = second.backend_pid().await.unwrap();
        let gate_pid = pid(&observer.client).await;
        observer.client.batch_execute(
            "CREATE FUNCTION pause_bootstrap() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF EXISTS (SELECT 1 FROM users WHERE user_id=NEW.user_id AND handle='synthetic-hosting-admin') THEN
                     PERFORM pg_advisory_xact_lock(71209);
                 END IF;
                 RETURN NEW;
             END; $$;
             CREATE TRIGGER pause_grant BEFORE INSERT ON hosting_administrators
                FOR EACH ROW EXECUTE FUNCTION pause_bootstrap();",
        ).await.unwrap();
        let gate = observer.client.transaction().await.unwrap();
        gate.query_one("SELECT pg_advisory_xact_lock(71209)", &[]).await.unwrap();
        let mut winner = Box::pin(first.setup_new_hosting_admin(HANDLE));
        tokio::select! {
            _ = &mut winner => panic!("first create did not reach the grant gate"),
            () = wait_for_blocker(client, first_pid, gate_pid, false) => {},
        }
        assert_eq!(counts(client).await, (0, 0, 0, 0));
        let mut loser = Box::pin(second.setup_new_hosting_admin("  Synthetic-Hosting-Admin  "));
        tokio::select! {
            _ = &mut loser => panic!("same handle did not wait for the first transaction"),
            () = wait_for_blocker(client, second_pid, first_pid, false) => {},
        }
        let unrelated = independent.setup_new_hosting_admin("synthetic-independent").await.unwrap();
        assert_bundle(client, &unrelated, "synthetic-independent").await;
        assert_eq!(counts(client).await, (1, 1, 1, 1));
        gate.rollback().await.unwrap();
        let winner = winner.await.unwrap();
        assert_conflict(loser.await);
        assert_bundle(client, &winner, HANDLE).await;
        assert_eq!(counts(client).await, (2, 2, 2, 2));
    }).await.expect("hosting concurrency watchdog expired");
    fixture.stop();
}
