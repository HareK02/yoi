//! Product orchestration for legacy manual Complete. Provider observations are
//! outside the authority transactions and never dispatch publication.

use std::{collections::BTreeMap, future::Future, sync::Arc};

use chrono::Utc;
use merge_request::{
    ConfirmedMergeRequestPublication, MergeEvent, MergeRequest, MergeRequestError,
    MergeRequestState, MergeRequestThreadEvent, WorkerIdentity,
};
use server_api::{
    CompleteMergeRequestRequest,
    authorization::{OperationAuthorizationRequest, PermissionResource},
};
use tokio_postgres::Transaction;
use worker_runtime::{catalog::RepositoryRefObservation, identity::RuntimeWorkerRef};

use super::{
    catalog::PostgresCatalog, mr, mr_authority::MrWorkerAuthority, mr_completion, mr_read,
    mr_write, unavailable, workspace_bootstrap,
};
use crate::{Error, Result, store::RepositoryRecord, worker_source::VerifiedRuntimeRequestSource};

const UNCONFIRMED: &str =
    "provider did not confirm that the MR target contains the approved source";
const SOURCE_CHANGED: &str = "MR source evidence changed during completion verification";

struct ObservationPlan {
    repository: RepositoryRecord,
    config_digest: String,
    from: String,
    to: String,
    // Include the latest sequence, not just the commit, to detect intervening
    // observations (even A -> B -> A) while the provider read was in flight.
    source_heads: BTreeMap<String, Option<i64>>,
}

enum Preflight {
    Replay(MergeEvent),
    Observe(ObservationPlan),
}

fn not_ready(message: &str) -> Error {
    MergeRequestError::NotReady(message.into()).into()
}

async fn require_operations(
    authority: Option<MrWorkerAuthority<'_, '_>>,
    ws: &str,
    id: &str,
) -> Result<RuntimeWorkerRef> {
    let authority = authority
        .ok_or_else(|| Error::WorkspacePermissionDenied("signed Worker required".into()))?;
    let resource = PermissionResource::MergeRequest {
        workspace_id: ws.into(),
        merge_request_id: id.into(),
    };
    authority
        .require(
            &["merge_request.complete", "merge_request.read"].map(|operation| {
                OperationAuthorizationRequest {
                    operation: operation.into(),
                    resource: resource.clone(),
                }
            }),
        )
        .await?;
    Ok(authority.worker().clone())
}

fn require_owner(
    mr: &MergeRequest,
    worker: &RuntimeWorkerRef,
    input: &CompleteMergeRequestRequest,
) -> Result<()> {
    let owner = mr
        .current_worker()
        .ok_or_else(|| not_ready("MR has no current Worker; assign explicitly"))?;
    let assigned = owner
        .worker
        .as_ref()
        .ok_or_else(|| not_ready("MR Worker assignment was released"))?;
    if owner.operation_id != input.expected_owner_operation_id
        || assigned.runtime_id != worker.runtime_id
        || assigned.worker_id != worker.worker_id
    {
        return Err(Error::WorkspacePermissionDenied(
            "completion MR ownership changed".into(),
        ));
    }
    Ok(())
}

fn approval_digest<'a>(mr: &'a MergeRequest, id: &str) -> Result<&'a str> {
    mr.thread
        .iter()
        .find_map(|event| match event {
            MergeRequestThreadEvent::Review(review) if review.event_id == id => {
                Some(review.ticket_content_digest.as_str())
            }
            _ => None,
        })
        .ok_or_else(|| Error::InvalidInput("completion approval was not found on this MR".into()))
}

async fn save(
    tx: &Transaction<'_>,
    mr: &MergeRequest,
    worker: RuntimeWorkerRef,
    input: &CompleteMergeRequestRequest,
    before: String,
    after: String,
) -> Result<MergeEvent> {
    mr_completion::record_verified_completion(
        tx,
        &ConfirmedMergeRequestPublication {
            workspace_id: mr.workspace_id.clone(),
            merge_request_id: mr.merge_request_id.clone(),
            operation_id: input.operation_id.clone(),
            repository_id: mr.repository_id.clone(),
            target: mr.selector_to.clone(),
            source: input.expected_source_ref.clone(),
            approval_event_id: input.approval_event_id.clone(),
            owner_operation_id: input.expected_owner_operation_id.clone(),
            worker: WorkerIdentity {
                runtime_id: worker.runtime_id,
                worker_id: worker.worker_id,
            },
            target_before: before,
            target_after: after,
        },
        approval_digest(mr, &input.approval_event_id)?,
        Utc::now(),
    )
    .await
}

