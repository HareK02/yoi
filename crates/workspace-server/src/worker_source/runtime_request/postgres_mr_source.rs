//! Provider observations from authorized Ticket and linked-review views.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    time::Duration,
};

use merge_request::{MergeRequest, MergeRequestError};
use server_api::MergeRequestRefDiagnostic;
use tokio::time::{Instant, timeout_at};
use tokio_postgres::Transaction;

use super::{mr, mr_read, mr_write, unavailable, workspace_bootstrap};
use crate::{
    Error, Result,
    store::{
        RepositoryRecord, WorkdirRegistryRecord, WorkerWorkdirLinkRecord, WorkspaceRuntimeBinding,
    },
};

pub(crate) type SourceWorkdirs = Vec<(WorkerWorkdirLinkRecord, WorkdirRegistryRecord)>;

pub(crate) type SourceCheckout<T> = std::result::Result<T, ConfirmedCheckoutRejection>;

pub(crate) struct PublishedSourceCheck {
    pub subject_ref: String,
    pub checkout: SourceCheckout<()>,
}

/// A business refusal backed by an observed checkout on a confirmed connection.
/// Unknown authority, connection, checkout or storage is an outer error instead.
pub(crate) struct ConfirmedCheckoutRejection {
    pub runtime_id: String,
    pub diagnostic: worker_runtime::working_directory::WorkingDirectoryDiagnostic,
}

impl ConfirmedCheckoutRejection {
    pub(crate) fn into_error(self) -> Error {
        Error::RuntimeOperationFailed {
            runtime_id: self.runtime_id,
            code: self.diagnostic.code,
            message: self.diagnostic.message,
        }
    }
}

impl PublishedSourceCheck {
    /// The caller has fenced authority and this exact source group. Persist the
    /// published evidence independent of whether the checked checkout admits
    /// the operation. Storage errors never become evidence-only outcomes.
    pub(super) async fn record_in_group(
        self,
        tx: &Transaction<'_>,
        workspace: &str,
        repository: &str,
        selector: &str,
    ) -> Result<SourceCheckout<String>> {
        mr_write::record_source_group(tx, workspace, repository, selector, &self.subject_ref, None)
            .await?;
        Ok(self.checkout.map(|()| self.subject_ref))
    }
}

pub(super) type TicketSourceObservation = std::result::Result<String, MergeRequestRefDiagnostic>;

/// Observations scoped to an authorized read transaction. The cache shares
/// provider results across one page; successful observations are staged for
/// CAS capture only after all provider calls have finished.
pub(super) struct TicketSourceReads<'a> {
    binding: Option<&'a WorkspaceRuntimeBinding>,
    binding_is_current: Option<bool>,
    provider_deadline: Instant,
    config_digest: Option<String>,
    refs: HashMap<(String, String), TicketSourceObservation>,
    pending: BTreeMap<(String, String), PendingSource>,
}

struct PendingSource {
    origin_id: String,
    ticket_id: String,
    runtime_id: String,
    previous: mr_write::SourceHeads,
    subject: String,
}

impl<'a> TicketSourceReads<'a> {
    pub(super) fn new(binding: Option<&'a WorkspaceRuntimeBinding>, db_budget: Duration) -> Self {
        Self {
            binding,
            binding_is_current: None,
            // Reserve time for PostgreSQL rechecks and completion. Provider
            // timeout is unavailable evidence, not a database timeout.
            provider_deadline: Instant::now() + db_budget / 2,
            config_digest: None,
            refs: HashMap::new(),
            pending: BTreeMap::new(),
        }
    }

