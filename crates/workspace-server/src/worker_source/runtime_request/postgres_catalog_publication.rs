//! PostgreSQL admission and retained evidence for automatic publication from a
//! newly saved approval. Provider observation is read-only; dispatch belongs to
//! the caller after the validation transaction has settled.

use std::{future::Future, sync::Arc};

use chrono::Utc;
use merge_request::{
    CommentEvent, MergeEvent, MergeRequest, MergeRequestError, MergeRequestReviewSubject,
    MergeRequestState, MergeRequestThreadEvent, PublicationBinding, ReviewDecision, ReviewEvent,
    WorkerIdentity, requirement_approval,
};
use server_api::{
    RepositorySourceKind,
    authorization::{OperationAuthorizationRequest, PermissionResource},
};
use tokio_postgres::Transaction;
use workdir::{WorkdirAttachmentAlias, WorkdirSessionCapability};
use worker_runtime::{
    catalog::{LogicalWorkdirAttachment, RepositoryRefObservation, WorkingDirectorySummary},
    identity::RuntimeWorkerRef,
};

use super::{
    catalog::PostgresCatalog,
    catalog_review::{fence_linked_mrs, review_workdirs},
    mr, mr_completion, mr_read,
    mr_source::SourceWorkdirs,
    mr_write, unavailable, workspace_bootstrap,
};
use crate::{
    Error, Result,
    store::{RepositoryRecord, WorkdirRegistrySource, WorkerWorkdirLinkRecord},
};

pub(crate) struct CatalogPublicationObservation {
    pub workspace_id: String,
    pub repository: RepositoryRecord,
    pub config_digest: String,
    pub worker: RuntimeWorkerRef,
    /// Canonical provider ref selectors, not object IDs.
    pub source_selector: String,
    pub target: String,
    pub approved_source: String,
    /// Admitted Repository Workdirs only; do not inspect another checkout.
    pub workdirs: SourceWorkdirs,
    /// Full managed logical plan for a read-only Runtime connection check.
    pub logical_attachments: Vec<LogicalWorkdirAttachment>,
}

/// A fresh, bound provider source observation. A moved source has no dispatch
/// evidence: it can refresh the source group but cannot authorize publication.
pub(crate) struct CatalogPublicationEvidence {
    source: RepositoryRefObservation,
    dispatch: Option<CatalogPublicationDispatchEvidence>,
}

/// Fresh target and live checkout selected from `workdirs`. The observer must
/// confirm the current connection and reject ambiguous checkout matches.
/// Retained registry cleanliness is not evidence.
struct CatalogPublicationDispatchEvidence {
    target: RepositoryRefObservation,
    link: WorkerWorkdirLinkRecord,
    checkout: WorkingDirectorySummary,
}

impl CatalogPublicationEvidence {
    pub(crate) fn source_moved(source: RepositoryRefObservation) -> Self {
        Self {
            source,
            dispatch: None,
        }
    }

