//! Submit acknowledgement observation shared by real dispatch and clock-only tests.
//! A single post-send deadline prevents unrelated events from extending the wait.
#[cfg(test)]
use super::Duration;
use super::{Event, USER_INPUT_COMMIT_TIMEOUT};
use tokio::sync::broadcast;
use tokio::time::Instant;

pub(super) async fn wait_for_acceptance(
    events: &mut broadcast::Receiver<Event>,
    request_id: &str,
    #[cfg(test)] lost_ack: Option<LostSubmissionAck>,
) -> Result<
    (
        String,
        protocol::SubmissionDisposition,
        protocol::SubmissionOutcome,
    ),
    String,
> {
    let deadline = Instant::now() + USER_INPUT_COMMIT_TIMEOUT;
    #[cfg(test)]
    let mut deadline = deadline;
    #[cfg(test)]
    let mut dropped = false;
    loop {
        let event = match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(event) => event,
            Err(_) => {
                #[cfg(test)]
                if dropped {
                    lost_ack.as_ref().unwrap().evidence.lock().unwrap().push(
                        LostAckObservation::Elapsed {
                            at: Instant::now(),
                            deadline,
                        },
                    );
                }
                return Err("timed out waiting for durable Worker Submit acceptance".to_string());
            }
        };
        match event {
            Ok(Event::SubmissionAccepted {
                submission_request_id,
                submission_id,
                disposition,
                outcome,
            }) if submission_request_id == request_id => {
                #[cfg(test)]
                if let Some(loss) = lost_ack
                    .as_ref()
                    .filter(|loss| loss.request_id == request_id)
                {
                    // Arm only after this real matching acceptance is received and lost.
                    // Duplicate ACKs stay lost but cannot reset or extend the deadline.
                    if !dropped {
                        let at = Instant::now();
                        deadline = deadline.min(at + loss.post_drop_budget);
                        loss.evidence
                            .lock()
                            .unwrap()
                            .push(LostAckObservation::Dropped {
                                request_id: submission_request_id,
                                submission_id,
                                disposition,
                                outcome,
                                at,
                                deadline,
                            });
                        dropped = true;
                    }
                    continue;
                }
                return Ok((submission_id, disposition, outcome));
            }
            Ok(Event::SubmissionRejected {
                submission_request_id,
                message,
            }) if submission_request_id == request_id => {
                return Err(format!("worker rejected Submit: {message}"));
            }
            Ok(Event::Error { message, .. }) => {
                return Err(format!(
                    "worker rejected Submit before durable acceptance: {message}"
                ));
            }
            Ok(Event::Shutdown) => {
                return Err("worker shut down before Submit was durably accepted".to_string());
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                return Err(format!(
                    "worker Submit acknowledgement lagged by {skipped} protocol event(s)"
                ));
            }
            Err(broadcast::error::RecvError::Closed) => {
                return Err(
                    "worker event stream closed before Submit was durably accepted".to_string(),
                );
            }
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(super) struct LostSubmissionAck {
    request_id: String,
    post_drop_budget: Duration,
    pub(super) evidence: std::sync::Arc<std::sync::Mutex<Vec<LostAckObservation>>>,
}

#[cfg(test)]
impl LostSubmissionAck {
    pub(super) fn new(request_id: &str, post_drop_budget: Duration) -> Self {
        Self {
            request_id: request_id.into(),
            post_drop_budget,
            evidence: Default::default(),
        }
    }

    /// Idle-only Runtime input now observes a private typed reply, not an Event.
    /// Keep the original real receipt-loss/elapsed-time test seam on that path.
    pub(super) async fn drop_typed_receipt(
        &self,
        receipt: &worker::controller::SubmissionReceipt,
    ) -> bool {
        if self.request_id != receipt.submission_request_id {
            return false;
        }
        let at = Instant::now();
        let deadline = at + self.post_drop_budget.min(USER_INPUT_COMMIT_TIMEOUT);
        self.evidence
            .lock()
            .unwrap()
            .push(LostAckObservation::Dropped {
                request_id: receipt.submission_request_id.clone(),
                submission_id: receipt.submission_id.clone(),
                disposition: receipt.disposition,
                outcome: receipt.outcome,
                at,
                deadline,
            });
        tokio::time::sleep_until(deadline).await;
        self.evidence
            .lock()
            .unwrap()
            .push(LostAckObservation::Elapsed {
                at: Instant::now(),
                deadline,
            });
        true
    }
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(super) enum LostAckObservation {
    Dropped {
        request_id: String,
        submission_id: String,
        disposition: protocol::SubmissionDisposition,
        outcome: protocol::SubmissionOutcome,
        at: Instant,
        deadline: Instant,
    },
    Elapsed {
        at: Instant,
        deadline: Instant,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::poll;
    use protocol::SubmissionDisposition::{Queued, Started};
    use std::task::Poll;

    fn accepted(id: &str, disposition: protocol::SubmissionDisposition) -> Event {
        Event::SubmissionAccepted {
            submission_request_id: id.into(),
            submission_id: format!("submission-{id}"),
            disposition,
            outcome: protocol::SubmissionOutcome::Accepted,
        }
    }

    // These use only a local event channel. Real Controller/FS/Stop coverage stays
    // on the original real-clock lost-ACK integration test.
    #[tokio::test(start_paused = true)]
    async fn missing_ack_keeps_nine_second_deadline_despite_foreign_events() {
        let (tx, mut rx) = broadcast::channel(8);
        let start = Instant::now();
        let loss = LostSubmissionAck::new("own", Duration::from_millis(10));
        let evidence = loss.evidence.clone();
        let mut wait = Box::pin(wait_for_acceptance(&mut rx, "own", Some(loss)));
        assert!(poll!(wait.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(8)).await;
        tx.send(accepted("foreign", Started)).unwrap();
        tx.send(Event::SubmissionRejected {
            submission_request_id: "foreign".into(),
            message: "not this dispatch".into(),
        })
        .unwrap();
        assert!(poll!(wait.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(999)).await;
        assert!(poll!(wait.as_mut()).is_pending());
        assert!(evidence.lock().unwrap().is_empty());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(wait.await.unwrap_err().contains("timed out waiting"));
        assert_eq!(Instant::now() - start, Duration::from_secs(9));
        assert!(evidence.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn matching_drop_arms_once_and_duplicate_ack_cannot_extend_deadline() {
        let (tx, mut rx) = broadcast::channel(8);
        let loss = LostSubmissionAck::new("own", Duration::from_millis(10));
        let evidence = loss.evidence.clone();
        let mut wait = Box::pin(wait_for_acceptance(&mut rx, "own", Some(loss)));
        assert!(poll!(wait.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(poll!(wait.as_mut()).is_pending());
        tx.send(accepted("own", Queued)).unwrap();
        assert!(poll!(wait.as_mut()).is_pending());
        let dropped_at = Instant::now();
        tokio::time::advance(Duration::from_millis(5)).await;
        tx.send(accepted("foreign", Started)).unwrap();
        tx.send(accepted("own", Queued)).unwrap();
        assert!(poll!(wait.as_mut()).is_pending());
        assert_eq!(evidence.lock().unwrap().len(), 1);
        tokio::time::advance(Duration::from_millis(5)).await;
        assert!(wait.await.unwrap_err().contains("timed out waiting"));
        let evidence = evidence.lock().unwrap();
        assert!(matches!(evidence.as_slice(), [
            LostAckObservation::Dropped { at, deadline, .. },
            LostAckObservation::Elapsed { at: elapsed_at, deadline: elapsed_deadline },
        ] if *at == dropped_at && *deadline == dropped_at + Duration::from_millis(10)
            && elapsed_deadline == deadline && *elapsed_at == *deadline));
    }

    #[tokio::test(start_paused = true)]
    async fn unarmed_or_foreign_hook_accepts_matching_receipt_without_loss() {
        for disposition in [Started, Queued] {
            for hook in [
                None,
                Some(LostSubmissionAck::new("foreign", Duration::ZERO)),
            ] {
                let evidence = hook.as_ref().map(|h| h.evidence.clone());
                let (tx, mut rx) = broadcast::channel(8);
                tx.send(accepted("own", disposition)).unwrap();
                assert_eq!(
                    wait_for_acceptance(&mut rx, "own", hook).await.unwrap(),
                    (
                        "submission-own".into(),
                        disposition,
                        protocol::SubmissionOutcome::Accepted,
                    )
                );
                if let Some(evidence) = evidence {
                    assert!(evidence.lock().unwrap().is_empty());
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn matching_receipt_preserves_committed_and_failed_replay_outcomes() {
        for outcome in [
            protocol::SubmissionOutcome::InputCommitted,
            protocol::SubmissionOutcome::FailedBeforeCommit {
                reason: protocol::SubmissionFailureReason::ActiveFlow,
            },
        ] {
            let (tx, mut rx) = broadcast::channel(8);
            tx.send(accepted("foreign", Started)).unwrap();
            tx.send(Event::SubmissionAccepted {
                submission_request_id: "own".into(),
                submission_id: "saved-submission".into(),
                disposition: Queued,
                outcome,
            })
            .unwrap();
            assert_eq!(
                wait_for_acceptance(&mut rx, "own", None).await.unwrap(),
                ("saved-submission".into(), Queued, outcome)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rejection_error_shutdown_lag_and_close_keep_distinct_failures() {
        for kind in 0..5 {
            let (tx, mut rx) = broadcast::channel(2);
            match kind {
                0 => {
                    tx.send(Event::SubmissionRejected {
                        submission_request_id: "own".into(),
                        message: "refused".into(),
                    })
                    .unwrap();
                }
                1 => {
                    tx.send(Event::Error {
                        code: protocol::ErrorCode::Internal,
                        message: "fault".into(),
                    })
                    .unwrap();
                }
                2 => {
                    tx.send(Event::Shutdown).unwrap();
                }
                3 => {
                    for _ in 0..4 {
                        tx.send(accepted("foreign", Started)).unwrap();
                    }
                }
                4 => {}
                _ => unreachable!(),
            }
            drop(tx);
            let loss = LostSubmissionAck::new("own", Duration::from_millis(10));
            let evidence = loss.evidence.clone();
            let message = wait_for_acceptance(&mut rx, "own", Some(loss))
                .await
                .unwrap_err();
            let expected = [
                "worker rejected Submit: refused",
                "before durable acceptance: fault",
                "shut down before",
                "lagged by",
                "event stream closed",
            ];
            assert!(message.contains(expected[kind]), "{message}");
            assert!(!message.contains("timed out"));
            assert!(evidence.lock().unwrap().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn post_drop_budget_never_extends_original_deadline() {
        let (tx, mut rx) = broadcast::channel(8);
        let loss = LostSubmissionAck::new("own", Duration::from_secs(2));
        let evidence = loss.evidence.clone();
        let start = Instant::now();
        let mut wait = Box::pin(wait_for_acceptance(&mut rx, "own", Some(loss)));
        assert!(poll!(wait.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(8999)).await;
        tx.send(accepted("own", Started)).unwrap();
        assert!(poll!(wait.as_mut()).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(matches!(poll!(wait.as_mut()), Poll::Ready(Err(_))));
        assert!(matches!(evidence.lock().unwrap().as_slice(), [
            LostAckObservation::Dropped { deadline, .. }, LostAckObservation::Elapsed { .. },
        ] if *deadline == start + Duration::from_secs(9)));
    }
}
