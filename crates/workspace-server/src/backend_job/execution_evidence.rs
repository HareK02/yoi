//! Storage-independent validation of retained execution and Host evidence.
use super::BackendJobAttemptRecord;
use crate::{Error, Result};
use worker_runtime::identity::RuntimeWorkerRef;

pub(crate) fn validate_fence(
    expected: &BackendJobAttemptRecord,
    controller: &str,
    host: &str,
) -> Result<crate::backend_job_host_effects::JobHostOwner> {
    use crate::backend_job_host_effects::JobHostOwner;
    use worker_runtime::execution::{WorkerExecutionTermination, WorkerExecutionTerminationScope};
    if controller.len() > 65536 || host.len() > 8192 {
        return Err(Error::InvalidInput(
            "execution evidence exceeds bound".into(),
        ));
    }
    let owner = JobHostOwner::try_from(expected)?;
    let host: JobHostOwner = serde_json::from_str(host)
        .map_err(|_| Error::InvalidInput("typed Host drain evidence required".into()))?;
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum ExecutionEvidence {
        NormalStopped {
            normal_stopped: bool,
            worker: RuntimeWorkerRef,
            observation_token: String,
            termination: Option<WorkerExecutionTermination>,
        },
        Controller(WorkerExecutionTermination),
    }
    let evidence: ExecutionEvidence = serde_json::from_str(controller).map_err(|_| {
        Error::InvalidInput("typed normal-Stopped or Controller evidence required".into())
    })?;
    if host != owner {
        return Err(Error::InvalidInput(
            "Host drain must confirm the exact execution owner".into(),
        ));
    }
    match evidence {
        ExecutionEvidence::NormalStopped {
            normal_stopped,
            worker,
            observation_token,
            termination,
        } => {
            // The private Runtime action validates allocation/binding/token and
            // holds its operation lock across fence and settlement. Historical
            // termination is retained provenance, not an additional stop gate.
            let _provenance = termination;
            if !normal_stopped || worker != owner.worker || observation_token.trim().is_empty() {
                return Err(Error::InvalidInput(
                    "normal-Stopped evidence requires the exact Worker and lifecycle token".into(),
                ));
            }
        }
        ExecutionEvidence::Controller(ended) => {
            // Historical Controller receipts independently fence this Worker;
            // submissions diagnose provenance rather than execution termination.
            if ended.scope != WorkerExecutionTerminationScope::Controller
                || !ended.feature_failures.is_empty()
                || ended.execution_id.is_nil()
                || ended.shutdown_command_id.is_none()
                || ended.worker_ref.worker_id.to_string() != owner.worker.worker_id
            {
                return Err(Error::InvalidInput("Controller/Feature/background and Host drain must confirm the exact owner independently".into()));
            }
        }
    }
    Ok(owner)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ExecutionBinding {
    attempt_id: String,
    attempt: u8,
    input_digest: String,
    worker: Option<RuntimeWorkerRef>,
    runtime_run_id: Option<String>,
}

impl From<&BackendJobAttemptRecord> for ExecutionBinding {
    fn from(value: &BackendJobAttemptRecord) -> Self {
        Self {
            attempt_id: value.attempt_id.clone(),
            attempt: value.attempt,
            input_digest: value.input_digest.clone(),
            worker: value.worker.clone(),
            runtime_run_id: value.runtime_run_id.clone(),
        }
    }
}

pub(crate) fn allocation_precluded(attempt: &BackendJobAttemptRecord) -> Result<bool> {
    use super::BackendJobAttemptState;
    if attempt.allocation_precluded_at.is_some() {
        if attempt.state != BackendJobAttemptState::Failed
            || attempt.worker.is_some()
            || attempt.runtime_run_id.is_some()
            || attempt.dispatched_at.is_some()
            || attempt.allocation_precluded_at != attempt.completed_at
        {
            return Err(Error::Store(
                "invalid pre-allocation rejection proof".into(),
            ));
        }
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn retained_fence_matches(
    expected: &BackendJobAttemptRecord,
    current: &[BackendJobAttemptRecord],
    controller: &str,
    host: &str,
    bindings: &str,
) -> Result<bool> {
    let bindings: Vec<ExecutionBinding> = serde_json::from_str(bindings)
        .map_err(|_| Error::Store("invalid execution fence history".into()))?;
    // Later owners do not inherit this fence. Earlier binding changes invalidate
    // its full-history evidence, while ordinary result/cleanup progress does not.
    if bindings.is_empty()
        || !bindings.iter().all(|binding| {
            current
                .iter()
                .any(|attempt| ExecutionBinding::from(attempt) == *binding)
        })
    {
        return Ok(false);
    }
    validate_fence(expected, controller, host).map(|_| true)
}
