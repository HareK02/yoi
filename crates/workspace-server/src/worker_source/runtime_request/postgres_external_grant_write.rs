//! External Workdir lifecycle transactions. Lock Workspace authority (where
//! supplied), then Workdir identity, then any grant/receipt rows. Do not hold
//! these locks across provider or Runtime I/O.

use chrono::{DateTime, FixedOffset, SecondsFormat, Utc};
use server_api::{ExternalWorkdirConnectionClosedReason, RequestActor};
use tokio_postgres::{Row, Transaction, types::ToSql};
use uuid::Uuid;

use super::{
    catalog::PostgresCatalog,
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

    pub(crate) async fn activate_external_workdir_grant(
        &self,
        workspace: &str,
        grant: &str,
        creator: &str,
        provider: &str,
        generation: u64,
        updated_at: &str,
    ) -> Result<bool> {
        let generation = positive_generation(generation)?;
        let now = parse_clock(updated_at)?;
        self.pool().transact(async |tx| {
            require_access(tx, workspace, creator).await?;
            let Some(workdir) = lock_live_workdir(tx, workspace, grant).await? else {
                return Ok(false);
            };
            let Some(row) = tx.query_opt(
                "SELECT expires_at,reconnect_deadline_at FROM external_workdir_grants
                 WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3 AND provider_instance_id=$4
                   AND ((status='pending' AND generation=$5) OR (status='offline' AND generation=$5::bigint-1))
                   AND created_by=$6 AND session_credential_digest<>'' FOR UPDATE",
                &[&workspace,&grant,&workdir,&provider,&generation,&creator],
            ).await.map_err(unavailable)? else { return Ok(false); };
            let expires = stored_time(&row, "expires_at")?;
            let deadline = stored_time(&row, "reconnect_deadline_at")?;
            if !deadline.is_some_and(|deadline| deadline > now)
                || expires.is_some_and(|expires| expires <= now)
            {
                return Ok(false);
            }
            // Admission was checked on this exact grant row with its lock held.
            let changed = tx.execute(
                "UPDATE external_workdir_grants SET generation=$4,status='online',updated_at=$5,reconnect_deadline_at=NULL
                 WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3",
                &[&workspace,&grant,&workdir,&generation,&updated_at],
            ).await.map_err(unavailable)?;
            if changed != 1 {
                return Err(Error::RegistryInconsistency(
                    "External Workdir grant disappeared during activation".into(),
                ));
            }
            update_registry_status_on(tx, workspace, grant, &workdir, "present", updated_at).await?;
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

    pub(crate) async fn update_external_workdir_grant_state(
        &self,
        workspace: &str,
        grant: &str,
        provider: &str,
        generation: u64,
        status: &str,
        updated_at: &str,
    ) -> Result<bool> {
        if !matches!(status, "offline" | "revoked" | "expired") {
            return Err(Error::InvalidInput(
                "External Workdir state update requires offline, revoked or expired".into(),
            ));
        }
        let generation = positive_generation(generation)?;
        let reconnect = (status == "offline")
            .then(|| reconnect_deadline(parse_clock(updated_at)?))
            .transpose()?;
        self.pool()
            .transact(async |tx| {
                let Some(workdir) = lock_live_workdir(tx, workspace, grant).await? else {
                    return Ok(false);
                };
                if !update_state_on(
                    tx,
                    workspace,
                    grant,
                    &workdir,
                    provider,
                    generation,
                    status,
                    updated_at,
                    reconnect.as_deref(),
                )
                .await?
                {
                    return Ok(false);
                }
                update_registry_status_on(tx, workspace, grant, &workdir, "unknown", updated_at)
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

/// The initial read locates the advisory key, not authority. Every caller
/// must revalidate its exact identity/guard in a new statement after locking.
async fn lock_live_workdir(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &str,
) -> Result<Option<String>> {
    let row = tx
        .query_opt(
            "SELECT workdir_id FROM external_workdir_grants WHERE workspace_id=$1 AND grant_id=$2",
            &[&workspace, &grant],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let workdir: String = row.try_get(0).map_err(unavailable)?;
    lock_workdir(tx, workspace, &workdir).await?;
    Ok(Some(workdir))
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
