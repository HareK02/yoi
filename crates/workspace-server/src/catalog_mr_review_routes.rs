//! Formal review HTTP uses the shared MR Runtime proof path for launch and
//! revoke. Verdict submission instead consumes the exact privately bound grant.
use super::*;
use crate::worker_source::ReviewSourceWorkdirs;
use server_api::server_api_operations::{
    MergeRequestReviewCapabilityRegister, MergeRequestReviewRevoke, MergeRequestReviewSubmit,
    MergeRequestReviewerChildRegister,
};

pub(super) fn routes() -> Router<MrRoutes> {
    Router::new()
        .route(
            MergeRequestReviewerChildRegister::METADATA.path,
            axum::routing::post(register_child),
        )
        .route(
            MergeRequestReviewCapabilityRegister::METADATA.path,
            axum::routing::post(request_review),
        )
        .route(
            MergeRequestReviewSubmit::METADATA.path,
            axum::routing::post(submit_review),
        )
        .route(
            MergeRequestReviewRevoke::METADATA.path,
            axum::routing::post(revoke_review),
        )
}

pub(super) async fn review_source(
    native: &VerifiedWorkerRuntime,
    record: crate::store::RepositoryRecord,
    digest: String,
    worker: RuntimeWorkerRef,
    selector: String,
    workdirs: Option<ReviewSourceWorkdirs>,
) -> Result<String> {
    if worker.runtime_id != native.binding.runtime_id {
        return Err(Error::WorkspacePermissionDenied(
            "Coder Runtime is not available".into(),
        ));
    }
    let ws = record.workspace_id.clone();
    let repository = configured_repository(record);
    let observation = catalog_mr_provider::observe_published_source_ref(
        native,
        &ws,
        &repository,
        &selector,
        &digest,
    )
    .await
    .map_err(|e| e.error)?;
    if let Some(workdirs) = workdirs {
        catalog_mr_provider::require_worker_workdir_source(
            native,
            &ws,
            &worker,
            &repository,
            &selector,
            &observation,
            workdirs,
        )
        .await
        .map_err(|e| e.error)?;
    }
    Ok(observation.resolved_ref)
}

async fn register_child(
    State(routes): State<MrRoutes>,
    AxumPath(ws): AxumPath<String>,
    mut request: Request,
) -> Response {
    let source = match routes.worker(&ws, &mut request).await {
        Ok(value) => value,
        Err(error) => return error,
    };
    let input = match payload(request).await {
        Ok(body) => body,
        Err(error) => return error,
    };
    match routes
        .store
        .register_catalog_reviewer_child(&ws, &source, input)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => ApiError::from(error).into_response(),
    }
}

async fn request_review(
    State(routes): State<MrRoutes>,
    AxumPath((ws, id)): AxumPath<(String, String)>,
    mut request: Request,
) -> Response {
    let source = match routes.worker(&ws, &mut request).await {
        Ok(value) => value,
        Err(error) => return error,
    };
    let input = match payload(request).await {
        Ok(body) => body,
        Err(error) => return error,
    };
    let native = routes.native.clone();
    response(
        routes
            .store
            .request_catalog_mr_review(
                &ws,
                &id,
                &source,
                input,
                move |repo, digest, worker, selector, workdirs| {
                    let native = native.clone();
                    async move { review_source(&native, repo, digest, worker, selector, workdirs).await }
                },
            )
            .await
            .map(|saved| server_api::ReviewRequestReceipt {
                request_event_id: saved.request_event.event_id,
            })
            .map_err(Into::into),
    )
}

async fn submit_review(
    State(routes): State<MrRoutes>,
    AxumPath((ws, id)): AxumPath<(String, String)>,
    request: Request,
) -> Response {
    let input = match payload(request).await {
        Ok(body) => body,
        Err(error) => return error,
    };
    let result = routes
        .store
        .submit_catalog_mr_review(
            &ws,
            &id,
            input,
            |repo, digest, worker, selector, workdirs| {
                review_source(&routes.native, repo, digest, worker, selector, workdirs)
            },
        )
        .await;
    let event = match result {
        Ok(event) => event,
        Err(error) => return ApiError::from(error).into_response(),
    };
    let publication = if event.decision == merge_request::ReviewDecision::Approve {
        advance_publication(&routes, &ws, &id, &event.event_id).await
    } else {
        server_api::ReviewPublicationState::NotRequested
    };
    response(Ok(server_api::ReviewSubmissionResponse {
        review_attempt: merge_request::ReviewAttemptStatus::saved(&event),
        review: public_review_event(event),
        publication,
    }))
}

