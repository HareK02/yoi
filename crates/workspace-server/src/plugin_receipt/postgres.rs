//! PostgreSQL storage, not authorization. The Host must hold current invocation,
//! plan and result-read authority through the caller-owned transaction and its
//! commit. Service delivery uses separate methods under the consumer fence;
//! Tool effect methods never accept a Service invocation. No method opens a
//! connection, retries an unknown transaction outcome or dispatches external I/O.

use super::{
    EffectAdmission, HttpResult, InvocationRecord, SavedEffect, begin_input, bounded_outcome,
    conflict, decode, encode, expired, fail, host_error, invalid, valid_identity, validate_key,
    verify_begin_replay, verify_identity,
};
use crate::{Error, Result, plugin_plan::StoredPluginPlan};
use server_api::{PluginConsumer, PluginEffectObservation, PluginHostErrorCode};
use tokio_postgres::{Row, Transaction};

pub(crate) const SCHEMA_SQL: &str = include_str!("postgres.sql");

pub(crate) struct InvocationLedger<'a, 'db> {
    tx: &'a Transaction<'db>,
}

fn unavailable(_: tokio_postgres::Error) -> Error {
    // Driver errors may contain protected row data and configuration.
    Error::DbExecutorUnavailable
}

const INVOCATION: &str = "SELECT invocation_id, plan_id, installation_id, execution_json,
    consumer_json, expires_at_ms, cancelled, expired FROM plugin_invocations";

fn invocation_record(workspace: &str, row: &Row) -> Result<InvocationRecord> {
    Ok(InvocationRecord {
        workspace_id: workspace.into(),
        invocation_id: row.try_get("invocation_id").map_err(unavailable)?,
        plan_id: row.try_get("plan_id").map_err(unavailable)?,
        installation_id: row.try_get("installation_id").map_err(unavailable)?,
        execution: decode(row.try_get("execution_json").map_err(unavailable)?)?,
        consumer: decode(row.try_get("consumer_json").map_err(unavailable)?)?,
        expires_at_ms: row.try_get("expires_at_ms").map_err(unavailable)?,
        cancelled: row.try_get("cancelled").map_err(unavailable)?,
        expired: row.try_get("expired").map_err(unavailable)?,
        service_lease: None,
    })
}

fn not_found<T>() -> Result<T> {
    fail(
        PluginHostErrorCode::NotFound,
        PluginEffectObservation::NotDispatched,
    )
}

fn require_tool_call(consumer: &PluginConsumer, has_service_lease: bool) -> Result<()> {
    if matches!(consumer, PluginConsumer::ToolCall { .. }) && !has_service_lease {
        Ok(())
    } else {
        fail(
            PluginHostErrorCode::Denied,
            PluginEffectObservation::NotDispatched,
        )
    }
}

impl<'a, 'db> InvocationLedger<'a, 'db> {
    pub(crate) async fn new(tx: &'a Transaction<'db>) -> Result<Self> {
        // The namespace check needs a fresh statement snapshot after waiting on
        // the invocation lock. The Data owner must use this same transaction and
        // lock; at Repeatable Read it could miss a committed competing key.
        let isolation = tx
            .query_one("SELECT current_setting('transaction_isolation')", &[])
            .await
            .map_err(unavailable)?;
        if isolation.try_get::<_, &str>(0).map_err(unavailable)? != "read committed" {
            return Err(Error::DbExecutorUnavailable);
        }
        Ok(Self { tx })
    }

    pub(crate) async fn begin(
        &self,
        stored: &StoredPluginPlan,
        installation_id: &str,
        consumer: &PluginConsumer,
        now_ms: i64,
        retention_ms: i64,
    ) -> Result<InvocationRecord> {
        require_tool_call(consumer, false)?;
        self.begin_record(
            stored,
            installation_id,
            consumer,
            now_ms,
            retention_ms,
            false,
        )
        .await?
        .ok_or(Error::DbExecutorUnavailable)
    }

