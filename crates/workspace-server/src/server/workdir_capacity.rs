//! Read-only inventory observation, independent of Worker admission and attachment ownership.
//! A provider is selected only from the Workspace registry. No Worker is restored, no
//! attachment is borrowed/changed, and an offline External grant is never reactivated here.

use super::*;
use server_api::{WorkdirHttpApiError, WorkingDirectoryFilesystemCapacityResponse};
use workdir::{
    FilesystemCapacityRequest, FilesystemCapacityResult, WorkdirError, WorkdirFailureReason,
    WorkdirSession,
};

const DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

fn provider_error(error: WorkdirError) -> WorkdirHttpApiError {
    project_workdir_http_error(
        server_api::WorkdirOperationApiError::provider(WorkdirTransportError::from_workdir_error(
            &error,
        )),
        workdir::failure::WorkdirFailureOperation::FilesystemCapacity,
    )
}

fn api_error(error: ApiError) -> WorkdirHttpApiError {
    match error.error {
        Error::WorkspacePermissionDenied(_) => {
            provider_error(WorkdirError::Denied("Workspace access denied".into()))
        }
        _ => provider_error(
            WorkdirError::Unavailable("capacity authority unavailable".into())
                .with_failure_reason(WorkdirFailureReason::AuthorizationUnavailable),
        ),
    }
}

fn unavailable(reason: WorkdirFailureReason) -> WorkdirError {
    WorkdirError::Unavailable("Workdir capacity unavailable".into()).with_failure_reason(reason)
}

async fn registry(
    api: &WorkspaceApi,
    id: &str,
) -> std::result::Result<WorkdirRegistryRecord, WorkdirHttpApiError> {
    let store = api.store.clone();
    let workspace = api.workspace_id().to_owned();
    let id = id.to_owned();
    api.store
        .db_executor()
        .run(move || store.get_workdir_registry(&workspace, &id))
        .await
        .map_err(|_| provider_error(unavailable(WorkdirFailureReason::AuthorizationUnavailable)))?
        .ok_or_else(|| provider_error(WorkdirError::NotFound(std::path::PathBuf::from("."))))
}

pub(super) async fn observe(
    api: &WorkspaceApi,
    actor: &RequestActor,
    workspace_id: String,
    id: String,
) -> std::result::Result<WorkingDirectoryFilesystemCapacityResponse, WorkdirHttpApiError> {
    tokio::time::timeout(DEADLINE, async {
        require_workspace_member(api, &workspace_id, actor)
            .await
            .map_err(api_error)?;
        let record = registry(api, &id).await?;
        // Revocation also marks materialization unavailable; retain its authority
        // rejection rather than obscuring it behind that derived status.
        if let WorkdirRegistrySource::ExternalGrant { grant_id } = &record.source {
            current_grant(api, grant_id, &id).await?;
        }
        if record.materialization_status != "present" {
            return Err(provider_error(unavailable(
                WorkdirFailureReason::WorkingDirectoryNotActive,
            )));
        }
        let request = FilesystemCapacityRequest {
            path: workdir::WorkdirPath::root(),
        };
        let capacity = match &record.source {
            WorkdirRegistrySource::Repository { runtime_id, .. } => api
                .runtime
                .filesystem_capacity(runtime_id, &id, request.clone())
                .await
                .map_err(provider_error)?,
            WorkdirRegistrySource::ExternalGrant { grant_id } => {
                external(api, grant_id, &id, request.clone()).await?
            }
            WorkdirRegistrySource::WorkspaceConfig { .. } => {
                return Err(provider_error(WorkdirError::UnsupportedOperation(
                    "logical configuration has no filesystem capacity".into(),
                )));
            }
        };
        // Deletion/source replacement during dispatch cannot turn a stale observation
        // into a result for a different logical Workdir. Runtime independently pins use.
        let current = registry(api, &id).await?;
        if current.source != record.source || current.materialization_status != "present" {
            return Err(provider_error(unavailable(
                WorkdirFailureReason::WorkingDirectoryNotActive,
            )));
        }
        require_workspace_member(api, &workspace_id, actor)
            .await
            .map_err(api_error)?;
        if capacity.path != request.path {
            return Err(provider_error(
                WorkdirError::Transport("capacity target mismatch".into())
                    .with_failure_reason(WorkdirFailureReason::OperationResultMismatch),
            ));
        }
        Ok(WorkingDirectoryFilesystemCapacityResponse {
            workspace_id,
            working_directory_id: id,
            capacity,
        })
    })
    .await
    .map_err(|_| provider_error(unavailable(WorkdirFailureReason::ProviderOperationTimeout)))?
}

