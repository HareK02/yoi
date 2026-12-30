//! The PostgreSQL side of Worker lifecycle delivery. Terminal facts are owned
//! by Runtime and bound to the immutable issuance endpoints of a spawn grant.
use super::{catalog::PostgresCatalog, unavailable};
use crate::{
    Error, Result,
    store::{
        WorkerControlGrantRecord, WorkerLifecycleEvent, WorkerLifecycleNotification,
        WorkerLifecycleScan,
    },
};
use tokio_postgres::{Row, Transaction};
use worker_runtime::identity::RuntimeWorkerRef;

fn decode_grant(row: &Row) -> Result<WorkerControlGrantRecord> {
    let permissions: String = row.try_get("permissions_json").map_err(unavailable)?;
    let get = |column| row.try_get::<_, String>(column).map_err(unavailable);
    Ok(WorkerControlGrantRecord {
        workspace_id: get("workspace_id")?,
        grant_id: get("grant_id")?,
        controller: RuntimeWorkerRef::new(
            get("controller_runtime_id")?,
            get("controller_worker_id")?,
        ),
        subject: RuntimeWorkerRef::new(get("subject_runtime_id")?, get("subject_worker_id")?),
        relation: get("relation")?,
        origin: get("origin")?,
        permissions: serde_json::from_str(&permissions)
            .map_err(|err| Error::Store(err.to_string()))?,
        operation_id: get("operation_id")?,
        created_at: get("created_at")?,
        revoked_at: row.try_get("revoked_at").map_err(unavailable)?,
    })
}

async fn capture(
    tx: &Transaction<'_>,
    workspace: &str,
    grant_id: &str,
    event: &WorkerLifecycleEvent,
) -> Result<WorkerLifecycleNotification> {
    let grant = tx
        .query_opt(
            "SELECT * FROM worker_control_grants WHERE workspace_id=$1 AND grant_id=$2
           AND relation='spawned' AND origin='worker_spawn' FOR SHARE",
            &[&workspace, &grant_id],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| Error::InvalidInput("Missing Worker lifecycle spawn grant".into()))?;
    let grant = decode_grant(&grant)?;
    let source = WorkerLifecycleNotification::from_event(&grant, event)?;
    let id = &source.delivery_id;
    let facts = serde_json::to_string(&source).map_err(|error| Error::Store(error.to_string()))?;
    let inserted = tx
        .query_opt(
            "INSERT INTO notification_sources
         (workspace_id,input_event_id,role,mr_owner_operation_id,kind,facts_json)
         VALUES ($1,$2,'worker_lifecycle','','worker_lifecycle',$3)
         ON CONFLICT (workspace_id,input_event_id) WHERE role='worker_lifecycle' DO NOTHING
         RETURNING sequence",
            &[&workspace, &id, &facts],
        )
        .await
        .map_err(unavailable)?;
    if let Some(inserted) = inserted {
        let sequence: i64 = inserted.try_get(0).map_err(unavailable)?;
        let (disposition, reason) = if grant.revoked_at.is_some() {
            ("suppress", "historical_only")
        } else {
            ("deliver", "attention")
        };
        tx.execute(
            "INSERT INTO notification_decisions (source_sequence,workspace_id,delivery_id,disposition,reason,purpose)
             VALUES ($1,$2,$3,$4,$5,'attention')",
            &[&sequence, &workspace, &id, &disposition, &reason],
        ).await.map_err(unavailable)?;
    } else {
        let saved = tx.query_opt(
            "SELECT s.facts_json FROM notification_sources s JOIN notification_decisions d
              ON s.sequence=d.source_sequence AND s.workspace_id=d.workspace_id AND s.input_event_id=d.delivery_id
              WHERE s.workspace_id=$1 AND s.input_event_id=$2 AND s.role='worker_lifecycle'",
            &[&workspace, &id],
        ).await.map_err(unavailable)?;
        let saved = saved
            .as_ref()
            .map(|row| row.try_get::<_, &str>(0))
            .transpose()
            .map_err(unavailable)?;
        if saved != Some(facts.as_str()) {
            return Err(Error::InvalidInput(
                "Worker lifecycle source identity reused with different facts or invalid decision"
                    .into(),
            ));
        }
    }
    Ok(source)
}

