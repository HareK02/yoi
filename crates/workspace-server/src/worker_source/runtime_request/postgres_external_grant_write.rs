//! External Workdir lifecycle transactions. Lock Workspace authority (where
//! supplied), then Workdir identity, then any grant/receipt rows. Do not hold
//! these locks across provider or Runtime I/O.

use std::time::Duration;

use chrono::{DateTime, FixedOffset, SecondsFormat, Utc};
use server_api::{ExternalWorkdirConnectionClosedReason, RequestActor};
use tokio::{
    sync::Mutex,
    time::{Instant, timeout_at},
};
use tokio_postgres::{IsolationLevel, Row, Transaction, types::ToSql};
use uuid::Uuid;

use super::{
    PgSession,
    catalog::{PostgresCatalog, check_catalog},
    external_grant_cleanup::install_fresh_fence_intent,
    membership::workspace_access_in_transaction,
    unavailable,
    workdir::{load_registry, lock_workdir, require_access, upsert_registry_on},
};
use crate::{
    Error, Result,
    store::{ExternalWorkdirGrantRecord, WorkdirRegistryRecord},
};

const GRANT_COLUMNS: &str = "grant_id,workspace_id,workdir_id,provider_instance_id,display_name,
    permissions,created_by,created_at,expires_at,generation,status,updated_at,reconnect_deadline_at";
// Same owner document as SQLite's store::external_workdir_owner. NULL means
// legacy unknown, not never attached.
const NEVER_ATTACHED: &str = r#"{"state":"never_attached"}"#;

// The recovery transaction and pump session contend on the same key. A
// key collision only denies admission; writes separately match row identity.
const PROVIDER_KEY: &str = "hashtextextended(jsonb_build_array(
    'yoi-external-provider-owner-v1'::text,$1::text,$2::text)::text,0)";

/// A non-recycled session whose lifetime is owned by a single WebSocket pump.
/// No open transaction, pool slot or row lock is retained across socket I/O.
pub(crate) struct ExternalProviderOwnership(ProviderSession);

pub(crate) enum ProviderRecovery {
    OwnerPresent,
    Recovered,
    Unchanged,
}

impl ProviderRecovery {
    pub(crate) fn owner_present(&self) -> bool {
        matches!(self, Self::OwnerPresent)
    }

    pub(crate) fn recovered(&self) -> bool {
        matches!(self, Self::Recovered)
    }
}

struct ProviderSession {
    session: Mutex<Option<PgSession>>,
    budget: Duration,
    workspace: String,
    grant: String,
}

impl ExternalProviderOwnership {
    fn check_grant(&self, grant: &ExternalWorkdirGrantRecord) -> Result<()> {
        if self.0.workspace != grant.workspace_id || self.0.grant != grant.grant_id {
            return Err(Error::WorkdirAttachmentConflict(
                "External Workdir session belongs to a different grant".into(),
            ));
        }
        Ok(())
    }

    async fn transact<T>(
        &self,
        operation: impl AsyncFnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let deadline = Instant::now() + self.0.budget;
        let mut guard = timeout_at(deadline, self.0.session.lock())
            .await
            .map_err(|_| Error::DbExecutorUnavailable)?;
        // Retire on error or cancellation after taking the session. Never
        // reuse an uncertain transaction or silently reacquire ownership.
        let mut session = guard.take().ok_or(Error::DbExecutorUnavailable)?;
        let tx = timeout_at(
            deadline,
            session
                .client
                .build_transaction()
                .isolation_level(IsolationLevel::ReadCommitted)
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
            return Err(Error::DbExecutorUnavailable);
        }
        timeout_at(deadline, tx.commit())
            .await
            .map_err(|_| Error::DbOperationOutcomeUnknown)?
            .map_err(|_| Error::DbOperationOutcomeUnknown)?;
        *guard = Some(session);
        Ok(result)
    }

    pub(crate) async fn release(&self) {
        let session = self.0.session.lock().await.take();
        if let Some(session) = session {
            // The caller has already fenced its exact local connection. Even
            // if explicit unlock fails, this unpooled session is never reused.
            let _ = timeout_at(
                Instant::now() + self.0.budget,
                session.client.query_one(
                    &format!("SELECT pg_advisory_unlock({PROVIDER_KEY})"),
                    &[&self.0.workspace, &self.0.grant],
                ),
            )
            .await;
        }
    }

    pub(crate) async fn require_membership(
        &self,
        grant: &ExternalWorkdirGrantRecord,
    ) -> Result<()> {
        self.check_grant(grant)?;
        // Use this exact session, not another pool connection, so loss of
        // ownership also closes access to the existing socket.
        if self
            .transact(async |tx| {
                workspace_access_in_transaction(tx, &grant.workspace_id, &grant.created_by).await
            })
            .await?
        {
            Ok(())
        } else {
            Err(Error::WorkspacePermissionDenied(
                "External provider creator membership revoked".into(),
            ))
        }
    }
}

