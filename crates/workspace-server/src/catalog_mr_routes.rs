//! The catalog serves the same MR API with current account and Runtime grants.
//! The catalog version boundary installs schema before mounting these routes.
use super::*;
use super::{
    catalog_hosting_routes::WorkspaceCatalogRoutes, catalog_worker_create::VerifiedWorkerRuntime,
    postgres_attachment::PostgresAttachmentHost,
};
use crate::worker_source::{CatalogMrSnapshot, PostgresCatalog, VerifiedRuntimeRequestSource};
use api_macros::Operation;
use server_api::server_api_operations::{
    MergeRequestCancel, MergeRequestComment, MergeRequestList, MergeRequestOpen, MergeRequestShow,
    MergeRequestThread, MergeRequestWorkerSet,
};

#[path = "catalog_mr_manual_routes.rs"]
mod manual;
#[path = "catalog_mr_review_routes.rs"]
mod review;

#[derive(Clone)]
struct MrRoutes {
    catalog: WorkspaceCatalogRoutes,
    store: Arc<PostgresCatalog>,
    audience: String,
    native: VerifiedWorkerRuntime,
    attachments: Arc<PostgresAttachmentHost>,
}

pub(super) fn router(
    catalog: WorkspaceCatalogRoutes,
    store: Arc<PostgresCatalog>,
    listen: std::net::SocketAddr,
    native: VerifiedWorkerRuntime,
    attachments: Arc<PostgresAttachmentHost>,
) -> Router {
    Router::new()
        .route(MergeRequestOpen::METADATA.path, axum::routing::post(open))
        .route(MergeRequestList::METADATA.path, axum::routing::get(list))
        .route(MergeRequestShow::METADATA.path, axum::routing::get(show))
        .route(
            MergeRequestCancel::METADATA.path,
            axum::routing::post(cancel),
        )
        .route(
            MergeRequestThread::METADATA.path,
            axum::routing::get(thread),
        )
        .route(
            MergeRequestComment::METADATA.path,
            axum::routing::post(comment),
        )
        .route(
            MergeRequestWorkerSet::METADATA.path,
            axum::routing::put(assign),
        )
        .merge(review::routes())
        .merge(manual::routes())
        .with_state(MrRoutes {
            catalog,
            store,
            audience: format!("http://{listen}"),
            native,
            attachments,
        })
}

struct Caller {
    account: Option<RequestActor>,
    worker: Option<VerifiedRuntimeRequestSource>,
}

impl MrRoutes {
    async fn worker(
        &self,
        ws: &str,
        request: &mut Request,
    ) -> std::result::Result<VerifiedRuntimeRequestSource, Response> {
        self.caller(ws, request, true).await?.worker.ok_or_else(|| {
            ApiError::from(Error::WorkspacePermissionDenied(
                "signed Worker required".into(),
            ))
            .into_response()
        })
    }

    async fn caller(
        &self,
        ws: &str,
        request: &mut Request,
        require_worker: bool,
    ) -> std::result::Result<Caller, Response> {
        let method = request.method().as_str().to_owned();
        let target = signed_request_target(request.uri()).to_owned();
        let headers = request.headers();
        const PROOF: &str = worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER;
        if require_worker
            || [PROOF, "x-yoi-runtime-id", "x-yoi-worker-id"]
                .iter()
                .any(|key| headers.contains_key(*key))
        {
            let proof = headers
                .get(PROOF)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .ok_or_else(|| {
                    repository_api_rejection(
                        &target,
                        StatusCode::UNAUTHORIZED,
                        "MR operation requires a signed Runtime Worker request",
                    )
                })?;
            let digest = runtime_request_body_digest(request).await?;
            let source = self
                .store
                .verify_workspace_worker_source(
                    &self.audience,
                    &proof,
                    ws,
                    &method,
                    &target,
                    &digest,
                )
                .await
                .map_err(|error| runtime_request_proof_rejection(&method, &target, ws, &error))?;
            let worker = source.worker_id.as_deref();
            let headers = request.headers();
            if worker.is_none()
                || self.native.binding.workspace_id != ws
                || self.native.binding.runtime_id != source.runtime_id
                || self.native.binding.binding_id != source.authentication_binding_id
                || headers
                    .get("x-yoi-runtime-id")
                    .is_some_and(|id| id.to_str().ok() != Some(source.runtime_id.as_str()))
                || headers
                    .get("x-yoi-worker-id")
                    .is_some_and(|id| id.to_str().ok() != worker)
            {
                return Err(repository_api_rejection(
                    &target,
                    StatusCode::FORBIDDEN,
                    "MR request does not match its verified Worker",
                ));
            }
            Ok(Caller {
                account: None,
                worker: Some(source),
            })
        } else {
            let account = catalog_hosting_routes::catalog_actor_for_request(
                &self.catalog,
                headers,
                request.method(),
            )
            .await
            .map_err(|e| *e)?;
            if account.is_none() {
                return Err(repository_api_rejection(
                    &target,
                    StatusCode::UNAUTHORIZED,
                    "authentication required",
                ));
            }
            Ok(Caller {
                account,
                worker: None,
            })
        }
    }
}

