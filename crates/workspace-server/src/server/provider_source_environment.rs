//! Resolve current provider metadata without deriving authority from the projection.
use super::*;

pub(super) async fn open_environment(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    headers: HeaderMap,
    source: Option<Extension<crate::worker_source::VerifiedRuntimeRequestSource>>,
    Json(request): Json<workdir::workspace::WorkspaceWorkdirSessionOpenRequest>,
) -> std::result::Result<Json<workdir::WorkdirSessionEnvironment>, InternalWorkdirOperationError> {
    validate_workspace_scope(&api, &path.workspace_id)?;
    let Extension(source) = source.ok_or_else(|| {
        Error::WorkspacePermissionDenied(
            "self Workdir requests require a verified Runtime Worker source".into(),
        )
    })?;
    // Ingress has verified membership or the active creation reservation. Startup
    // needs this source before Runtime can expose a live Worker for callbacks.
    let worker = verified_worker_request_identity(
        &headers,
        &source.runtime_id,
        source.worker_id.as_deref(),
    )?;
    let guard = Arc::new(
        current_worker_session_lock(&api, &worker)
            .lock_owned()
            .await,
    );
    let link = validated_current_worker_attachment_async(
        &api,
        &worker,
        &request.target_workdir,
        Some(&guard),
    )
    .await?;
    require_workdir_connection(&link, &request.expected_connection_id)?;
    let source = open_current_worker_workdir_session_locked(&api, &worker, &link, &guard).await?;
    Ok(Json(source.environment()))
}
