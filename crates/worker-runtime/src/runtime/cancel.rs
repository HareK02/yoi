//! Retained cancellation admission evidence belongs to the Worker aggregate.
//! The initial unknown result is committed before dispatch. Replays and queries
//! only read it, including after interrupted dispatch; they never resume a command.
use super::*;
use crate::execution::WorkerExecutionOutcome;
use runtime_api::{
    WorkerCancelOutcome, WorkerCancelRequest, WorkerCancelResult, WorkerCancelStage,
};
use serde::{Deserialize, Serialize};

pub(super) const CANCEL_RESULT_CAPACITY: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CancelRequestResult {
    pub(crate) request: WorkerCancelRequest,
    pub(crate) outcome: WorkerCancelOutcome,
}

impl CancelRequestResult {
    fn replay(
        &self,
        worker_id: WorkerId,
        request: &WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RuntimeError> {
        if self.request != *request {
            return Err(RuntimeError::CancelRequestConflict { worker_id });
        }
        Ok(WorkerCancelResult {
            request_id: request.request_id.clone(),
            replayed: true,
            recording_failure: None,
            outcome: self.outcome.clone(),
        })
    }
}

pub(super) fn validate_cancel_request(request: &WorkerCancelRequest) -> Result<(), RuntimeError> {
    request
        .validate()
        .map_err(|message| RuntimeError::InvalidRequest(message.into()))
}

pub(crate) fn validate_cancel_results(
    results: &BTreeMap<String, CancelRequestResult>,
) -> Result<(), RuntimeError> {
    if results.len() > CANCEL_RESULT_CAPACITY {
        return Err(RuntimeError::InvalidRequest(
            "Cancel result capacity exceeded".into(),
        ));
    }
    for (id, saved) in results {
        validate_cancel_request(&saved.request)?;
        saved
            .outcome
            .validate()
            .map_err(|message| RuntimeError::InvalidRequest(message.into()))?;
        if id != &saved.request.request_id || matches!(saved.outcome, WorkerCancelOutcome::NotFound)
        {
            return Err(RuntimeError::InvalidRequest(
                "Invalid retained Cancel identity or outcome".into(),
            ));
        }
    }
    Ok(())
}

impl Runtime {
    pub fn cancel_worker_operation_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RuntimeError> {
        self.cancel_worker_operation_with_scope(worker_ref, request, Some(scope))
    }