fn response<T: serde::Serialize>(result: ApiResult<T>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn payload<T: serde::de::DeserializeOwned>(
    request: Request,
) -> std::result::Result<T, Response> {
    use axum::extract::FromRequest;
    Json::from_request(request, &())
        .await
        .map(|Json(value)| value)
        .map_err(|error| {
            repository_api_rejection(
                "/api/w/",
                StatusCode::BAD_REQUEST,
                &sanitize_backend_error(&error.to_string()),
            )
        })
}

async fn open(
    State(routes): State<MrRoutes>,
    AxumPath((ws, ticket)): AxumPath<(String, String)>,
    mut request: Request,
) -> Response {
    let caller = match routes.caller(&ws, &mut request, true).await {
        Ok(caller) => caller,
        Err(error) => return error,
    };
    let input: server_api::OpenMergeRequestRequest = match payload(request).await {
        Ok(body) => body,
        Err(error) => return error,
    };
    let source_selector = input.selector_from.clone();
    let target_selector = input.selector_to.clone();
    let (Some(source), native) = (caller.worker, routes.native.clone()) else {
        return response::<()>(Err(Error::WorkspacePermissionDenied(
            "signed Worker required".into(),
        )
        .into()));
    };
    response(
        routes
            .store
            .open_catalog_mr(
                &ws,
                &ticket,
                &source,
                input,
                move |repo, digest, worker, workdirs| async move {
                    let observed = catalog_mr_provider::observe_source_checkout(
                        &native,
                        repo.clone(),
                        &digest,
                        &worker,
                        &source_selector,
                        Some(workdirs),
                    )
                    .await
                    .map_err(|e| e.error)?;
                    if observed.checkout.is_ok() {
                        // The target is only needed to admit creation; a checked
                        // refusal already rules it out. Unconfirmed providers fail closed.
                        catalog_mr_provider::observe_published_ref(
                            &native,
                            &repo.workspace_id,
                            &configured_repository(repo.clone()),
                            &target_selector,
                            &digest,
                            None,
                        )
                        .await
                        .map_err(|e| e.error)?;
                    }
                    Ok(observed)
                },
            )
            .await
            .map(|(mr, key)| public_merge_request_from_record(mr, key))
            .map_err(Into::into),
    )
}

async fn cancel(
    State(routes): State<MrRoutes>,
    AxumPath((ws, id)): AxumPath<(String, String)>,
    request: Request,
) -> Response {
    let actor = match catalog_hosting_routes::catalog_actor_for_browser_mutation(
        &routes.catalog,
        request.headers(),
        request.method(),
    )
    .await
    {
        Ok(Some(actor)) if matches!(actor.auth_method, ActorAuthMethod::BrowserSession) => actor,
        Ok(None) => return StatusCode::UNAUTHORIZED.into_response(),
        Ok(_) => return StatusCode::FORBIDDEN.into_response(),
        Err(error) => return *error,
    };
    let _publication = match mr_publication::PublicationUse::for_mr(&ws, &id) {
        Ok(guard) => guard,
        Err(error) => return ApiError::from(error).into_response(),
    };
    match routes.store.cancel_catalog_mr(&ws, &id, &actor).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => ApiError::from(error).into_response(),
    }
}