async fn revoke_review(
    State(routes): State<MrRoutes>,
    AxumPath((ws, id)): AxumPath<(String, String)>,
    mut request: Request,
) -> Response {
    let source = match routes.worker(&ws, &mut request).await {
        Ok(value) => value,
        Err(error) => return error,
    };
    let input: server_api::RevokeMergeRequestReviewRequest = match payload(request).await {
        Ok(body) => body,
        Err(error) => return error,
    };
    if !input.explicit_confirmation {
        return ApiError::from(Error::BrowserReopenConfirmationRequired).into_response();
    }
    response(
        routes
            .store
            .revoke_catalog_mr_review(&ws, &id, &source, input)
            .await
            .map(public_review_revoked_event)
            .map_err(Into::into),
    )
}

async fn advance_publication(
    routes: &MrRoutes,
    ws: &str,
    id: &str,
    approval: &str,
) -> server_api::ReviewPublicationState {
    let operation = format!("mr-publication-{}", Uuid::now_v7());
    let reason = match publish(routes, ws, id, approval, &operation).await {
        Ok(state) => return state,
        Err(reason) => reason,
    };
    let diagnostic = format!(
        "Automatic Git publication did not complete with confirmed MR evidence. Operation {operation}, approval {approval}: {reason}. Check ShowMergeRequest and provider evidence; do not repush or reapprove to check the outcome."
    );
    let comment_confirmed = routes
        .store
        .record_catalog_mr_publication_problem(ws, id, &diagnostic)
        .await
        .is_ok();
    server_api::ReviewPublicationState::Unconfirmed {
        diagnostic,
        comment_confirmed,
    }
}

async fn publish(
    routes: &MrRoutes,
    ws: &str,
    id: &str,
    approval: &str,
    operation: &str,
) -> std::result::Result<server_api::ReviewPublicationState, &'static str> {
    use crate::worker_source::CatalogPublicationPreparation;
    let native = routes.native.clone();
    let prepared = match routes
        .store
        .prepare_catalog_mr_publication(
            ws,
            id,
            approval,
            operation,
            &routes.native.binding.runtime_id,
            &routes.native.binding.binding_id,
            move |input| catalog_mr_provider::observe_publication(native, input),
        )
        .await
    {
        CatalogPublicationPreparation::Ready(prepared) => prepared,
        CatalogPublicationPreparation::NotRequested => {
            return Ok(server_api::ReviewPublicationState::NotRequested);
        }
        CatalogPublicationPreparation::NotDispatched(reason) => return Err(reason.diagnostic()),
    };
    let request = catalog_mr_provider::publication_request(
        &routes.native,
        &configured_repository(prepared.repository.clone()),
        &prepared.binding,
        prepared.config_digest.clone(),
    )
    .map_err(|_| "Not dispatched: publication validation unavailable")?;
    let _target = mr_publication::TargetUse::acquire(
        ws,
        &prepared.binding.repository_id,
        &prepared.binding.target,
    )
    .map_err(|_| "Not dispatched: target lock unavailable")?;
    catalog_mr_provider::dispatch_publication(&routes.native, request).await?;
    let event = routes
        .store
        .record_catalog_mr_confirmed_publication(&prepared)
        .await
        .map_err(|error| match error {
            Error::MergeRequest(
                merge_request::MergeRequestError::Conflict(_)
                | merge_request::MergeRequestError::NotReady(_),
            ) => "Target confirmed at approved source; merge recording conflict",
            _ => "Target confirmed at approved source; merge recording failed",
        })?;
    Ok(server_api::ReviewPublicationState::Completed {
        merge_event_id: event.event_id,
    })
}
