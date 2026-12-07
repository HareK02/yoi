//! OPEN admits the authenticated caller, not a singleton Ticket Worker pointer.
//! Ticket participation records cannot confer permission or replace source checks.

use super::*;

/// Called only after Host authentication has bound `source` to this request.
/// Admission is checked before provider reads and again by the MR store before
/// creation; no participation record is created or used as an authority grant.
pub(super) fn open_merge_request(
    api: &WorkspaceApi,
    workspace_id: &str,
    ticket_id: &str,
    source: &WorkerMutationSource,
    input: server_api::OpenMergeRequestRequest,
) -> ApiResult<server_api::PublicMergeRequest> {
    require_workspace_access(workspace_id, api)?;
    let repository = api.require_configured_workspace_repository_by_key(&input.repository_key)?;
    let repository_id = repository.id;
    let auth = merge_request::MergeRequestAuth {
        workspace_id: workspace_id.to_string(),
        repository_id: repository_id.clone(),
        runtime_id: source.runtime_id.clone(),
        worker_id: source.worker_id.clone(),
        // OPEN has no Ticket assignment fence. The store generates a fresh MR
        // owner operation; this field is only used by other legacy/review APIs.
        assignment_id: String::new(),
    };
    let store = merge_request_store(api, workspace_id)?;
    store.authorize_open(&auth, ticket_id, &repository_id)?;
    require_ticket_read_write_target(api, ticket_id, &repository_id, &input.selector_to)?;
    let source_observation = observe_published_source_ref(
        api,
        workspace_id,
        &source.runtime_id,
        &repository_id,
        &input.selector_from,
    )?;
    let source_workdir = mr_source::resolve(
        api,
        &RuntimeWorkerRef::new(&source.runtime_id, &source.worker_id),
        &repository_id,
        &input.selector_from,
        &source_observation.resolved_ref,
    )?;
    observe_published_merge_ref(
        api,
        workspace_id,
        &source.runtime_id,
        &repository_id,
        &input.selector_to,
    )?;
    let merge_request_id = Uuid::now_v7().to_string();
    let merge_request = store.open_merge_request_with_evidence(
        merge_request::OpenMergeRequest {
            merge_request_id: merge_request_id.clone(),
            ticket_id: ticket_id.to_string(),
            repository_id,
            selector_from: input.selector_from,
            selector_to: input.selector_to,
            summary: input.summary,
            auth,
            now: Utc::now(),
        },
        |tx| {
            source_workdir.require_current_on(tx)?;
            // This exact provider read preceded creation; retain it atomically
            // so a later first read cannot erase the original source baseline.
            tx.execute(
                "INSERT INTO merge_request_source_observations(workspace_id,merge_request_id,subject_ref,previous_subject_ref,observed_at) VALUES(?1,?2,?3,NULL,?4)",
                rusqlite::params![workspace_id, merge_request_id, source_observation.resolved_ref, Utc::now().to_rfc3339()],
            )?;
            Ok(())
        },
    )?;
    public_merge_request(api, workspace_id, merge_request)
}