async fn comment(
    State(routes): State<MrRoutes>,
    AxumPath((ws, id)): AxumPath<(String, String)>,
    mut request: Request,
) -> Response {
    let caller = match routes.caller(&ws, &mut request, true).await {
        Ok(caller) => caller,
        Err(error) => return error,
    };
    let input = match payload(request).await {
        Ok(body) => body,
        Err(error) => return error,
    };
    let Some(source) = caller.worker else {
        return response::<()>(Err(Error::WorkspacePermissionDenied(
            "signed Worker required".into(),
        )
        .into()));
    };
    response(
        routes
            .store
            .comment_catalog_mr(&ws, &id, &source, input)
            .await
            .map(|event| {
                let server_api::MergeRequestThreadEvent::Comment(value) =
                    public_merge_request_thread_event(
                        merge_request::MergeRequestThreadEvent::Comment(event),
                    )
                else {
                    unreachable!()
                };
                value
            })
            .map_err(Into::into),
    )
}

async fn assign(
    State(routes): State<MrRoutes>,
    AxumPath((ws, id)): AxumPath<(String, String)>,
    mut request: Request,
) -> Response {
    let caller = match routes.caller(&ws, &mut request, true).await {
        Ok(caller) => caller,
        Err(error) => return error,
    };
    let input = match payload(request).await {
        Ok(body) => body,
        Err(error) => return error,
    };
    let Some(source) = caller.worker else {
        return response::<()>(Err(Error::WorkspacePermissionDenied(
            "signed Worker required".into(),
        )
        .into()));
    };
    let (native, target_ws) = (routes.native.clone(), ws.clone());
    response(
        routes
            .store
            .assign_catalog_mr(&ws, &id, &source, input, move |target| async move {
                catalog_mr_provider::require_assignment_target(&native, &target_ws, target)
                    .await
                    .map_err(|e| e.error)
            })
            .await
            .map(public_mr_worker_assignment)
            .map_err(Into::into),
    )
}

async fn list(
    State(routes): State<MrRoutes>,
    AxumPath(ws): AxumPath<String>,
    Query(query): Query<server_api::MergeRequestListQuery>,
    mut request: Request,
) -> Response {
    let caller = match routes.caller(&ws, &mut request, false).await {
        Ok(caller) => caller,
        Err(error) => return error,
    };
    let result = async {
        let (records, next_cursor, _) = routes
            .store
            .list_catalog_mrs(&ws, caller.account.as_ref(), caller.worker.as_ref(), query)
            .await?;
        let mut items = Vec::with_capacity(records.len());
        for (mr, repo, worker_resource_key) in records {
            let worker_assignment = mr
                .current_worker()
                .cloned()
                .map(public_mr_worker_assignment);
            let ticket_ids = mr.ticket_ids.clone();
            let thread_event_count = mr.thread.len();
            let mut ref_diagnostics = Vec::new();
            let key = repo.repository_key.clone();
            let observation = if mr.state.is_open() {
                observe_source(&routes, &caller, &mr, &configured_repository(repo)).await
            } else {
                unknown_merge_ref(
                    "source_ref_unavailable",
                    "Source observation is unavailable",
                )
            };
            if mr.state.is_open() {
                ref_diagnostics.extend(observation.diagnostic.clone());
            }
            items.push(MergeRequestListItem {
                summary: merge_request_summary(
                    mr,
                    key,
                    observation.resolved_ref.ok_or_else(|| {
                        observation
                            .diagnostic
                            .unwrap_or_else(|| MergeRequestRefDiagnostic {
                                code: "source_ref_unavailable".into(),
                                message: "Source observation is unavailable".into(),
                            })
                    }),
                ),
                worker_assignment,
                worker_resource_key,
                ticket_ids,
                thread_event_count,
                ref_diagnostics,
            });
        }
        Ok(MergeRequestListResponse { items, next_cursor })
    }
    .await;
    response(result)
}

