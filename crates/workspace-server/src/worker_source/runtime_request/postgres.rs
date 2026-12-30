//! PostgreSQL storage for the shared catalog's proof boundary, not a
//! `ControlPlaneStore` or a source of authenticated principals. Each mounted
//! consumer checks the current binding in its effect transaction. The signed
//! Ticket classification and link routes share the live Worker and Subject
//! authority resolver with the other signed catalog operations.

#[path = "postgres_activation.rs"]
mod activation;
#[path = "postgres_backend_job_allocation.rs"]
pub(super) mod backend_job_allocation;
#[path = "postgres_backend_job_execution.rs"]
mod backend_job_execution;
#[path = "postgres_backend_job_receipt.rs"]
mod backend_job_receipt;
#[path = "postgres_backend_job_result.rs"]
mod backend_job_result;
#[path = "postgres_backend_job_settlement.rs"]
mod backend_job_settlement;
#[cfg(test)]
#[path = "postgres_backend_job_tests.rs"]
mod backend_job_tests;
#[path = "postgres_backend_jobs.rs"]
mod backend_jobs;
#[path = "postgres_binding.rs"]
mod binding;
#[path = "postgres_catalog.rs"]
pub(super) mod catalog;
#[path = "postgres_config_adoption.rs"]
mod config_adoption;
#[path = "postgres_config_plugins.rs"]
mod config_plugins;
#[path = "postgres_device_login.rs"]
mod device_login;
#[path = "postgres_drive.rs"]
mod drive;
#[path = "postgres_drive_grants.rs"]
mod drive_grants;
#[path = "postgres_external_workdir.rs"]
pub(crate) mod external_workdir;
#[path = "postgres_feature_worker_launch.rs"]
mod feature_worker_launch;
#[path = "postgres_flow_sources.rs"]
mod flow_sources;
#[path = "postgres_hosting_access.rs"]
mod hosting_access;
#[path = "postgres_managed_workdirs.rs"]
mod managed_workdirs;
#[path = "postgres_membership.rs"]
mod membership;
#[path = "postgres_mr.rs"]
mod mr;
#[path = "postgres_plugin_data.rs"]
pub(crate) mod plugin_data;
pub(crate) use mr::CatalogMrSnapshot;
#[path = "postgres_catalog_manual.rs"]
mod catalog_manual;
#[path = "postgres_catalog_publication.rs"]
mod catalog_publication;
pub(crate) use catalog_publication::{
    CatalogPublicationEvidence, CatalogPublicationNoDispatch, CatalogPublicationObservation,
    CatalogPublicationPreparation,
};
#[path = "postgres_catalog_review.rs"]
mod catalog_review;
#[path = "postgres_mr_authority.rs"]
mod mr_authority;
#[path = "postgres_mr_completion.rs"]
mod mr_completion;
#[path = "postgres_mr_read.rs"]
mod mr_read;
#[path = "postgres_mr_source.rs"]
mod mr_source;
pub(crate) use mr_source::{
    ConfirmedCheckoutRejection, PublishedSourceCheck, SourceCheckout, SourceWorkdirs,
};
#[path = "postgres_mr_review.rs"]
mod mr_review;
#[path = "postgres_mr_write.rs"]
mod mr_write;
#[allow(
    dead_code,
    reason = "storage-only candidate; the service is not wired yet"
)]
#[path = "postgres_plugin_catalog.rs"]
mod plugin_catalog;
#[path = "postgres_plugin_host.rs"]
pub(crate) mod plugin_host;
#[path = "postgres_plugin_service.rs"]
mod plugin_service;
#[path = "postgres_repository_access.rs"]
mod repository_access;
#[path = "postgres_runtime_enrollment.rs"]
pub(super) mod runtime_enrollment;
#[path = "postgres_subject_body.rs"]
mod subject_body;
#[path = "postgres_subject_core_grant.rs"]
mod subject_core_grant;
#[path = "postgres_subject_policy.rs"]
mod subject_policy;
pub(crate) use subject_body::SubjectBodyStartAdmission;
#[path = "postgres_subject_lifecycle.rs"]
mod subject_lifecycle;
#[path = "postgres_subject_memory_job.rs"]
mod subject_memory_job;
#[path = "postgres_subject_plugin_read.rs"]
mod subject_plugin_read;
#[path = "postgres_subject_resident.rs"]
mod subject_resident;
#[path = "postgres_subject_session.rs"]
mod subject_session;
#[cfg(all(test, feature = "postgres-catalog-validation"))]
#[path = "postgres_subject_session_tests.rs"]
mod subject_session_tests;
#[path = "postgres_ticket.rs"]
mod ticket_store;
pub(crate) use ticket_store::classification_authorization_pair;
#[path = "postgres_external_grant_cleanup.rs"]
mod external_grant_cleanup;
#[path = "postgres_external_grant_write.rs"]
mod external_grant_write;
pub(crate) use external_grant_write::ExternalProviderOwnership;
#[path = "postgres_workdir.rs"]
mod workdir;
#[path = "postgres_workdir_create.rs"]
mod workdir_create;
#[path = "postgres_workdir_links.rs"]
mod workdir_links;
#[path = "postgres_workdir_removal.rs"]
mod workdir_removal;
#[path = "postgres_worker_lifecycle.rs"]
mod worker_lifecycle;
#[path = "postgres_worker_lifecycle_delivery.rs"]
mod worker_lifecycle_delivery;
#[path = "postgres_worker_restore.rs"]
mod worker_restore;
pub(crate) use worker_lifecycle::{AccountWorkerFinalization, AccountWorkerLaunch};
#[path = "postgres_user_notifications.rs"]
mod user_notifications;
#[path = "postgres_worker_observation.rs"]
mod worker_observation;
#[path = "postgres_worker_removal.rs"]
mod worker_removal;
#[path = "postgres_worker_retention.rs"]
mod worker_retention;
#[path = "postgres_worker_ticket.rs"]
mod worker_ticket;
#[path = "postgres_workspace_bootstrap.rs"]
mod workspace_bootstrap;