impl PostgresCatalog {
    pub(crate) async fn offer_worker_lifecycle_scans(
        &self,
        workspace: &str,
        runtime: &str,
        limit: i64,
    ) -> Result<Vec<WorkerLifecycleScan>> {
        self.pool().transact(async |tx| {
            // Only this scheduler's writes contend on this key; nothing holds
            // the transaction or lock during communication with Runtime.
            tx.query_one("SELECT pg_advisory_xact_lock(hashtextextended($1, 928011419))", &[&workspace])
                .await.map_err(unavailable)?;
            let rows = tx.query(
                "SELECT g.*,o.run_cursor_json,o.stop_after
                 FROM worker_control_grants g
                 JOIN worker_registry w ON (w.workspace_id,w.runtime_id,w.worker_id)=(g.workspace_id,g.subject_runtime_id,g.subject_worker_id)
                 JOIN legacy_worker_registry_observations s ON (s.workspace_id,s.runtime_id,s.worker_id)=(w.workspace_id,w.runtime_id,w.worker_id) AND s.availability='observed'
                 LEFT JOIN worker_lifecycle_scan_offers o ON (o.workspace_id,o.grant_id)=(g.workspace_id,g.grant_id)
                 WHERE g.workspace_id=$1 AND g.subject_runtime_id=$2
                   AND g.relation='spawned' AND g.origin='worker_spawn' AND g.revoked_at IS NULL
                 ORDER BY COALESCE(o.last_offered,0), g.grant_id COLLATE \"C\" LIMIT $3
                 FOR SHARE OF g",
                &[&workspace, &runtime, &limit.clamp(1, 100)],
            ).await.map_err(unavailable)?;
            if rows.is_empty() { return Ok(Vec::new()); }
            let tick: i64 = tx.query_one(
                "SELECT COALESCE(MAX(last_offered),0)+1 FROM worker_lifecycle_scan_offers WHERE workspace_id=$1",
                &[&workspace],
            ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
            let mut scans = Vec::with_capacity(rows.len());
            for row in rows {
                let grant = decode_grant(&row)?;
                tx.execute(
                    "INSERT INTO worker_lifecycle_scan_offers (workspace_id,grant_id,last_offered) VALUES ($1,$2,$3)
                     ON CONFLICT (workspace_id,grant_id) DO UPDATE SET last_offered=EXCLUDED.last_offered",
                    &[&workspace, &grant.grant_id, &tick],
                ).await.map_err(unavailable)?;
                scans.push(WorkerLifecycleScan {
                    grant,
                    run_cursor: row.try_get("run_cursor_json").map_err(unavailable)?,
                    stop_after: row.try_get("stop_after").map_err(unavailable)?,
                });
            }
            Ok(scans)
        }).await
    }

    pub(crate) async fn capture_lifecycle_event(
        &self,
        workspace: &str,
        grant_id: &str,
        event: &WorkerLifecycleEvent,
    ) -> Result<WorkerLifecycleNotification> {
        self.pool()
            .transact(async |tx| capture(tx, workspace, grant_id, event).await)
            .await
    }

    /// Call only after all terminal facts on the page have committed. Retain
    /// progress on loss of the Runtime or a stale scan from another owner.
    pub(crate) async fn checkpoint_lifecycle_scan(
        &self,
        scan: &WorkerLifecycleScan,
        run_cursor: Option<&str>,
        stop_after: Option<&str>,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                let changed = tx
                    .execute(
                        "UPDATE worker_lifecycle_scan_offers SET run_cursor_json=$5,stop_after=$6
                 WHERE workspace_id=$1 AND grant_id=$2 AND run_cursor_json IS NOT DISTINCT FROM $3
                   AND stop_after IS NOT DISTINCT FROM $4",
                        &[
                            &scan.grant.workspace_id,
                            &scan.grant.grant_id,
                            &scan.run_cursor,
                            &scan.stop_after,
                            &run_cursor,
                            &stop_after,
                        ],
                    )
                    .await
                    .map_err(unavailable)?;
                if changed != 1 {
                    return Err(Error::Store(
                        "Worker activity scan cursor changed concurrently".into(),
                    ));
                }
                Ok(())
            })
            .await
    }
}

