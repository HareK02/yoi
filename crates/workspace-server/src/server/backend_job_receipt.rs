//! Only this Worker's current attempt is addressable. Never serialize the Job
//! record (including its input), or run recovery/application during lookup.
use super::*;
use crate::backend_job::BackendJobRecord;
#[cfg(unix)]
use axum::extract::FromRequest;
use job::receipt::{ResultIdentity, ResultReceipt, SubmitResult};

pub(super) const ROUTE: &str = "/api/w/{workspace_id}/workers/self/backend-job-result";

fn unavailable() -> Error {
    Error::WorkspacePermissionDenied("Backend Job receipt unavailable".into())
}

type SignedCaller = Option<axum::Extension<crate::worker_source::VerifiedRuntimeRequestSource>>;

struct BoundResult {
    worker: RuntimeWorkerRef,
    job: BackendJobRecord,
    attempt: BackendJobAttemptRecord,
}

impl BoundResult {
    fn resolve(
        api: &WorkspaceApi,
        workspace: &str,
        headers: &HeaderMap,
        source: SignedCaller,
    ) -> ApiResult<Self> {
        validate_workspace_scope(api, workspace)?;
        let source = source.ok_or_else(unavailable)?.0;
        let worker =
            RuntimeWorkerRef::new(source.runtime_id, source.worker_id.ok_or_else(unavailable)?);
        // Legacy hints are optional assertions, never a second source of authority.
        if headers.contains_key("x-yoi-worker-id") || headers.contains_key("x-yoi-runtime-id") {
            if current_worker_identity(api, workspace, headers)? != worker {
                return Err(unavailable().into());
            }
        } else if api
            .runtime
            .worker(&worker)
            .map_err(|_| unavailable())?
            .workspace
            .workspace_id
            .as_deref()
            != Some(workspace)
        {
            return Err(unavailable().into());
        }
        let binding = api
            .store
            .worker_registry_projection(workspace, &worker)?
            .and_then(|projection| projection.job)
            .ok_or_else(unavailable)?;
        let job = api
            .store
            .get_backend_job(workspace, &binding.job_id)?
            .ok_or_else(unavailable)?;
        let attempt = api
            .store
            .get_backend_job_attempt(workspace, &binding.job_id, &binding.attempt_id)?
            .ok_or_else(unavailable)?;
        let bound = Self::from_records(worker, job, attempt)?;
        subject_authorization::authorize_job_input(api, &bound.job.request)?;
        Ok(bound)
    }

    fn from_records(
        worker: RuntimeWorkerRef,
        job: BackendJobRecord,
        attempt: BackendJobAttemptRecord,
    ) -> Result<Self> {
        if attempt.worker.as_ref() != Some(&worker)
            || attempt.runtime_run_id.is_none()
            || job.current_attempt != attempt.attempt
            || job.input_digest != attempt.input_digest
            || chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at)
                .map_err(|_| unavailable())?
                <= Utc::now()
        {
            return Err(unavailable());
        }
        job.load_executable_request()?;
        Ok(Self {
            worker,
            job,
            attempt,
        })
    }

    fn identity(&self, result: &serde_json::Value) -> Result<ResultIdentity> {
        Ok(ResultIdentity {
            workspace_id: self.attempt.workspace_id.clone(),
            job_id: self.attempt.job_id.clone(),
            attempt_id: self.attempt.attempt_id.clone(),
            input_digest: self.attempt.input_digest.clone(),
            submission_digest: crate::backend_job::result_digest(
                result,
                job::ABSOLUTE_MAX_RESULT_BYTES,
            )?
            .0,
        })
    }

    fn saved(&self) -> Result<ResultIdentity> {
        let mut result = self.attempt.result.clone().ok_or_else(unavailable)?;
        let digest =
            crate::backend_job::result_digest(&result, self.job.request.limits.max_result_bytes)?.0;
        if self.attempt.state != BackendJobAttemptState::Completed
            || self.attempt.result_digest.as_ref() != Some(&digest)
            || self.job.result_digest.as_ref() != Some(&digest)
            || self.job.result.as_ref() != Some(&result)
        {
            return Err(unavailable());
        }
        // The consolidation input schema excludes this one Backend-owned field.
        if self.job.request.grants.subjektiv_consolidation.is_some() {
            result
                .as_object_mut()
                .and_then(|object| object.remove("candidate_dispositions"))
                .filter(|v| v.is_array())
                .ok_or_else(unavailable)?;
        }
        self.identity(&result)
    }

    fn submission_identity(&self, request: &SubmitResult) -> Result<ResultIdentity> {
        let identity = self.identity(&request.result)?;
        if identity != request.expected
            || request.dispatch_id.is_empty()
            || request.dispatch_id.len() > 64
        {
            return Err(unavailable());
        }
        Ok(identity)
    }

    fn submit(
        mut self,
        api: &WorkspaceApi,
        request: SubmitResult,
    ) -> ApiResult<(StatusCode, Json<ResultReceipt>)> {
        let identity = self.submission_identity(&request)?;
        if self.attempt.state == BackendJobAttemptState::Dispatched
            && self.job.state == BackendJobState::Pending
        {
            // Only explicit validation *before* admission can invite correction.
            // In particular a domain error after admission may follow a commit,
            // a terminal failure, or retention by the recovery owner.
            let reject = |rebuild_surface| {
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(ResultReceipt::Correctable {
                        identity: identity.clone(),
                        dispatch_id: request.dispatch_id.clone(),
                        rebuild_surface,
                    }),
                )
            };
            if crate::backend_job::result_digest(
                &request.result,
                self.job.request.limits.max_result_bytes,
            )
            .is_err()
            {
                return Ok(reject(false));
            }
            if let Some(grant) = &self.job.request.grants.subjektiv_consolidation {
                if request.result["subject_id"] != grant.subject_id
                    || request.result["candidate_ids"] != serde_json::json!(grant.candidate_ids)
                {
                    return Ok(reject(false));
                }
                match subjektiv_job::validate_result(
                    api,
                    &self.job.request,
                    &self.attempt,
                    &request.result,
                ) {
                    Err(Error::InvalidInput(_)) => return Ok(reject(true)),
                    other => other?,
                }
            }
            let accepted = api.accept_backend_job_result(
                &self.worker,
                &BackendJobResultSubmission {
                    job_id: identity.job_id.clone(),
                    attempt_id: identity.attempt_id.clone(),
                    input_digest: identity.input_digest.clone(),
                    result: request.result,
                },
            )?;
            self.job = accepted.job;
            self.attempt = accepted.attempt;
        }
        if self.saved()? != identity {
            return Err(unavailable().into());
        }
        Ok((StatusCode::OK, Json(ResultReceipt::Accepted { identity })))
    }
}

