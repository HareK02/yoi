//! Opt-in PostgreSQL comparison (`nix shell .#postgresql-test`). It exercises
//! the Server's production Runtime-only signature, trust, and replay decision
//! against real transactional storage. Neither HTTP/Worker authority nor the
//! complete Ticket schema is ported; this prototype is compiled only for tests.

#[path = "pg_fixture.rs"]
mod pg_fixture;

use std::time::{Duration, Instant};

use pg_fixture::PgFixture;
use tokio::{sync::Semaphore, task::JoinHandle, time::timeout};
use tokio_postgres::{Client, Config, NoTls, Transaction, error::SqlState};
use worker_runtime::auth::{
    BACKEND_RESOURCE_FETCH_PERMISSION, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
    request_body_digest,
};

use super::{ProofBinding, RuntimeProofStorage, verify_and_consume_proof};
use crate::{Error, Result, server::ServerConfig, store::WorkspaceRecord};

const LIMIT: Duration = Duration::from_secs(10);
const WORKSPACE: &str = "synthetic-workspace";
const ISSUER: &str = "synthetic-runtime";
const AUDIENCE: &str = "synthetic-server";
const PATH: &str = "/api/runtime/v1/resources/fetch";
const NOW: i64 = 1_700_000_000;

struct PgConnection {
    client: Client,
    driver: JoinHandle<()>,
}

impl PgConnection {
    async fn open(config: &Config) -> Result<Self> {
        let (client, connection) = config.connect(NoTls).await.map_err(pg_unavailable)?;
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(Self { client, driver })
    }
}

impl Drop for PgConnection {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

fn pg_unavailable(_: tokio_postgres::Error) -> Error {
    Error::Store("PostgreSQL proof fixture storage unavailable".into())
}

// The SQLite adapter schedules synchronous operations on its existing DB lane.
// This prototype admits at most two native async DB operations, each with its
// own session; it does not put a connection mutex or a shared one-worker FIFO
// around Ticket and replay writes. No transport failure is retried here.
struct PgProofStore {
    config: Config,
    slots: Semaphore,
}

#[async_trait::async_trait]
impl RuntimeProofStorage for PgProofStore {
    async fn trusted_binding(
        &self,
        workspace: &str,
        runtime: &str,
    ) -> Result<Option<ProofBinding>> {
        let _slot = self
            .slots
            .try_acquire()
            .map_err(|_| Error::DbCapacityExceeded)?;
        let connection = PgConnection::open(&self.config).await?;
        let row = connection.client.query_opt(
            "SELECT public_key, binding_id FROM runtime_trust WHERE workspace_id = $1 AND runtime_id = $2 AND NOT revoked",
            &[&workspace, &runtime],
        ).await.map_err(pg_unavailable)?;
        row.map(|row| {
            Ok(ProofBinding {
                public_key: row.try_get(0).map_err(pg_unavailable)?,
                binding_id: row.try_get(1).map_err(pg_unavailable)?,
            })
        })
        .transpose()
    }

    async fn consume_jti(
        &self,
        workspace: &str,
        runtime: &str,
        jti: &str,
        expires: u64,
        now: u64,
        consumed_at: &str,
    ) -> Result<bool> {
        let _slot = self
            .slots
            .try_acquire()
            .map_err(|_| Error::DbCapacityExceeded)?;
        let expires =
            i64::try_from(expires).map_err(|_| Error::Store("proof expiry out of range".into()))?;
        let now =
            i64::try_from(now).map_err(|_| Error::Store("proof clock out of range".into()))?;
        let mut connection = PgConnection::open(&self.config).await?;
        let transaction = connection
            .client
            .transaction()
            .await
            .map_err(pg_unavailable)?;
        transaction
            .execute("DELETE FROM replay_jti WHERE expires_at < $1", &[&now])
            .await
            .map_err(pg_unavailable)?;
        let inserted = transaction.execute(
            "INSERT INTO replay_jti (workspace_id, runtime_id, jti, expires_at, consumed_at) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (workspace_id, runtime_id, jti) DO NOTHING",
            &[&workspace, &runtime, &jti, &expires, &consumed_at],
        ).await.map_err(pg_unavailable)?;
        transaction.commit().await.map_err(pg_unavailable)?;
        Ok(inserted == 1)
    }
}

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
                        (SELECT COUNT(*) FROM replay_jti) FROM tickets WHERE id = 'ticket'", &[],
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
    let observer = PgConnection::open(&pg).await.unwrap();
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
         CREATE TABLE runtime_trust (workspace_id text NOT NULL, runtime_id text NOT NULL, public_key text NOT NULL,
             binding_id text NOT NULL, revoked boolean NOT NULL DEFAULT false, PRIMARY KEY (workspace_id, runtime_id));
         CREATE TABLE replay_jti (workspace_id text NOT NULL, runtime_id text NOT NULL, jti text NOT NULL,
             expires_at bigint NOT NULL, consumed_at text NOT NULL, PRIMARY KEY (workspace_id, runtime_id, jti));
         INSERT INTO tickets VALUES ('ticket', 'initial', 'open', NULL);",
    ).await.unwrap();
    let identity = RuntimeIdentityMaterial::generate(ISSUER).unwrap();
    observer.client.execute(
        "INSERT INTO runtime_trust (workspace_id, runtime_id, public_key, binding_id) VALUES ($1, $2, $3, 'binding')",
        &[&WORKSPACE, &ISSUER, &identity.public_key],
    ).await.unwrap();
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
            owner_account_id: "owner".into(),
            display_name: "Synthetic".into(),
            state: "active".into(),
            created_at: "1".into(),
            updated_at: "1".into(),
        },
    );
    config.backend_base_url = Some(AUDIENCE.into());
    let store = PgProofStore {
        config: pg.clone(),
        slots: Semaphore::new(2),
    };
    let digest = request_body_digest(b"{}");
    let verify = async |proof: &str| {
        verify_and_consume_proof(
            &store,
            &config,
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

    let mut writer = PgConnection::open(&pg).await.unwrap();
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
    assert_eq!(observe(&observer.client).await, ("open".into(), 0, 0, 1));
    let visible = Instant::now();

    let mut contender = PgConnection::open(&pg).await.unwrap();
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
        .batch_execute("ALTER TABLE replay_jti RENAME TO unavailable_replay_jti")
        .await
        .unwrap();
    let error = verify(&sign()).await.unwrap_err();
    assert!(error.is_availability_error());
    assert_eq!(error.reason, "replay_authority_unavailable");
    assert_eq!(error.verification, "request_verified");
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
