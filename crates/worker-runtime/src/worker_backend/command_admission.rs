//! Bounded observation of the actual Controller's admission, not operation completion.

use super::*;
use protocol::control_failure::RuntimeControlCause;
use protocol::{
    WorkerCommandDelivery, WorkerCommandDisposition, WorkerCommandKind,
    WorkerCommandObservationFailure, WorkerCommandResult,
};

pub(super) fn controller_command_identity(method: &Method) -> Option<(u64, WorkerCommandKind)> {
    let (envelope, kind) = match method {
        Method::Cancel { command } => (command, WorkerCommandKind::Cancel),
        Method::Compact { command } => (command, WorkerCommandKind::Compact),
        Method::Pause { command } => (command, WorkerCommandKind::Pause),
        Method::Resume { command } => (command, WorkerCommandKind::Resume),
        Method::Shutdown { command } => (command, WorkerCommandKind::Shutdown),
        _ => return None,
    };
    Some((envelope.command_id, kind))
}

pub(super) async fn observe_command<Fut>(
    operation: WorkerExecutionOperation,
    send: Fut,
    command: WorkerCommandKind,
    command_id: Option<u64>,
    timeout: Duration,
) -> WorkerExecutionResult
where
    Fut: Future<
        Output = Result<protocol::WorkerCommandAcknowledgement, worker::WorkerCommandSendError>,
    >,
{
    let evidence = match tokio::time::timeout(timeout, send).await {
        Ok(Ok(acknowledgement)) => WorkerCommandResult::Acknowledged { acknowledgement },
        Ok(Err(worker::WorkerCommandSendError::NotDelivered {
            command,
            command_id,
            reason,
        })) => {
            // The send owner has a concrete cause that the public admission
            // evidence cannot represent. Preserve it without inventing an ID
            // or inferring a cause from diagnostics or Controller state.
            let cause = match reason {
                worker::WorkerCommandNotDeliveredReason::ControllerClosed => {
                    RuntimeControlCause::CommandControllerClosed
                }
                worker::WorkerCommandNotDeliveredReason::SubjectReleaseReserved => {
                    RuntimeControlCause::CommandSubjectReleaseReserved
                }
                worker::WorkerCommandNotDeliveredReason::CommandIdExhausted => {
                    RuntimeControlCause::CommandIdExhausted
                }
            };
            return command_execution_result(
                operation,
                WorkerCommandResult::NotDelivered {
                    command,
                    command_id,
                },
            )
            .with_control_cause(cause);
        }
        Ok(Err(worker::WorkerCommandSendError::AdmissionUnknown {
            command,
            command_id,
        })) => WorkerCommandResult::Unconfirmed {
            command,
            command_id,
            delivery: WorkerCommandDelivery::Enqueued,
            reason: WorkerCommandObservationFailure::Closed,
        },
        Ok(Err(worker::WorkerCommandSendError::NotACommand)) => WorkerCommandResult::NotDelivered {
            command,
            command_id,
        },
        Err(_) => WorkerCommandResult::Unconfirmed {
            command,
            command_id,
            // Cancellation can race enqueue or Controller dequeue. Without a
            // receipt neither delivery nor a generated Host ID can be inferred.
            delivery: WorkerCommandDelivery::Unknown,
            reason: WorkerCommandObservationFailure::TimedOut,
        },
    };
    command_execution_result(operation, evidence)
}

