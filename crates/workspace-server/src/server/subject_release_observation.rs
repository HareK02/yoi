//! Host-only observations are separate reads, not a distributed snapshot. The
//! original attempt's failure and compensation diagnostics are response-only;
//! neither a missing receipt nor a retained intent reconstructs them.
use super::*;
use runtime_api::{SubjectReleaseAction, SubjectReleaseRequest, SubjectReleaseState};

#[derive(serde::Serialize)]
pub(in crate::server) struct ReleaseObservation {
    operation_hash: String,
    current_owner: bool,
    host_cancelled: bool,
    host_completed: bool,
    host_disconnect_proof: bool,
    runtime_snapshot: &'static str,
    handoff: &'static str,
    limits: &'static str,
}

pub(in crate::server) fn observe_release(
    api: &WorkspaceApi,
    input: SubjectReleaseInput,
) -> Result<ReleaseObservation> {
    let workspace = api.workspace_id();
    let lease = api
        .config_store
        .retained_worker_singleton_lease(workspace, &input.worker)?
        .ok_or_else(|| Error::WorkspacePermissionDenied("Subject lease is absent".into()))?;
    let (subject, role) = subjektiv_scope_from_singleton_key(&lease.key).map_err(|e| e.error)?;
    if role != SubjektivWorkerAuthority::Subject {
        return Err(Error::WorkspacePermissionDenied(
            "Expected Subject body".into(),
        ));
    }
    let saved = api
        .config_store
        .release_evidence(workspace, &lease, &input.operation_id)?;
    if !input.binding_id.is_empty() && input.binding_id != saved.binding {
        return Err(Error::RepositoryConflict(
            "No matching retained Subject release".into(),
        ));
    }
    let request = SubjectReleaseRequest {
        workspace_id: workspace.into(),
        worker_id: worker_runtime::identity::WorkerId::parse(&input.worker.worker_id)
            .ok_or_else(|| Error::InvalidInput("invalid Worker ID".into()))?,
        binding_id: saved.binding.clone(),
        operation_id: input.operation_id.clone(),
        action: SubjectReleaseAction::Observe,
    };
    let runtime_snapshot = match api
        .runtime
        .subject_release(&input.worker.runtime_id, request)
    {
        Ok(r) if r.operation_id == input.operation_id && r.binding_id == saved.binding => {
            match r.state {
                SubjectReleaseState::Reserved => "intent_only_or_reserved",
                SubjectReleaseState::Disconnected => "disconnected",
                SubjectReleaseState::Cancelled => "cancelled",
            }
        }
        Ok(_) => "receipt_mismatch",
        Err(_) => "unavailable",
    };
    use crate::store::InputHandoffStatus;
    let handoff = match saved.handoff {
        Err(_) => "unreadable",
        Ok(None) => "absent",
        Ok(Some(h))
            if h.binding.subject_id != subject || h.binding.writer_binding_id != saved.binding =>
        {
            "mismatch"
        }
        Ok(Some(_)) if saved.cancelled => "cancelled_preparation",
        Ok(Some(h)) => match h.handoff_status {
            InputHandoffStatus::Pending => "pending",
            InputHandoffStatus::Admitted => "admitted",
            InputHandoffStatus::SubjectDeleted => "subject_deleted",
        },
    };
    Ok(ReleaseObservation {
        operation_hash: crate::worker_source::diagnostic_id_hash(&input.operation_id),
        current_owner: api
            .store
            .current_worker_singleton_owner(workspace, &lease.key)?
            .as_ref()
            == Some(&lease),
        host_cancelled: saved.cancelled,
        host_completed: saved.completed,
        host_disconnect_proof: saved.proof.as_deref() == Some("runtime_disconnected"),
        runtime_snapshot,
        handoff,
        limits: "Separate reads; no attempt history, Controller lease, cleanup or recording completion proof. No release action retried.",
    })
}

pub(in crate::server) async fn observe_route(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    source: Option<axum::Extension<crate::worker_source::VerifiedRuntimeRequestSource>>,
    Json(input): Json<SubjectReleaseInput>,
) -> ApiResult<Json<ReleaseObservation>> {
    if source.is_some() {
        return Err(Error::WorkspacePermissionDenied(
            "Subject release observation is a user Host operation".into(),
        )
        .into());
    }
    api.host_executors
        .host()?
        .run(move || {
            validate_workspace_scope(&api, &path.workspace_id)?;
            observe_release(&api, input)
                .map(Json)
                .map_err(ApiError::from)
        })
        .await
}
