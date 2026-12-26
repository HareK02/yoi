//! Existing repository and external Workdirs in an isolated account Worker launch.
//!
//! SQLite commits the Worker registration and attachment links before Runtime
//! startup. The PG caller must do the same for these claims in the transaction
//! that *inserts* the launch reservation. A loaded reservation never authorizes a
//! new dispatch, and an unknown Runtime outcome must retain the link lifetimes.

use super::*;
use crate::{hosts::WorkspaceWorkerRuntime, worker_source::PostgresCatalog};
use std::collections::BTreeMap;
use workdir::WorkdirSessionCapabilities;

#[derive(Debug)]
pub(crate) struct PreparedWorkerWorkdir {
    claim: WorkingDirectoryAttachmentClaim,
    source: PreparedSource,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum PreparedSource {
    Repository(RepositoryRecord),
    External(ExternalWorkdirGrantRecord),
}

impl PreparedWorkerWorkdir {
    pub(crate) fn workdir_id(&self) -> &str {
        &self.claim.working_directory_id
    }

    pub(crate) fn repository_key(&self) -> Option<&str> {
        match &self.source {
            PreparedSource::Repository(repository) => Some(&repository.repository_key),
            PreparedSource::External(_) => None,
        }
    }

    pub(crate) fn external_grant(&self) -> Option<&ExternalWorkdirGrantRecord> {
        match &self.source {
            PreparedSource::External(grant) => Some(grant),
            PreparedSource::Repository(_) => None,
        }
    }

    /// Recheck under the Workdir lock in the transaction admitting the launch.
    /// `repository` is the current Workspace repository read by repository_key().
    pub(crate) fn revalidate(
        &self,
        worker: &WorkerRegistryRecord,
        workdir: &WorkdirRegistryRecord,
        repository: &RepositoryRecord,
    ) -> Result<()> {
        let PreparedSource::Repository(expected) = &self.source else {
            return Err(Error::RegistryInconsistency(
                "Repository launch source missing".into(),
            ));
        };
        if workdir.workspace_id != worker.workspace_id
            || workdir.workdir_id != self.workdir_id()
            || !matches!(&workdir.source, WorkdirRegistrySource::Repository { runtime_id, repository_id }
                if runtime_id == &worker.worker.runtime_id && repository_id == &expected.repository_id)
            || repository.workspace_id != worker.workspace_id
            || repository.repository_id != expected.repository_id
            || repository.repository_key != expected.repository_key
            || repository.source != expected.source
            || repository.source_fingerprint != expected.source_fingerprint
        {
            return Err(Error::WorkdirAttachmentConflict(
                "Repository Workdir identity or source changed before Worker dispatch".into(),
            ));
        }
        Ok(())
    }

