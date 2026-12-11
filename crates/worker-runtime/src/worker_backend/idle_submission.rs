//! Ordinary Runtime idle-only input uses the Controller's private typed reply.
//! Public protocol events are observations, not this caller's admission authority.

use super::{WorkerExecutionOperation, WorkerExecutionResult};
use protocol::control_failure::RuntimeControlCause;
use worker::controller::{SubmissionError, SubmissionReceipt, SubmissionRejection};

fn accepted_receipt(
    operation: WorkerExecutionOperation,
    receipt: SubmissionReceipt,
) -> WorkerExecutionResult {
    let mut result = WorkerExecutionResult::accepted_submission(
        operation,
        receipt.submission_request_id,
        receipt.submission_id,
        receipt.disposition,
    );
    result
        .submission
        .as_mut()
        .expect("submission receipt")
        .outcome = receipt.outcome;
    result
}

/// Project facts into existing Runtime DTOs. Diagnostic text is never inspected
/// to decide whether dispatch, acceptance, or a persistence failure is known.
pub(super) fn execution_result(
    operation: WorkerExecutionOperation,
    submission: Result<SubmissionReceipt, SubmissionError>,
) -> WorkerExecutionResult {
    let error = match submission {
        Ok(receipt) => return accepted_receipt(operation, receipt),
        Err(error) => error,
    };
    let message = error.to_string();
    match error {
        SubmissionError::Busy { .. } => WorkerExecutionResult::busy(
            operation,
            format!("{message}. WorkerSendInput never queues input; use WorkerNotify for work already in progress."),
        )
        .with_control_cause(RuntimeControlCause::ExecutionRejected),
        SubmissionError::Stopped { .. } => WorkerExecutionResult::rejected(operation, message)
            .with_control_cause(RuntimeControlCause::ExecutionUnavailable),
        SubmissionError::SubjectReleaseReserved { .. } => {
            WorkerExecutionResult::rejected(operation, message)
                .with_control_cause(RuntimeControlCause::CommandSubjectReleaseReserved)
        }
        SubmissionError::Rejected { reason, .. } => {
            let cause = match reason {
                SubmissionRejection::EmptyRequestId
                | SubmissionRejection::RequestIdLimit
                | SubmissionRejection::EmptyInput
                | SubmissionRejection::InvalidInvocation(_) => RuntimeControlCause::InvalidRequest,
                _ => RuntimeControlCause::ExecutionRejected,
            };
            WorkerExecutionResult::rejected(operation, message).with_control_cause(cause)
        }
        SubmissionError::AcceptancePersistenceFailure { .. } => {
            WorkerExecutionResult::errored(operation, message)
                .with_control_cause(RuntimeControlCause::PersistenceFailed)
        }
        SubmissionError::ReceiptUnavailable { .. } | SubmissionError::AdmissionUnknown { .. } => {
            WorkerExecutionResult::errored(operation, message)
                .with_control_cause(RuntimeControlCause::ResultUnavailable)
        }
        SubmissionError::AcceptedDeliveryUnknown { receipt } => {
            // Acceptance and delivery acknowledgement are independent facts.
            // Keep the exact durable receipt even though this operation errored.
            let mut result = accepted_receipt(operation, receipt);
            result.outcome = crate::execution::WorkerExecutionOutcome::Errored;
            result.control_cause = Some(RuntimeControlCause::ResultUnavailable);
            result.message = Some(message);
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::WorkerExecutionOutcome;

    fn receipt() -> SubmissionReceipt {
        SubmissionReceipt {
            submission_request_id: "request-typed".into(),
            submission_id: "durable-typed".into(),
            disposition: protocol::SubmissionDisposition::Started,
            outcome: protocol::SubmissionOutcome::InputCommitted,
        }
    }

    #[test]
    fn accepted_and_accepted_delivery_unknown_preserve_exact_receipt() {
        let accepted = execution_result(WorkerExecutionOperation::Input, Ok(receipt()));
        assert_eq!(accepted.outcome, WorkerExecutionOutcome::Accepted);
        assert_eq!(accepted.control_cause, None);
        let unknown = execution_result(
            WorkerExecutionOperation::Input,
            Err(SubmissionError::AcceptedDeliveryUnknown { receipt: receipt() }),
        );
        assert_eq!(unknown.outcome, WorkerExecutionOutcome::Errored);
        assert_eq!(
            unknown.control_cause,
            Some(RuntimeControlCause::ResultUnavailable)
        );
        assert_eq!(unknown.submission, accepted.submission);
        let ack = unknown.submission.unwrap();
        assert_eq!(ack.submission_request_id, "request-typed");
        assert_eq!(ack.submission_id, "durable-typed");
        assert_eq!(ack.disposition, protocol::SubmissionDisposition::Started);
        assert_eq!(ack.outcome, protocol::SubmissionOutcome::InputCommitted);
    }

    #[test]
    fn typed_refusals_persistence_failure_and_unknown_are_distinct() {
        let id = || "request-typed".to_owned();
        for (error, outcome, cause) in [
            (
                SubmissionError::Busy {
                    submission_request_id: id(),
                    state: protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                        protocol::WorkerRunState::Running,
                    )),
                },
                WorkerExecutionOutcome::Busy,
                RuntimeControlCause::ExecutionRejected,
            ),
            (
                SubmissionError::Stopped {
                    submission_request_id: id(),
                },
                WorkerExecutionOutcome::Rejected,
                RuntimeControlCause::ExecutionUnavailable,
            ),
            (
                SubmissionError::SubjectReleaseReserved {
                    submission_request_id: id(),
                },
                WorkerExecutionOutcome::Rejected,
                RuntimeControlCause::CommandSubjectReleaseReserved,
            ),
            (
                SubmissionError::Rejected {
                    submission_request_id: id(),
                    reason: SubmissionRejection::IdempotencyConflict,
                },
                WorkerExecutionOutcome::Rejected,
                RuntimeControlCause::ExecutionRejected,
            ),
            (
                SubmissionError::Rejected {
                    submission_request_id: id(),
                    reason: SubmissionRejection::EmptyInput,
                },
                WorkerExecutionOutcome::Rejected,
                RuntimeControlCause::InvalidRequest,
            ),
            (
                SubmissionError::AcceptancePersistenceFailure {
                    submission_request_id: id(),
                    // Words resembling another outcome cannot alter the type.
                    message: "busy stopped admission unknown".into(),
                },
                WorkerExecutionOutcome::Errored,
                RuntimeControlCause::PersistenceFailed,
            ),
            (
                SubmissionError::ReceiptUnavailable {
                    submission_request_id: id(),
                    message: "rejected".into(),
                },
                WorkerExecutionOutcome::Errored,
                RuntimeControlCause::ResultUnavailable,
            ),
            (
                SubmissionError::AdmissionUnknown {
                    submission_request_id: id(),
                },
                WorkerExecutionOutcome::Errored,
                RuntimeControlCause::ResultUnavailable,
            ),
        ] {
            let result = execution_result(WorkerExecutionOperation::Input, Err(error));
            assert_eq!(result.outcome, outcome);
            assert_eq!(result.control_cause, Some(cause));
            assert!(result.submission.is_none());
        }
    }
}
