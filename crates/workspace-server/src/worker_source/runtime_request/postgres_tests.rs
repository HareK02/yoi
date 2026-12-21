//! Opt-in tests for PostgreSQL proof storage and connection ownership. The
//! T-1092 comparison still uses a reduced Ticket transaction, but now routes
//! signed proof verification through the product storage component.

#[path = "postgres_activation_tests.rs"]
mod activation;
#[path = "postgres_binding_tests.rs"]
mod binding;
#[path = "postgres_catalog_tests.rs"]
mod catalog;
#[path = "postgres_hosting_bootstrap_tests.rs"]
mod hosting_bootstrap;
#[path = "postgres_membership_tests.rs"]
mod membership;
#[path = "pg_fixture.rs"]
pub(super) mod pg_fixture;

use std::time::{Duration, Instant};

use pg_fixture::PgFixture;
use tokio::time::timeout;
use tokio_postgres::{Client, Transaction, error::SqlState};
use worker_runtime::auth::{
    BACKEND_RESOURCE_FETCH_PERMISSION, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
    request_body_digest,
};

use super::{
    RuntimeProofStorage, RuntimeRequestStoreCause,
    postgres::{AUTHORITY_SCHEMA, PROOF_SCHEMA, PgSession, PostgresProofStore},
    verify_and_consume_proof,
};
use crate::{Error, server::ServerConfig, store::WorkspaceRecord};

const LIMIT: Duration = Duration::from_secs(10);
const WORKSPACE: &str = "synthetic-workspace";
const OWNER: &str = "synthetic-owner";
const OWNER_USER: &str = "synthetic-owner-user";
const ISSUER: &str = "synthetic-runtime";
const AUDIENCE: &str = "synthetic-server";
const PATH: &str = "/api/runtime/v1/resources/fetch";
const NOW: i64 = 1_700_000_000;

// Representative case/receipt/outbox transaction, not a port of the Ticket
// backend. The first writer that matches all three CAS fields owns the change.
async fn close_ticket(tx: &Transaction<'_>, operation: &str) -> u64 {
    tx.execute(
        "WITH winner AS (
           UPDATE tickets SET state = 'closed', closure_key = $1
             WHERE id = 'ticket' AND content_digest = 'initial' AND state = 'open' AND closure_key IS NULL
             RETURNING id
         ), audit AS (
           INSERT INTO ticket_history (ticket_id, operation_key) SELECT id, $1 FROM winner RETURNING ticket_id
         ) INSERT INTO ticket_outbox (ticket_id, operation_key) SELECT ticket_id, $1 FROM audit",
        &[&operation],
    ).await.unwrap()
}