    pub fn cancel_worker_operation(
        &self,
        worker_ref: &WorkerRef,
        request: WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RuntimeError> {
        self.cancel_worker_operation_with_scope(worker_ref, request, None)
    }

    pub fn worker_cancel_outcome_scoped(
        &self,
        scope: &RuntimeWorkspaceScope,
        worker_ref: &WorkerRef,
        request: WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RuntimeError> {
        self.worker_cancel_outcome_with_scope(worker_ref, request, Some(scope))
    }

    pub fn worker_cancel_outcome(
        &self,
        worker_ref: &WorkerRef,
        request: WorkerCancelRequest,
    ) -> Result<WorkerCancelResult, RuntimeError> {
        self.worker_cancel_outcome_with_scope(worker_ref, request, None)
    }

    // Read authorization must not bind a previously absent Workspace owner.
    fn authorize_cancel_scope(
        &self,
        worker_ref: &WorkerRef,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<(), RuntimeError> {
        let mut state = self.lock()?;
        state.ensure_worker_ref(worker_ref)?;
        if let Some(scope) = scope {
            if !state
                .worker(worker_ref)?
                .belongs_to_workspace(&scope.workspace_id)
            {
                return Err(RuntimeError::WorkerNotFound {
                    worker_id: worker_ref.worker_id,
                });
            }
            state.ensure_workspace_owner(scope, false)?;
        }
        state.refresh_uncertain_worker_write(worker_ref)
    }

    fn worker_cancel_outcome_with_scope(
        &self,
        worker_ref: &WorkerRef,
        request: WorkerCancelRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<WorkerCancelResult, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        self.authorize_cancel_scope(worker_ref, scope)?;
        validate_cancel_request(&request)?;
        let state = self.lock()?;
        match state
            .worker(worker_ref)?
            .cancel_results
            .get(&request.request_id)
        {
            Some(saved) => saved.replay(worker_ref.worker_id, &request),
            None => Ok(WorkerCancelResult {
                request_id: request.request_id,
                replayed: false,
                recording_failure: None,
                outcome: WorkerCancelOutcome::NotFound,
            }),
        }
    }

    fn cancel_worker_operation_with_scope(
        &self,
        worker_ref: &WorkerRef,
        request: WorkerCancelRequest,
        scope: Option<&RuntimeWorkspaceScope>,
    ) -> Result<WorkerCancelResult, RuntimeError> {
        let operation_lock = self.worker_operation_lock(worker_ref.worker_id)?;
        let _operation_guard = operation_lock
            .lock()
            .map_err(|_| RuntimeError::StatePoisoned)?;
        self.authorize_cancel_scope(worker_ref, scope)?;
        validate_cancel_request(&request)?;
        {
            let mut state = self.lock()?;
            let worker = state.worker(worker_ref)?;
            // Historical exact replay wins over the current observation fence.
            if let Some(saved) = worker.cancel_results.get(&request.request_id) {
                return saved.replay(worker_ref.worker_id, &request);
            }
            if worker.restore_guard.observation_token != request.expected_observation_token {
                return Err(RuntimeError::CancelObservationStale {
                    worker_id: worker_ref.worker_id,
                });
            }
            // Only the caller selects a new operation identity. Historical unknown
            // outcomes prohibit automatic retry, not explicit later cancellation.
            if worker.cancel_results.len() >= CANCEL_RESULT_CAPACITY {
                return Err(RuntimeError::CancelResultCapacity {
                    worker_id: worker_ref.worker_id,
                });
            }
            let mut candidate = worker.clone();
            candidate.cancel_results.insert(
                request.request_id.clone(),
                CancelRequestResult {
                    request: request.clone(),
                    outcome: WorkerCancelOutcome::Unconfirmed {
                        cause: RuntimeControlCause::ResultUnavailable,
                        stage: WorkerCancelStage::Admission,
                        command: None,
                    },
                },
            );
            #[cfg(feature = "fs-store")]
            if let Some(store) = state.fs_store() {
                store.preflight_cancel_result(&candidate.persisted_record())?;
            }
            // A failed/unknown admission write must not dispatch. Existing aggregate
            // write fencing controls canonical refresh before any later operation.
            state.persist_worker_record_with_fence(&candidate)?;
            state.workers.insert(worker_ref.worker_id, candidate);
        }
        tracing::debug!(worker_id = %worker_ref.worker_id, request_id = %request.request_id,
            "Cancel admission evidence retained before dispatch");
        let outcome = match self.cancel_worker_locked(worker_ref, request.reason.clone()) {
            Ok(ack) if ack.command.is_none() && ack.status == WorkerStatus::Stopped => {
                WorkerCancelOutcome::AlreadyStopped
            }
            Ok(ack) => {
                let outcome = WorkerCancelOutcome::Accepted {
                    command: ack.command.clone(),
                };
                if outcome.validate().is_ok() {
                    outcome
                } else {
                    WorkerCancelOutcome::Unconfirmed {
                        cause: RuntimeControlCause::ResultUnavailable,
                        stage: WorkerCancelStage::CommandObservation,
                        command: ack.command,
                    }
                }
            }
            Err(error) => cancel_failure_outcome(&error),
        };
        let recording = (|| -> Result<(), RuntimeError> {
            let mut state = self.lock()?;
            let mut candidate = state.worker(worker_ref)?.clone();
            candidate
                .cancel_results
                .get_mut(&request.request_id)
                .expect("durable Cancel admission")
                .outcome = outcome.clone();
            state.persist_worker_record_with_fence(&candidate)?;
            state.workers.insert(worker_ref.worker_id, candidate);
            Ok(())
        })();
        // Storage failure does not erase a Controller disposition we observed.
        // Only the response carries this unsaved evidence; canonical lookup still
        // refreshes the existing write fence and never dispatches or repairs a command.
        let recording_failure = recording.err().map(|error| error.control_cause());
        if let Some(cause) = recording_failure {
            tracing::warn!(worker_id = %worker_ref.worker_id, request_id = %request.request_id,
                cause = cause.reason(), "Cancel outcome observed but final recording failed");
        }
        Ok(WorkerCancelResult {
            request_id: request.request_id,
            replayed: false,
            outcome,
            recording_failure,
        })
    }
}

fn cancel_failure_outcome(error: &RuntimeError) -> WorkerCancelOutcome {
    let cause = error.control_cause();
    let command = error.command_result().cloned();
    if let Some(protocol::WorkerCommandResult::Acknowledged { acknowledgement }) = &command {
        if acknowledgement.command == protocol::WorkerCommandKind::Cancel {
            // This receipt settles admission even when another backend effect failed.
            return if acknowledgement.disposition == protocol::WorkerCommandDisposition::Accepted {
                WorkerCancelOutcome::Accepted { command }
            } else {
                WorkerCancelOutcome::Rejected {
                    cause: RuntimeControlCause::from_command_result(command.as_ref().unwrap())
                        .expect("rejected Controller acknowledgement has a cause"),
                    stage: WorkerCancelStage::ControllerAdmission,
                    command,
                }
            };
        }
    }
    let unrelated_command = command.as_ref().is_some_and(|command| match command {
        protocol::WorkerCommandResult::Acknowledged { acknowledgement } => {
            acknowledgement.command != protocol::WorkerCommandKind::Cancel
        }
        protocol::WorkerCommandResult::NotDelivered { command, .. }
        | protocol::WorkerCommandResult::Unconfirmed { command, .. } => {
            *command != protocol::WorkerCommandKind::Cancel
        }
    });
    let stage = match &command {
        Some(_) if unrelated_command => WorkerCancelStage::CommandObservation,
        Some(protocol::WorkerCommandResult::Acknowledged { .. }) => {
            WorkerCancelStage::ControllerAdmission
        }
        Some(protocol::WorkerCommandResult::Unconfirmed { .. }) => {
            WorkerCancelStage::CommandObservation
        }
        Some(protocol::WorkerCommandResult::NotDelivered { .. }) => {
            WorkerCancelStage::ControllerAdmission
        }
        None if error.execution_result().is_some()
            && matches!(
                cause,
                RuntimeControlCause::ResultUnavailable
                    | RuntimeControlCause::CommandAcknowledgementTimedOut
                    | RuntimeControlCause::CommandSendFailed
            ) =>
        {
            WorkerCancelStage::CommandObservation
        }
        None if error.execution_result().is_some()
            || matches!(
                error,
                RuntimeError::WorkerExecutionUnavailable { .. }
                    | RuntimeError::ExecutionBackendUnavailable { .. }
            ) =>
        {
            WorkerCancelStage::ExecutionLookup
        }
        None => WorkerCancelStage::Admission,
    };
    let unconfirmed = matches!(
        &command,
        Some(protocol::WorkerCommandResult::Unconfirmed { .. })
    ) || unrelated_command
        || error_contract::FailureCause::identity(&cause).category
            == error_contract::Category::Unknown
        || (command.is_none()
            && error
                .execution_result()
                .is_some_and(|result| result.outcome == WorkerExecutionOutcome::Errored));
    if unconfirmed {
        WorkerCancelOutcome::Unconfirmed {
            cause,
            stage,
            command,
        }
    } else {
        WorkerCancelOutcome::Rejected {
            cause,
            stage,
            command,
        }
    }
}