pub(super) fn command_execution_result(
    operation: WorkerExecutionOperation,
    evidence: WorkerCommandResult,
) -> WorkerExecutionResult {
    let mut result = match &evidence {
        WorkerCommandResult::Acknowledged { acknowledgement }
            if acknowledgement.disposition == WorkerCommandDisposition::Accepted =>
        {
            WorkerExecutionResult::accepted(operation)
        }
        WorkerCommandResult::Acknowledged { acknowledgement } => WorkerExecutionResult::rejected(
            operation,
            format!(
                "Controller command {} {:?} rejected: {:?}",
                acknowledgement.command_id, acknowledgement.command, acknowledgement.disposition
            ),
        ),
        WorkerCommandResult::NotDelivered { .. } => WorkerExecutionResult::rejected(
            operation,
            "command was not delivered to the Controller",
        ),
        WorkerCommandResult::Unconfirmed { .. } => WorkerExecutionResult::errored(
            operation,
            "Controller admission is unconfirmed; do not resend as a fresh command. Exact retry requires the original ID on the same endpoint within its retained admission window",
        ),
    };
    // Acknowledgement snapshots are evidence for this command only. State
    // observation remains owned by the Controller stream, not this result path.
    result.control_cause = RuntimeControlCause::from_command_result(&evidence);
    result.command = Some(evidence);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn admission_timeout_and_endpoint_loss_are_not_rejections() {
        let timed_out = observe_command(
            WorkerExecutionOperation::Cancel,
            std::future::pending(),
            WorkerCommandKind::Cancel,
            None,
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(
            timed_out.command.as_ref(),
            Some(WorkerCommandResult::Unconfirmed {
                command_id: None,
                delivery: WorkerCommandDelivery::Unknown,
                reason: WorkerCommandObservationFailure::TimedOut,
                ..
            })
        ));
        let closed = observe_command(
            WorkerExecutionOperation::Input,
            async {
                Err(worker::WorkerCommandSendError::AdmissionUnknown {
                    command: WorkerCommandKind::Compact,
                    command_id: Some(39),
                })
            },
            WorkerCommandKind::Compact,
            Some(39),
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(
            closed.command.as_ref(),
            Some(WorkerCommandResult::Unconfirmed {
                command_id: Some(39),
                delivery: WorkerCommandDelivery::Enqueued,
                reason: WorkerCommandObservationFailure::Closed,
                ..
            })
        ));
        for (result, cause) in [
            (
                timed_out,
                RuntimeControlCause::CommandAcknowledgementTimedOut,
            ),
            (closed, RuntimeControlCause::ResultUnavailable),
        ] {
            assert_eq!(
                result.outcome,
                crate::execution::WorkerExecutionOutcome::Errored
            );
            assert_eq!(result.control_cause, Some(cause));
            assert_eq!(
                error_contract::FailureCause::identity(&cause).category,
                error_contract::Category::Unknown
            );
        }
    }

    async fn assert_not_delivered_cause(
        reason: worker::WorkerCommandNotDeliveredReason,
        cause: RuntimeControlCause,
    ) {
        let result = observe_command(
            WorkerExecutionOperation::Cancel,
            async move {
                Err(worker::WorkerCommandSendError::NotDelivered {
                    command: WorkerCommandKind::Cancel,
                    command_id: None,
                    reason,
                })
            },
            WorkerCommandKind::Cancel,
            None,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(
            result.outcome,
            crate::execution::WorkerExecutionOutcome::Rejected
        );
        assert_eq!(result.control_cause, Some(cause));
        assert_eq!(
            result.command,
            Some(WorkerCommandResult::NotDelivered {
                command: WorkerCommandKind::Cancel,
                command_id: None,
            })
        );
        assert!(result.worker_state.is_none());
        let wire = serde_json::to_value(&result).unwrap();
        assert_eq!(wire["control_cause"], cause.reason());
        assert!(wire["command"]["command_id"].is_null());
        let restored = serde_json::from_value::<WorkerExecutionResult>(wire).unwrap();
        assert_eq!(restored, result);
    }

    #[tokio::test]
    async fn controller_closed_retains_owner_cause_without_inventing_command_id() {
        assert_not_delivered_cause(
            worker::WorkerCommandNotDeliveredReason::ControllerClosed,
            RuntimeControlCause::CommandControllerClosed,
        )
        .await;
    }

    #[tokio::test]
    async fn subject_release_reserved_retains_owner_cause_without_inventing_command_id() {
        assert_not_delivered_cause(
            worker::WorkerCommandNotDeliveredReason::SubjectReleaseReserved,
            RuntimeControlCause::CommandSubjectReleaseReserved,
        )
        .await;
    }

    #[tokio::test]
    async fn command_id_exhausted_retains_owner_cause_without_inventing_command_id() {
        assert_not_delivered_cause(
            worker::WorkerCommandNotDeliveredReason::CommandIdExhausted,
            RuntimeControlCause::CommandIdExhausted,
        )
        .await;
    }

    #[test]
    fn controller_dispositions_survive_without_becoming_live_snapshot_writes() {
        for disposition in [
            WorkerCommandDisposition::Accepted,
            WorkerCommandDisposition::StaleCommandId,
            WorkerCommandDisposition::Conflict,
            WorkerCommandDisposition::InvalidState,
        ] {
            let acknowledgement = protocol::WorkerCommandAcknowledgement {
                command_id: 17,
                command: WorkerCommandKind::Cancel,
                disposition,
                state: protocol::WorkerStateSnapshot::initial(),
            };
            let evidence = WorkerCommandResult::Acknowledged { acknowledgement };
            let result =
                command_execution_result(WorkerExecutionOperation::Cancel, evidence.clone());
            assert_eq!(
                result.is_accepted(),
                disposition == WorkerCommandDisposition::Accepted
            );
            assert_eq!(
                result.control_cause,
                match disposition {
                    WorkerCommandDisposition::Accepted => None,
                    WorkerCommandDisposition::StaleCommandId => {
                        Some(RuntimeControlCause::CommandIdStale)
                    }
                    WorkerCommandDisposition::Conflict =>
                        Some(RuntimeControlCause::CommandConflict),
                    WorkerCommandDisposition::InvalidState => {
                        Some(RuntimeControlCause::CommandInvalidState)
                    }
                }
            );
            assert_eq!(result.command, Some(evidence));
            assert!(result.worker_state.is_none());
        }
    }
}
