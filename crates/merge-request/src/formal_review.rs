//! Pure decisions and event construction shared by the formal review stores.
//!
//! These helpers do not authorize an operation. The adapter must run the existing
//! ownership, reviewer-attestation, capability, and transaction checks before
//! using the corresponding decision or committing an event.

use super::*;

/// The request checks reviewability both before and inside its write transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewRequestStage {
    Preflight,
    InTransaction,
}

impl RequestMergeRequestReview {
    /// Validate and canonicalize the submitted linked subject set before loading the MR.
    pub fn validate(&mut self) -> Result<(), MergeRequestError> {
        nonempty("subject_ref", &self.subject_ref)?;
        if self.ticket_merge_request_subjects.is_empty() {
            return Err(MergeRequestError::Validation(
                "review must bind the linked Merge Request subject set".into(),
            ));
        }
        for subject in &self.ticket_merge_request_subjects {
            nonempty("merge_request_id", &subject.merge_request_id)?;
            nonempty("subject_ref", &subject.subject_ref)?;
        }
        self.ticket_merge_request_subjects
            .sort_by(|left, right| left.merge_request_id.cmp(&right.merge_request_id));
        if self
            .ticket_merge_request_subjects
            .windows(2)
            .any(|subjects| subjects[0].merge_request_id == subjects[1].merge_request_id)
        {
            return Err(MergeRequestError::Validation(
                "review Merge Request subject set must not contain duplicates".into(),
            ));
        }
        if !self.ticket_merge_request_subjects.iter().any(|subject| {
            subject.merge_request_id == self.merge_request_id
                && subject.subject_ref == self.subject_ref
        }) {
            return Err(MergeRequestError::Validation(
                "review subject set does not contain the addressed Merge Request subject".into(),
            ));
        }
        Ok(())
    }

    /// Call with the loaded MR after checking its Ticket link and current owner.
    pub fn require_reviewable(
        &self,
        mr: &MergeRequest,
        stage: ReviewRequestStage,
    ) -> Result<(), MergeRequestError> {
        if mr.state.is_canceled() || (mr.state.is_open() && mr.selector_from.is_none()) {
            let message = match stage {
                ReviewRequestStage::Preflight => "Merge Request is not reviewable",
                ReviewRequestStage::InTransaction => "Merge Request changed before review request",
            };
            return Err(MergeRequestError::Conflict(message.into()));
        }
        Ok(())
    }

    /// In the write transaction this check precedes the MR/ownership recheck.
    pub fn validate_ticket_digest(
        &self,
        current_digest: Option<&str>,
    ) -> Result<(), MergeRequestError> {
        if current_digest.ok_or(MergeRequestError::NotFound)? != self.ticket_content_digest.as_str()
        {
            return Err(MergeRequestError::Conflict(
                "Ticket item digest changed before review request".into(),
            ));
        }
        Ok(())
    }

    /// Supply the current Ticket's `implements` MR IDs in ascending ID order.
    pub fn validate_linked_ids(&self, linked_ids: &[String]) -> Result<(), MergeRequestError> {
        if !linked_ids_match(linked_ids, &self.ticket_merge_request_subjects) {
            return Err(MergeRequestError::Conflict(
                "linked Merge Request set changed before review request".into(),
            ));
        }
        Ok(())
    }

