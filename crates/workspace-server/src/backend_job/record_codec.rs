//! Decode the same retained observations for both SQL backends.

use super::*;

pub(crate) type JobRow = (
    String,
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
);

pub(crate) type AttemptRow = (
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

pub(crate) fn decode_job_row(workspace_id: &str, row: JobRow) -> Result<BackendJobRecord> {
    let (
        request_json,
        intent_fingerprint,
        state,
        current_attempt,
        result_json,
        result_digest,
        failure_category,
        failure_detail,
        created_at,
        updated_at,
        completed_at,
        input_digest,
        input_disposition,
        failure_cause,
    ) = row;
    let request_value: serde_json::Value = serde_json::from_str(&request_json)
        .map_err(|error| Error::Store(format!("invalid stored Backend Job request: {error}")))?;
    if request_value.get("input").is_none() {
        return Err(Error::Store(
            "stored Backend Job input field is missing".into(),
        ));
    }
    let request: BackendJobRequest = serde_json::from_value(request_value)
        .map_err(|error| Error::Store(format!("invalid stored Backend Job request: {error}")))?;
    let result = result_json
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(|error| Error::Store(format!("invalid stored Backend Job result: {error}")))?;
    let current_attempt = u8::try_from(current_attempt)
        .map_err(|_| Error::Store("Backend Job attempt number is out of range".to_string()))?;
    Ok(BackendJobRecord {
        workspace_id: workspace_id.to_string(),
        request,
        intent_fingerprint,
        input_digest,
        input_disposition: serde_json::from_value(serde_json::Value::String(input_disposition))
            .map_err(|e| Error::Store(format!("invalid Job input disposition: {e}")))?,
        state: BackendJobState::parse(&state)?,
        current_attempt,
        result,
        result_digest,
        failure_category,
        failure_detail,
        failure_cause: failure_cause.map(crate::backend_job::StoredFailure::from_storage),
        created_at,
        updated_at,
        completed_at,
    })
}

pub(crate) fn decode_attempt_row(
    workspace_id: &str,
    job_id: &str,
    attempt_id: &str,
    row: AttemptRow,
) -> Result<BackendJobAttemptRecord> {
    let (
        attempt,
        input_digest,
        state,
        runtime_id,
        worker_id,
        runtime_run_id,
        dispatched_at,
        deadline_at,
        result_json,
        result_digest,
        failure_category,
        failure_detail,
        worker_cleanup_state,
        worker_cleanup_failure_category,
        worker_cleanup_failure_detail,
        worker_cleanup_updated_at,
        worker_cleanup_completed_at,
        created_at,
        updated_at,
        completed_at,
        allocation_precluded_at,
        failure_cause,
        worker_cleanup_failure_cause,
        result_application_disposition,
        result_application_recorded_at,
    ) = row;
    let worker = match (runtime_id, worker_id) {
        (Some(runtime_id), Some(worker_id)) => Some(RuntimeWorkerRef::new(runtime_id, worker_id)),
        (None, None) => None,
        _ => {
            return Err(Error::Store(
                "Backend Job attempt has a partial Worker binding".to_string(),
            ));
        }
    };
    let result = result_json
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(|error| {
            Error::Store(format!(
                "invalid stored Backend Job attempt result: {error}"
            ))
        })?;
    let attempt = u8::try_from(attempt)
        .map_err(|_| Error::Store("Backend Job attempt number is out of range".to_string()))?;
    Ok(BackendJobAttemptRecord {
        workspace_id: workspace_id.to_string(),
        job_id: job_id.to_string(),
        attempt_id: attempt_id.to_string(),
        attempt,
        input_digest,
        state: BackendJobAttemptState::parse(&state)?,
        worker,
        runtime_run_id,
        dispatched_at,
        allocation_precluded_at,
        deadline_at,
        result,
        result_digest,
        failure_category,
        failure_detail,
        failure_cause: failure_cause.map(crate::backend_job::StoredFailure::from_storage),
        worker_cleanup_failure_cause: worker_cleanup_failure_cause
            .map(crate::backend_job::StoredFailure::from_storage),
        result_application_disposition: result_application_disposition
            .as_deref()
            .map(JobResultApplicationDisposition::parse)
            .transpose()?,
        result_application_recorded_at,
        worker_cleanup_state: worker_cleanup_state
            .as_deref()
            .map(BackendJobWorkerCleanupState::parse)
            .transpose()?,
        worker_cleanup_failure_category,
        worker_cleanup_failure_detail,
        worker_cleanup_updated_at,
        worker_cleanup_completed_at,
        created_at,
        updated_at,
        completed_at,
    })
}