    /// PG writes this with `finalize_reserved_worker_workdir_attachment_on`;
    /// that adapter, not the launch caller, allocates the connection identity.
    pub(crate) fn startup_link(&self, worker: &WorkerRegistryRecord) -> WorkerWorkdirLinkRecord {
        WorkerWorkdirLinkRecord {
            workspace_id: worker.workspace_id.clone(),
            worker: worker.worker.clone(),
            workdir_id: self.workdir_id().to_owned(),
            alias: self.claim.alias.to_string(),
            capabilities: self.claim.capabilities,
            linked_at: worker.created_at.clone(),
            unlinked_at: None,
            connection_id: String::new(),
        }
    }
}

/// Resolve only the shared browser spawn shape. This is observation, not
/// admission. Pass the result to the fresh-reservation transaction and copy the
/// claims into the actual spawn only if that transaction grants dispatch.
pub(super) async fn prepare_worker_workdirs(
    store: &PostgresCatalog,
    binding: &WorkspaceRuntimeBinding,
    runtime: &RemoteWorkerRuntime,
    account: &str,
    external: Option<&external_sharing::PostgresExternalSharing>,
    spawn: &WorkerSpawnRequest,
) -> ApiResult<Vec<PreparedWorkerWorkdir>> {
    if !spawn.workdir_attachment_requests.is_empty()
        || !spawn.resolved_workdir_attachment_requests.is_empty()
    {
        return Err(Error::InvalidInput(
            "Worker launch supports only existing Workdirs on this catalog".into(),
        )
        .into());
    }
    let claims = &spawn.resolved_workdir_attachments;
    validate_working_directory_claims_for_browser(claims)?;
    let workspace = binding.workspace_id.as_str();
    let runtime_id = binding.runtime_id.as_str();
    if runtime.runtime_id() != runtime_id {
        return Err(Error::WorkspacePermissionDenied(
            "Workdir preparation requires the selected Workspace Runtime".into(),
        )
        .into());
    }
    let mut prepared = Vec::with_capacity(claims.len());
    for claim in claims {
        let id = claim.working_directory_id.as_str();
        crate::store::validate_identifier("working_directory_id", id)?;
        // The existing remote detail client interpolates the ID into a path
        // segment. Do not send a malformed ID to either PostgreSQL or Runtime.
        if matches!(id, "." | "..")
            || !id.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
            })
        {
            return Err(Error::InvalidInput("invalid Working directory ID".into()).into());
        }
        let missing = || Error::RuntimeControlFailed {
            runtime_id: runtime_id.to_owned(),
            cause: protocol::control_failure::RuntimeControlCause::SpawnWorkdirMissing,
        };
        if let Some(record) = store
            .external_workdir_launch_registry(workspace, account, id)
            .await?
        {
            let grant_id = record.source.external_grant_id().ok_or_else(missing)?;
            if claim
                .relative_cwd
                .as_deref()
                .is_some_and(|cwd| !matches!(cwd.trim(), "" | "."))
            {
                return Err(Error::InvalidInput(
                    "External Workdir attachments use the provider session cwd".into(),
                )
                .into());
            }
            let (grant, live) = external
                .ok_or_else(missing)?
                .connected(workspace, grant_id, id)
                .await?;
            let mut claim = claim.clone();
            claim.provider = runtime_api::WorkdirAttachmentProvider::Workspace;
            claim.capabilities =
                external_workdir_capabilities(&grant.permissions)?.intersection(live.capabilities);
            prepared.push(PreparedWorkerWorkdir {
                claim,
                source: PreparedSource::External(grant),
            });
            continue;
        }
        let entry = store
            .repository_workdir_projection(workspace, account, id)
            .await?
            .ok_or_else(missing)?;
        let WorkdirRegistrySource::Repository {
            runtime_id: owner,
            repository_id,
        } = &entry.record.source
        else {
            return Err(missing().into());
        };
        if owner != runtime_id {
            return Err(settings_bad_request(
                "working_directory_runtime_mismatch",
                "Working directory is owned by a different Runtime",
            ));
        }
        let key = entry.repository_key.as_deref().ok_or_else(missing)?;
        let repository = store
            .workdir_repository_by_key(workspace, account, key)
            .await?;
        if &repository.repository_id != repository_id {
            return Err(Error::WorkdirAttachmentConflict(
                "Repository Workdir identity changed before Worker creation".into(),
            )
            .into());
        }
        // The SQLite spawn path obtains fresh repository access for SSH. This
        // catalog cannot issue it; a cached checkout is not a substitute.
        if repository.source.kind == server_api::RepositorySourceKind::Ssh {
            return Err(settings_bad_request(
                "working_directory_remote_repository_access_required",
                "SSH Repository access authority is unavailable",
            ));
        }
        let provider = runtime.clone();
        let workdir_id = id.to_owned();
        let reply =
            RemoteWorkerRuntime::run_workdir_on_host(&HostExecutors::shared().host()?, move || {
                Ok::<_, Error>(provider.working_directory(&workdir_id))
            })
            .await?;
        let current = reply.working_directory.ok_or_else(|| {
            ApiError::with_diagnostics(
                Error::RuntimeOperationFailed {
                    runtime_id: runtime_id.to_owned(),
                    code: "working_directory_observation_unavailable".into(),
                    message: "Could not validate the Runtime-owned Workdir".into(),
                },
                reply.diagnostics,
            )
        })?;
        let summary = current.summary;
        if summary.working_directory_id != id
            || &summary.repository_id != repository_id
            || summary.status != WorkingDirectoryStatusKind::Active
        {
            return Err(Error::WorkdirAttachmentConflict(
                "Runtime did not observe the requested active repository Workdir".into(),
            )
            .into());
        }
        // This is the existing repository source ceiling (not a Worker grant).
        // Runtime still validates relative_cwd on bind and enforces scope; every
        // Workspace-bound local session retains live signed Host authorization.
        let mut claim = claim.clone();
        claim.provider = runtime_api::WorkdirAttachmentProvider::Runtime;
        claim.capabilities = WorkdirSessionCapabilities::ALL;
        prepared.push(PreparedWorkerWorkdir {
            claim,
            source: PreparedSource::Repository(repository),
        });
    }
    Ok(prepared)
}

/// Use only on the fresh dispatch branch, with the plan admitted in its
/// reservation transaction. Leave all other launch fields untouched.
pub(super) fn apply_worker_workdirs(
    spawn: &mut WorkerSpawnRequest,
    prepared: &[PreparedWorkerWorkdir],
) -> Result<()> {
    let claims = &mut spawn.resolved_workdir_attachments;
    if claims.len() != prepared.len()
        || !claims.iter().zip(prepared).all(|(expected, item)| {
            expected.alias == item.claim.alias
                && expected.working_directory_id == item.claim.working_directory_id
                && expected.relative_cwd == item.claim.relative_cwd
        })
    {
        return Err(Error::WorkdirAttachmentConflict(
            "Worker launch Workdir selection differs from its admitted plan".into(),
        ));
    }
    *claims = prepared.iter().map(|item| item.claim.clone()).collect();
    Ok(())
}