pub(super) async fn submit(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    headers: HeaderMap,
    source: SignedCaller,
    Json(request): Json<SubmitResult>,
) -> ApiResult<(StatusCode, Json<ResultReceipt>)> {
    api.host_executors
        .host()?
        .run(move || {
            BoundResult::resolve(&api, &path.workspace_id, &headers, source)?.submit(&api, request)
        })
        .await
}

pub(super) async fn lookup(
    State(api): State<WorkspaceApi>,
    AxumPath(path): AxumPath<ScopedWorkspacePath>,
    headers: HeaderMap,
    source: SignedCaller,
) -> ApiResult<([(&'static str, &'static str); 1], Json<ResultReceipt>)> {
    api.host_executors
        .host()?
        .run(move || {
            let identity =
                BoundResult::resolve(&api, &path.workspace_id, &headers, source)?.saved()?;
            Ok((
                [("cache-control", "no-store")],
                Json(ResultReceipt::Accepted { identity }),
            ))
        })
        .await
}

/// Same signed receipt contract. POST requires a live Host owner as well as
/// the exact retained binding. GET does not reopen admission.
#[cfg(unix)]
pub(super) fn postgres_receipt_router(
    catalog: Arc<crate::worker_source::PostgresCatalog>,
    runtime: Arc<super::catalog_worker_create::PostgresWorkerCreate>,
    listen: std::net::SocketAddr,
) -> Router {
    let state = (catalog, runtime, format!("http://{listen}"));
    Router::new()
        .route(ROUTE, get(route_postgres).post(route_postgres))
        .with_state(state)
}

#[cfg(unix)]
type PgLookupState = (
    Arc<crate::worker_source::PostgresCatalog>,
    Arc<super::catalog_worker_create::PostgresWorkerCreate>,
    String,
);