async fn show(
    State(routes): State<MrRoutes>,
    AxumPath((ws, id)): AxumPath<(String, String)>,
    Query(query): Query<server_api::MergeRequestThreadQuery>,
    mut request: Request,
) -> Response {
    let caller = match routes.caller(&ws, &mut request, false).await {
        Ok(caller) => caller,
        Err(error) => return error,
    };
    let result = async {
        if query.view == Some(server_api::MergeRequestReadView::Summary)
            && (query.after.is_some() || query.limit.is_some())
        {
            return Err(merge_request::MergeRequestError::Validation(
                "after/limit require view=detail".into(),
            )
            .into());
        }
        let CatalogMrSnapshot {
            mut mr,
            repository,
            worker_key: worker_resource_key,
            tickets: linked_tickets,
            config_digest,
            ticket_digest,
            review_grant,
            review_linked_subjects,
        } = routes
            .store
            .show_catalog_mr(
                &ws,
                &id,
                caller.account.as_ref(),
                caller.worker.as_ref(),
                routes.native.binding.clone(),
                {
                    let native = routes.native.clone();
                    move |repo, digest, selector| {
                        let native = native.clone();
                        async move {
                            super::catalog_hosting_routes::observe_ticket_source(
                                Some(&native),
                                repo,
                                digest,
                                selector,
                            )
                            .await
                        }
                    }
                },
            )
            .await?;
        let worker_assignment = mr
            .current_worker()
            .cloned()
            .map(public_mr_worker_assignment);
        let repo = configured_repository(repository);
        let (source, target) = if let Some(refs) = integrated_merge_refs(&mr) {
            refs
        } else {
            let source = observe_source(&routes, &caller, &mr, &repo).await;
            let target = observe_ref(&routes.native, &ws, &mr, &repo, &config_digest, false).await;
            (source, target)
        };
        let mut report =
            mr.readiness_for_observation(source.resolved_ref.clone(), ticket_digest.as_deref());
        if let Some(diagnostic) = &source.diagnostic {
            report
                .blockers
                .push(source_ref_readiness_blocker(&diagnostic.code).into());
            report.ready = false;
        }
        let summary = merge_request_status_summary(
            &mr,
            &source,
            server_api::MergeRequestReadinessResponse {
                ready: report.ready,
                blockers: report.blockers,
                subject_ref: report.subject_ref,
                review: report.review.map(public_review_event),
            },
        );
        let review_attempt =
            if let (Some(grant), Some(request)) = (review_grant, mr.latest_review_request(None)) {
                let snapshot =
                    review_snapshot_for_view(&mr, &source, ticket_digest, review_linked_subjects);
                Some(merge_request::ReviewAttemptStatus::for_observation(
                    &mr,
                    request,
                    grant,
                    snapshot.as_ref(),
                ))
            } else {
                None
            };
        let event_page = project_merge_request_thread(&mut mr, &query);
        Ok(server_api::MergeRequestDetailResponse {
            merge_request: public_merge_request_from_record(mr, repo.repository_key),
            source,
            target,
            linked_tickets,
            view: query.view.unwrap_or_default(),
            summary,
            worker_assignment,
            worker_resource_key,
            event_page,
            review_attempt,
        })
    }
    .await;
    response(result)
}

async fn thread(
    State(routes): State<MrRoutes>,
    AxumPath((ws, id)): AxumPath<(String, String)>,
    Query(query): Query<server_api::MergeRequestThreadQuery>,
    mut request: Request,
) -> Response {
    let caller = match routes.caller(&ws, &mut request, false).await {
        Ok(caller) => caller,
        Err(error) => return error,
    };
    let result = async {
        let events = routes
            .store
            .thread_catalog_mr(
                &ws,
                &id,
                caller.account.as_ref(),
                caller.worker.as_ref(),
                query.after,
                query.limit.unwrap_or(100),
            )
            .await?;
        Ok(server_api::MergeRequestThreadResponse(
            events
                .into_iter()
                .map(public_merge_request_thread_event)
                .collect(),
        ))
    }
    .await;
    response(result)
}

