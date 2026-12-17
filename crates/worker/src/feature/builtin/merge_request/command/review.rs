// A POST receipt proves a saved verdict, not publication. If it cannot be
// verified, make one fresh authorized observation. The latest attempt is never
// a substitute for the immutable registration, even at the same source.
use super::*;
use crate::worker::{ReviewDispatchError, ReviewTarget};
use server_api::{
    ReviewAttemptStatus, ReviewDecision, ReviewGrantState, ReviewSubmissionResponse,
    ReviewVerdictState,
};

// Decode the committed part independently: a malformed publication projection
// cannot undo an otherwise verified receipt.
#[derive(Deserialize)]
struct Receipt {
    #[serde(flatten)]
    review: server_api::ReviewEvent,
    review_attempt: ReviewAttemptStatus,
    #[serde(default)]
    publication: Value,
}

struct Submission<'a> {
    client: &'a dyn WorkspaceClient,
    workspace: &'a str,
    mr: &'a str,
    target: ReviewTarget,
}

pub(super) fn submit(
    client: &dyn WorkspaceClient,
    workspace: &str,
    mr: &str,
    request: WorkspaceRequest,
    decision: ReviewDecision,
) -> Result<Value, ToolError> {
    let target = client.review_target().ok_or_else(|| {
        ToolError::ExecutionFailed(format!(
            "Review refused before dispatch: missing original request binding for {mr}"
        ))
    })?;
    let submission = Submission {
        client,
        workspace,
        mr,
        target,
    };
    let reference = submission.reference();
    let response = match client.execute_review(request) {
        Ok(response) => response,
        Err(error @ (ReviewDispatchError::Refused(_) | ReviewDispatchError::Preparation)) => {
            return Err(ToolError::ExecutionFailed(format!(
                "Review refused before dispatch: {error}; {reference}. Do not resubmit or replace an unverified request."
            )));
        }
        Err(error) => return submission.reconcile(error.to_string()),
    };
    let status = response.status;
    if (400..500).contains(&status) {
        // Conflict bodies can include arbitrary diagnostics and even an unrelated
        // attempt. Rejection of this POST is not proof the request is unused.
        return Err(ToolError::ExecutionFailed(format!(
            "Review submission rejected: HTTP {status}; {reference}. Check ShowMergeRequest for this request before correcting input; do not resubmit or re-request while unverified."
        )));
    }
    if !response.is_success() {
        return submission.reconcile(format!("unexpected HTTP status={status}"));
    }
    let receipt = match serde_json::from_str::<Receipt>(&response.body) {
        Ok(receipt) => receipt,
        Err(error) => {
            let cause = if error.is_data() {
                "invalid receipt"
            } else {
                "invalid JSON"
            };
            return submission.reconcile(format!("response decode: {cause} (status={status})"));
        }
    };
    let event = &receipt.review;
    if event.decision != decision
        || event.request_event_id != submission.target.request_event_id
        || event.subject_ref != submission.target.subject_ref
        || submission.saved(&receipt.review_attempt) != Some((event.event_id.as_str(), decision))
    {
        return submission.reconcile(format!(
            "response verification: inconsistent receipt (status={status})"
        ));
    }
    // Presentation is downstream of confirmation. Never turn an encoding
    // failure back into an uncertain submit or require another successful GET.
    let Ok(publication) = serde_json::from_value(receipt.publication) else {
        return Ok(submission.confirmed(&event.event_id, decision, "publication display failed"));
    };
    let receipt = ReviewSubmissionResponse {
        review: receipt.review,
        review_attempt: receipt.review_attempt,
        publication,
    };
    Ok(serde_json::to_value(&receipt).unwrap_or_else(|_| {
        submission.confirmed(&receipt.review.event_id, decision, "receipt display failed")
    }))
}

#[derive(Deserialize)]
struct Observation {
    workspace_id: String,
    merge_request_id: String,
    review_attempt: Option<ReviewAttemptStatus>,
}

impl Submission<'_> {
    fn reference(&self) -> String {
        format!(
            "merge_request_id={} request_event_id={}",
            self.mr, self.target.request_event_id
        )
    }

    fn matches(&self, attempt: &ReviewAttemptStatus) -> bool {
        attempt.request_event_id == self.target.request_event_id
            && attempt.subject_ref == self.target.subject_ref
    }

    fn saved<'a>(&self, attempt: &'a ReviewAttemptStatus) -> Option<(&'a str, ReviewDecision)> {
        if self.matches(attempt)
            && attempt.grant == ReviewGrantState::Consumed
            && let ReviewVerdictState::Saved { event_id, decision } = &attempt.verdict
            && !event_id.is_empty()
            && event_id.len() <= 128
            && event_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            Some((event_id, *decision))
        } else {
            None
        }
    }

    fn confirmed(&self, event: &str, decision: ReviewDecision, cause: &str) -> Value {
        json!({"merge_request_id":self.mr,"request_event_id":self.target.request_event_id,
            "event_id":event,"decision":decision,"verdict":"saved","diagnostic":cause,
            "guidance":"Saved verdict for the original request; do not resubmit. Publication not verified. Read ShowMergeRequest for details."})
    }

    fn reconcile(&self, cause: String) -> Result<Value, ToolError> {
        let unknown = |reason: &str| {
            ToolError::ExecutionFailed(format!(
                "Review submission outcome is unknown after dispatch: {cause}; {}. Reconcile ShowMergeRequest (detail, match review.request_event_id): {reason}. Stop and diagnose; do not resubmit or re-request. This submit has no exact-replay guarantee. Publication is separate.",
                self.reference()
            ))
        };
        self.client
            .authorize_operation(
                "merge_request.read",
                &PermissionResource::MergeRequest {
                    workspace_id: self.workspace.into(),
                    merge_request_id: self.mr.into(),
                },
            )
            .map_err(|error| {
                unknown(if error.is_authorization_denial() {
                    "read denied"
                } else {
                    "read authorization unavailable"
                })
            })?;
        let response = self
            .client
            .execute_with_timeout(
                WorkspaceRequest::get(format!(
                    "/api/w/{}/merge-requests/{}?view=summary",
                    encode_path_segment(self.workspace),
                    encode_path_segment(self.mr)
                )),
                std::time::Duration::from_secs(10),
            )
            .map_err(|_| unknown("read failed"))?;
        if !response.is_success() {
            return Err(unknown(&format!("read status={}", response.status)));
        }
        if response.body.len() > 256 * 1024 {
            return Err(unknown("read exceeded budget"));
        }
        let observation: Observation =
            serde_json::from_str(&response.body).map_err(|_| unknown("invalid observation"))?;
        let attempt = observation
            .review_attempt
            .ok_or_else(|| unknown("missing attempt"))?;
        if observation.workspace_id != self.workspace
            || observation.merge_request_id != self.mr
            || !self.matches(&attempt)
        {
            return Err(unknown("original attempt not matched"));
        }
        if let Some((event, decision)) = self.saved(&attempt) {
            return Ok(self.confirmed(event, decision, &cause));
        }
        // A read may race a still-running handler. Absence is not a rejection.
        Err(unknown(
            if attempt.verdict == ReviewVerdictState::NotSaved {
                "no saved verdict observed"
            } else {
                "verdict unverified"
            },
        ))
    }
}
