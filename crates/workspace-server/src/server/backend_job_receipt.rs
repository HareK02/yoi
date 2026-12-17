//! Only this Worker's current attempt is addressable. Never serialize the Job
//! record (including its input), or run recovery/application during lookup.
use super::*;
use crate::backend_job::BackendJobRecord;
use job::receipt::{ResultIdentity, ResultReceipt, SubmitResult};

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
        if attempt.worker.as_ref() != Some(&worker)
            || attempt.runtime_run_id.is_none()
            || job.current_attempt != attempt.attempt
            || job.input_digest != attempt.input_digest
            || chrono::DateTime::parse_from_rfc3339(&attempt.deadline_at)
                .map_err(|_| unavailable())?
                <= Utc::now()
        {
            return Err(unavailable().into());
        }
        job.load_executable_request()?;
        subject_authorization::authorize_job_input(api, &job.request)?;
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

    fn submit(
        mut self,
        api: &WorkspaceApi,
        request: SubmitResult,
    ) -> ApiResult<(StatusCode, Json<ResultReceipt>)> {
        let identity = self.identity(&request.result)?;
        if identity != request.expected
            || request.dispatch_id.is_empty()
            || request.dispatch_id.len() > 64
        {
            return Err(unavailable().into());
        }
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