/// A Runtime observation is useful only for an already admitted link. Keep the
/// alias for the catalog transaction, rather than matching on checkout ID alone.
#[derive(Debug)]
pub(crate) struct ObservedWorkerWorkdir {
    alias: workdir::WorkdirAttachmentAlias,
    observation: WorkdirRegistryRecord,
}

impl ObservedWorkerWorkdir {
    pub(crate) fn workdir_id(&self) -> &str {
        &self.observation.workdir_id
    }

    pub(crate) fn registry_update(
        &self,
        current: &WorkdirRegistryRecord,
    ) -> Result<WorkdirRegistryRecord> {
        let mut observation = self.observation.clone();
        if current.workspace_id != observation.workspace_id
            || current.workdir_id != observation.workdir_id
            || !matches!(&current.source, WorkdirRegistrySource::Repository { .. })
            || current.source.runtime_id() != observation.source.runtime_id()
        {
            return Err(Error::WorkdirAttachmentConflict(
                "Runtime observation does not match the registered repository Workdir".into(),
            ));
        }
        preserve_workdir_identity_for_corrupted_summary(&mut observation, Some(current));
        if current.source != observation.source {
            return Err(Error::WorkdirAttachmentConflict(
                "Runtime observation does not match the registered repository Workdir".into(),
            ));
        }
        Ok(observation)
    }
}

/// Check the entire active link set read under the Worker authority and
/// Workdir locks before refreshing any observations at completion.
pub(crate) fn verify_worker_workdir_startup_links(
    record: &WorkerRegistryRecord,
    observed: &[ObservedWorkerWorkdir],
    active: &[WorkerWorkdirLinkRecord],
    external: &[WorkerWorkdirLinkRecord],
) -> Result<()> {
    if observed.len() + external.len() != active.len()
        || external.iter().any(|preimage| {
            !active.iter().any(|link| {
                link.worker == preimage.worker
                    && link.workspace_id == preimage.workspace_id
                    && link.workdir_id == preimage.workdir_id
                    && link.alias == preimage.alias
                    && link.connection_id == preimage.connection_id
                    && link.capabilities == preimage.capabilities
                    && link.unlinked_at.is_none()
            })
        })
        || observed.iter().any(|item| {
            !active.iter().any(|link| {
                link.workspace_id == record.workspace_id
                    && link.worker == record.worker
                    && link.unlinked_at.is_none()
                    && link.alias == item.alias.as_str()
                    && link.workdir_id == item.workdir_id()
                    && link.capabilities == WorkdirSessionCapabilities::ALL
            })
        })
    {
        return Err(Error::WorkdirAttachmentConflict(
            "Worker startup links changed before creation completed".into(),
        ));
    }
    Ok(())
}

/// Compute observations for the same transaction as Worker create completion.
/// Only call after confirmed acceptance for this allocation (or the existing
/// acceptance-backed finalization replay). This never infers links from Runtime
/// output: the PG caller must compare with the active startup links and current
/// registrations under lock before refreshing any metadata.
pub(super) fn finalize_worker_workdirs(
    record: &WorkerRegistryRecord,
    requested: &[WorkingDirectoryAttachmentClaim],
    worker: &InternalWorkerSummary,
    external: &[WorkerWorkdirLinkRecord],
) -> Result<Vec<ObservedWorkerWorkdir>> {
    let mismatch = || {
        Error::WorkdirAttachmentConflict(
            "Runtime Worker attachments differ from the admitted Workdir selection".into(),
        )
    };
    if worker.worker != record.worker
        || worker.workspace.workspace_id.as_deref() != Some(record.workspace_id.as_str())
        || worker.workdir_attachments.len() != requested.len() - external.len().min(requested.len())
    {
        return Err(mismatch());
    }
    let mut expected = BTreeMap::new();
    for link in external {
        if !requested.iter().any(|claim| {
            claim.alias.as_str() == link.alias && claim.working_directory_id == link.workdir_id
        }) {
            return Err(mismatch());
        }
    }
    for claim in requested {
        if external
            .iter()
            .any(|link| link.alias == claim.alias.as_str())
        {
            continue;
        }
        if expected
            .insert(claim.alias.as_str(), claim.working_directory_id.as_str())
            .is_some()
        {
            return Err(mismatch());
        }
    }
    let mut observations = Vec::with_capacity(requested.len());
    for attachment in &worker.workdir_attachments {
        let summary = &attachment.working_directory.summary;
        if expected.remove(attachment.alias.as_str()) != Some(summary.working_directory_id.as_str())
        {
            return Err(mismatch());
        }
        observations.push(ObservedWorkerWorkdir {
            alias: attachment.alias.clone(),
            observation: repository_workdir_record_from_observation(
                &record.workspace_id,
                &record.worker.runtime_id,
                summary,
            ),
        });
    }
    Ok(observations)
}