    pub(crate) fn with_checkout(
        source: RepositoryRefObservation,
        target: RepositoryRefObservation,
        link: WorkerWorkdirLinkRecord,
        checkout: WorkingDirectorySummary,
    ) -> Self {
        Self {
            source,
            dispatch: Some(CatalogPublicationDispatchEvidence {
                target,
                link,
                checkout,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CatalogPublicationNoDispatch {
    ApprovalOrMrConflict,
    AuthorityUnavailable,
    ConnectionUnavailable,
    WorkdirAuthorityUnavailable,
    ConnectionChanged,
    WorkdirDirty,
    WorkdirRefMismatch,
    RepositoryUnavailable,
    RepositoryMismatch,
    SourceChanged,
    SourceObservationUnavailable,
    TargetObservationUnavailable,
    TicketTargetChanged,
    ValidationUnavailable,
    /// A sanitized static diagnostic from the trusted provider adapter, never
    /// raw Runtime data or an error message from storage.
    Provider(&'static str),
}

impl CatalogPublicationNoDispatch {
    pub(crate) fn diagnostic(self) -> &'static str {
        match self {
            Self::ApprovalOrMrConflict => "Not dispatched: approval or MR conflict",
            Self::AuthorityUnavailable => "Not dispatched: authority unavailable",
            Self::ConnectionUnavailable => "Not dispatched: no usable source connection",
            Self::WorkdirAuthorityUnavailable => "Not dispatched: Workdir authority unavailable",
            Self::ConnectionChanged => "Not dispatched: Workdir connection changed",
            Self::WorkdirDirty => "Not dispatched: source Workdir not confirmed clean",
            Self::WorkdirRefMismatch => "Not dispatched: source Workdir selector or HEAD mismatch",
            Self::RepositoryUnavailable => "Not dispatched: Repository unavailable",
            Self::RepositoryMismatch => "Not dispatched: repository mismatch",
            Self::SourceChanged => "Not dispatched: source changed",
            Self::SourceObservationUnavailable => "Not dispatched: source observation unavailable",
            Self::TargetObservationUnavailable => "Not dispatched: target observation unavailable",
            Self::TicketTargetChanged => "Not dispatched: Ticket no longer permits the target",
            Self::ValidationUnavailable => "Not dispatched: publication validation unavailable",
            Self::Provider(reason) => reason,
        }
    }
}

pub(crate) enum CatalogPublicationPreparation {
    /// A completed-MR requirements review never requests another publication.
    NotRequested,
    NotDispatched(CatalogPublicationNoDispatch),
    Ready(PreparedCatalogPublication),
}

pub(crate) struct PreparedCatalogPublication {
    pub binding: PublicationBinding,
    pub repository: RepositoryRecord,
    pub config_digest: String,
    ticket_content_digest: String,
}

use CatalogPublicationNoDispatch as NoDispatch;
use CatalogPublicationPreparation::{NotDispatched, NotRequested, Ready};

impl PostgresCatalog {
    /// Internal entry point for the just-saved approval only, not a resume or
    /// retry API. The Backend selects the Runtime binding and rereads the
    /// retained current Coder; the Reviewer bearer never admits dispatch.
    /// The caller owns provider/connection/target serialization through dispatch.
    /// `observe` runs under the catalog fences: use the supplied repository and
    /// digest, and do not reacquire those fences or dispatch from the callback.
    pub(crate) async fn prepare_catalog_mr_publication<F>(
        self: &Arc<Self>,
        ws: &str,
        id: &str,
        approval_event_id: &str,
        operation_id: &str,
        selected_runtime: &str,
        selected_binding: &str,
        observe: impl FnOnce(CatalogPublicationObservation) -> F + Send + 'static,
    ) -> CatalogPublicationPreparation
    where
        F: Future<Output = std::result::Result<CatalogPublicationEvidence, NoDispatch>> + Send,
    {
        // Classification only: present ownership, approval and every dispatch
        // preimage are reread under their respective locks below.
        let preliminary = self
            .pool()
            .transact(async |tx| mr_read::get(tx, ws, id).await)
            .await;
        let preliminary = match preliminary {
            Ok(mr) => mr,
            Err(error) => return NotDispatched(validation_failure(&error)),
        };
        if saved_approval(&preliminary, approval_event_id).is_none() {
            return NotDispatched(NoDispatch::ApprovalOrMrConflict);
        }
        if preliminary.state.is_completed() {
            return NotRequested;
        }
        if !matches!(preliminary.state, MergeRequestState::Integration { .. }) {
            return NotDispatched(NoDispatch::ApprovalOrMrConflict);
        }
        let Some(owner) = preliminary
            .current_worker()
            .and_then(|owner| owner.worker.as_ref())
            .filter(|worker| worker.runtime_id == selected_runtime)
        else {
            return NotDispatched(NoDispatch::AuthorityUnavailable);
        };
        let source = server_api::ServerRuntimeSource {
            runtime_id: owner.runtime_id.clone(),
            worker_id: Some(owner.worker_id.clone()),
            authentication_binding_id: selected_binding.into(),
        };
        if !valid_value(operation_id) {
            return NotDispatched(NoDispatch::ValidationUnavailable);
        }
        let Some(ticket) = preliminary.ticket_ids.first().cloned() else {
            return NotDispatched(NoDispatch::ApprovalOrMrConflict);
        };
        let (ws_owned, id, approval_event_id, operation_id) = (
            ws.to_owned(),
            id.to_owned(),
            approval_event_id.to_owned(),
            operation_id.to_owned(),
        );
        let result = self.with_mr_worker_identity(ws, source, move |tx, authority| Box::pin(async move {
            let ws = ws_owned.as_str();
            let authority = authority.ok_or_else(mr::denied)?;
            authority.require(&[OperationAuthorizationRequest {
                operation: "merge_request.publish".into(),
                resource: PermissionResource::MergeRequest {
                    workspace_id: ws.into(),
                    merge_request_id: id.clone(),
                },
            }]).await?;

            // Match other product MR/attachment writers' Worker -> Workdir ->
            // Ticket -> linked MRs lock order. The managed fence also denies
            // pending or unknown connection changes, not just missing links.
            let worker = authority.worker();
            let workdirs = match review_workdirs(tx, ws, worker).await {
                Ok(workdirs) => workdirs,
                Err(Error::DbExecutorUnavailable) => return Ok(NotDispatched(NoDispatch::ValidationUnavailable)),
                Err(_) => return Ok(NotDispatched(NoDispatch::ConnectionUnavailable)),
            };
            let records = fence_linked_mrs(tx, ws, &ticket).await?;
            let Some(current) = records.iter().find(|mr| mr.merge_request_id == id) else {
                return Ok(NotDispatched(NoDispatch::ApprovalOrMrConflict));
            };
            if current.state.is_completed() && saved_approval(current, &approval_event_id).is_some() {
                return Ok(NotRequested);
            }
            if !matches!(current.state, MergeRequestState::Integration { .. })
                || current.ticket_ids.first() != Some(&ticket)
            {
                return Ok(NotDispatched(NoDispatch::ApprovalOrMrConflict));
            }
            let Some(owner) = current.current_worker().filter(|owner| {
                owner.worker.as_ref().is_some_and(|identity| {
                    identity.runtime_id == worker.runtime_id && identity.worker_id == worker.worker_id
                })
            }) else {
                return Ok(NotDispatched(NoDispatch::AuthorityUnavailable));
            };
            let Some(approval) = saved_approval(current, &approval_event_id).filter(|approval| {
                current.effective_review(&approval.subject_ref)
                    .is_some_and(|effective| effective.event_id == approval.event_id)
            }) else {
                return Ok(NotDispatched(NoDispatch::ApprovalOrMrConflict));
            };
            let Some(source_selector) = current.selector_from.as_deref().and_then(canonical_branch) else {
                return Ok(NotDispatched(NoDispatch::SourceObservationUnavailable));
            };
            let Some(target_selector) = canonical_branch(&current.selector_to) else {
                return Ok(NotDispatched(NoDispatch::TargetObservationUnavailable));
            };

            let config_digest = workspace_bootstrap::read_config(tx, ws).await?.projection_digest;
            if tx.query_opt(
                "SELECT 1 FROM repositories WHERE workspace_id=$1 AND repository_id=$2 FOR SHARE",
                &[&ws, &current.repository_id],
            ).await.map_err(unavailable)?.is_none() {
                return Ok(NotDispatched(NoDispatch::RepositoryUnavailable));
            }
            let repository = mr::repository_for_mr(tx, current).await?;
            if repository.source.kind == RepositorySourceKind::Invalid {
                return Ok(NotDispatched(NoDispatch::RepositoryUnavailable));
            }
            if !has_write_target(tx, ws, &ticket, &repository.repository_key, &target_selector).await? {
                return Ok(NotDispatched(NoDispatch::TicketTargetChanged));
            }
            let digest = super::ticket_store::mr_ticket_digest(tx, ws, &ticket).await?;
            if !retained_snapshot_matches(tx, ws, current, &records, &digest, approval).await? {
                return Ok(NotDispatched(NoDispatch::ApprovalOrMrConflict));
            }

            let mut logical_attachments = Vec::new();
            let mut candidates = Vec::new();
            let mut denied_workdir = false;
            for (link, row) in workdirs {
                if !matches!(&row.source, WorkdirRegistrySource::WorkspaceConfig { .. }) {
                    let Ok(alias) = WorkdirAttachmentAlias::new(link.alias.clone()) else {
                        return Ok(NotDispatched(NoDispatch::ConnectionUnavailable));
                    };
                    logical_attachments.push(LogicalWorkdirAttachment {
                        alias,
                        working_directory_id: link.workdir_id.clone(),
                        capabilities: link.capabilities,
                    });
                }
                if row.materialization_status != "present" || !matches!(&row.source,
                    WorkdirRegistrySource::Repository { runtime_id, repository_id }
                    if runtime_id == &worker.runtime_id && repository_id == &repository.repository_id)
                {
                    continue;
                }
                if ![WorkdirSessionCapability::Command, WorkdirSessionCapability::Read, WorkdirSessionCapability::Write]
                    .into_iter().all(|cap| link.capabilities.supports(cap))
                {
                    denied_workdir = true;
                    continue;
                }
                let requests = ["bash.execute", "filesystem.read", "filesystem.write"].map(|operation| {
                    OperationAuthorizationRequest {
                        operation: operation.into(),
                        resource: PermissionResource::Workdir {
                            working_directory_id: link.workdir_id.clone(),
                            path: ".".into(),
                            recursive: true,
                        },
                    }
                });
                match authority.require(&requests).await {
                    Ok(()) => candidates.push((link, row)),
                    Err(Error::WorkspacePermissionDenied(_)) => denied_workdir = true,
                    Err(error) => return Err(error),
                }
            }
            if candidates.is_empty() {
                return Ok(NotDispatched(if denied_workdir {
                    NoDispatch::WorkdirAuthorityUnavailable
                } else {
                    NoDispatch::ConnectionUnavailable
                }));
            }
            let links: Vec<_> = candidates.iter().map(|(link, _)| link.clone()).collect();
            let evidence = match observe(CatalogPublicationObservation {
                workspace_id: ws.into(),
                repository: repository.clone(),
                config_digest: config_digest.clone(),
                worker: worker.clone(),
                source_selector: source_selector.clone(),
                target: target_selector.clone(),
                approved_source: approval.subject_ref.clone(),
                workdirs: candidates,
                logical_attachments,
            }).await {
                Ok(evidence) => evidence,
                Err(reason) => return Ok(NotDispatched(reason)),
            };
            let CatalogPublicationEvidence { source, dispatch } = evidence;
            if let Some(evidence) = &dispatch {
                if !links.contains(&evidence.link)
                    || evidence.checkout.working_directory_id != evidence.link.workdir_id
                {
                    return Ok(NotDispatched(NoDispatch::ConnectionChanged));
                }
                if evidence.target.repository_id != repository.repository_id
                    || evidence.target.source_fingerprint != repository.source_fingerprint
                    || evidence.checkout.repository_id != repository.repository_id
                {
                    return Ok(NotDispatched(NoDispatch::RepositoryMismatch));
                }
            }
            if source.repository_id != repository.repository_id
                || source.source_fingerprint != repository.source_fingerprint
            {
                return Ok(NotDispatched(NoDispatch::RepositoryMismatch));
            }
            if source.selector != source_selector || !valid_value(&source.resolved_ref) {
                return Ok(NotDispatched(NoDispatch::SourceObservationUnavailable));
            }
            let source_matches = source.resolved_ref == approval.subject_ref;
            if source_matches && dispatch.is_none() {
                return Ok(NotDispatched(NoDispatch::ValidationUnavailable));
            }
            // Capture source movement even when the new ref invalidates this
            // approved publication. The union of source siblings is fenced.
            mr_write::record_source_group(tx, ws, &repository.repository_id,
                current.selector_from.as_deref().unwrap_or(&source_selector), &source.resolved_ref, None).await?;
            let Some(CatalogPublicationDispatchEvidence { target, link, checkout }) =
                dispatch.filter(|_| source_matches)
            else {
                return Ok(NotDispatched(NoDispatch::SourceChanged));
            };
            if target.selector != target_selector || !valid_value(&target.resolved_ref) {
                return Ok(NotDispatched(NoDispatch::TargetObservationUnavailable));
            }
            if checkout.cleanliness.as_deref() != Some("clean") {
                return Ok(NotDispatched(NoDispatch::WorkdirDirty));
            }
            if checkout.current_selector.as_deref().and_then(canonical_branch).as_deref() != Some(source_selector.as_str())
                || checkout.current_ref.as_deref() != Some(approval.subject_ref.as_str())
            {
                return Ok(NotDispatched(NoDispatch::WorkdirRefMismatch));
            }

            let binding = PublicationBinding {
                workspace_id: ws.into(),
                merge_request_id: id,
                operation_id,
                repository_id: repository.repository_id.clone(),
                repository_source_fingerprint: repository.source_fingerprint.clone(),
                target: target_selector,
                source: source.resolved_ref,
                approval_event_id,
                owner_operation_id: owner.operation_id.clone(),
                worker: WorkerIdentity { runtime_id: worker.runtime_id.clone(), worker_id: worker.worker_id.clone() },
                working_directory_id: link.workdir_id,
                connection_id: link.connection_id,
                alias: link.alias,
                target_before: target.resolved_ref,
            };
            let ticket_content_digest = mr_completion::validate_publication(tx, &binding).await?;
            Ok(Ready(PreparedCatalogPublication { binding, repository, config_digest, ticket_content_digest }))
        })).await;
        result.unwrap_or_else(|error| NotDispatched(validation_failure(&error)))
    }

    /// Only after the caller confirms the exact dispatch response binding and
    /// target-after == approved source. This records evidence; it does not
    /// reauthorize a push or depend on post-dispatch Worker/connection liveness.
    pub(crate) async fn record_catalog_mr_confirmed_publication(
        &self,
        prepared: &PreparedCatalogPublication,
    ) -> Result<MergeEvent> {
        self.pool()
            .transact(async |tx| {
                mr_completion::record_confirmed_publication(
                    tx,
                    &prepared.binding,
                    &prepared.ticket_content_digest,
                    Utc::now(),
                )
                .await
            })
            .await
    }

    /// Backend-owned attention, separate from completion. Pass only a bounded,
    /// sanitized diagnostic, never raw provider or storage failure text.
    pub(crate) async fn record_catalog_mr_publication_problem(
        &self,
        ws: &str,
        id: &str,
        diagnostic: &str,
    ) -> Result<CommentEvent> {
        self.pool()
            .transact(async |tx| {
                mr_completion::record_publication_problem(tx, ws, id, diagnostic, Utc::now()).await
            })
            .await
    }
}

fn saved_approval<'a>(mr: &'a MergeRequest, event_id: &str) -> Option<&'a ReviewEvent> {
    mr.thread.iter().find_map(|event| match event {
        MergeRequestThreadEvent::Review(review)
            if review.event_id == event_id && review.decision == ReviewDecision::Approve =>
        {
            Some(review)
        }
        _ => None,
    })
}

async fn has_write_target(
    tx: &Transaction<'_>,
    ws: &str,
    ticket: &str,
    repository_key: &str,
    target: &str,
) -> Result<bool> {
    let branch = target.strip_prefix("refs/heads/").unwrap_or(target);
    tx.query_one(
        "SELECT EXISTS (SELECT 1 FROM typed_ticket_targets
         WHERE workspace_id=$1 AND ticket_id=$2 AND repository_key=$3 AND access='read_write'
           AND ref_selector IN ($4, $5))",
        &[&ws, &ticket, &repository_key, &target, &branch],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

// The addressed source is checked freshly by the callback. Compare the other
// linked MRs against their latest retained evidence while their rows and the
// Ticket are fenced. Completed members use their immutable integration result.
async fn retained_snapshot_matches(
    tx: &Transaction<'_>,
    ws: &str,
    mr: &MergeRequest,
    records: &[MergeRequest],
    digest: &str,
    approval: &ReviewEvent,
) -> Result<bool> {
    let mut subjects = Vec::with_capacity(records.len());
    for linked in records {
        let subject_ref = if linked.merge_request_id == mr.merge_request_id {
            approval.subject_ref.clone()
        } else if linked.state.is_completed() {
            let Ok(event) = linked.merged_result() else {
                return Ok(false);
            };
            event.approved_source_ref.clone()
        } else if linked.state.is_open() {
            let Some(row) = tx
                .query_opt(
                    "SELECT subject_ref FROM merge_request_source_observations
                 WHERE workspace_id=$1 AND merge_request_id=$2 ORDER BY sequence DESC LIMIT 1",
                    &[&ws, &linked.merge_request_id],
                )
                .await
                .map_err(unavailable)?
            else {
                return Ok(false);
            };
            row.try_get(0).map_err(unavailable)?
        } else {
            return Ok(false);
        };
        subjects.push(MergeRequestReviewSubject {
            merge_request_id: linked.merge_request_id.clone(),
            subject_ref,
        });
    }
    Ok(requirement_approval(records, digest, &subjects, Some(&approval.event_id)).is_ok())
}

fn valid_value(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

// Convert branch shorthand only. The read-only provider adapter validates Git
// ref format as well; no subprocess is required by the catalog itself.
fn canonical_branch(selector: &str) -> Option<String> {
    let branch = selector.strip_prefix("refs/heads/").unwrap_or(selector);
    if !valid_value(branch)
        || branch.chars().any(char::is_whitespace)
        || selector.starts_with('-')
        || (selector.starts_with("refs/") && branch == selector)
    {
        return None;
    }
    Some(format!("refs/heads/{branch}"))
}

fn validation_failure(error: &Error) -> NoDispatch {
    match error {
        Error::WorkspacePermissionDenied(_)
        | Error::MergeRequest(MergeRequestError::Unauthorized(_)) => {
            NoDispatch::AuthorityUnavailable
        }
        Error::MergeRequest(
            MergeRequestError::NotFound
            | MergeRequestError::NotReady(_)
            | MergeRequestError::Conflict(_),
        )
        | Error::Ticket(_) => NoDispatch::ApprovalOrMrConflict,
        Error::UnknownRepository(_) => NoDispatch::RepositoryUnavailable,
        _ => NoDispatch::ValidationUnavailable,
    }
}