async fn replay(
    tx: &Transaction<'_>,
    mr: &MergeRequest,
    worker: &RuntimeWorkerRef,
    input: &CompleteMergeRequestRequest,
) -> Result<Option<MergeEvent>> {
    let Some(event) = mr_completion::recorded_completion(mr, &input.operation_id) else {
        return Ok(None);
    };
    save(
        tx,
        mr,
        worker.clone(),
        input,
        event.target_ref_before.clone(),
        event.target_ref_after.clone(),
    )
    .await
    .map(Some)
}

impl ObservationPlan {
    async fn require_current(&self, tx: &Transaction<'_>, mr: &MergeRequest) -> Result<()> {
        if mr.repository_id != self.repository.repository_id
            || mr.selector_from.as_deref() != Some(self.from.as_str())
            || mr.selector_to != self.to
        {
            return Err(not_ready(
                "MR Repository or selectors changed during completion",
            ));
        }
        let digest = workspace_bootstrap::read_config(tx, &mr.workspace_id)
            .await?
            .projection_digest;
        // Pin the Repository through the effect, not just the config tree.
        let fingerprint: String = tx
            .query_opt(
                "SELECT source_fingerprint FROM repositories
                 WHERE workspace_id=$1 AND repository_id=$2 FOR SHARE",
                &[&mr.workspace_id, &mr.repository_id],
            )
            .await
            .map_err(unavailable)?
            .ok_or_else(|| not_ready("MR Repository is no longer configured"))?
            .try_get(0)
            .map_err(unavailable)?;
        if digest != self.config_digest || fingerprint != self.repository.source_fingerprint {
            return Err(not_ready(
                "MR Repository configuration changed during completion",
            ));
        }
        Ok(())
    }

    fn matches_repository(&self, observation: &RepositoryRefObservation) -> bool {
        observation.repository_id == self.repository.repository_id
            && observation.source_fingerprint == self.repository.source_fingerprint
    }
}

async fn source_heads(
    tx: &Transaction<'_>,
    mr: &MergeRequest,
    from: &str,
) -> Result<BTreeMap<String, Option<i64>>> {
    tx.query(
        "SELECT m.merge_request_id, (SELECT max(s.sequence) FROM merge_request_source_observations s
                  WHERE s.workspace_id=m.workspace_id AND s.merge_request_id=m.merge_request_id)
         FROM merge_requests m
         WHERE m.workspace_id=$1 AND m.repository_id=$2 AND m.selector_from=$3
           AND m.lifecycle::json ->> 'kind' IN ('implementation','integration')",
        &[&mr.workspace_id, &mr.repository_id, &from],
    )
    .await
    .map_err(unavailable)?
    .into_iter()
    .map(|row| Ok((row.try_get(0).map_err(unavailable)?, row.try_get(1).map_err(unavailable)?)))
    .collect()
}

async fn capture_source(
    tx: &Transaction<'_>,
    ws: &str,
    id: &str,
    worker: &RuntimeWorkerRef,
    input: &CompleteMergeRequestRequest,
    plan: &ObservationPlan,
    ref_seen: &str,
) -> Result<bool> {
    // Preserve the passive source observation for other open MRs on this
    // Repository selector. Take only MR locks in canonical order here; the
    // completion transaction takes the linked Ticket before its MR.
    let rows = tx
        .query(
            "SELECT merge_request_id FROM merge_requests
             WHERE workspace_id=$1 AND (merge_request_id=$2 OR (
                 repository_id=$3 AND selector_from=$4
                 AND lifecycle::json ->> 'kind' IN ('implementation','integration')))
             ORDER BY merge_request_id FOR NO KEY UPDATE",
            &[&ws, &id, &plan.repository.repository_id, &plan.from],
        )
        .await
        .map_err(unavailable)?;
    let current = mr_read::get(tx, ws, id).await?;
    require_owner(&current, worker, input)?;
    if mr_completion::recorded_completion(&current, &input.operation_id).is_some() {
        // Let the completion transaction validate the replay fingerprint.
        return Ok(false);
    }
    if !matches!(current.state, MergeRequestState::Integration { .. }) {
        return Err(not_ready("MR is not in integration"));
    }
    plan.require_current(tx, &current).await?;
    let live = source_heads(tx, &current, &plan.from).await?;
    let initial_head = live.get(id).ok_or_else(|| not_ready(SOURCE_CHANGED))?;
    if plan.source_heads.get(id) != Some(initial_head) {
        return Err(not_ready(SOURCE_CHANGED));
    }
    for row in rows {
        let other_id: String = row.try_get(0).map_err(unavailable)?;
        // Do not append a late observation over one saved while we were
        // waiting for the provider, or to an MR not in the original snapshot.
        if live
            .get(&other_id)
            .is_some_and(|head| plan.source_heads.get(&other_id) == Some(head))
        {
            let other = mr_read::get(tx, ws, &other_id).await?;
            mr_write::record_source(tx, &other, ref_seen).await?;
        }
    }
    Ok(true)
}