use super::worker_observation::require_observation_binding;
use crate::store::{TicketWorkerNotificationTarget, WorkspaceRuntimeBinding};

impl PostgresCatalog {
    pub(crate) async fn pending_lifecycle_deliveries(
        &self,
        binding: &WorkspaceRuntimeBinding,
        limit: i64,
    ) -> Result<Vec<WorkerLifecycleNotification>> {
        self.pool().transact(async |tx| {
            require_observation_binding(tx, binding).await?;
            let workspace = &binding.workspace_id;
            tx.query_one("SELECT pg_advisory_xact_lock(hashtextextended($1, 928011420))", &[workspace])
                .await.map_err(unavailable)?;
            let rows = tx.query(
                "SELECT d.delivery_id,s.facts_json FROM notification_sources s
                 JOIN notification_decisions d ON (d.source_sequence,d.workspace_id,d.delivery_id)=(s.sequence,s.workspace_id,s.input_event_id)
                 WHERE s.workspace_id=$1 AND s.role='worker_lifecycle' AND d.disposition='deliver'
                   AND NOT EXISTS (SELECT 1 FROM worker_lifecycle_notification_acknowledgements a
                       WHERE (a.workspace_id,a.delivery_id)=(d.workspace_id,d.delivery_id))
                 ORDER BY d.last_offered,s.sequence LIMIT $2",
                &[workspace, &limit.clamp(1, 100)],
            ).await.map_err(unavailable)?;
            if rows.is_empty() { return Ok(Vec::new()); }
            let tick: i64 = tx.query_one(
                "SELECT COALESCE(MAX(d.last_offered),0)+1 FROM notification_decisions d
                 JOIN notification_sources s ON s.sequence=d.source_sequence
                 WHERE d.workspace_id=$1 AND s.role='worker_lifecycle'", &[workspace],
            ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
            let mut deliveries = Vec::with_capacity(rows.len());
            for row in rows {
                let id: String = row.try_get(0).map_err(unavailable)?;
                let facts: &str = row.try_get(1).map_err(unavailable)?;
                let source: WorkerLifecycleNotification = serde_json::from_str(facts).map_err(|err| Error::Store(err.to_string()))?;
                if source.delivery_id != id { return Err(Error::Store("Worker lifecycle delivery identity mismatch".into())); }
                tx.execute("UPDATE notification_decisions SET last_offered=$3 WHERE workspace_id=$1 AND delivery_id=$2",
                    &[workspace,&id,&tick]).await.map_err(unavailable)?;
                deliveries.push(source);
            }
            Ok(deliveries)
        }).await
    }

    /// The caller resolves and authorizes the current recipient independently.
    /// In particular, a retained Subject association is not authorization to
    /// deliver to an old body. Persist the exact authorized request before I/O.
    pub(crate) async fn prepare_lifecycle_delivery(
        &self,
        binding: &WorkspaceRuntimeBinding,
        source: &WorkerLifecycleNotification,
        content: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<Option<String>> {
        if content.is_empty() || content.len() > 8192 || content.contains('\0') {
            return Err(Error::InvalidInput(
                "Invalid lifecycle notification content".into(),
            ));
        }
        if target.worker.runtime_id != binding.runtime_id
            || target.authentication_binding_id != binding.binding_id
        {
            return Err(Error::InvalidInput(
                "Lifecycle target binding mismatch".into(),
            ));
        }
        self.pool().transact(async |tx| {
            require_observation_binding(tx, binding).await?;
            let workspace = &binding.workspace_id;
            let id = &source.delivery_id;
            let saved = tx.query_opt(
                "SELECT s.facts_json FROM notification_sources s
                 JOIN notification_decisions d ON (d.source_sequence,d.workspace_id,d.delivery_id)=(s.sequence,s.workspace_id,s.input_event_id)
                 WHERE s.workspace_id=$1 AND s.input_event_id=$2 AND s.role='worker_lifecycle'
                   AND d.disposition='deliver' FOR UPDATE OF d", &[workspace,&id],
            ).await.map_err(unavailable)?.ok_or_else(|| Error::InvalidInput("Missing lifecycle delivery decision".into()))?;
            let saved: &str = saved.try_get(0).map_err(unavailable)?;
            if saved != serde_json::to_string(source).map_err(|err| Error::Store(err.to_string()))? {
                return Err(Error::InvalidInput("Lifecycle notification source mismatch".into()));
            }
            let available = tx.query_opt(
                "SELECT 1 FROM worker_control_grants g
                 JOIN worker_registry w ON w.workspace_id=g.workspace_id AND w.runtime_id=$3 AND w.worker_id=$4
                 WHERE g.workspace_id=$1 AND g.grant_id=$2 AND g.relation='spawned' AND g.origin='worker_spawn'
                   AND g.revoked_at IS NULL AND g.permissions_json::jsonb ? 'observe'
                 FOR SHARE OF g,w",
                &[workspace, &source.grant_id, &target.worker.runtime_id, &target.worker.worker_id],
            ).await.map_err(unavailable)?.is_some();
            if !available { return Err(Error::InvalidInput("Lifecycle notification target or spawn relation unavailable".into())); }
            let target_json = serde_json::to_string(target).map_err(|err| Error::Store(err.to_string()))?;
            let previous = tx.query_opt(
                "SELECT r.content,r.target_json,a.delivery_id IS NOT NULL
                 FROM worker_lifecycle_notification_requests r
                 LEFT JOIN worker_lifecycle_notification_acknowledgements a USING (workspace_id,delivery_id)
                 WHERE r.workspace_id=$1 AND r.delivery_id=$2", &[workspace,&id],
            ).await.map_err(unavailable)?;
            if let Some(previous) = previous {
                if previous.try_get::<_, &str>(1).map_err(unavailable)? != target_json {
                    return Err(Error::InvalidInput("Lifecycle notification target changed after preparation".into()));
                }
                if previous.try_get::<_, bool>(2).map_err(unavailable)? { return Ok(None); }
                return Ok(Some(previous.try_get(0).map_err(unavailable)?));
            }
            tx.execute(
                "INSERT INTO worker_lifecycle_notification_requests (workspace_id,delivery_id,content,target_json) VALUES ($1,$2,$3,$4)",
                &[workspace,&id,&content,&target_json],
            ).await.map_err(unavailable)?;
            Ok(Some(content.to_owned()))
        }).await
    }

    /// Record only the acceptance of the pinned request. Receipt recording does
    /// not confer current authority or require the recipient to remain live.
    pub(crate) async fn ack_lifecycle_delivery(
        &self,
        workspace: &str,
        id: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<()> {
        self.pool().transact(async |tx| {
            let saved = tx.query_opt(
                "SELECT target_json FROM worker_lifecycle_notification_requests WHERE workspace_id=$1 AND delivery_id=$2 FOR SHARE",
                &[&workspace,&id],
            ).await.map_err(unavailable)?.ok_or_else(|| Error::InvalidInput("Missing prepared lifecycle notification".into()))?;
            let target_json = serde_json::to_string(target).map_err(|err| Error::Store(err.to_string()))?;
            if saved.try_get::<_, &str>(0).map_err(unavailable)? != target_json {
                return Err(Error::InvalidInput("Lifecycle notification acknowledgement target mismatch".into()));
            }
            tx.execute("INSERT INTO worker_lifecycle_notification_acknowledgements (workspace_id,delivery_id) VALUES ($1,$2) ON CONFLICT DO NOTHING",
                &[&workspace,&id]).await.map_err(unavailable)?;
            Ok(())
        }).await
    }
}