use std::{sync::Mutex, time::Duration};

use tokio::{
    sync::{Semaphore, SemaphorePermit},
    task::JoinHandle,
    time::{Instant, timeout_at},
};
use tokio_postgres::{
    Client, Config, IsolationLevel, NoTls, Transaction,
    config::{Host, SslMode},
    types::ToSql,
};

use super::{ProofBinding, RuntimeProofStorage};
use crate::{Error, Result, store::validate_identifier};

// Apply these only as part of versioned catalog initialization, in dependency order.
pub(super) const AUTHORITY_SCHEMA: &str = concat!(
    include_str!("postgres_authority_schema.sql"),
    "\n",
    include_str!("../../workspace_members_schema.sql")
);
// Neither opening a connection nor checking a proof creates or repairs tables.
pub(super) const PROOF_SCHEMA: &str = include_str!("postgres_proof_schema.sql");

/// A live-cluster identity, not a logical catalog row that pg_dump copies.
/// The database OID also distinguishes a dropped/recreated database in the
/// same cluster. Supported transfers require one physical primary authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct PgDatabaseIdentity {
    system_identifier: i64,
    database_oid: u32,
}

impl PgDatabaseIdentity {
    async fn observe(client: &impl tokio_postgres::GenericClient) -> Result<Self> {
        let invalid = || {
            Error::Config("cannot read PostgreSQL physical database identity; the dedicated role needs EXECUTE on pg_catalog.pg_control_system()".into())
        };
        let row = client
            .query_one(
                "SELECT c.system_identifier, d.oid FROM pg_catalog.pg_control_system() AS c
             JOIN pg_catalog.pg_database AS d ON d.datname = pg_catalog.current_database()",
                &[],
            )
            .await
            .map_err(|_| invalid())?;
        let system_identifier = row.try_get(0).map_err(|_| invalid())?;
        let database_oid = row.try_get(1).map_err(|_| invalid())?;
        if system_identifier == 0 || database_oid == 0 {
            return Err(invalid());
        }
        Ok(Self {
            system_identifier,
            database_oid,
        })
    }