    /// Only for a newly selected Service head under its consumer fence. A
    /// matching archived ledger row never becomes native delivery provenance.
    pub(crate) async fn begin_fresh_service(
        &self,
        stored: &StoredPluginPlan,
        installation_id: &str,
        consumer: &PluginConsumer,
        now_ms: i64,
        retention_ms: i64,
    ) -> Result<Option<InvocationRecord>> {
        if !matches!(consumer, PluginConsumer::Consumer { .. }) {
            return invalid();
        }
        self.begin_record(
            stored,
            installation_id,
            consumer,
            now_ms,
            retention_ms,
            true,
        )
        .await
    }

    async fn begin_record(
        &self,
        stored: &StoredPluginPlan,
        installation_id: &str,
        consumer: &PluginConsumer,
        now_ms: i64,
        retention_ms: i64,
        fresh_only: bool,
    ) -> Result<Option<InvocationRecord>> {
        let (key, expires_at_ms) =
            begin_input(stored, installation_id, consumer, now_ms, retention_ms)?;
        let workspace = stored.plan.workspace_id();
        let execution = stored.plan.execution();
        let invocation_id = uuid::Uuid::now_v7().to_string();
        // Do not overwrite the deadline or immutable identity on a replay.
        let inserted = self.tx.execute(
            "INSERT INTO plugin_invocations(workspace_id, invocation_id, plan_id, plan_fingerprint,
                installation_id, runtime_id, worker_id, execution_json, consumer_key, consumer_json,
                created_at_ms, expires_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
             ON CONFLICT (workspace_id, runtime_id, worker_id, installation_id, consumer_key_digest)
                DO NOTHING",
            &[&workspace, &invocation_id, &stored.plan_id, &stored.fingerprint, &installation_id,
              &execution.runtime_id, &execution.worker_id, &encode(execution)?, &key,
              &encode(consumer)?, &now_ms, &expires_at_ms],
        ).await.map_err(unavailable)?;
        if fresh_only && inserted == 0 {
            return Ok(None);
        }
        // Separate statement so Read Committed sees a concurrent winning INSERT
        // after the uniqueness wait.
        let row = self
            .tx
            .query_one(
                "SELECT invocation_id, plan_id, installation_id, execution_json, consumer_json,
                expires_at_ms, cancelled, expired, consumer_key, plan_fingerprint
             FROM plugin_invocations WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3
               AND installation_id=$4 AND consumer_key_digest=sha256(convert_to($5, 'UTF8'))",
                &[
                    &workspace,
                    &execution.runtime_id,
                    &execution.worker_id,
                    &installation_id,
                    &key,
                ],
            )
            .await
            .map_err(unavailable)?;
        let saved_key: &str = row.try_get("consumer_key").map_err(unavailable)?;
        if saved_key != key {
            return conflict();
        }
        let record = invocation_record(workspace, &row)?;
        verify_begin_replay(
            &record,
            stored,
            consumer,
            row.try_get("plan_fingerprint").map_err(unavailable)?,
        )?;
        Ok(Some(record))
    }

    /// Lock the exact invocation named by a native delivery attempt. Does not
    /// issue a nested effect capability or accept a Tool invocation here.
    pub(crate) async fn lock_service_delivery(
        &self,
        stored: &StoredPluginPlan,
        installation: &str,
        consumer: &PluginConsumer,
        id: &str,
    ) -> Result<InvocationRecord> {
        if !matches!(consumer, PluginConsumer::Consumer { .. }) {
            return invalid();
        }
        let w = stored.plan.workspace_id();
        let row = self.tx.query_opt(
            "SELECT invocation_id,plan_id,installation_id,execution_json,consumer_json,
                    expires_at_ms,cancelled,expired,plan_fingerprint,consumer_key,runtime_id,worker_id
               FROM plugin_invocations WHERE workspace_id=$1 AND invocation_id=$2 FOR UPDATE",
            &[&w,&id],
        ).await.map_err(unavailable)?.ok_or(Error::DbExecutorUnavailable)?;
        let record = invocation_record(w, &row)?;
        verify_begin_replay(
            &record,
            stored,
            consumer,
            row.try_get("plan_fingerprint").map_err(unavailable)?,
        )?;
        if record.installation_id != installation
            || row
                .try_get::<_, &str>("consumer_key")
                .map_err(unavailable)?
                != super::consumer_key(consumer)?
            || row.try_get::<_, &str>("runtime_id").map_err(unavailable)?
                != record.execution.runtime_id
            || row.try_get::<_, &str>("worker_id").map_err(unavailable)?
                != record.execution.worker_id
        {
            return conflict();
        }
        Ok(record)
    }

