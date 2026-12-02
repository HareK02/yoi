//! Ticket participation records have no execution or resource side effects.
//! Identity lookup uses retained Workspace metadata, never Runtime availability.
//! Every replay reauthorizes the caller; the receipt binds only authenticated identity,
//! not a signature token, current body observation or mutable Ticket handling.

use super::*;

pub(super) fn query(
    api: &WorkspaceApi,
    context: &server_api::ServerRequestContext,
    workspace_id: &str,
    reference: &str,
    request: ticket::TicketRelatedWorkersQuery,
) -> ApiResult<server_api::TicketRelatedWorkersResponse> {
    validate_workspace_scope(api, workspace_id)?;
    let ticket_id = resolve_workspace_ticket_reference(api, workspace_id, reference)?;
    authorize_ticket_assignment_operation(
        api,
        &contract_request_headers(context).map_err(|error| Error::Config(error.message))?,
        context,
        &ticket_id,
        "ticket.related_worker.read",
    )?;
    let page = browser_ticket_backend(api)?
        .related_workers(TicketIdOrSlug::Id(ticket_id), request)
        .map_err(Error::from)?;
    crate::authority::project_ticket_related_workers(api.store.as_ref(), workspace_id, page)
        .map_err(Into::into)
}

pub(super) fn add(
    api: &WorkspaceApi,
    context: &server_api::ServerRequestContext,
    workspace_id: &str,
    reference: &str,
    request: ticket::TicketRelatedWorkerAddRequest,
) -> ApiResult<server_api::TicketRelatedWorkerResponse> {
    validate_workspace_scope(api, workspace_id)?;
    let ticket_id = resolve_workspace_ticket_reference(api, workspace_id, reference)?;
    let headers =
        contract_request_headers(context).map_err(|error| Error::Config(error.message))?;
    authorize_ticket_assignment_operation(
        api,
        &headers,
        context,
        &ticket_id,
        "ticket.related_worker.add",
    )?;
    let target = RuntimeWorkerRef::new(&request.runtime_id, &request.worker_id);
    // Resource keys outlive registry entries. A missing Runtime/removed Worker is
    // not a reason to discard participation, but an arbitrary cross-Workspace ID
    // cannot be installed as this Workspace's identity.
    if api
        .store
        .worker_resource_key(workspace_id, &target)?
        .is_none()
    {
        return Err(Error::WorkspacePermissionDenied(
            "Related Worker identity is not recorded in this Workspace".into(),
        )
        .into());
    }
    let (source, actor) = if let Some(worker) =
        authenticated_ticket_worker_source(&headers, context)?
    {
        (
            serde_json::json!({"kind":"worker","runtime_id":worker.runtime_id,"worker_id":worker.worker_id}),
            format!("worker:{}/{}", worker.runtime_id, worker.worker_id),
        )
    } else if let Some(actor) = context.actor.as_ref() {
        (
            serde_json::json!({"kind":"user","account_id":actor.account_id,"user_id":actor.user_id}),
            format!(
                "workspace-user:{}",
                serde_json::to_string(&(&actor.account_id, &actor.user_id))
                    .map_err(|error| Error::Store(error.to_string()))?
            ),
        )
    } else {
        return Err(Error::WorkspacePermissionDenied(
            "Authenticated related Worker author required".into(),
        )
        .into());
    };
    let record = browser_ticket_backend(api)?
        .add_related_worker(TicketIdOrSlug::Id(ticket_id), request, &source, &actor)
        .map_err(Error::from)?;
    crate::authority::project_ticket_related_worker(api.store.as_ref(), workspace_id, record)
        .map_err(Into::into)
}