    async fn require(self, client: &impl tokio_postgres::GenericClient) -> Result<()> {
        if Self::observe(client).await? != self {
            return Err(Error::Config(
                "PostgreSQL physical database identity does not match the Host catalog transfer"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// An exclusive lease per operation, with no queue for saturated callers. The
/// idle-list lock is never held across I/O. A lease is returned only after a
/// successful operation with known session state; errors, deadlines and dropped
/// futures retire that session. Closing the driver is not a rollback receipt:
/// a retired backend can still be finishing work and is not reused.
struct PgPool {
    config: Config,
    slots: Semaphore,
    idle: Mutex<Vec<PgSession>>,
    catalog_identity: Option<String>,
    physical_database: Option<PgDatabaseIdentity>,
    local_runtime_bindings_only: bool,
    budget: Duration,
}

enum PgSessionKind {
    Pooled,
    Dedicated,
}

pub(super) struct PgSession {
    pub(super) client: Client,
    driver: JoinHandle<()>,
}

impl PgSession {
    pub(super) async fn connect(config: &Config) -> Result<Self> {
        let (client, connection) = config.connect(NoTls).await.map_err(unavailable)?;
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok(Self { client, driver })
    }

    fn is_open(&self) -> bool {
        !self.client.is_closed() && !self.driver.is_finished()
    }
}

impl Drop for PgSession {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

fn unavailable(_: tokio_postgres::Error) -> Error {
    // Connection and SQL diagnostics may contain configuration and row data.
    Error::DbExecutorUnavailable
}

struct Lease<'a> {
    // Retire a non-recycled session before returning its admission slot.
    session: PgSession,
    _slot: SemaphorePermit<'a>,
    pool: &'a PgPool,
    deadline: Instant,
}

impl Lease<'_> {
    fn recycle(self) {
        if self.session.is_open()
            && let Ok(mut idle) = self.pool.idle.lock()
        {
            idle.push(self.session);
        }
    }
}

impl PgPool {
    fn new(config: Config, capacity: usize, budget: Duration) -> Result<Self> {
        // This slice supports a single explicit local Unix socket endpoint.
        // Do not silently downgrade TLS or fail over to another authority.
        if !matches!(config.get_hosts(), [Host::Unix(path)] if path.is_absolute())
            || !config.get_hostaddrs().is_empty()
            || !config.get_user().is_some_and(|user| !user.is_empty())
            || !config.get_dbname().is_some_and(|db| !db.is_empty())
            || config.get_ssl_mode() != SslMode::Disable
            || !(1..=Semaphore::MAX_PERMITS).contains(&capacity)
            || !(1..=i32::MAX as u128).contains(&budget.as_millis())
        {
            return Err(Error::InvalidInput(
                "invalid PostgreSQL pool settings".into(),
            ));
        }
        Ok(Self {
            config,
            slots: Semaphore::new(capacity),
            idle: Mutex::new(Vec::new()),
            catalog_identity: None,
            physical_database: None,
            local_runtime_bindings_only: false,
            budget,
        })
    }

    /// Admit a new transport to the catalog, whether the caller will recycle
    /// it or retain it outside the pool. Each connection establishes its own
    /// authority before use; another connection's checks cannot vouch for it.
    /// The caller supplies the outer deadline for the entire admission.
    async fn connect_checked(&self, kind: PgSessionKind) -> Result<PgSession> {
        let session = PgSession::connect(&self.config).await?;
        // Server-side backstops even if a lock waiter loses its transport. A
        // dedicated provider keeps session ownership between transactions.
        let ms = self.budget.as_millis();
        let idle_policy = match kind {
            PgSessionKind::Pooled => "",
            PgSessionKind::Dedicated => "; SET idle_session_timeout = 0",
        };
        session.client.batch_execute(&format!(
            "SET statement_timeout = '{ms}ms'; SET idle_in_transaction_session_timeout = '{ms}ms'{idle_policy}"
        )).await.map_err(unavailable)?;
        if let Some(expected_database) = self.physical_database {
            expected_database
                .require(&session.client)
                .await
                .map_err(|error| {
                    if self.catalog_identity.is_some() {
                        // Runtime callers see an unavailable authority, not a
                        // configuration diagnostic from connection admission.
                        Error::DbExecutorUnavailable
                    } else {
                        error
                    }
                })?;
        }
        if let Some(expected_id) = &self.catalog_identity {
            catalog::check_catalog(&session.client, expected_id).await?;
        }
        Ok(session)
    }

    async fn lease(&self) -> Result<Lease<'_>> {
        let deadline = Instant::now() + self.budget;
        let slot = self
            .slots
            .try_acquire()
            .map_err(|_| Error::DbCapacityExceeded)?;
        let idle = {
            let mut idle = self.idle.lock().map_err(|_| Error::DbExecutorUnavailable)?;
            // Skip only sessions already observed closed, before dispatch. A
            // transport failure after dispatch is never transparently retried.
            std::iter::from_fn(|| idle.pop()).find(PgSession::is_open)
        };
        let session = match idle {
            Some(session) => session,
            None => timeout_at(deadline, self.connect_checked(PgSessionKind::Pooled))
                .await
                .map_err(|_| Error::DbExecutorUnavailable)??,
        };
        Ok(Lease {
            session,
            _slot: slot,
            pool: self,
            deadline,
        })
    }

    /// Retain catalog admission until a local native effect settles. The
    /// admission queries have the normal finite budget. No business write is
    /// sent on this connection; drop retires it and releases the locks.
    async fn retain_admission(
        &self,
        admit: impl AsyncFnOnce(&Client) -> Result<()>,
    ) -> Result<Lease<'_>> {
        let lease = self.lease().await?;
        let client = &lease.session.client;
        timeout_at(lease.deadline, async {
            client
                .batch_execute("BEGIN ISOLATION LEVEL READ COMMITTED")
                .await
                .map_err(unavailable)?;
            admit(client).await?;
            // The synchronous native owner, not an HTTP waiter or an idle
            // timer, must keep the reservation through commit or rollback.
            client
                .batch_execute("SET LOCAL idle_in_transaction_session_timeout=0")
                .await
                .map_err(unavailable)
        })
        .await
        .map_err(|_| Error::DbExecutorUnavailable)??;
        Ok(lease)
    }

    async fn write(&self, sql: &str, args: &[&(dyn ToSql + Sync)]) -> Result<u64> {
        self.transact(async |tx| tx.execute(sql, args).await.map_err(unavailable))
            .await
    }

    async fn transact<T>(
        &self,
        operation: impl AsyncFnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.transact_at(IsolationLevel::ReadCommitted, operation)
            .await
    }

    async fn transact_at<T>(
        &self,
        isolation: IsolationLevel,
        operation: impl AsyncFnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut lease = self.lease().await?;
        let deadline = lease.deadline;
        let tx = timeout_at(
            deadline,
            lease
                .session
                .client
                .build_transaction()
                .isolation_level(isolation)
                .start(),
        )
        .await
        .map_err(|_| Error::DbExecutorUnavailable)?
        .map_err(unavailable)?;
        let result = timeout_at(deadline, async {
            tx.batch_execute("SET LOCAL synchronous_commit = on")
                .await
                .map_err(unavailable)?;
            operation(&tx).await
        })
        .await
        .map_err(|_| Error::DbExecutorUnavailable)??;
        if Instant::now() >= deadline {
            // No COMMIT has been dispatched. The lease is discarded on return.
            return Err(Error::DbExecutorUnavailable);
        }
        // No acknowledgement is an unknown outcome, never success or replay.
        // Do not retry or infer absence from a dropped future or connection.
        timeout_at(deadline, tx.commit())
            .await
            .map_err(|_| Error::DbOperationOutcomeUnknown)?
            .map_err(|_| Error::DbOperationOutcomeUnknown)?;
        lease.recycle();
        Ok(result)
    }
}

pub(super) struct PostgresProofStore(PgPool);

impl PostgresProofStore {
    pub(super) fn new(config: Config, capacity: usize, budget: Duration) -> Result<Self> {
        PgPool::new(config, capacity, budget).map(Self)
    }

    /// Storage maintenance, not part of proof admission. Skip rows owned by
    /// concurrent writers; cutover must schedule bounded batches using the
    /// authority's clock. No new table, receipt or replay identity is needed.
    pub(super) async fn prune_expired(&self, now: u64, max_rows: u32) -> Result<u64> {
        let now = signed_seconds(now)?;
        self.0
            .write(
                "WITH expired AS (
                 SELECT workspace_id, runtime_id, jti FROM worker_mutation_source_proof_jtis
                 WHERE expires_at < $1 ORDER BY expires_at
                 LIMIT $2 FOR UPDATE SKIP LOCKED
             )
             DELETE FROM worker_mutation_source_proof_jtis j USING expired e
             WHERE (j.workspace_id, j.runtime_id, j.jti) = (e.workspace_id, e.runtime_id, e.jti)",
                &[&now, &i64::from(max_rows)],
            )
            .await
    }

    #[cfg(test)]
    pub(super) async fn backend_pid(&self) -> Result<i32> {
        self.with_backend_pid(async |pid| pid).await
    }

    #[cfg(test)]
    pub(super) async fn with_backend_pid<T>(&self, hold: impl AsyncFnOnce(i32) -> T) -> Result<T> {
        let lease = self.0.lease().await?;
        let pid = lease
            .session
            .client
            .query_one("SELECT pg_backend_pid()", &[])
            .await
            .map_err(unavailable)?
            .try_get(0)
            .map_err(unavailable)?;
        let result = hold(pid).await;
        lease.recycle();
        Ok(result)
    }
}

fn signed_seconds(seconds: u64) -> Result<i64> {
    i64::try_from(seconds).map_err(|_| Error::InvalidInput("proof time out of range".into()))
}

fn admits_local_runtime_binding(runtime: &str, origin: &str, authentication_mode: &str) -> bool {
    runtime != crate::hosts::EMBEDDED_RUNTIME_ID
        && authentication_mode == "workspace_identity"
        && crate::hosts::is_local_catalog_runtime_origin(origin)
}

#[async_trait::async_trait]
impl RuntimeProofStorage for PostgresProofStore {
    async fn trusted_binding(
        &self,
        workspace: &str,
        runtime: &str,
    ) -> Result<Option<ProofBinding>> {
        validate_identifier("workspace_id", workspace)?;
        validate_identifier("runtime_id", runtime)?;
        let lease = self.0.lease().await?;
        // Standalone proof-store fixtures predate the catalog. A verified
        // catalog, however, must consult the historical-only binding fence.
        let sql = if self.0.catalog_identity.is_some() {
            "SELECT public_key, binding_id, b.base_url, b.authentication_mode FROM workspace_runtime_bindings b
             WHERE b.workspace_id=$1 AND b.runtime_id=$2 AND b.revoked_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM legacy_runtime_removal_operations r
                   WHERE r.runtime_id=b.runtime_id AND r.state IN ('pending', 'cleanup_pending'))
               AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
                   WHERE l.workspace_id=b.workspace_id AND l.runtime_id=b.runtime_id AND NOT l.reauthorized)"
        } else {
            "SELECT public_key, binding_id FROM workspace_runtime_bindings
             WHERE workspace_id=$1 AND runtime_id=$2 AND revoked_at IS NULL"
        };
        let row = timeout_at(
            lease.deadline,
            lease.session.client.query_opt(sql, &[&workspace, &runtime]),
        )
        .await
        .map_err(|_| Error::DbExecutorUnavailable)?
        .map_err(unavailable)?;
        let binding = match row {
            Some(row) => {
                let allowed = if self.0.local_runtime_bindings_only {
                    let origin: &str = row.try_get(2).map_err(unavailable)?;
                    let mode: &str = row.try_get(3).map_err(unavailable)?;
                    admits_local_runtime_binding(runtime, origin, mode)
                } else {
                    true
                };
                if allowed {
                    Some(ProofBinding {
                        public_key: row.try_get(0).map_err(unavailable)?,
                        binding_id: row.try_get(1).map_err(unavailable)?,
                    })
                } else {
                    None
                }
            }
            None => None,
        };
        lease.recycle();
        Ok(binding)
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
        let (expires, now) = (signed_seconds(expires)?, signed_seconds(now)?);
        // Preserve the strict expiry boundary without purging a shared set of
        // rows in every write transaction. Compete only on the same replay key
        // (including when an expired incarnation can be replaced).
        let changed = self.0.write(
            "INSERT INTO worker_mutation_source_proof_jtis AS j (workspace_id, runtime_id, jti, expires_at, consumed_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (workspace_id, runtime_id, jti) DO UPDATE
               SET expires_at = EXCLUDED.expires_at, consumed_at = EXCLUDED.consumed_at
             WHERE j.expires_at < $6",
            &[&workspace, &runtime, &jti, &expires, &consumed_at, &now],
        ).await?;
        Ok(changed == 1)
    }
}

#[path = "postgres_journal_child.rs"]
mod journal_child;
#[path = "postgres_journal_producer.rs"]
mod journal_producer;
#[path = "postgres_recording_input.rs"]
mod recording_input;

#[cfg(all(test, feature = "postgres-catalog-validation"))]
#[path = "postgres_journal_product_tests.rs"]
mod journal_product_tests;
