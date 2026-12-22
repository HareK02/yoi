use super::*;

/// A non-secret observation of one request, not a grant or submit replay receipt.
/// Publication has its own evidence; a saved verdict never proves publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ReviewAttemptStatus {
    pub request_event_id: String,
    pub subject_ref: String,
    pub verdict: ReviewVerdictState,
    pub grant: ReviewGrantState,
    pub snapshot: ReviewSnapshotState,
    pub next_action: ReviewNextAction,
}

impl ReviewAttemptStatus {
    /// The submit transaction has committed this verdict and consumed its grant.
    /// This records no current snapshot or publication observation.
    pub fn saved(event: &ReviewEvent) -> Self {
        Self {
            request_event_id: event.request_event_id.clone(),
            subject_ref: event.subject_ref.clone(),
            verdict: ReviewVerdictState::Saved {
                event_id: event.event_id.clone(),
                decision: event.decision,
            },
            grant: ReviewGrantState::Consumed,
            snapshot: ReviewSnapshotState::Unknown,
            next_action: match event.decision {
                ReviewDecision::RequestChanges => ReviewNextAction::RequestFreshReview,
                ReviewDecision::Approve => ReviewNextAction::DoNotResubmit,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewVerdictState {
    Saved {
        event_id: String,
        decision: ReviewDecision,
    },
    NotSaved,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReviewGrantState {
    Issued,
    Consumed,
    Revoked,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReviewSnapshotState {
    Current,
    Changed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ReviewNextAction {
    CorrectInputOrContinueReview,
    RequestFreshReview,
    DoNotResubmit,
    StopAndDiagnose,
}

/// Complete provider/requirements observation supplied by the Host. Target and
/// Coder identity are deliberately absent: neither changes the review snapshot.
#[derive(Debug, Clone)]
pub struct CurrentReviewSnapshot {
    pub subject_ref: String,
    pub ticket_content_digest: String,
    pub ticket_merge_request_subjects: Vec<MergeRequestReviewSubject>,
}

impl ReviewGrantState {
    /// Interpret the stored state without treating a missing or unknown value as authority.
    pub fn from_stored_status(status: Option<&str>) -> Self {
        match status {
            Some("issued") => Self::Issued,
            Some("consumed") => Self::Consumed,
            Some("revoked") => Self::Revoked,
            _ => Self::Unknown,
        }
    }
}

impl MergeRequest {
    /// Select the latest request, optionally restricted to an exact request ID.
    pub fn latest_review_request(
        &self,
        request_event_id: Option<&str>,
    ) -> Option<&ReviewRequestedEvent> {
        self.thread.iter().rev().find_map(|event| match event {
            MergeRequestThreadEvent::ReviewRequested(request)
                if request_event_id.is_none_or(|id| id == request.event_id) =>
            {
                Some(request)
            }
            _ => None,
        })
    }

    /// Load the request named by a previously resolved grant.
    pub fn review_request_event(&self, request_event_id: &str) -> Option<&ReviewRequestedEvent> {
        self.thread.iter().find_map(|event| match event {
            MergeRequestThreadEvent::ReviewRequested(request)
                if request.event_id == request_event_id =>
            {
                Some(request)
            }
            _ => None,
        })
    }
}

impl MergeRequestStore {
    /// Only call after authorizing the addressed MR read. The latest request is
    /// used for compact reads; an exact request can be reconciled without resubmit.
    pub fn review_attempt_status(
        &self,
        workspace_id: &str,
        merge_request_id: &str,
        request_event_id: Option<&str>,
        current: Option<&CurrentReviewSnapshot>,
    ) -> Result<Option<ReviewAttemptStatus>, MergeRequestError> {
        let c = self.lock()?;
        let mr = load_mr(&c, workspace_id, merge_request_id)?.ok_or(MergeRequestError::NotFound)?;
        mr.latest_review_request(request_event_id)
            .map(|request| attempt_status(&c, &mr, request, current))
            .transpose()
    }

    /// Unknown, foreign-MR and foreign-Workspace credentials are indistinguishable.
    /// Possession of an exact bound capability permits only its non-secret status;
    /// it does not renew a consumed/revoked capability or authorize submission.
    pub fn review_capability_status(
        &self,
        workspace_id: &str,
        merge_request_id: &str,
        capability_token: &str,
        current: Option<&CurrentReviewSnapshot>,
    ) -> Result<Option<ReviewAttemptStatus>, MergeRequestError> {
        let c = self.lock()?;
        capability_status(
            &c,
            workspace_id,
            merge_request_id,
            capability_token,
            current,
        )
    }
}

pub(super) fn capability_status(
    c: &Connection,
    workspace_id: &str,
    merge_request_id: &str,
    capability_token: &str,
    current: Option<&CurrentReviewSnapshot>,
) -> Result<Option<ReviewAttemptStatus>, MergeRequestError> {
    let request_id: Option<String> = c.query_row(
        "SELECT request_event_id FROM merge_request_review_grants WHERE workspace_id=?1 AND merge_request_id=?2 AND capability_token=?3",
        params![workspace_id, merge_request_id, capability_token], |r| r.get(0),
    ).optional()?;
    let Some(request_id) = request_id else {
        return Ok(None);
    };
    let mr = load_mr(c, workspace_id, merge_request_id)?
        .ok_or_else(|| MergeRequestError::Corrupt("review request missing".into()))?;
    let request = mr
        .review_request_event(&request_id)
        .ok_or_else(|| MergeRequestError::Corrupt("review request event missing".into()))?;
    attempt_status(c, &mr, request, current).map(Some)
}

fn attempt_status(
    c: &Connection,
    mr: &MergeRequest,
    request: &ReviewRequestedEvent,
    current: Option<&CurrentReviewSnapshot>,
) -> Result<ReviewAttemptStatus, MergeRequestError> {
    let status: Option<String> = c.query_row(
        "SELECT status FROM merge_request_review_grants WHERE workspace_id=?1 AND merge_request_id=?2 AND request_event_id=?3",
        params![mr.workspace_id, mr.merge_request_id, request.event_id], |r| r.get(0),
    ).optional()?;
    Ok(ReviewAttemptStatus::for_observation(
        mr,
        request,
        ReviewGrantState::from_stored_status(status.as_deref()),
        current,
    ))
}

impl ReviewAttemptStatus {
    /// Project one saved request from complete MR history and the observed grant state.
    /// The result is not a capability check or a publication observation.
    pub fn for_observation(
        mr: &MergeRequest,
        request: &ReviewRequestedEvent,
        grant: ReviewGrantState,
        current: Option<&CurrentReviewSnapshot>,
    ) -> Self {
        let review = mr.thread.iter().find_map(|event| match event {
            MergeRequestThreadEvent::Review(review)
                if review.request_event_id == request.event_id =>
            {
                Some(review)
            }
            _ => None,
        });
        let verdict = match review {
            Some(review) => ReviewVerdictState::Saved {
                event_id: review.event_id.clone(),
                decision: review.decision,
            },
            None if matches!(grant, ReviewGrantState::Issued | ReviewGrantState::Revoked) => {
                ReviewVerdictState::NotSaved
            }
            None => ReviewVerdictState::Unknown,
        };
        let cancelled = mr.thread.iter().any(|event| matches!(event,
            MergeRequestThreadEvent::ReviewCancelled(cancelled) if cancelled.request_event_id == request.event_id));
        let snapshot = match current {
            Some(current) => {
                let mut subjects = current.ticket_merge_request_subjects.clone();
                subjects.sort_by(|a, b| a.merge_request_id.cmp(&b.merge_request_id));
                if current.subject_ref == request.subject_ref
                    && !request.ticket_content_digest.is_empty()
                    && current.ticket_content_digest == request.ticket_content_digest
                    && subjects == request.ticket_merge_request_subjects
                {
                    ReviewSnapshotState::Current
                } else {
                    ReviewSnapshotState::Changed
                }
            }
            None => ReviewSnapshotState::Unknown,
        };
        let review_revoked = review.is_some_and(|review| mr.thread.iter().any(|event| matches!(event,
            MergeRequestThreadEvent::ReviewRevoked(revoked) if revoked.review_event_id == review.event_id)));
        let next_action = if mr.state.is_canceled() || verdict == ReviewVerdictState::Unknown {
            ReviewNextAction::StopAndDiagnose
        } else if snapshot == ReviewSnapshotState::Changed || review_revoked {
            ReviewNextAction::RequestFreshReview
        } else if let ReviewVerdictState::Saved { decision, .. } = &verdict {
            match decision {
                ReviewDecision::RequestChanges => ReviewNextAction::RequestFreshReview,
                ReviewDecision::Approve => ReviewNextAction::DoNotResubmit,
            }
        } else if cancelled || grant == ReviewGrantState::Revoked {
            ReviewNextAction::RequestFreshReview
        } else if verdict == ReviewVerdictState::NotSaved
            && grant == ReviewGrantState::Issued
            && snapshot == ReviewSnapshotState::Current
        {
            ReviewNextAction::CorrectInputOrContinueReview
        } else {
            ReviewNextAction::StopAndDiagnose
        };
        Self {
            request_event_id: request.event_id.clone(),
            subject_ref: request.subject_ref.clone(),
            verdict,
            grant,
            snapshot,
            next_action,
        }
    }
}