#[cfg(unix)]
async fn route_postgres(
    State((catalog, runtime, audience)): State<PgLookupState>,
    AxumPath(ScopedWorkspacePath { workspace_id }): AxumPath<ScopedWorkspacePath>,
    mut request: Request,
) -> Response {
    let path = signed_request_target(request.uri()).to_owned();
    let method = request.method().as_str().to_owned();
    let Some(proof) = request
        .headers()
        .get(worker_runtime::auth::RUNTIME_REQUEST_SOURCE_PROOF_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
    else {
        return ApiError::from(unavailable()).into_response();
    };
    let digest = match runtime_request_body_digest(&mut request).await {
        Ok(digest) => digest,
        Err(response) => return response,
    };
    let source = match catalog
        .verify_workspace_worker_source(&audience, &proof, &workspace_id, &method, &path, &digest)
        .await
    {
        Ok(source) => source,
        Err(error) => {
            return runtime_request_proof_rejection(&method, &path, &workspace_id, &error);
        }
    };
    let result = async move {
        let worker = RuntimeWorkerRef::new(
            &source.runtime_id,
            source.worker_id.as_deref().ok_or_else(unavailable)?,
        );
        let headers = request.headers();
        if (headers.contains_key("x-yoi-worker-id") || headers.contains_key("x-yoi-runtime-id"))
            && (headers.get("x-yoi-worker-id").and_then(|h| h.to_str().ok())
                != Some(worker.worker_id.as_str())
                || headers
                    .get("x-yoi-runtime-id")
                    .and_then(|h| h.to_str().ok())
                    != Some(worker.runtime_id.as_str()))
        {
            return Err(unavailable());
        }
        runtime
            .observe_runtime_worker(&workspace_id, &source)
            .await?;
        if method == "GET" {
            let identity = catalog
                .with_backend_job_receipt(&workspace_id, &source, |job, attempt| {
                    BoundResult::from_records(worker, job, attempt)?.saved()
                })
                .await?;
            return Ok((StatusCode::OK, ResultReceipt::Accepted { identity }));
        }
        let request = Json::<SubmitResult>::from_request(request, &())
            .await
            .map_err(|_| Error::InvalidInput("Invalid Backend Job result submission".into()))?
            .0;
        let bound = catalog
            .with_backend_job_receipt(&workspace_id, &source, |job, attempt| {
                BoundResult::from_records(worker, job, attempt)
            })
            .await?;
        let identity = bound.submission_identity(&request)?;
        if bound.attempt.state != BackendJobAttemptState::Dispatched
            || bound.job.state != BackendJobState::Pending
        {
            return Err(unavailable());
        }
        let owner = crate::backend_job_host_effects::JobHostOwner::try_from(&bound.attempt)?;
        let effects = runtime
            .job_owners
            .existing(&workspace_id)?
            .ok_or_else(unavailable)?
            .effects(&owner)
            .map_err(|_| unavailable())?;
        let gate_effects = effects.clone();
        let gate_owner = owner.clone();
        let lease = tokio::task::spawn_blocking(move || gate_effects.admit(&gate_owner))
            .await
            .map_err(|_| Error::DbExecutorUnavailable)??;
        if crate::backend_job::result_digest(
            &request.result,
            bound.job.request.limits.max_result_bytes,
        )
        .is_err()
        {
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                ResultReceipt::Correctable {
                    identity,
                    dispatch_id: request.dispatch_id,
                    rebuild_surface: false,
                },
            ));
        }
        let submission = BackendJobResultSubmission {
            job_id: identity.job_id.clone(),
            attempt_id: identity.attempt_id.clone(),
            input_digest: identity.input_digest.clone(),
            result: request.result,
        };
        let memory = bound.job.request.grants.subjektiv_consolidation.is_some();
        let journal = bound.job.request.grants.subjektiv_journal.is_some();
        // Own the accepted lease until the DB writer returns; cancellation of
        // an HTTP waiter must not create apparent absence of a Host callback.
        tokio::spawn(async move {
            let _lease = lease;
            let accepted = if memory {
                use crate::backend_job::CatalogMemoryResult as Outcome;
                match catalog
                    .accept_memory_job_result(owner.clone(), source, submission)
                    .await?
                {
                    Outcome::Accepted(accepted) => *accepted,
                    Outcome::Correctable { rebuild_surface } => {
                        return Ok((
                            StatusCode::UNPROCESSABLE_ENTITY,
                            ResultReceipt::Correctable {
                                identity,
                                dispatch_id: request.dispatch_id,
                                rebuild_surface,
                            },
                        ));
                    }
                }
            } else if journal {
                catalog
                    .accept_journal_child_result(owner.clone(), source, submission)
                    .await?
            } else {
                catalog
                    .accept_generic_job_result(&workspace_id, &source, &owner, &submission)
                    .await?
            };
            effects.close_admission(&owner)?;
            if BoundResult::from_records(owner.worker, accepted.job, accepted.attempt)?.saved()?
                != identity
            {
                return Err(unavailable());
            }
            Ok((StatusCode::OK, ResultReceipt::Accepted { identity }))
        })
        .await
        .map_err(|_| Error::DbOperationOutcomeUnknown)?
    }
    .await;
    match result {
        Ok((status, receipt)) => {
            (status, [("cache-control", "no-store")], Json(receipt)).into_response()
        }
        Err(error) => ApiError::from(error).into_response(),
    }
}