impl PostgresCatalog {
    pub(crate) async fn create_external_workdir_grant(
        &self,
        actor: &RequestActor,
        grant: &ExternalWorkdirGrantRecord,
        workdir: &WorkdirRegistryRecord,
    ) -> Result<()> {
        if workdir.workspace_id != grant.workspace_id
            || workdir.workdir_id != grant.workdir_id
            || workdir.source.external_grant_id() != Some(grant.grant_id.as_str())
        {
            return Err(Error::Store(
                "External Workdir grant and registry identity do not match".into(),
            ));
        }
        if grant.created_by != actor.account_id {
            return Err(Error::WorkspacePermissionDenied(
                "External Workdir creator must match the current account".into(),
            ));
        }
        let generation = positive_generation(grant.generation)?;
        self.pool()
            .transact(async |tx| {
                require_access(tx, &grant.workspace_id, &actor.account_id).await?;
                lock_workdir(tx, &grant.workspace_id, &grant.workdir_id).await?;
                // Creation must never replace an occupied identity via the shared upsert.
                if load_registry(tx, &grant.workspace_id, &grant.workdir_id)
                    .await?
                    .is_some()
                {
                    return Err(Error::WorkdirAttachmentConflict(
                        "External Workdir registration already exists".into(),
                    ));
                }
                tx.execute(
                    "INSERT INTO external_workdir_grants (
                    grant_id,workspace_id,workdir_id,provider_instance_id,display_name,permissions,
                    created_by,created_at,expires_at,generation,status,updated_at,
                    session_credential_digest,reconnect_deadline_at,resource_owner
                 ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)",
                    &[
                        &grant.grant_id,
                        &grant.workspace_id,
                        &grant.workdir_id,
                        &grant.provider_instance_id,
                        &grant.display_name,
                        &grant.permissions,
                        &grant.created_by,
                        &grant.created_at,
                        &grant.expires_at,
                        &generation,
                        &grant.status,
                        &grant.updated_at,
                        &grant.session_credential_digest,
                        &grant.reconnect_deadline_at,
                        &NEVER_ATTACHED,
                    ],
                )
                .await
                .map_err(unavailable)?;
                upsert_registry_on(tx, workdir).await?;
                write_audit_on(
                    tx,
                    &grant.workspace_id,
                    "account",
                    &actor.account_id,
                    "external_workdir_grant_created",
                    &grant.grant_id,
                    None,
                    "completed",
                    &format!(
                        "workdir_id={} permission={} generation={}",
                        grant.workdir_id, grant.permissions, generation
                    ),
                    &grant.created_at,
                )
                .await
            })
            .await
    }

    /// Internal provider admission only. Never project or log the credential digest.
    pub(crate) async fn get_external_workdir_grant(
        &self,
        workspace: &str,
        grant: &str,
    ) -> Result<Option<ExternalWorkdirGrantRecord>> {
        self.pool()
            .transact(async |tx| {
                tx.query_opt(
                    &format!(
                        "SELECT {GRANT_COLUMNS},session_credential_digest
                          FROM external_workdir_grants WHERE workspace_id=$1 AND grant_id=$2"
                    ),
                    &[&workspace, &grant],
                )
                .await
                .map_err(unavailable)?
                .as_ref()
                .map(read_grant)
                .transpose()
            })
            .await
    }

    /// Startup scheduler input; unlike single-grant admission, this needs no digest.
    pub(crate) async fn list_external_workdir_grants(
        &self,
        workspace: &str,
    ) -> Result<Vec<ExternalWorkdirGrantRecord>> {
        self.pool().transact(async |tx| {
            tx.query(
                &format!("SELECT {GRANT_COLUMNS},NULL::text AS session_credential_digest
                          FROM external_workdir_grants WHERE workspace_id=$1 ORDER BY grant_id COLLATE \"C\""),
                &[&workspace],
            ).await.map_err(unavailable)?.iter().map(read_grant).collect()
        }).await
    }

    pub(crate) async fn external_workdir_account_has_access(
        &self,
        workspace: &str,
        account: &str,
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| workspace_access_in_transaction(tx, workspace, account).await)
            .await
    }

    pub(crate) async fn try_external_provider_ownership(
        &self,
        grant: &ExternalWorkdirGrantRecord,
    ) -> Result<Option<ExternalProviderOwnership>> {
        let pool = self.pool();
        let budget = pool.budget;
        let expected = pool
            .catalog_identity
            .as_deref()
            .ok_or(Error::DbExecutorUnavailable)?;
        let workspace = &grant.workspace_id;
        let grant_id = &grant.grant_id;
        let session = timeout_at(Instant::now() + budget, async {
            let session = PgSession::connect(&pool.config).await?;
            let ms = budget.as_millis();
            session.client.batch_execute(&format!(
                "SET statement_timeout = '{ms}ms'; SET idle_in_transaction_session_timeout = '{ms}ms';
                 SET idle_session_timeout = 0"
            )).await.map_err(unavailable)?;
            check_catalog(&session.client, expected).await?;
            let locked: bool = session.client.query_one(
                &format!("SELECT pg_try_advisory_lock({PROVIDER_KEY})"),
                &[workspace, grant_id],
            ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
            Ok::<_, Error>(locked.then_some(session))
        }).await.map_err(|_| Error::DbExecutorUnavailable)??;
        Ok(session.map(|session| {
            ExternalProviderOwnership(ProviderSession {
                session: Mutex::new(Some(session)),
                budget,
                workspace: workspace.clone(),
                grant: grant_id.clone(),
            })
        }))
    }

    /// An absent local connection does not prove owner death. Reconcile
    /// only lock-aware online generations, under the exact advisory lock.
    pub(crate) async fn reconcile_external_workdir_provider(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        updated_at: &str,
    ) -> Result<ProviderRecovery> {
        if grant.status != "online" {
            return Ok(ProviderRecovery::Unchanged);
        }
        let generation = positive_generation(grant.generation)?;
        let now = parse_clock(updated_at)?;
        let reconnect = reconnect_deadline(now)?;
        let workspace = &grant.workspace_id;
        self.pool().transact(async |tx| {
            let vacant: bool = tx.query_one(
                &format!("SELECT pg_try_advisory_xact_lock({PROVIDER_KEY})"),
                &[workspace, &grant.grant_id],
            ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
            if !vacant {
                return Ok(ProviderRecovery::OwnerPresent);
            }
            lock_workdir(tx, workspace, &grant.workdir_id).await?;
            // The activation audit and online transition commit together.
            // SQLite history, even with identical text, never attests this lock protocol.
            let installed = tx.query_opt(
                "SELECT expires_at,reconnect_deadline_at FROM external_workdir_grants g
                 WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3 AND provider_instance_id=$4
                   AND generation=$5 AND status='online' AND updated_at=$6 AND created_by=$7
                   AND EXISTS (SELECT 1 FROM audit_events a WHERE a.workspace_id=g.workspace_id
                     AND NOT a.sqlite_imported AND a.created_at=g.updated_at AND a.target_kind='external_workdir_grant'
                     AND a.target_id=g.grant_id AND a.actor_kind='account' AND a.actor_key=g.created_by
                     AND a.action='external_workdir_provider_connected' AND a.outcome='online'
                     AND a.summary=$8)
                 FOR UPDATE",
                &[workspace,&grant.grant_id,&grant.workdir_id,&grant.provider_instance_id,
                  &generation,&grant.updated_at,&grant.created_by,&ownership_audit_summary(grant, generation)],
            ).await.map_err(unavailable)?;
            let Some(installed) = installed else { return Ok(ProviderRecovery::Unchanged); };
            if stored_time(&installed, "expires_at")?.is_some_and(|expires| expires <= now)
                || stored_time(&installed, "reconnect_deadline_at")?.is_some_and(|expires| expires <= now)
            {
                return Ok(ProviderRecovery::Unchanged); // Normal expiry, not crash reconciliation.
            }
            if !update_state_on(tx, workspace, &grant.grant_id, &grant.workdir_id,
                &grant.provider_instance_id, generation, "offline", updated_at, Some(&reconnect)).await?
            {
                return Err(Error::RegistryInconsistency(
                    "External Workdir grant changed under recovery lock".into(),
                ));
            }
            update_registry_status_on(tx, workspace, &grant.grant_id, &grant.workdir_id,
                "unknown", updated_at).await?;
            write_audit_on(tx, workspace, "server", "workspace-backend",
                "external_workdir_provider_owner_lost", &grant.grant_id, None, "offline",
                &format!("workdir_id={} generation={generation}", grant.workdir_id), updated_at).await?;
            Ok(ProviderRecovery::Recovered)
        }).await
    }

    pub(crate) async fn activate_external_workdir_grant(
        &self,
        owner: &ExternalProviderOwnership,
        grant: &ExternalWorkdirGrantRecord,
        generation: u64,
        updated_at: &str,
    ) -> Result<bool> {
        owner.check_grant(grant)?;
        let next = match grant.status.as_str() {
            "pending" => Some(grant.generation),
            "offline" => grant.generation.checked_add(1),
            _ => None,
        };
        if next != Some(generation) {
            return Ok(false);
        }
        let generation = positive_generation(generation)?;
        let observed = positive_generation(grant.generation)?;
        let now = parse_clock(updated_at)?;
        let workspace = &grant.workspace_id;
        owner.transact(async |tx| {
            require_access(tx, workspace, &grant.created_by).await?;
            lock_workdir(tx, workspace, &grant.workdir_id).await?;
            let Some(row) = tx.query_opt(
                "SELECT expires_at,reconnect_deadline_at FROM external_workdir_grants
                 WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3 AND provider_instance_id=$4
                   AND status=$5 AND generation=$6 AND created_by=$7 AND updated_at=$8
                   AND session_credential_digest=$9 AND session_credential_digest<>'' FOR UPDATE",
                &[workspace,&grant.grant_id,&grant.workdir_id,&grant.provider_instance_id,
                  &grant.status,&observed,&grant.created_by,&grant.updated_at,&grant.session_credential_digest],
            ).await.map_err(unavailable)? else { return Ok(false); };
            let expires = stored_time(&row, "expires_at")?;
            let deadline = stored_time(&row, "reconnect_deadline_at")?;
            if !deadline.is_some_and(|deadline| deadline > now)
                || expires.is_some_and(|expires| expires <= now)
            {
                return Ok(false);
            }
            let changed = tx.execute(
                "UPDATE external_workdir_grants SET generation=$4,status='online',updated_at=$5,reconnect_deadline_at=NULL
                 WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3",
                &[workspace,&grant.grant_id,&grant.workdir_id,&generation,&updated_at],
            ).await.map_err(unavailable)?;
            if changed != 1 {
                return Err(Error::RegistryInconsistency(
                    "External Workdir grant disappeared during activation".into(),
                ));
            }
            update_registry_status_on(tx, workspace, &grant.grant_id, &grant.workdir_id,
                "present", updated_at).await?;
            write_audit_on(tx, workspace, "account", &grant.created_by,
                "external_workdir_provider_connected", &grant.grant_id, None, "online",
                &ownership_audit_summary(grant, generation), updated_at).await?;
            Ok(true)
        }).await
    }

    pub(crate) async fn revoke_external_workdir_grant(
        &self,
        actor: &RequestActor,
        grant: &ExternalWorkdirGrantRecord,
        now: &str,
    ) -> Result<bool> {
        if actor.account_id != grant.created_by {
            return Err(Error::WorkspacePermissionDenied(
                "External Workdir revoke requires the grant creator".into(),
            ));
        }
        self.fence_observed_grant(grant, Some(actor), now).await
    }

    pub(crate) async fn expire_external_workdir_grant_if_due(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        now: &str,
    ) -> Result<bool> {
        self.fence_observed_grant(grant, None, now).await
    }

    async fn fence_observed_grant(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        actor: Option<&RequestActor>,
        now: &str,
    ) -> Result<bool> {
        let workspace = &grant.workspace_id;
        let generation = positive_generation(grant.generation)?;
        let clock = parse_clock(now)?;
        self.pool()
            .transact(async |tx| {
                if let Some(actor) = actor {
                    require_access(tx, workspace, &actor.account_id).await?;
                }
                lock_workdir(tx, workspace, &grant.workdir_id).await?;
                let Some(row) = tx
                    .query_opt(
                        "SELECT expires_at,reconnect_deadline_at FROM external_workdir_grants
                 WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3 AND provider_instance_id=$4
                   AND generation=$5 AND status=$6 AND updated_at=$7 AND created_by=$8
                   AND status NOT IN ('revoked','expired') FOR UPDATE",
                        &[
                            workspace,
                            &grant.grant_id,
                            &grant.workdir_id,
                            &grant.provider_instance_id,
                            &generation,
                            &grant.status,
                            &grant.updated_at,
                            &grant.created_by,
                        ],
                    )
                    .await
                    .map_err(unavailable)?
                else {
                    return Ok(false);
                };
                let status = if actor.is_some() {
                    "revoked"
                } else if stored_time(&row, "expires_at")?.is_some_and(|expiry| expiry <= clock)
                    || stored_time(&row, "reconnect_deadline_at")?
                        .is_some_and(|expiry| expiry <= clock)
                {
                    "expired"
                } else {
                    return Ok(false);
                };
                if !update_state_on(
                    tx,
                    workspace,
                    &grant.grant_id,
                    &grant.workdir_id,
                    &grant.provider_instance_id,
                    generation,
                    status,
                    now,
                    None,
                )
                .await?
                {
                    return Err(Error::RegistryInconsistency(
                        "External Workdir fence changed under lock".into(),
                    ));
                }
                update_registry_status_on(
                    tx,
                    workspace,
                    &grant.grant_id,
                    &grant.workdir_id,
                    "unknown",
                    now,
                )
                .await?;
                Ok(true)
            })
            .await
    }

    pub(crate) async fn close_external_workdir_provider(
        &self,
        owner: &ExternalProviderOwnership,
        grant: &ExternalWorkdirGrantRecord,
        generation: u64,
        status: &str,
        updated_at: &str,
    ) -> Result<bool> {
        owner.check_grant(grant)?;
        if !matches!(status, "offline" | "revoked" | "expired") {
            return Err(Error::InvalidInput(
                "External Workdir state update requires offline, revoked or expired".into(),
            ));
        }
        let generation = positive_generation(generation)?;
        let reconnect = (status == "offline")
            .then(|| reconnect_deadline(parse_clock(updated_at)?))
            .transpose()?;
        let workspace = &grant.workspace_id;
        owner
            .transact(async |tx| {
                lock_workdir(tx, workspace, &grant.workdir_id).await?;
                if tx.query_opt(
                    "SELECT 1 FROM external_workdir_grants WHERE workspace_id=$1 AND grant_id=$2
                       AND workdir_id=$3 AND provider_instance_id=$4 AND generation=$5
                       AND created_by=$6 AND status='online' FOR UPDATE",
                    &[workspace,&grant.grant_id,&grant.workdir_id,&grant.provider_instance_id,&generation,&grant.created_by],
                ).await.map_err(unavailable)?.is_none() {
                    return Ok(false);
                }
                if !update_state_on(
                    tx,
                    workspace,
                    &grant.grant_id,
                    &grant.workdir_id,
                    &grant.provider_instance_id,
                    generation,
                    status,
                    updated_at,
                    reconnect.as_deref(),
                )
                .await?
                {
                    return Ok(false);
                }
                update_registry_status_on(
                    tx,
                    workspace,
                    &grant.grant_id,
                    &grant.workdir_id,
                    "unknown",
                    updated_at,
                )
                .await?;
                Ok(true)
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_external_workdir_audit(
        &self,
        workspace: &str,
        actor_kind: &str,
        actor_key: &str,
        action: &str,
        grant: &str,
        operation_id: Option<&str>,
        outcome: &str,
        summary: &str,
        created_at: &str,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                write_audit_on(
                    tx,
                    workspace,
                    actor_kind,
                    actor_key,
                    action,
                    grant,
                    operation_id,
                    outcome,
                    summary,
                    created_at,
                )
                .await
            })
            .await
    }

    pub(crate) async fn record_external_workdir_connection_observation(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        connection_generation: u64,
        reason: ExternalWorkdirConnectionClosedReason,
        failures: Option<&str>,
        now: &str,
    ) -> Result<bool> {
        let generation = positive_generation(connection_generation)?;
        if connection_generation != grant.generation
            && grant.generation.checked_add(1) != Some(connection_generation)
        {
            return Ok(false);
        }
        if failures.is_some_and(|raw| raw.len() > 262_144) {
            return Err(Error::InvalidInput(
                "External Workdir connection evidence exceeds its storage bound".into(),
            ));
        }
        let observed_generation = positive_generation(grant.generation)?;
        let reason_value = serde_json::to_value(reason).expect("closed reason serialization");
        let reason = reason_value.as_str().expect("closed reason string");
        self.pool().transact(async |tx| {
            lock_workdir(tx, &grant.workspace_id, &grant.workdir_id).await?;
            // Close evidence belongs to the accepted connection generation, or to
            // an offline grant whose observed next-generation activation failed.
            let params: [&(dyn ToSql + Sync); 9] = [
                &grant.workspace_id,&grant.grant_id,&grant.workdir_id,&grant.provider_instance_id,
                &generation,&reason,&failures,&now,&observed_generation,
            ];
            let recorded = tx.execute(
                "INSERT INTO external_workdir_connection_observations
                    (workspace_id,grant_id,provider_instance_id,grant_generation,connection_generation,closed_reason,failures_json,observed_at)
                 SELECT workspace_id,grant_id,provider_instance_id,generation,$5,$6,$7,$8
                 FROM external_workdir_grants
                 WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3 AND provider_instance_id=$4
                   AND (generation=$5 OR (status='offline' AND generation=$5::bigint-1
                     AND generation=$9 AND $6='activation_failed'))
                 FOR SHARE",
                &params,
            ).await.map_err(unavailable)?;
            if recorded != 0 {
                return Ok(true);
            }
            // A late socket close can append to an exact retired receipt but
            // cannot undo retirement or belong to a proposed generation.
            let recorded = tx.execute(
                "UPDATE external_workdir_cleanup_receipts
                 SET connection_history_json=(connection_history_json::jsonb || jsonb_build_array(jsonb_build_object(
                     'grant_generation',$5::bigint,'connection_generation',$5::bigint,'closed_reason',$6::text,
                     'failures_json',$7::text,'observed_at',$8::text)))::text
                 WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3
                   AND cleanup_document::jsonb #>> '{request,provider_instance_id}' = $4
                   AND cleanup_document::jsonb #> '{request,grant_generation}' = to_jsonb($5::bigint)
                   AND jsonb_typeof(connection_history_json::jsonb)='array'",
                &params[..8],
            ).await.map_err(unavailable)?;
            Ok(recorded != 0)
        }).await
    }
}

fn read_grant(row: &Row) -> Result<ExternalWorkdirGrantRecord> {
    let generation = row.try_get::<_, i64>("generation").map_err(unavailable)?;
    let generation = u64::try_from(generation)
        .map_err(|_| Error::RegistryInconsistency("Invalid External Workdir generation".into()))?;
    Ok(ExternalWorkdirGrantRecord {
        grant_id: row.try_get("grant_id").map_err(unavailable)?,
        workspace_id: row.try_get("workspace_id").map_err(unavailable)?,
        workdir_id: row.try_get("workdir_id").map_err(unavailable)?,
        provider_instance_id: row.try_get("provider_instance_id").map_err(unavailable)?,
        display_name: row.try_get("display_name").map_err(unavailable)?,
        permissions: row.try_get("permissions").map_err(unavailable)?,
        created_by: row.try_get("created_by").map_err(unavailable)?,
        created_at: row.try_get("created_at").map_err(unavailable)?,
        expires_at: row.try_get("expires_at").map_err(unavailable)?,
        generation,
        status: row.try_get("status").map_err(unavailable)?,
        updated_at: row.try_get("updated_at").map_err(unavailable)?,
        session_credential_digest: row
            .try_get("session_credential_digest")
            .map_err(unavailable)?,
        reconnect_deadline_at: row.try_get("reconnect_deadline_at").map_err(unavailable)?,
    })
}

fn positive_generation(value: u64) -> Result<i64> {
    i64::try_from(value)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| Error::InvalidInput("External Workdir generation is out of range".into()))
}

fn parse_clock(value: &str) -> Result<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(value)
        .map_err(|_| Error::InvalidInput("Invalid External Workdir timestamp".into()))
}