    pub(crate) async fn service_effect_uncertain(
        &self,
        record: &InvocationRecord,
        now: i64,
    ) -> Result<bool> {
        if record.cancelled || record.expired || record.expires_at_ms <= now {
            return Ok(true);
        }
        self.tx.query_one(
            "SELECT EXISTS(SELECT 1 FROM plugin_effect_receipts WHERE workspace_id=$1 AND invocation_id=$2
               AND (state IN ('pending','expired') OR error_json::json->>'effect'='indeterminate'))",
            &[&record.workspace_id,&record.invocation_id],
        ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)
    }

    pub(crate) async fn lookup(&self, workspace: &str, id: &str) -> Result<InvocationRecord> {
        self.read_invocation(workspace, id, false).await
    }

    async fn read_invocation(
        &self,
        workspace: &str,
        id: &str,
        lock: bool,
    ) -> Result<InvocationRecord> {
        if !valid_identity(workspace, 512) || !valid_identity(id, 512) {
            return invalid();
        }
        let sql = format!(
            "{INVOCATION} WHERE workspace_id=$1 AND invocation_id=$2{}",
            if lock { " FOR UPDATE" } else { "" }
        );
        match self
            .tx
            .query_opt(&sql, &[&workspace, &id])
            .await
            .map_err(unavailable)?
        {
            Some(row) => invocation_record(workspace, &row),
            None => not_found(),
        }
    }

    /// Data mutation must acquire this same invocation lock before checking the
    /// shared operation-key namespace. A detached read is not a write fence.
    pub(crate) async fn lock_record(
        &self,
        supplied: &InvocationRecord,
    ) -> Result<InvocationRecord> {
        // The public authority wrapper binds the current plan, declarations
        // and Worker policy before calling the effect. The ledger itself also
        // requires the exact live attempt, not merely a supplied lease field.
        if let Some(lease) = &supplied.service_lease {
            let PluginConsumer::Consumer {
                consumer_id,
                event_id,
                export_name,
            } = &supplied.consumer
            else {
                return fail(
                    PluginHostErrorCode::Denied,
                    PluginEffectObservation::NotDispatched,
                );
            };
            if consumer_id != &lease.consumer_id {
                return conflict();
            }
            let denied = || {
                host_error(
                    PluginHostErrorCode::Denied,
                    PluginEffectObservation::NotDispatched,
                )
            };
            let row = self.tx.query_opt(
                "SELECT attempt FROM plugin_service_consumers
                 WHERE (workspace_id,consumer_id,runtime_id,worker_id,plan_id,installation_id,service_name)=
                       ($1,$2,$3,$4,$5,$6,$7)
                   AND current_event_id=$8 AND invocation_id=$9 AND lease_token=$10
                   AND pause_reason IS NULL AND current_sequence IS NOT NULL FOR UPDATE",
                &[&supplied.workspace_id, consumer_id, &supplied.execution.runtime_id, &supplied.execution.worker_id,
                  &supplied.plan_id, &supplied.installation_id, export_name, event_id, &supplied.invocation_id, &lease.lease_token],
            ).await.map_err(unavailable)?.ok_or_else(denied)?;
            let attempt: i32 = row.try_get(0).map_err(unavailable)?;
            // Use a fresh snapshot after the consumer lock, including after
            // waiting for the concurrent Complete that may have closed it.
            self.tx.query_opt(
                "SELECT 1 FROM plugin_service_delivery_attempts a JOIN plugin_service_consumers c
                   USING (workspace_id,consumer_id)
                 WHERE (a.workspace_id,a.consumer_id,a.event_id,a.invocation_id,a.attempt)=($1,$2,$3,$4,$5)
                   AND a.lease_digest=sha256(convert_to($6,'UTF8')) AND a.completion_fingerprint IS NULL
                   AND LEAST(c.lease_until_ms,c.next_attempt_ms)>plugin_service_now_ms()",
                &[&supplied.workspace_id, consumer_id, event_id, &supplied.invocation_id, &attempt, &lease.lease_token],
            ).await.map_err(unavailable)?.ok_or_else(denied)?;
        } else {
            require_tool_call(&supplied.consumer, false)?;
        }
        let mut saved = self
            .read_invocation(&supplied.workspace_id, &supplied.invocation_id, true)
            .await?;
        verify_identity(supplied, &saved)?;
        saved.service_lease.clone_from(&supplied.service_lease);
        Ok(saved)
    }

    async fn saved_effect(
        &self,
        record: &InvocationRecord,
        key: &str,
    ) -> Result<Option<(SavedEffect, bool)>> {
        let row = self.tx.query_opt(
            "SELECT fingerprint, state, response_status, response_headers, response_body, error_json,
                    native_admission FROM plugin_effect_receipts WHERE workspace_id=$1 AND invocation_id=$2 AND effect_key=$3",
            &[&record.workspace_id, &record.invocation_id, &key],
        ).await.map_err(unavailable)?;
        row.map(|row| {
            let status: Option<i32> = row.try_get(2).map_err(unavailable)?;
            let saved = SavedEffect {
                fingerprint: row.try_get(0).map_err(unavailable)?,
                state: row.try_get(1).map_err(unavailable)?,
                status: status
                    .map(u16::try_from)
                    .transpose()
                    .map_err(|_| Error::Store("invalid persisted Plugin response status".into()))?,
                headers: row.try_get(3).map_err(unavailable)?,
                body: row.try_get(4).map_err(unavailable)?,
                error: row.try_get(5).map_err(unavailable)?,
            };
            Ok((saved, row.try_get(6).map_err(unavailable)?))
        })
        .transpose()
    }

    /// Check the shared Data/HTTPS key namespace under the invocation lock.
    /// Pending and expired keys are spent even when no response is retained.
    pub(crate) async fn has_effect_key(
        &self,
        record: &InvocationRecord,
        key: &str,
    ) -> Result<bool> {
        let record = self.lock_record(record).await?;
        self.tx
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM plugin_effect_receipts
                 WHERE workspace_id=$1 AND invocation_id=$2 AND effect_key=$3)",
                &[&record.workspace_id, &record.invocation_id, &key],
            )
            .await
            .and_then(|row| row.try_get(0))
            .map_err(unavailable)
    }

    // Call under the invocation lock. A missing Data table is unavailable,
    // not an empty namespace.
    async fn require_http_key(&self, record: &InvocationRecord, key: &str) -> Result<()> {
        let found = self
            .tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM yoi_catalog.plugin_data_receipts
                WHERE workspace_id=$1 AND invocation_id=$2 AND operation_key=$3)",
                &[&record.workspace_id, &record.invocation_id, &key],
            )
            .await
            .map_err(unavailable)?
            .try_get::<_, bool>(0)
            .map_err(unavailable)?;
        if found {
            return conflict();
        }
        Ok(())
    }

    /// A first insert is only a reservation. `Dispatch` must remain local until
    /// commit is acknowledged; on commit failure/unknown, do not send or retry.
    pub(crate) async fn effect_admit(
        &self,
        supplied: &InvocationRecord,
        key: &str,
        fingerprint: &str,
        now_ms: impl FnOnce() -> i64,
    ) -> Result<EffectAdmission> {
        validate_key(key, fingerprint)?;
        let record = self.lock_record(supplied).await?;
        let now_ms = now_ms();
        if now_ms < 0 {
            return invalid();
        }
        if record.expired || now_ms >= record.expires_at_ms {
            return expired();
        }
        if record.cancelled {
            return fail(
                PluginHostErrorCode::Cancelled,
                PluginEffectObservation::Indeterminate,
            );
        }
        if let Some((saved, native_admission)) = self.saved_effect(&record, key).await? {
            if saved.fingerprint != fingerprint {
                return conflict();
            }
            if record.service_lease.is_some() && !native_admission {
                return fail(
                    PluginHostErrorCode::Indeterminate,
                    PluginEffectObservation::Indeterminate,
                );
            }
            return Ok(EffectAdmission::Replay(saved.result()?));
        }
        let unknown = host_error(
            PluginHostErrorCode::Indeterminate,
            PluginEffectObservation::Indeterminate,
        );
        self.require_http_key(&record, key).await?;
        let changed = self.tx.execute(
            "INSERT INTO plugin_effect_receipts(workspace_id, invocation_id, effect_key, fingerprint,
                admitted_at_ms, state, error_json, native_admission) VALUES($1,$2,$3,$4,$5,'pending',$6,TRUE)",
            &[&record.workspace_id, &record.invocation_id, &key, &fingerprint, &now_ms, &encode(&unknown)?],
        ).await.map_err(unavailable)?;
        if changed != 1 {
            return conflict();
        }
        Ok(EffectAdmission::Dispatch)
    }

    pub(crate) async fn effect_complete(
        &self,
        supplied: &InvocationRecord,
        key: &str,
        fingerprint: &str,
        result: &HttpResult,
    ) -> Result<()> {
        validate_key(key, fingerprint)?;
        let record = self.lock_record(supplied).await?;
        if record.expired {
            return expired();
        }
        let Some((saved, native_admission)) = self.saved_effect(&record, key).await? else {
            return not_found();
        };
        if saved.fingerprint != fingerprint {
            return conflict();
        }
        match saved.state.as_str() {
            "expired" => return expired(),
            "completed" => {
                return if saved.result()? == *result {
                    Ok(())
                } else {
                    conflict()
                };
            }
            _ => (),
        }
        if !native_admission {
            // This Server cannot observe completion of a dispatch made by the
            // retired owner. Keep its original indeterminate receipt intact.
            return fail(
                PluginHostErrorCode::Indeterminate,
                PluginEffectObservation::Indeterminate,
            );
        }
        let (status, headers, body, error) = bounded_outcome(result)?;
        self.require_http_key(&record, key).await?;
        let status = status.map(i32::from);
        let changed = self
            .tx
            .execute(
                "UPDATE plugin_effect_receipts SET state='completed', response_status=$4,
                response_headers=$5, response_body=$6, error_json=$7 WHERE workspace_id=$1
                AND invocation_id=$2 AND effect_key=$3 AND state='pending' AND fingerprint=$8 AND native_admission",
                &[
                    &record.workspace_id,
                    &record.invocation_id,
                    &key,
                    &status,
                    &headers,
                    &body,
                    &error,
                    &fingerprint,
                ],
            )
            .await
            .map_err(unavailable)?;
        if changed != 1 {
            return conflict();
        }
        Ok(())
    }

    pub(crate) async fn cancel(&self, supplied: &InvocationRecord) -> Result<()> {
        require_tool_call(&supplied.consumer, supplied.service_lease.is_some())?;
        let record = self.lock_record(supplied).await?;
        if !record.cancelled {
            self.tx.execute(
                "UPDATE plugin_invocations SET cancelled=TRUE WHERE workspace_id=$1 AND invocation_id=$2",
                &[&record.workspace_id, &record.invocation_id],
            ).await.map_err(unavailable)?;
        }
        Ok(())
    }

    /// Expire invocations and their bodies without dropping any tombstone.
    /// The Data schema redacts its receipt payloads on the same flag update.
    pub(crate) async fn prune(&self, workspace: &str, now_ms: i64) -> Result<u64> {
        if !valid_identity(workspace, 512) || now_ms < 0 {
            return invalid();
        }
        self.tx
            .execute(
                "WITH due AS (
                SELECT invocation_id FROM plugin_invocations WHERE workspace_id=$1
                    AND expires_at_ms <= $2 AND NOT expired ORDER BY invocation_id FOR UPDATE
             ) UPDATE plugin_invocations AS i SET expired=TRUE FROM due WHERE i.workspace_id=$1
                AND i.invocation_id=due.invocation_id",
                &[&workspace, &now_ms],
            )
            .await
            .map_err(unavailable)?;
        self.tx.execute(
            "UPDATE plugin_effect_receipts AS r SET state='expired', response_status=NULL,
                response_headers=NULL, response_body=NULL, error_json=NULL FROM plugin_invocations AS i
             WHERE r.workspace_id=$1 AND i.workspace_id=r.workspace_id AND i.invocation_id=r.invocation_id
               AND i.expired AND r.state <> 'expired'",
            &[&workspace],
        ).await.map_err(unavailable)
    }
}