async fn current_grant(
    api: &WorkspaceApi,
    grant_id: &str,
    id: &str,
) -> std::result::Result<ExternalWorkdirGrantRecord, WorkdirHttpApiError> {
    let store = api.store.clone();
    let workspace = api.workspace_id().to_owned();
    let grant_id = grant_id.to_owned();
    let grant = api
        .store
        .db_executor()
        .run(move || store.get_external_workdir_grant(&workspace, &grant_id))
        .await
        .map_err(|_| provider_error(unavailable(WorkdirFailureReason::AuthorizationUnavailable)))?
        .ok_or_else(|| provider_error(WorkdirError::Denied("External grant unavailable".into())))?;
    if grant.workdir_id != id || grant.workspace_id != api.workspace_id() {
        return Err(provider_error(WorkdirError::Denied(
            "External grant identity mismatch".into(),
        )));
    }
    if matches!(grant.status.as_str(), "revoked" | "expired") {
        return Err(provider_error(WorkdirError::Denied(
            "External grant no longer authorizes reads".into(),
        )));
    }
    if external_workdir_grant_is_expired(&grant).map_err(|e| api_error(e.into()))? {
        return Err(provider_error(unavailable(
            WorkdirFailureReason::ProviderGrantExpired,
        )));
    }
    if grant.status != "online" {
        return Err(provider_error(unavailable(
            WorkdirFailureReason::ProviderUnavailable,
        )));
    }
    Ok(grant)
}

async fn external(
    api: &WorkspaceApi,
    grant_id: &str,
    id: &str,
    request: FilesystemCapacityRequest,
) -> std::result::Result<FilesystemCapacityResult, WorkdirHttpApiError> {
    let grant = current_grant(api, grant_id, id).await?;
    let connection = api
        .external_workdir_providers
        .lock()
        .map_err(|_| provider_error(unavailable(WorkdirFailureReason::ProviderLockPoisoned)))?
        .connection(grant_id)
        .ok_or_else(|| provider_error(unavailable(WorkdirFailureReason::ProviderUnavailable)))?;
    if connection.workdir_id != id
        || connection.provider_instance_id != grant.provider_instance_id
        || connection.generation != grant.generation
        || connection.access_fenced.load(Ordering::Acquire)
    {
        return Err(provider_error(unavailable(
            WorkdirFailureReason::AttachmentRevoked,
        )));
    }
    let permissions =
        external_workdir_permissions(&grant.permissions).map_err(|e| api_error(e.into()))?;
    if !permissions.read {
        return Err(provider_error(WorkdirError::Denied(
            "External grant does not authorize reads".into(),
        )));
    }
    // This transient handle has no command state or attachment registration to evict.
    let session = ExternalProviderWorkdirSession::new(connection.clone(), None);
    let capacity = session
        .filesystem_capacity(request)
        .await
        .map_err(provider_error)?;
    let current = current_grant(api, grant_id, id).await?;
    if current.generation != grant.generation
        || current.provider_instance_id != grant.provider_instance_id
        || connection.access_fenced.load(Ordering::Acquire)
    {
        return Err(provider_error(unavailable(
            WorkdirFailureReason::AttachmentRevoked,
        )));
    }
    Ok(capacity)
}