    pub(super) async fn read<F>(
        &mut self,
        tx: &Transaction<'_>,
        workspace: &str,
        ticket_id: &str,
        request: &MergeRequest,
        observe: &(impl Fn(RepositoryRecord, String, String) -> F + Sync),
    ) -> Result<Option<TicketSourceObservation>>
    where
        F: Future<Output = TicketSourceObservation> + Send,
    {
        let Some(selector) = request
            .selector_from
            .as_deref()
            .filter(|_| request.state.is_open())
        else {
            // The shared interpreter handles missing selectors and terminal states.
            return Ok(None);
        };
        let Some(binding) = self.binding.filter(|binding| {
            binding.workspace_id == workspace
                && binding.revoked_at.is_none()
                && request
                    .current_worker()
                    .and_then(|event| event.worker.as_ref())
                    .is_some_and(|worker| worker.runtime_id == binding.runtime_id)
        }) else {
            return Ok(None);
        };
        if request.workspace_id != workspace || !request.ticket_ids.iter().any(|id| id == ticket_id)
        {
            return Ok(Some(changed_source()));
        }
        let binding_is_current = match self.binding_is_current {
            Some(current) => current,
            None => {
                let current = tx
                    .query_opt(
                        "SELECT 1 FROM workspace_runtime_bindings
                         WHERE workspace_id=$1 AND runtime_id=$2 AND binding_id=$3
                           AND revoked_at IS NULL AND authentication_mode='workspace_identity'
                         FOR SHARE",
                        &[&workspace, &binding.runtime_id, &binding.binding_id],
                    )
                    .await
                    .map_err(unavailable)?
                    .is_some();
                self.binding_is_current = Some(current);
                current
            }
        };
        if !binding_is_current {
            return Ok(None);
        }

        let key = (request.repository_id.clone(), selector.to_owned());
        if let Some(cached) = self.refs.get(&key) {
            return Ok(Some(if same_mr_snapshot(tx, workspace, request).await? {
                cached.clone()
            } else {
                changed_source()
            }));
        }
        if Instant::now() >= self.provider_deadline {
            return Ok(Some(source_timeout()));
        }
        if tx
            .query_opt(
                "SELECT 1 FROM repositories WHERE workspace_id=$1 AND repository_id=$2 FOR SHARE",
                &[&workspace, &request.repository_id],
            )
            .await
            .map_err(unavailable)?
            .is_none()
        {
            return Ok(Some(changed_source()));
        }
        let repository = mr::repository_for_mr(tx, request).await?;
        let digest = match &self.config_digest {
            Some(digest) => digest.clone(),
            None => {
                let digest = workspace_bootstrap::read_config(tx, workspace)
                    .await?
                    .projection_digest;
                self.config_digest = Some(digest.clone());
                digest
            }
        };
        if !same_mr_snapshot(tx, workspace, request).await? {
            return Ok(Some(changed_source()));
        }
        let previous = mr_write::source_heads(tx, workspace, &key.0, &key.1).await?;
        let observation = if Instant::now() >= self.provider_deadline {
            source_timeout()
        } else {
            timeout_at(
                self.provider_deadline,
                observe(repository, digest, selector.to_owned()),
            )
            .await
            .unwrap_or_else(|_| source_timeout())
        };
        if let Ok(subject) = &observation {
            self.pending.insert(
                key.clone(),
                PendingSource {
                    origin_id: request.merge_request_id.clone(),
                    ticket_id: ticket_id.to_owned(),
                    runtime_id: binding.runtime_id.clone(),
                    previous,
                    subject: subject.clone(),
                },
            );
        }
        // A display snapshot cannot use new provider evidence if the MR
        // changed during the call. Persistence instead checks the source's
        // authority and each group member's observation head at the fence.
        if !same_mr_snapshot(tx, workspace, request).await? {
            return Ok(Some(changed_source()));
        }
        self.refs.insert(key, observation.clone());
        Ok(Some(observation))
    }

    /// Fence every group in one order, then compare the pre-provider sequence
    /// of each currently open member. Competing reads may return their own
    /// observation, but cannot append it after a newer saved observation.
    pub(super) async fn flush(self, tx: &Transaction<'_>, workspace: &str) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let (repositories, selectors): (Vec<_>, Vec<_>) = self.pending.keys().cloned().unzip();
        mr_write::lock_source_groups(tx, workspace, &repositories, &selectors).await?;
        mr_write::lock_source_group_rows(tx, workspace, &repositories, &selectors).await?;
        for ((repo, selector), pending) in self.pending {
            if pending
                .still_linked(tx, workspace, &repo, &selector)
                .await?
            {
                mr_write::record_source_group(
                    tx,
                    workspace,
                    &repo,
                    &selector,
                    &pending.subject,
                    Some(&pending.previous),
                )
                .await?;
            }
        }
        Ok(())
    }
}

impl PendingSource {
    async fn still_linked(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        repository: &str,
        selector: &str,
    ) -> Result<bool> {
        // The binding and repository were locked for share before the provider
        // read. Recheck the origin under the source fence, but do not let
        // comments or changes to review history discard provider evidence.
        Ok(load_mr(tx, workspace, &self.origin_id)
            .await?
            .is_some_and(|current| {
                current.state.is_open()
                    && current.repository_id == repository
                    && current.selector_from.as_deref() == Some(selector)
                    && current.ticket_ids.contains(&self.ticket_id)
                    && current
                        .current_worker()
                        .and_then(|event| event.worker.as_ref())
                        .is_some_and(|worker| worker.runtime_id == self.runtime_id)
            }))
    }
}

async fn same_mr_snapshot(
    tx: &Transaction<'_>,
    workspace: &str,
    expected: &MergeRequest,
) -> Result<bool> {
    Ok(load_mr(tx, workspace, &expected.merge_request_id)
        .await?
        .as_ref()
        == Some(expected))
}

async fn load_mr(tx: &Transaction<'_>, workspace: &str, id: &str) -> Result<Option<MergeRequest>> {
    match mr_read::get(tx, workspace, id).await {
        Ok(current) => Ok(Some(current)),
        Err(Error::MergeRequest(MergeRequestError::NotFound)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn changed_source() -> TicketSourceObservation {
    Err(MergeRequestRefDiagnostic {
        code: "source_ref_mr_mismatch".into(),
        message: "The linked Merge Request changed during source observation".into(),
    })
}

fn source_timeout() -> TicketSourceObservation {
    Err(MergeRequestRefDiagnostic {
        code: "source_ref_provider_timeout".into(),
        message: "Ticket source observation exceeded the provider deadline".into(),
    })
}