async fn observe(client: &Client) -> (String, i64, i64, i64) {
    let row = client.query_one(
        "SELECT state, (SELECT COUNT(*) FROM ticket_history), (SELECT COUNT(*) FROM ticket_outbox),
                        (SELECT COUNT(*) FROM worker_mutation_source_proof_jtis) FROM tickets WHERE id = 'ticket'", &[],
    ).await.unwrap();
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
async fn postgres_signed_jti_is_visible_before_ticket_commit() {
    let mut fixture = PgFixture::start().await;
    // The timeout is only an outer watchdog. Commit ordering is proved by
    // independent read-committed observations, never by elapsed time alone.
    timeout(LIMIT * 3, compare_catalogs(&fixture))
        .await
        .expect("PostgreSQL comparison watchdog expired");
    fixture.stop();
}

async fn compare_catalogs(fixture: &PgFixture) {
    let pg = fixture.config();
    let observer = setup(fixture).await;
    let listen: String = observer
        .client
        .query_one("SHOW listen_addresses", &[])
        .await
        .unwrap()
        .get(0);
    assert!(listen.is_empty(), "fixture must not listen on TCP");
    observer.client.batch_execute(
        "CREATE TABLE tickets (id text PRIMARY KEY, content_digest text NOT NULL, state text NOT NULL, closure_key text);
         CREATE TABLE ticket_history (ticket_id text NOT NULL REFERENCES tickets, operation_key text PRIMARY KEY);
         CREATE TABLE ticket_outbox (ticket_id text NOT NULL REFERENCES tickets, operation_key text PRIMARY KEY REFERENCES ticket_history);
         INSERT INTO tickets VALUES ('ticket', 'initial', 'open', NULL);",
    ).await.unwrap();
    let identity = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
    seed_binding(&observer.client, &identity.public_key).await;
    let signer = RuntimeRequestSourceSigner::from_identity(&identity);
    let sign = || {
        signer
            .issue(
                AUDIENCE,
                WORKSPACE,
                None,
                BACKEND_RESOURCE_FETCH_PERMISSION,
                "POST",
                PATH,
                b"{}",
                NOW,
                30,
            )
            .unwrap()
    };
    let mut config = ServerConfig::local_dev(
        ".",
        WorkspaceRecord {
            workspace_id: WORKSPACE.into(),
            owner_account_id: OWNER.into(),
            display_name: "Synthetic".into(),
            state: "active".into(),
            created_at: "1".into(),
            updated_at: "1".into(),
        },
    );
    config.backend_base_url = Some(AUDIENCE.into());
    let store = PostgresProofStore::new(pg.clone(), 2, LIMIT).unwrap();
    let proof_pid = store.backend_pid().await.unwrap();
    let digest = request_body_digest(b"{}");
    let verify = async |proof: &str| {
        verify_and_consume_proof(
            &store,
            config.backend_base_url.as_deref(),
            proof,
            WORKSPACE,
            BACKEND_RESOURCE_FETCH_PERMISSION,
            "POST",
            PATH,
            &digest,
            &|| NOW,
        )
        .await
    };

    let mut writer = PgSession::connect(&pg).await.unwrap();
    let tx = writer.client.transaction().await.unwrap();
    let writer_pid: i32 = tx
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(close_ticket(&tx, "first").await, 1);
    let staged = Instant::now();
    assert_eq!(observe(&observer.client).await, ("open".into(), 0, 0, 0));
    let proof = sign();
    let request_started = Instant::now();
    let source = timeout(LIMIT, verify(&proof))
        .await
        .expect("JTI did not return with the Ticket still held")
        .unwrap();
    let accepted = Instant::now();
    assert_eq!(source.runtime_id, ISSUER);
    assert_eq!(source.binding_id, "binding");
    assert!(source.worker_id.is_none());
    assert_eq!(store.backend_pid().await.unwrap(), proof_pid);
    assert_eq!(observe(&observer.client).await, ("open".into(), 0, 0, 1));
    let visible = Instant::now();

    let mut contender = PgSession::connect(&pg).await.unwrap();
    let contender_pid: i32 = contender
        .client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let contender_submitted = Instant::now();
    let second = tokio::spawn(async move {
        let tx = contender.client.transaction().await.unwrap();
        let changed = close_ticket(&tx, "second").await;
        tx.commit().await.unwrap();
        changed
    });
    timeout(LIMIT, async {
        loop {
            let row = observer
                .client
                .query_one(
                    "SELECT $2 = ANY(pg_blocking_pids($1))",
                    &[&contender_pid, &writer_pid],
                )
                .await
                .unwrap();
            if row.get::<_, bool>(0) {
                break;
            }
            assert!(
                !second.is_finished(),
                "same-version contender did not wait for the held row"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("same-version contender never entered a database lock wait");
    let lock_seen = Instant::now();
    tx.commit().await.unwrap();
    let released = Instant::now();
    assert_eq!(second.await.unwrap(), 0);
    let contender_done = Instant::now();
    assert_eq!(observe(&observer.client).await, ("closed".into(), 1, 1, 1));

    let duplicate = sign();
    let replay_submitted = Instant::now();
    let (a, b) = tokio::join!(verify(&duplicate), verify(&duplicate));
    let replay_resolved = Instant::now();
    let rejected = match (a, b) {
        (Ok(_), Err(error)) | (Err(error), Ok(_)) => error,
        _ => panic!("a fresh JTI must be accepted exactly once across sessions"),
    };
    assert_eq!(rejected.reason, "replay");
    assert!(!rejected.is_availability_error());
    assert_eq!(observe(&observer.client).await, ("closed".into(), 1, 1, 2));
    let error = observer
        .client
        .execute(
            "INSERT INTO ticket_history VALUES ('missing', 'orphan')",
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some(&SqlState::FOREIGN_KEY_VIOLATION));

    // A real SQL failure only in replay persistence, after trust and signature
    // validation. The Server must not return an authenticated Runtime source.
    observer
        .client
        .batch_execute(
            "ALTER TABLE worker_mutation_source_proof_jtis RENAME TO unavailable_replay_jti",
        )
        .await
        .unwrap();
    let error = verify(&sign()).await.unwrap_err();
    assert!(error.is_availability_error());
    assert_eq!(error.reason, "replay_authority_unavailable");
    assert_eq!(error.verification, "request_verified");
    assert_eq!(
        error.store_cause,
        Some(RuntimeRequestStoreCause::DbExecutorUnavailable)
    );
    eprintln!(
        "PostgreSQL sample: staged→JTI visible {:?}; JTI submit→accepted {:?}; accepted→third read {:?}; third read→Ticket commit {:?}",
        visible.duration_since(staged),
        accepted.duration_since(request_started),
        visible.duration_since(accepted),
        released.duration_since(visible)
    );
    eprintln!(
        "PostgreSQL sample: contender submit→writer lock observed {:?}; Ticket commit ack→contender ack {:?}; same-JTI race end-to-end {:?}",
        lock_seen.duration_since(contender_submitted),
        contender_done.duration_since(released),
        replay_resolved.duration_since(replay_submitted)
    );
}

async fn seed_user(client: &Client, account: &str, user: &str) {
    client
        .execute(
            "INSERT INTO accounts (account_id, kind, handle, display_name, created_at, updated_at)
         VALUES ($1, 'user', $1, $1, '1', '1')",
            &[&account],
        )
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO users (user_id, account_id, handle, display_name, created_at, updated_at)
         VALUES ($1, $2, $1, $1, '1', '1')",
            &[&user, &account],
        )
        .await
        .unwrap();
}

async fn seed_workspace(client: &Client) {
    seed_user(client, OWNER, OWNER_USER).await;
    client.execute(
        "INSERT INTO workspaces (workspace_id, display_name, state, created_at, updated_at, owner_account_id)
         VALUES ($1, 'Synthetic', 'active', '1', '1', $2)",
        &[&WORKSPACE, &OWNER],
    ).await.unwrap();
}

async fn seed_binding(client: &Client, public_key: &str) {
    seed_workspace(client).await;
    client.execute(
        "INSERT INTO workspace_runtime_bindings (workspace_id, runtime_id, display_name, base_url,
             public_key, public_key_fingerprint, binding_id, authentication_mode, created_at, updated_at)
         VALUES ($1, $2, 'Synthetic Runtime', 'in-process://synthetic', $3, 'fixture-fingerprint',
             'binding', 'workspace_identity', '1', '1')",
        &[&WORKSPACE, &ISSUER, &public_key],
    ).await.unwrap();
}

async fn setup(fixture: &PgFixture) -> PgSession {
    let observer = PgSession::connect(&fixture.config()).await.unwrap();
    observer
        .client
        .batch_execute(AUTHORITY_SCHEMA)
        .await
        .unwrap();
    observer.client.batch_execute(PROOF_SCHEMA).await.unwrap();
    observer
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn postgres_current_trust_and_replay_lifetime() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT, async {
        let observer = setup(&fixture).await;
        let client = &observer.client;
        let store = PostgresProofStore::new(fixture.config(), 1, LIMIT).unwrap();
        seed_binding(client, "fixture-public-key").await;
        assert!(store.trusted_binding("another-workspace", ISSUER).await.unwrap().is_none());
        assert!(store.trusted_binding(WORKSPACE, "another-runtime").await.unwrap().is_none());
        let binding = store.trusted_binding(WORKSPACE, ISSUER).await.unwrap().unwrap();
        assert_eq!(binding.binding_id, "binding");
        assert_eq!(binding.public_key, "fixture-public-key");
        assert!(store.consume_jti(WORKSPACE, ISSUER, "used", 10, 1, "first").await.unwrap());
        assert!(store.consume_jti(WORKSPACE, ISSUER, "expired-unrelated", 9, 1, "first").await.unwrap());
        assert!(store.consume_jti("another-workspace", ISSUER, "used", 20, 1, "first").await.unwrap());
        assert!(store.consume_jti(WORKSPACE, "another-runtime", "used", 20, 1, "first").await.unwrap());
        client.batch_execute("UPDATE workspace_runtime_bindings SET revoked_at = '2'").await.unwrap();
        assert!(store.trusted_binding(WORKSPACE, ISSUER).await.unwrap().is_none());
        client.batch_execute("UPDATE workspace_runtime_bindings SET binding_id = 'replacement', revoked_at = NULL").await.unwrap();
        assert_eq!(store.trusted_binding(WORKSPACE, ISSUER).await.unwrap().unwrap().binding_id, "replacement");
        assert_eq!(store.prune_expired(10, 1).await.unwrap(), 1);
        assert!(!store.consume_jti(WORKSPACE, ISSUER, "used", 20, 10, "replay").await.unwrap());
        assert!(store.consume_jti(WORKSPACE, ISSUER, "used", 20, 11, "replacement").await.unwrap());
        assert_eq!(store.prune_expired(20, 10).await.unwrap(), 0);
        assert_eq!(store.prune_expired(21, 2).await.unwrap(), 2);
        assert_eq!(store.prune_expired(21, 2).await.unwrap(), 1);
    }).await.expect("proof lifetime watchdog expired");
    fixture.stop();
}

// Observe the actual database wait, not a delay guessed to be long enough.
pub(super) async fn wait_for_blocker(
    observer: &Client,
    waiter: i32,
    blocker: i32,
    committing: bool,
) {
    timeout(LIMIT, async {
        loop {
            let row = observer
                .query_opt(
                    "SELECT $2 = ANY(pg_blocking_pids(pid)) AND (NOT $3 OR query = 'COMMIT')
                 FROM pg_stat_activity WHERE pid = $1",
                    &[&waiter, &blocker, &committing],
                )
                .await
                .unwrap();
            if row.is_some_and(|row| row.get::<_, bool>(0)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("proof never entered the expected database lock wait");
}

async fn pid(client: &Client) -> i32 {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0)
}

async fn assert_missing(client: &Client, jti: &str) {
    let exists: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM worker_mutation_source_proof_jtis WHERE jti = $1)",
            &[&jti],
        )
        .await
        .unwrap()
        .get(0);
    assert!(!exists);
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn postgres_pool_admission_cancellation_and_reuse() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = setup(&fixture).await;
        let pg = fixture.config();
        let store = PostgresProofStore::new(pg.clone(), 2, LIMIT).unwrap();
        let first_pid = store.backend_pid().await.unwrap();
        let peer = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let mut holder = PgSession::connect(&pg).await.unwrap();
        let holder_pid = pid(&holder.client).await;
        assert!(
            peer.consume_jti(WORKSPACE, ISSUER, "old", 1, 1, "old")
                .await
                .unwrap()
        );
        let held = holder.client.transaction().await.unwrap();
        // Lock a committed expired row. Neither pruning nor a different JTI
        // should wait for that row. The two pending proof writes wait on
        // distinct keys so neither can queue behind the other.
        held.batch_execute(
            "SELECT jti FROM worker_mutation_source_proof_jtis WHERE jti = 'old' FOR UPDATE;
             INSERT INTO worker_mutation_source_proof_jtis VALUES
             ('synthetic-workspace', 'synthetic-runtime', 'blocked', 30, 'held'),
             ('synthetic-workspace', 'synthetic-runtime', 'blocked-peer', 30, 'held')",
        )
        .await
        .unwrap();
        let mut pending =
            Box::pin(store.consume_jti(WORKSPACE, ISSUER, "blocked", 40, 2, "pending"));
        tokio::select! {
            result = &mut pending => panic!("blocked JTI finished before release: {result:?}"),
            () = wait_for_blocker(&observer.client, first_pid, holder_pid, false) => {},
        }
        let second_pid = store.backend_pid().await.unwrap();
        assert_ne!(first_pid, second_pid);
        assert!(
            store
                .consume_jti(WORKSPACE, ISSUER, "independent", 40, 2, "other")
                .await
                .unwrap()
        );
        assert_eq!(store.backend_pid().await.unwrap(), second_pid);
        assert_eq!(peer.prune_expired(2, 2).await.unwrap(), 0);

        // Hold the second slot on the other key, then observe a third request's
        // typed rejection. Dropping both futures must discard both sessions.
        let mut other =
            Box::pin(store.consume_jti(WORKSPACE, ISSUER, "blocked-peer", 40, 2, "other pending"));
        tokio::select! {
            result = &mut other => panic!("second blocked JTI finished before release: {result:?}"),
            () = wait_for_blocker(&observer.client, second_pid, holder_pid, false) => {},
        }
        assert!(matches!(
            store.trusted_binding(WORKSPACE, ISSUER).await,
            Err(Error::DbCapacityExceeded)
        ));
        drop(other);
        drop(pending);
        store
            .with_backend_pid(async |new_first| {
                // Acquire the second slot while the first is still checked out.
                store
                    .with_backend_pid(async |new_second| {
                        assert_ne!(new_first, new_second);
                        for recovered in [new_first, new_second] {
                            assert!(![first_pid, second_pid].contains(&recovered));
                        }
                        assert!(matches!(
                            store.backend_pid().await,
                            Err(Error::DbCapacityExceeded)
                        ));
                    })
                    .await
                    .unwrap();
            })
            .await
            .unwrap();
        held.rollback().await.unwrap();
        // After the former waiters are gone, neither abandoned write exists.
        timeout(LIMIT, async {
            while observer
                .client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid IN ($1, $2))",
                    &[&first_pid, &second_pid],
                )
                .await
                .unwrap()
                .get::<_, bool>(0)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_missing(&observer.client, "blocked").await;
        assert_missing(&observer.client, "blocked-peer").await;
    })
    .await
    .expect("pool admission watchdog expired");
    fixture.stop();
}

#[tokio::test]
#[ignore = "requires the pinned PostgreSQL 17 distribution"]
async fn postgres_commit_disconnect_fails_closed_without_reuse() {
    let mut fixture = PgFixture::start().await;
    timeout(LIMIT * 3, async {
        let observer = setup(&fixture).await;
        let pg = fixture.config();
        let store = PostgresProofStore::new(pg.clone(), 1, LIMIT).unwrap();
        let store_pid = store.backend_pid().await.unwrap();
        let mut holder = PgSession::connect(&pg).await.unwrap();
        let holder_pid = pid(&holder.client).await;
        observer.client.batch_execute(
            "CREATE FUNCTION fixture_commit_wait() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_advisory_xact_lock(123); RETURN NEW; END $$;
             CREATE CONSTRAINT TRIGGER fixture_commit_wait AFTER INSERT
             ON worker_mutation_source_proof_jtis DEFERRABLE INITIALLY DEFERRED
             FOR EACH ROW EXECUTE FUNCTION fixture_commit_wait();",
        ).await.unwrap();
        let held = holder.client.transaction().await.unwrap();
        held.batch_execute("SELECT pg_advisory_xact_lock(123)").await.unwrap();
        let mut writing = Box::pin(store.consume_jti(WORKSPACE, ISSUER, "interrupted", 30, 1, "attempt"));
        tokio::select! {
            result = &mut writing => panic!("COMMIT finished before the deferred check: {result:?}"),
            () = wait_for_blocker(&observer.client, store_pid, holder_pid, true) => {},
        }
        assert!(observer.client.query_one("SELECT pg_terminate_backend($1, 5000)", &[&store_pid])
            .await.unwrap().get::<_, bool>(0));
        assert!(matches!(writing.await, Err(Error::DbOperationOutcomeUnknown)));
        held.rollback().await.unwrap();
        // This is a separate database observation for this fixture, not a
        // guarantee of rollback on production transport/ack loss.
        assert_missing(&observer.client, "interrupted").await;
        assert_ne!(store.backend_pid().await.unwrap(), store_pid);
        assert!(store.consume_jti(WORKSPACE, ISSUER, "new-request", 30, 1, "another").await.unwrap());
    }).await.expect("commit disconnect watchdog expired");
    fixture.stop();
    let store = PostgresProofStore::new(fixture.config(), 1, LIMIT).unwrap();
    assert!(matches!(
        store.trusted_binding(WORKSPACE, ISSUER).await,
        Err(Error::DbExecutorUnavailable)
    ));
}
