//! Review diagnostics derive from the MR owner; they are not submit receipts or
//! publication authority. Unknown provider/transport state stays unknown.
use super::*;

pub(super) fn current_snapshot(
    api: &WorkspaceApi,
    store: &merge_request::MergeRequestStore,
    workspace_id: &str,
    ticket_id: &str,
    subject_ref: String,
) -> ApiResult<merge_request::CurrentReviewSnapshot> {
    let mut subjects = Vec::new();
    for linked in store.list_for_ticket(workspace_id, ticket_id)? {
        let linked_subject_ref = if linked.state.is_completed() {
            merged_result_source_ref(&linked)?
        } else {
            let selector = linked
                .selector_from
                .as_deref()
                .ok_or_else(|| Error::InvalidInput("linked MR source requires repair".into()))?;
            let (_, worker) = current_mr_worker(store, workspace_id, &linked.merge_request_id)?;
            observe_published_source_ref(
                api,
                workspace_id,
                &worker.runtime_id,
                &linked.repository_id,
                selector,
            )?
            .resolved_ref
        };
        subjects.push(merge_request::MergeRequestReviewSubject {
            merge_request_id: linked.merge_request_id,
            subject_ref: linked_subject_ref,
        });
    }
    Ok(merge_request::CurrentReviewSnapshot {
        subject_ref,
        ticket_content_digest: api.authority.ticket(ticket_id)?.content_digest,
        ticket_merge_request_subjects: subjects,
    })
}

pub(super) fn rejection(status: merge_request::ReviewAttemptStatus) -> ApiError {
    Error::MergeRequest(merge_request::MergeRequestError::ReviewAttemptRejected(
        Box::new(status),
    ))
    .into()
}

pub(super) fn submission_response(
    api: &WorkspaceApi,
    store: &merge_request::MergeRequestStore,
    workspace_id: &str,
    merge_request_id: &str,
    event: merge_request::ReviewEvent,
) -> ApiResult<server_api::ReviewSubmissionResponse> {
    // This is a committed fact, even if subsequent publication or its record fails.
    let review_attempt = merge_request::ReviewAttemptStatus::saved(&event);
    let publication = if event.decision == merge_request::ReviewDecision::Approve {
        // advance already owns publication failure comments/notification. A failure
        // after review commit must not erase the saved verdict from this response.
        let advanced = mr_publication::advance(api, merge_request_id);
        match (advanced, store.get_by_id(workspace_id, merge_request_id)) {
            (Ok(()), Ok(mr)) => match mr.merged_result() {
                Ok(merge) => server_api::ReviewPublicationState::Completed {
                    merge_event_id: merge.event_id.clone(),
                },
                Err(_) => server_api::ReviewPublicationState::Unconfirmed,
            },
            _ => server_api::ReviewPublicationState::Unconfirmed,
        }
    } else {
        server_api::ReviewPublicationState::NotRequested
    };
    drop(enqueue_ticket_notification_recovery(api));
    Ok(server_api::ReviewSubmissionResponse {
        review: public_review_event(event),
        review_attempt,
        publication,
    })
}
