//! Persist ordered RuntimeWorkers observations without changing Worker authority.

use std::collections::HashMap;
use worker_runtime::identity::RuntimeWorkerRef;

use protocol::subscription::{
    SubscriptionEventPayload, SubscriptionSnapshot, SubscriptionWorkerAvailability,
};

use super::{
    catalog::PostgresCatalog,
    unavailable,
    workdir::{require_access, require_selected_runtime_on},
};
use crate::{
    Error, Result,
    runtime_subscription::BrokerSubscriptionEvent,
    store::{
        WorkerRegistryProjectionRecord, WorkerRegistryRecord, WorkspaceRuntimeBinding,
        decode_worker_observation,
    },
};

impl PostgresCatalog {
    pub(crate) async fn list_worker_observations(
        &self,
        workspace: &str,
        account: &str,
        selected: Option<&WorkspaceRuntimeBinding>,
        limit: i64,
    ) -> Result<Vec<WorkerRegistryProjectionRecord>> {
        self.pool().transact(async |tx| {
            require_access(tx, workspace, account).await?;
            let selected = match selected.filter(|binding| binding.workspace_id == workspace) {
                Some(binding) => match require_selected_runtime_on(tx, binding).await {
                    Ok(()) => Some(binding.runtime_id.as_str()),
                    Err(Error::UnknownRuntime(_)) => None,
                    Err(error) => return Err(error),
                },
                None => None,
            };
            tx.query(r#"SELECT r.*, k.resource_key, o.availability, o.worker_json, o.observed_at
                FROM worker_registry r
                LEFT JOIN workspace_resource_keys k ON k.workspace_id=r.workspace_id
                    AND k.resource_kind='worker'
                    AND k.resource_id=upper(encode(convert_to(r.runtime_id, 'UTF8'), 'hex') || ':' ||
                        encode(convert_to(r.worker_id, 'UTF8'), 'hex'))
                LEFT JOIN worker_registry_observations o
                    ON (o.workspace_id,o.runtime_id,o.worker_id) = (r.workspace_id,r.runtime_id,r.worker_id)
                WHERE r.workspace_id=$1
                ORDER BY r.updated_at COLLATE "C" DESC, r.runtime_id COLLATE "C", r.worker_id COLLATE "C"
                LIMIT $2"#, &[&workspace, &limit]).await.map_err(unavailable)?.into_iter().map(|row| {
                let registry = WorkerRegistryRecord {
                    workspace_id: workspace.to_owned(),
                    worker: RuntimeWorkerRef::new(row.try_get::<_, String>("runtime_id").map_err(unavailable)?, row.try_get::<_, String>("worker_id").map_err(unavailable)?),
                    display_name: row.try_get("display_name").map_err(unavailable)?,
                    profile: row.try_get("profile").map_err(unavailable)?,
                    retention_state: row.try_get("retention_state").map_err(unavailable)?,
                    transcript_ref: row.try_get("transcript_ref").map_err(unavailable)?,
                    session_ref: row.try_get("session_ref").map_err(unavailable)?,
                    summary_ref: row.try_get("summary_ref").map_err(unavailable)?,
                    diagnostics_ref: row.try_get("diagnostics_ref").map_err(unavailable)?,
                    created_at: row.try_get("created_at").map_err(unavailable)?,
                    updated_at: row.try_get("updated_at").map_err(unavailable)?,
                };
                let resource_key: Option<String> = row.try_get("resource_key").map_err(unavailable)?;
                let availability: Option<String> = row.try_get("availability").map_err(unavailable)?;
                let observation = availability.map(|availability| {
                    // Preserve the historical sample without reporting it as current.
                    let availability = if selected == Some(registry.worker.runtime_id.as_str()) {
                        availability.as_str()
                    } else {
                        "unavailable"
                    };
                    decode_worker_observation(&registry, resource_key.as_deref(), availability,
                        row.try_get("worker_json").map_err(unavailable)?, row.try_get("observed_at").map_err(unavailable)?)
                }).transpose()?;
                Ok(WorkerRegistryProjectionRecord { registry, resource_key, observation, job: None })
            }).collect()
        }).await
    }

    /// Called sequentially for the selected binding's RuntimeWorkers subscription.
    /// A missing sample marks the targeted registry row(s) unavailable, not stopped.
    pub(crate) async fn apply_worker_registry_observation_event(
        &self,
        binding: &WorkspaceRuntimeBinding,
        event: BrokerSubscriptionEvent,
    ) -> Result<()> {
        let (only_worker, samples) = match &event {
            BrokerSubscriptionEvent::Snapshot {
                snapshot: SubscriptionSnapshot::Workers { workers },
                ..
            } => (None, workers.as_slice()),
            BrokerSubscriptionEvent::Event {
                payload: SubscriptionEventPayload::WorkerUpserted { worker },
            } => (
                Some(worker.worker_id.as_str()),
                std::slice::from_ref(worker),
            ),
            BrokerSubscriptionEvent::Event {
                payload: SubscriptionEventPayload::WorkerRemoved { worker_id, .. },
            } => (Some(worker_id.as_str()), &[][..]),
            BrokerSubscriptionEvent::Disconnected { .. }
            | BrokerSubscriptionEvent::Rejected { .. }
            | BrokerSubscriptionEvent::Closed { .. } => (None, &[][..]),
            _ => return Ok(()),
        };
        let observed_at = chrono::Utc::now().to_rfc3339();

        // Match SQLite's last sample per Worker ID; the connection, not the
        // payload's Runtime ID, determines the catalog identity.
        let samples: HashMap<_, _> = samples
            .iter()
            .map(|worker| (worker.worker_id.as_str(), worker))
            .collect();
        let mut ids = Vec::with_capacity(samples.len());
        let mut availability = Vec::with_capacity(samples.len());
        let mut json = Vec::with_capacity(samples.len());
        for (id, worker) in samples {
            let mut worker = worker.clone();
            worker.runtime_id = Some(binding.runtime_id.clone());
            let encoded = serde_json::to_string(&worker).map_err(|error| {
                Error::InvalidInput(format!("failed to encode Worker observation: {error}"))
            })?;
            ids.push(id);
            availability.push(match worker.availability {
                SubscriptionWorkerAvailability::Observed => "observed",
                SubscriptionWorkerAvailability::Unavailable => "unavailable",
            });
            json.push(encoded);
        }

        self.pool()
            .transact(async |tx| {
                require_selected_runtime_on(tx, binding).await?;
                // Drive the write from the catalog, ignoring orphan payloads.
                // Key-share locks serialize with concurrent deletion of the exact
                // registry rows; a later deletion cascades to their observations.
                // A NULL sample preserves stored JSON and the first unavailable
                // timestamp. An explicit sample refreshes both as in SQLite.
                tx.execute(
                    r#"INSERT INTO worker_registry_observations AS o
                           (workspace_id, runtime_id, worker_id, availability, worker_json, observed_at)
                       SELECT r.workspace_id, r.runtime_id, r.worker_id,
                              COALESCE(s.availability, 'unavailable'), s.worker_json, $7
                       FROM worker_registry r
                       LEFT JOIN unnest($4::text[], $5::text[], $6::text[])
                           AS s(worker_id, availability, worker_json) ON s.worker_id = r.worker_id
                       WHERE r.workspace_id = $1 AND r.runtime_id = $2
                         AND ($3::text IS NULL OR r.worker_id = $3)
                       ORDER BY r.worker_id
                       FOR KEY SHARE OF r
                       ON CONFLICT (workspace_id, runtime_id, worker_id) DO UPDATE SET
                           availability = excluded.availability,
                           worker_json = COALESCE(excluded.worker_json, o.worker_json),
                           observed_at = excluded.observed_at
                       WHERE excluded.worker_json IS NOT NULL OR o.availability <> 'unavailable'"#,
                    &[
                        &binding.workspace_id,
                        &binding.runtime_id,
                        &only_worker,
                        &ids,
                        &availability,
                        &json,
                        &observed_at,
                    ],
                )
                .await
                .map_err(unavailable)?;
                Ok(())
            })
            .await
    }
}