    /// `reviewer` is the identity from the existing active child-attestation check.
    pub fn event(
        &self,
        event_id: String,
        sequence: u64,
        reviewer: WorkerIdentity,
    ) -> ReviewRequestedEvent {
        ReviewRequestedEvent {
            event_id,
            sequence,
            subject_ref: self.subject_ref.clone(),
            ticket_content_digest: self.ticket_content_digest.clone(),
            ticket_merge_request_subjects: self.ticket_merge_request_subjects.clone(),
            requested_by: self.auth.actor(),
            reviewer,
            created_at: self.now,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewSubmissionEvent {
    Review(ReviewEvent),
    Cancelled(ReviewCancelledEvent),
}

impl SubmitMergeRequestReview {
    /// Call only after the existing in-transaction grant lookup and after finding its
    /// exact request event. Use the subject and reviewer from the grant row, not the
    /// request event. A source move cancels the request instead of saving a verdict.
    pub fn event(
        &self,
        event_id: String,
        sequence: u64,
        request: &ReviewRequestedEvent,
        granted_subject_ref: String,
        reviewer: WorkerIdentity,
    ) -> ReviewSubmissionEvent {
        if granted_subject_ref != self.current_subject_ref {
            let reason = format!(
                "selector_from moved from requested subject {granted_subject_ref} to current subject {}; fresh review of the exact current source ref is required",
                self.current_subject_ref
            );
            return ReviewSubmissionEvent::Cancelled(ReviewCancelledEvent {
                event_id,
                sequence,
                request_event_id: request.event_id.clone(),
                subject_ref: granted_subject_ref,
                reason,
                created_at: self.now,
            });
        }
        ReviewSubmissionEvent::Review(ReviewEvent {
            event_id,
            sequence,
            request_event_id: request.event_id.clone(),
            subject_ref: granted_subject_ref,
            ticket_content_digest: request.ticket_content_digest.clone(),
            ticket_merge_request_subjects: request.ticket_merge_request_subjects.clone(),
            decision: self.decision,
            body: self.body.clone(),
            findings: self.findings.clone(),
            reviewer,
            created_at: self.now,
        })
    }
}

impl ReviewEvent {
    /// Check only for integration entry, not verdict acceptance. Do not load the
    /// current digest for a request-changes verdict or the links if this is false.
    pub fn allows_integration_for_digest(&self, current_digest: Option<&str>) -> bool {
        self.decision == ReviewDecision::Approve
            && current_digest == Some(self.ticket_content_digest.as_str())
            && !self.ticket_content_digest.is_empty()
    }

    /// Supply the current Ticket's `implements` MR IDs in ascending ID order.
    /// This is the second integration-entry check, after the current digest.
    pub fn matches_linked_ids(&self, linked_ids: &[String]) -> bool {
        linked_ids_match(linked_ids, &self.ticket_merge_request_subjects)
    }
}

fn linked_ids_match(linked_ids: &[String], subjects: &[MergeRequestReviewSubject]) -> bool {
    linked_ids
        .iter()
        .eq(subjects.iter().map(|subject| &subject.merge_request_id))
}

impl RevokeMergeRequestReview {
    /// Apply the same byte bound as SQLite, without imposing new content rules.
    pub fn validate(&self) -> Result<(), MergeRequestError> {
        bounded_body("revocation reason", &self.reason)
    }

    /// Call after checking the addressed Ticket link and current MR owner in the
    /// write transaction. An already-revoked review conflicts rather than replaying.
    pub fn review_to_revoke<'a>(
        &self,
        mr: &'a MergeRequest,
    ) -> Result<&'a ReviewEvent, MergeRequestError> {
        let review = mr
            .thread
            .iter()
            .find_map(|event| match event {
                MergeRequestThreadEvent::Review(review)
                    if review.event_id == self.review_event_id =>
                {
                    Some(review)
                }
                _ => None,
            })
            .ok_or(MergeRequestError::NotFound)?;
        if mr.thread.iter().any(|event| {
            matches!(event, MergeRequestThreadEvent::ReviewRevoked(revoked)
                if revoked.review_event_id == review.event_id)
        }) {
            return Err(MergeRequestError::Conflict("already revoked".into()));
        }
        Ok(review)
    }

    pub fn event(
        &self,
        event_id: String,
        sequence: u64,
        review: &ReviewEvent,
    ) -> ReviewRevokedEvent {
        ReviewRevokedEvent {
            event_id,
            sequence,
            review_event_id: review.event_id.clone(),
            subject_ref: review.subject_ref.clone(),
            reason: self.reason.clone(),
            revoked_by: self.auth.actor(),
            created_at: self.now,
        }
    }
}
