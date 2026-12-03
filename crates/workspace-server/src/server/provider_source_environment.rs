//! Resolve current provider metadata without deriving authority from the projection.
use super::*;

pub(super) async fn open_environment(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    headers: HeaderMap,
    Json(request): Json<workdir::workspace::WorkspaceWorkdirSessionOpenRequest>,
) -> std::result::Result<Json<workdir::WorkdirSessionEnvironment>, InternalWorkdirOperationError> {
    validate_workspace_scope(&api, &path.workspace_id)?;
    let stage = api.clone();
    let worker = api
        .host_executors
        .host()?
        .run(move || current_worker_identity(&stage, stage.workspace_id(), &headers))
        .await?;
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