pub(super) fn configured_repository(repo: crate::store::RepositoryRecord) -> ConfiguredRepository {
    ConfiguredRepository {
        id: repo.repository_id,
        repository_key: repo.repository_key,
        provider: repo.provider.unwrap_or(repo.kind),
        source: repo.source,
        source_fingerprint: repo.source_fingerprint,
        observed_status: repo.observed_status,
        observed_at: repo.observed_at,
        path: None,
        default_selector: repo.default_ref,
    }
}

async fn observe_source(
    routes: &MrRoutes,
    caller: &Caller,
    mr: &merge_request::MergeRequest,
    repo: &ConfiguredRepository,
) -> server_api::MergeRequestRefResponse {
    if mr.selector_from.is_none()
        || !mr
            .current_worker()
            .and_then(|a| a.worker.as_ref())
            .is_some_and(|w| w.runtime_id == routes.native.binding.runtime_id)
    {
        return observe_ref(&routes.native, &mr.workspace_id, mr, repo, "", true).await;
    }
    let (native, workspace) = (routes.native.clone(), mr.workspace_id.clone());
    routes
        .store
        .capture_catalog_mr_source(
            mr,
            caller.account.as_ref(),
            caller.worker.as_ref(),
            &routes.native.binding.runtime_id,
            &routes.native.binding.binding_id,
            move |repo, digest, selector| async move {
                let observation = catalog_mr_provider::observe_published_source_ref(
                    &native,
                    &workspace,
                    &configured_repository(repo),
                    &selector,
                    &digest,
                )
                .await
                .map_err(|e| e.error)?;
                Ok((observation.resolved_ref.clone(), observation))
            },
        )
        .await
        .map(merge_ref_response)
        .unwrap_or_else(|error| unknown_merge_ref_response(error.into()))
}

async fn observe_ref(
    native: &VerifiedWorkerRuntime,
    ws: &str,
    mr: &merge_request::MergeRequest,
    repo: &ConfiguredRepository,
    digest: &str,
    source: bool,
) -> server_api::MergeRequestRefResponse {
    let selector = if source {
        let Some(selector) = mr.selector_from.as_deref() else {
            return server_api::MergeRequestRefResponse {
                status: "requires_repair".into(),
                resolved_ref: None,
                observed_at: Utc::now().to_rfc3339(),
                diagnostic: None,
            };
        };
        selector
    } else {
        &mr.selector_to
    };
    if !mr
        .current_worker()
        .and_then(|a| a.worker.as_ref())
        .is_some_and(|worker| worker.runtime_id == native.binding.runtime_id)
    {
        return unknown_merge_ref(
            if source {
                "source_ref_runtime_unavailable"
            } else {
                "target_ref_runtime_unavailable"
            },
            "No current Coder Runtime is available to observe the ref",
        );
    }
    let observation = if source {
        catalog_mr_provider::observe_published_source_ref(native, ws, repo, selector, digest).await
    } else {
        catalog_mr_provider::observe_published_ref(native, ws, repo, selector, digest, None).await
    };
    observation
        .map(merge_ref_response)
        .unwrap_or_else(unknown_merge_ref_response)
}

fn review_snapshot_for_view(
    mr: &merge_request::MergeRequest,
    source: &server_api::MergeRequestRefResponse,
    ticket_digest: Option<String>,
    linked_subjects: Option<Vec<merge_request::MergeRequestReviewSubject>>,
) -> Option<merge_request::CurrentReviewSnapshot> {
    if source.status != "known" {
        return None;
    }
    let subject_ref = source.resolved_ref.clone()?;
    let ticket_content_digest = ticket_digest?;
    let mut subjects = linked_subjects?;
    subjects.push(merge_request::MergeRequestReviewSubject {
        merge_request_id: mr.merge_request_id.clone(),
        subject_ref: subject_ref.clone(),
    });
    subjects.sort_by(|a, b| a.merge_request_id.cmp(&b.merge_request_id));
    Some(merge_request::CurrentReviewSnapshot {
        subject_ref,
        ticket_content_digest,
        ticket_merge_request_subjects: subjects,
    })
}