impl PostgresCatalog {
    pub(crate) async fn complete_catalog_mr<F>(
        self: &Arc<Self>,
        ws: &str,
        id: &str,
        source: &VerifiedRuntimeRequestSource,
        input: CompleteMergeRequestRequest,
        observe: impl Fn(RepositoryRecord, String, String, Option<String>) -> F + Send,
    ) -> Result<MergeEvent>
    where
        F: Future<Output = Result<RepositoryRefObservation>> + Send,
    {
        for value in [
            &input.operation_id,
            &input.expected_owner_operation_id,
            &input.approval_event_id,
            &input.expected_source_ref,
        ] {
            if value.trim().is_empty() || value.len() > 200 || value.chars().any(char::is_control) {
                return Err(Error::InvalidInput(
                    "completion expectations must be nonempty, bounded identifiers".into(),
                ));
            }
        }
        let coords = (ws.to_owned(), id.to_owned());
        let (workspace, mr_id) = coords.clone();
        let request = input.clone();
        let preflight = self
            .with_mr_authority(ws, Some(source), move |tx, authority| {
                Box::pin(async move {
                    let worker = require_operations(authority, &workspace, &mr_id).await?;
                    let current =
                        mr_completion::lock_publication_mr(tx, &workspace, &mr_id).await?;
                    require_owner(&current, &worker, &request)?;
                    if let Some(event) = replay(tx, &current, &worker, &request).await? {
                        return Ok(Preflight::Replay(event));
                    }
                    approval_digest(&current, &request.approval_event_id)?;
                    if !matches!(current.state, MergeRequestState::Integration { .. }) {
                        return Err(not_ready("MR is not in integration"));
                    }
                    let from = current
                        .selector_from
                        .clone()
                        .ok_or_else(|| Error::InvalidInput("MR source requires repair".into()))?;
                    let config_digest = workspace_bootstrap::read_config(tx, &workspace)
                        .await?
                        .projection_digest;
                    Ok(Preflight::Observe(ObservationPlan {
                        repository: mr::repository_for_mr(tx, &current).await?,
                        config_digest,
                        to: current.selector_to.clone(),
                        source_heads: source_heads(tx, &current, &from).await?,
                        from,
                    }))
                })
            })
            .await?;
        let plan = Arc::new(match preflight {
            Preflight::Replay(event) => return Ok(event),
            Preflight::Observe(plan) => plan,
        });

        let observed_source = observe(
            plan.repository.clone(),
            plan.config_digest.clone(),
            plan.from.clone(),
            None,
        )
        .await?;
        if !plan.matches_repository(&observed_source) {
            return Err(not_ready(UNCONFIRMED));
        }
        let ref_seen = observed_source.resolved_ref;
        let (workspace, mr_id) = coords.clone();
        let request = input.clone();
        let capture_plan = Arc::clone(&plan);
        let capture_ref = ref_seen.clone();
        let needs_target = self
            .with_mr_authority(ws, Some(source), move |tx, authority| {
                Box::pin(async move {
                    let worker = require_operations(authority, &workspace, &mr_id).await?;
                    capture_source(
                        tx,
                        &workspace,
                        &mr_id,
                        &worker,
                        &request,
                        &capture_plan,
                        &capture_ref,
                    )
                    .await
                })
            })
            .await?;

        let target = if needs_target {
            let target = observe(
                plan.repository.clone(),
                plan.config_digest.clone(),
                plan.to.clone(),
                Some(input.expected_source_ref.clone()),
            )
            .await?;
            if ref_seen != input.expected_source_ref
                || !plan.matches_repository(&target)
                || target.contained_commit.as_deref() != Some(input.expected_source_ref.as_str())
            {
                return Err(not_ready(UNCONFIRMED));
            }
            Some(target.resolved_ref)
        } else {
            None
        };

        let (workspace, mr_id) = coords;
        self.with_mr_authority(ws, Some(source), move |tx, authority| {
            Box::pin(async move {
                let worker = require_operations(authority, &workspace, &mr_id).await?;
                let current = mr_completion::lock_publication_mr(tx, &workspace, &mr_id).await?;
                require_owner(&current, &worker, &input)?;
                if let Some(event) = replay(tx, &current, &worker, &input).await? {
                    return Ok(event);
                }
                let target = target.ok_or_else(|| not_ready(UNCONFIRMED))?;
                plan.require_current(tx, &current).await?;
                mr_completion::require_manual_completion_source(
                    tx,
                    &current,
                    &input.expected_source_ref,
                )
                .await?;
                // Manual verification observes one target, which may be a
                // descendant of the approved source rather than that exact commit.
                save(tx, &current, worker, &input, target.clone(), target).await
            })
        })
        .await
    }
}