// Compare stored timestamp instants without truncating the provider clock to
// SQL timestamp precision or ordering differently encoded offsets as text.
fn stored_time(row: &Row, column: &str) -> Result<Option<DateTime<FixedOffset>>> {
    row.try_get::<_, Option<&str>>(column)
        .map_err(unavailable)?
        .map(|raw| {
            DateTime::parse_from_rfc3339(raw).map_err(|_| {
                Error::RegistryInconsistency("Invalid stored External Workdir timestamp".into())
            })
        })
        .transpose()
}

fn reconnect_deadline(now: DateTime<FixedOffset>) -> Result<String> {
    let grace =
        chrono::Duration::seconds(workdir::external::EXTERNAL_WORKDIR_RECONNECT_GRACE_SECS as i64);
    let deadline = now
        .checked_add_signed(grace)
        .ok_or_else(|| Error::InvalidInput("External Workdir deadline overflow".into()))?;
    Ok(deadline
        .with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Nanos, true))
}

fn ownership_audit_summary(grant: &ExternalWorkdirGrantRecord, generation: i64) -> String {
    format!(
        "workdir_id={} generation={generation} ownership=postgres_session_v1",
        grant.workdir_id
    )
}

async fn update_registry_status_on(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &str,
    workdir: &str,
    status: &str,
    now: &str,
) -> Result<()> {
    let changed = tx.execute(
        "UPDATE workdir_registry SET materialization_status=$4,updated_at=$5
         WHERE workspace_id=$1 AND workdir_id=$2 AND external_grant_id=$3 AND source_kind='external_grant'",
        &[&workspace,&workdir,&grant,&status,&now],
    ).await.map_err(unavailable)?;
    if changed != 1 {
        return Err(Error::RegistryInconsistency(
            "External Workdir registration no longer matches the grant".into(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn update_state_on(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &str,
    workdir: &str,
    provider: &str,
    generation: i64,
    status: &str,
    now: &str,
    reconnect: Option<&str>,
) -> Result<bool> {
    let changed = tx.execute(
        "UPDATE external_workdir_grants
         SET status=$6,updated_at=$7,
             reconnect_deadline_at=CASE WHEN $6='offline' AND status='online'
                 THEN COALESCE(reconnect_deadline_at,$8) ELSE reconnect_deadline_at END,
             cleanup_state=CASE WHEN $6 IN ('revoked','expired') THEN 'pending' ELSE cleanup_state END,
             cleanup_error=CASE WHEN $6 IN ('revoked','expired') THEN NULL ELSE cleanup_error END,
             cleanup_updated_at=CASE WHEN $6 IN ('revoked','expired') THEN $7 ELSE cleanup_updated_at END
         WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3 AND provider_instance_id=$4
           AND generation=$5 AND status NOT IN ('revoked','expired')",
        &[&workspace,&grant,&workdir,&provider,&generation,&status,&now,&reconnect],
    ).await.map_err(unavailable)? != 0;
    if changed && matches!(status, "revoked" | "expired") {
        install_fresh_fence_intent(tx, workspace, grant, now).await?;
    }
    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
async fn write_audit_on(
    tx: &Transaction<'_>,
    workspace: &str,
    actor_kind: &str,
    actor_key: &str,
    action: &str,
    grant: &str,
    operation_id: Option<&str>,
    outcome: &str,
    summary: &str,
    created_at: &str,
) -> Result<()> {
    if summary.len() > 500 || summary.chars().any(char::is_control) {
        return Err(Error::InvalidInput(
            "External Workdir audit summary is invalid".into(),
        ));
    }
    let id = format!("audit-{}", Uuid::now_v7());
    tx.execute(
        "INSERT INTO audit_events (
            workspace_id,audit_event_id,created_at,actor_kind,actor_key,actor_display,
            actor_source_kind,actor_source_key,action,target_kind,target_id,outcome,request_id,summary
         ) VALUES ($1,$2,$3,$4,$5,$5,NULL,NULL,$6,'external_workdir_grant',$7,$8,$9,$10)",
        &[&workspace,&id,&created_at,&actor_kind,&actor_key,&action,&grant,&outcome,&operation_id,&summary],
    ).await.map_err(unavailable)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker_source::runtime_request::{
        postgres::catalog::{CatalogEndpoint, OpenCatalog},
        postgres_tests::pg_fixture::PgFixture,
    };
    use tokio_postgres::config::Host;

    #[tokio::test]
    #[ignore = "requires the pinned PostgreSQL 17 distribution and a private socket fixture"]
    async fn provider_recovery_needs_session_absence_and_exact_generation() {
        const START: &str = "2026-01-01T00:00:00Z";
        const ACTIVE: &str = "2026-01-01T00:00:01Z";
        const RECOVERY: &str = "2026-01-01T00:00:02Z";
        const NEXT: &str = "2026-01-01T00:00:03Z";
        const END: &str = "2026-01-01T00:00:04Z";
        let mut fixture = PgFixture::start().await;
        let config = fixture.config();
        let [Host::Unix(socket_dir)] = config.get_hosts() else {
            panic!("fixture must have a private local socket");
        };
        let endpoint = || CatalogEndpoint {
            socket_dir,
            port: config.get_ports()[0],
            database: config.get_dbname().unwrap(),
            user: config.get_user().unwrap(),
            catalog_id: Uuid::from_u128(1),
        };
        let first = PostgresCatalog::open(endpoint(), OpenCatalog::InitializeEmpty)
            .await
            .unwrap();
        let second = PostgresCatalog::open(endpoint(), OpenCatalog::Existing)
            .await
            .unwrap();
        let db = PgSession::connect(&config).await.unwrap();
        db.client.batch_execute(&format!(
            "SET search_path=yoi_catalog,pg_temp;
             INSERT INTO accounts VALUES ('owner','user','fixture-owner','Owner','1','1'),
                                         ('creator','user','fixture-creator','Creator','1','1');
             INSERT INTO workspaces VALUES ('w','Workspace','active','1','1','owner');
             INSERT INTO workspace_members VALUES ('w','creator','fixture-membership');
             BEGIN;
             INSERT INTO external_workdir_grants
               (workspace_id,grant_id,workdir_id,provider_instance_id,display_name,permissions,created_by,
                generation,status,created_at,updated_at,session_credential_digest,reconnect_deadline_at,resource_owner)
             VALUES ('w','g','work','provider','External','read_only','creator',1,'pending',
                     '{START}','{START}','fixture-digest','2026-01-01T00:02:00Z','{NEVER_ATTACHED}'),
                    ('w','legacy','old-work','old-provider','Legacy','read_only','creator',1,'online',
                     '{START}','{START}','fixture-digest',NULL,NULL);
             INSERT INTO workdir_registry
               (workspace_id,workdir_id,source_kind,external_grant_id,materialization_status,cleanliness,created_at,updated_at)
             VALUES ('w','work','external_grant','g','unknown','unknown','{START}','{START}'),
                    ('w','old-work','external_grant','legacy','present','unknown','{START}','{START}');
             INSERT INTO worker_workdir_attachment_reservations VALUES ('w','work','reservation','{START}');
             COMMIT;",
        )).await.unwrap();

        let pending = first
            .get_external_workdir_grant("w", "g")
            .await
            .unwrap()
            .unwrap();
        let owner = first
            .try_external_provider_ownership(&pending)
            .await
            .unwrap()
            .unwrap();
        assert!(
            first
                .activate_external_workdir_grant(&owner, &pending, 1, ACTIVE)
                .await
                .unwrap()
        );
        let online = second
            .get_external_workdir_grant("w", "g")
            .await
            .unwrap()
            .unwrap();
        assert!(
            second
                .reconcile_external_workdir_provider(&online, RECOVERY)
                .await
                .unwrap()
                .owner_present()
        );
        assert!(
            second
                .try_external_provider_ownership(&online)
                .await
                .unwrap()
                .is_none()
        );
        let legacy = second
            .get_external_workdir_grant("w", "legacy")
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            second
                .reconcile_external_workdir_provider(&legacy, RECOVERY)
                .await
                .unwrap(),
            ProviderRecovery::Unchanged
        ));

        // Simulate abrupt loss of the private lock-owning backend, with the
        // original Rust object still available to attempt a stale close.
        let pid: i32 = owner
            .transact(async |tx| {
                tx.query_one("SELECT pg_backend_pid()", &[])
                    .await
                    .map_err(unavailable)?
                    .try_get(0)
                    .map_err(unavailable)
            })
            .await
            .unwrap();
        assert!(
            db.client
                .query_one("SELECT pg_terminate_backend($1,5000)", &[&pid])
                .await
                .unwrap()
                .get::<_, bool>(0)
        );
        assert!(
            second
                .reconcile_external_workdir_provider(&online, RECOVERY)
                .await
                .unwrap()
                .recovered()
        );
        assert!(matches!(
            second
                .reconcile_external_workdir_provider(&online, NEXT)
                .await
                .unwrap(),
            ProviderRecovery::Unchanged
        ));
        let offline = second
            .get_external_workdir_grant("w", "g")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (offline.status.as_str(), offline.generation),
            ("offline", 1)
        );
        assert_eq!(
            offline.reconnect_deadline_at,
            Some(reconnect_deadline(parse_clock(RECOVERY).unwrap()).unwrap())
        );
        let preserved = db.client.query_one(
            "SELECT r.materialization_status, a.reservation_id, g.resource_owner
             FROM workdir_registry r JOIN worker_workdir_attachment_reservations a
               USING (workspace_id,workdir_id) JOIN external_workdir_grants g USING (workspace_id,workdir_id)
             WHERE g.workspace_id='w' AND g.grant_id='g'", &[],
        ).await.unwrap();
        assert_eq!(preserved.get::<_, &str>(0), "unknown");
        assert_eq!(preserved.get::<_, &str>(1), "reservation");
        assert_eq!(preserved.get::<_, &str>(2), NEVER_ATTACHED);

        db.client
            .batch_execute(
                "DELETE FROM workspace_members WHERE workspace_id='w' AND account_id='creator'",
            )
            .await
            .unwrap();
        let denied = second
            .try_external_provider_ownership(&offline)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            second
                .activate_external_workdir_grant(&denied, &offline, 2, NEXT)
                .await,
            Err(Error::WorkspacePermissionDenied(_))
        ));
        db.client.batch_execute("INSERT INTO workspace_members VALUES ('w','creator','fixture-membership-restored')").await.unwrap();
        let successor = timeout_at(Instant::now() + Duration::from_secs(5), async {
            loop {
                if let Some(next) = second
                    .try_external_provider_ownership(&offline)
                    .await
                    .unwrap()
                {
                    break next;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            second
                .activate_external_workdir_grant(&successor, &offline, 2, NEXT)
                .await
                .unwrap()
        );
        assert!(
            first
                .close_external_workdir_provider(&owner, &pending, 1, "offline", END)
                .await
                .is_err()
        );
        let current = second
            .get_external_workdir_grant("w", "g")
            .await
            .unwrap()
            .unwrap();
        assert_eq!((current.status.as_str(), current.generation), ("online", 2));
        assert!(
            second
                .close_external_workdir_provider(&successor, &offline, 2, "offline", END)
                .await
                .unwrap()
        );
        let recovered = db
            .client
            .query_one(
                "SELECT count(*) FROM audit_events WHERE workspace_id='w' AND target_id='g'
               AND action='external_workdir_provider_owner_lost'",
                &[],
            )
            .await
            .unwrap()
            .get::<_, i64>(0);
        assert_eq!(recovered, 1);
        drop(successor);
        drop(db);
        fixture.stop();
    }
}
