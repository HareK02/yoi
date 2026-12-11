//! Idle-only input uses the Controller inbox and durable Submit receipt ledger.
//! A private reply proves acceptance, never model start or execution completion.
//! Losing that reply after enqueue is not evidence that input was rejected.

use super::{ControllerMessage, SubmissionReceipt, WorkerHandle};
use crate::worker::{PendingSubmissionError, SubmissionAcceptance};
use protocol::{AuthenticatedInputSource, Method, Segment, WorkerState};
use tokio::sync::{mpsc, oneshot};

/// Input conversion only; strings and typed segments share the same admission path.
pub enum SubmissionInput {
    Text(String),
    Segments(Vec<Segment>),
}

impl From<String> for SubmissionInput {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for SubmissionInput {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<Vec<Segment>> for SubmissionInput {
    fn from(value: Vec<Segment>) -> Self {
        Self::Segments(value)
    }
}

impl SubmissionInput {
    fn into_segments(self) -> Vec<Segment> {
        match self {
            Self::Text(content) => vec![Segment::Text { content }],
            Self::Segments(input) => input,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubmissionError {
    #[error("submission {submission_request_id} requires an Idle Worker ({state:?})")]
    Busy {
        submission_request_id: String,
        state: WorkerState,
    },
    #[error("submission {submission_request_id} was not dispatched: Controller is closed")]
    Stopped { submission_request_id: String },
    #[error("submission {submission_request_id} was not admitted: Subject release is reserved")]
    SubjectReleaseReserved { submission_request_id: String },
    #[error("submission {submission_request_id} acceptance persistence failed: {message}")]
    AcceptancePersistenceFailure {
        submission_request_id: String,
        message: String,
    },
    #[error("submission {submission_request_id} was rejected: {reason:?}")]
    Rejected {
        submission_request_id: String,
        reason: SubmissionRejection,
    },
    #[error("submission {submission_request_id} receipt could not be reconciled: {message}")]
    ReceiptUnavailable {
        submission_request_id: String,
        message: String,
    },
    #[error("submission {submission_request_id} admission is unknown after dispatch")]
    AdmissionUnknown { submission_request_id: String },
    #[error(
        "submission was accepted, but Controller delivery acknowledgement was lost: {receipt:?}"
    )]
    AcceptedDeliveryUnknown { receipt: SubmissionReceipt },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmissionRejection {
    ReviewContinuation(crate::worker::ReviewerContinuationRefusal),
    EmptyRequestId,
    RequestIdLimit,
    EmptyInput,
    InvalidInvocation(String),
    IdempotencyConflict,
    ReceiptLimit,
    CountLimit,
    ByteLimit,
    ArtifactLimit,
    PendingContentConflict {
        expected: Vec<String>,
        current: Vec<String>,
    },
    PendingHeadConflict {
        expected: String,
        current: Option<String>,
    },
    NotFound(String),
}

pub(crate) struct SubmissionRequest {
    pub(crate) submission_request_id: String,
    pub(crate) input: Vec<Segment>,
    pub(crate) source: AuthenticatedInputSource,
}

impl SubmissionRequest {
    pub(crate) fn into_method(self) -> Method {
        Method::SubmitIfIdle {
            submission_request_id: self.submission_request_id,
            input: self.input,
            source: self.source,
        }
    }
}

/// Carried with its Method from dequeue to the actual acceptance/rejection site.
/// Dropping it without a verdict deliberately yields AdmissionUnknown to the caller.
pub(crate) struct SubmissionReply {
    submission_request_id: String,
    tx: oneshot::Sender<Result<SubmissionReceipt, SubmissionError>>,
}

impl SubmissionReply {
    pub(crate) fn complete(self, result: Result<SubmissionReceipt, SubmissionError>) {
        let _ = self.tx.send(result);
    }

    pub(crate) fn reject_busy(self, state: WorkerState) {
        let submission_request_id = self.submission_request_id.clone();
        self.complete(Err(SubmissionError::Busy {
            submission_request_id,
            state,
        }));
    }

    pub(crate) fn reject_subject_release(self) {
        let submission_request_id = self.submission_request_id.clone();
        self.complete(Err(SubmissionError::SubjectReleaseReserved {
            submission_request_id,
        }));
    }

    /// Call on the unmodified result of PendingSubmissionHandle::accept_from_source,
    /// before consuming its activation or publishing the public receipt event.
    pub(crate) fn complete_acceptance(
        self,
        result: &Result<SubmissionAcceptance, PendingSubmissionError>,
    ) {
        let result = result
            .as_ref()
            .map(receipt_from_acceptance)
            .map_err(|error| acceptance_error(self.submission_request_id.clone(), error));
        self.complete(result);
    }
}

fn receipt_from_acceptance(acceptance: &SubmissionAcceptance) -> SubmissionReceipt {
    SubmissionReceipt {
        submission_request_id: acceptance.submission_request_id.clone(),
        submission_id: acceptance.submission_id.clone(),
        disposition: acceptance.disposition,
        outcome: acceptance.outcome,
    }
}

pub(super) fn acceptance_error(
    request_id: String,
    error: &PendingSubmissionError,
) -> SubmissionError {
    use PendingSubmissionError as E;
    let reason = match error {
        E::Store(error) => {
            return SubmissionError::AcceptancePersistenceFailure {
                submission_request_id: request_id,
                message: error.to_string(),
            };
        }
        E::EmptyRequestId => SubmissionRejection::EmptyRequestId,
        E::RequestIdLimit => SubmissionRejection::RequestIdLimit,
        E::EmptyInput => SubmissionRejection::EmptyInput,
        E::InvalidInvocation(message) => SubmissionRejection::InvalidInvocation(message.clone()),
        E::IdempotencyConflict => SubmissionRejection::IdempotencyConflict,
        E::ReceiptLimit => SubmissionRejection::ReceiptLimit,
        E::CountLimit => SubmissionRejection::CountLimit,
        E::ByteLimit => SubmissionRejection::ByteLimit,
        E::ArtifactLimit => SubmissionRejection::ArtifactLimit,
        E::ContentConflict { expected, current } => SubmissionRejection::PendingContentConflict {
            expected: expected.clone(),
            current: current.clone(),
        },
        E::HeadConflict { expected, current } => SubmissionRejection::PendingHeadConflict {
            expected: expected.clone(),
            current: current.clone(),
        },
        E::NotFound(id) => SubmissionRejection::NotFound(id.clone()),
    };
    SubmissionError::Rejected {
        submission_request_id: request_id,
        reason,
    }
}

type SubmissionResponse = oneshot::Receiver<Result<SubmissionReceipt, SubmissionError>>;

async fn enqueue_submission(
    tx: &mpsc::Sender<ControllerMessage>,
    request: SubmissionRequest,
) -> Result<SubmissionResponse, SubmissionError> {
    let submission_request_id = request.submission_request_id.clone();
    let (tx_reply, response) = oneshot::channel();
    let reply = SubmissionReply {
        submission_request_id: submission_request_id.clone(),
        tx: tx_reply,
    };
    tx.send(ControllerMessage::Submission { request, reply })
        .await
        .map_err(|_| SubmissionError::Stopped {
            submission_request_id,
        })?;
    Ok(response)
}

async fn await_response(
    response: SubmissionResponse,
    submission_request_id: String,
) -> Result<SubmissionReceipt, SubmissionError> {
    response
        .await
        .unwrap_or(Err(SubmissionError::AdmissionUnknown {
            submission_request_id,
        }))
}

impl WorkerHandle {
    /// No second state gate: the Controller decides Idle at dequeue/acceptance.
    /// Exact saved receipts are reconciled before any new admission, including
    /// while Busy or closed. An unknown result must not trigger a fresh request ID.
    /// There is no internal timeout; cancelling after enqueue also leaves admission
    /// unknown and requires reconcile_submission rather than blind replay.
    pub async fn submit_if_idle(
        &self,
        submission_request_id: String,
        input: impl Into<SubmissionInput>,
        source: AuthenticatedInputSource,
    ) -> Result<SubmissionReceipt, SubmissionError> {
        let input = input.into().into_segments();
        let reconcile = || self.reconcile_submission_typed(&submission_request_id, &input, &source);
        if let Some(receipt) = reconcile()? {
            return Ok(receipt);
        }
        let admission = self
            .shared_state
            .subject_release
            .get()
            .map(|control| control.authority.enter())
            .transpose()
            .map_err(|_| SubmissionError::SubjectReleaseReserved {
                submission_request_id: submission_request_id.clone(),
            })?;
        let response = enqueue_submission(
            &self.method_tx,
            SubmissionRequest {
                submission_request_id: submission_request_id.clone(),
                input: input.clone(),
                source: source.clone(),
            },
        )
        .await;
        // The Subject-release lease protects enqueue, not the reply wait.
        drop(admission);
        let result = match response {
            Ok(response) => await_response(response, submission_request_id.clone()).await,
            Err(error) => Err(error),
        };
        match result {
            Err(error @ SubmissionError::AdmissionUnknown { .. }) => {
                match reconcile() {
                    Ok(Some(receipt)) => Err(SubmissionError::AcceptedDeliveryUnknown { receipt }),
                    // Failure to read a receipt must not turn post-dispatch
                    // uncertainty into a known rejection or pre-dispatch failure.
                    Ok(None) | Err(_) => Err(error),
                }
            }
            Err(error @ (SubmissionError::Busy { .. } | SubmissionError::Stopped { .. })) => {
                // A concurrent exact acceptance can race the first lookup. Replay
                // that receipt, never a new activation or a misleading Busy error.
                match reconcile() {
                    Ok(Some(receipt)) => Ok(receipt),
                    // Keep an authoritative refusal typed even when the optional
                    // race-closing lookup is unavailable.
                    Ok(None) | Err(_) => Err(error),
                }
            }
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> SubmissionRequest {
        SubmissionRequest {
            submission_request_id: "request".into(),
            input: vec![Segment::Text {
                content: "input".into(),
            }],
            source: AuthenticatedInputSource::UntrustedWire,
        }
    }

    #[tokio::test]
    async fn closed_inbox_is_known_not_dispatched() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        assert!(matches!(
            enqueue_submission(&tx, request()).await,
            Err(SubmissionError::Stopped { .. })
        ));
    }

    #[tokio::test]
    async fn lost_reply_after_enqueue_is_admission_unknown() {
        let (tx, mut rx) = mpsc::channel(1);
        let response = enqueue_submission(&tx, request()).await.unwrap();
        drop(rx.recv().await.unwrap());
        assert!(matches!(
            await_response(response, "request".into()).await,
            Err(SubmissionError::AdmissionUnknown { .. })
        ));
    }

    #[tokio::test]
    async fn busy_reply_preserves_typed_state_without_broadcast() {
        let (tx, mut rx) = mpsc::channel(1);
        let response = enqueue_submission(&tx, request()).await.unwrap();
        let ControllerMessage::Submission { reply, .. } = rx.recv().await.unwrap() else {
            panic!("expected common inbox submission");
        };
        let state = WorkerState::Busy(protocol::WorkerBusyState::Run(
            protocol::WorkerRunState::Running,
        ));
        reply.reject_busy(state.clone());
        assert_eq!(
            await_response(response, "request".into()).await,
            Err(SubmissionError::Busy {
                submission_request_id: "request".into(),
                state
            })
        );
    }

    #[tokio::test]
    async fn acceptance_persistence_failure_reaches_caller_as_typed_error() {
        let (tx, mut rx) = mpsc::channel(1);
        let response = enqueue_submission(&tx, request()).await.unwrap();
        let ControllerMessage::Submission { reply, .. } = rx.recv().await.unwrap() else {
            panic!("expected common inbox submission");
        };
        let result = Err(PendingSubmissionError::Store(
            session_store::StoreError::Io(std::io::Error::other("acceptance write failed")),
        ));
        reply.complete_acceptance(&result);
        assert!(matches!(await_response(response, "request".into()).await,
            Err(SubmissionError::AcceptancePersistenceFailure { submission_request_id, .. })
                if submission_request_id == "request"));
    }

    #[tokio::test]
    async fn conflicting_payload_reaches_caller_without_becoming_persistence_failure() {
        let (tx, mut rx) = mpsc::channel(1);
        let response = enqueue_submission(&tx, request()).await.unwrap();
        let ControllerMessage::Submission { reply, .. } = rx.recv().await.unwrap() else {
            panic!("expected common inbox submission");
        };
        reply.complete_acceptance(&Err(PendingSubmissionError::IdempotencyConflict));
        assert!(matches!(
            await_response(response, "request".into()).await,
            Err(SubmissionError::Rejected {
                reason: SubmissionRejection::IdempotencyConflict,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn acceptance_reply_is_independent_of_event_subscribers() {
        let (tx, mut rx) = mpsc::channel(1);
        let response = enqueue_submission(&tx, request()).await.unwrap();
        let ControllerMessage::Submission { reply, .. } = rx.recv().await.unwrap() else {
            panic!("expected common inbox submission");
        };
        let acceptance = Ok(SubmissionAcceptance {
            submission_request_id: "request".into(),
            submission_id: "saved".into(),
            disposition: protocol::SubmissionDisposition::Started,
            outcome: protocol::SubmissionOutcome::Accepted,
            activation: None,
        });
        reply.complete_acceptance(&acceptance);
        let receipt = await_response(response, "request".into()).await.unwrap();
        assert_eq!(receipt.submission_id, "saved");
        assert_eq!(receipt.outcome, protocol::SubmissionOutcome::Accepted);
    }
}
