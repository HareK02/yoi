//! Same-session continuation of an existing formal request, never request issuance.
//!
//! The trusted spawn layer binds a successful registration receipt before first input,
//! saves the returned value in private child config (NOT the spawn fingerprint or
//! model history), and loads it with `ReviewerChildWorkspaceClient::restore`.
//! Before every continuation send, call `binding.check_continuation` with the
//! retained session ID and expected review context. The client repeats that check
//! before every verdict POST. The store's final submit transaction remains authoritative.

use super::{
    ReviewerChildWorkspaceClient, ReviewerContext, WorkspaceClient, WorkspaceClientError,
    WorkspaceRequest, encode_workspace_path_segment,
};
use server_api::{
    MergeRequestRefResponse, ReviewAttemptStatus, ReviewGrantState, ReviewNextAction,
    ReviewSnapshotState, ReviewVerdictState,
};
use std::{fmt, sync::Arc, time::Duration};

/// Sensitive private saved configuration. Serialization intentionally retains the
/// original capability; never put this value in tool output, diagnostics, or history.
/// Fields are private so normal callers cannot silently replace a bound request.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewerContinuationBinding {
    version: u8,
    workspace_id: String,
    context: ReviewerContext,
    capability_token: String,
    child_session_id: String,
    request_event_id: String,
    subject_ref: String,
}

impl fmt::Debug for ReviewerContinuationBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReviewerContinuationBinding")
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for ReviewerChildWorkspaceClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Do not delegate Debug to the inner client or the capability String.
        f.debug_struct("ReviewerChildWorkspaceClient")
            .finish_non_exhaustive()
    }
}

/// Closed, non-secret diagnostics. None of these outcomes issues or renews a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewerContinuationRefusal {
    #[error("review_continuation_missing_binding: original request binding is unavailable")]
    MissingBinding,
    #[error(
        "review_continuation_identity_mismatch: original Workspace, review, or session differs"
    )]
    IdentityMismatch,
    #[error(
        "review_continuation_request_changed: ShowMergeRequest does not identify the original request"
    )]
    RequestChanged,
    #[error("review_continuation_source_changed: original review source differs")]
    SourceChanged,
    #[error("review_continuation_verdict_saved: verdict is saved; do not submit another verdict")]
    VerdictSaved,
    #[error("review_continuation_grant_revoked: original grant is revoked")]
    GrantRevoked,
    #[error("review_continuation_grant_consumed: original grant is consumed; do not resubmit")]
    GrantConsumed,
    #[error("review_continuation_snapshot_changed: original review snapshot is stale")]
    SnapshotChanged,
    #[error(
        "review_continuation_unknown: stop and reconcile ShowMergeRequest; no automatic request or submission"
    )]
    Unknown,
}

impl ReviewerContinuationRefusal {
    pub(super) fn into_workspace_error(self) -> WorkspaceClientError {
        // Keep the existing WorkspaceClientError contract (exhaustively matched
        // outside this module). Trusted lifecycle callers retain the typed error.
        WorkspaceClientError::Unavailable(self.to_string())
    }
}

// Only the existing ShowMR projection is needed. Unknown top-level fields are
// deliberately ignored; source and attempt use their shared wire DTOs.
#[derive(serde::Deserialize)]
struct ReviewObservation {
    workspace_id: String,
    merge_request_id: String,
    source: MergeRequestRefResponse,
    review_attempt: Option<ReviewAttemptStatus>,
}

impl ReviewerContinuationBinding {
    pub(super) fn target(&self) -> super::ReviewTarget {
        super::ReviewTarget {
            request_event_id: self.request_event_id.clone(),
            subject_ref: self.subject_ref.clone(),
        }
    }

    pub(super) fn child_session_id(&self) -> &str {
        &self.child_session_id
    }

    fn validate_identity(
        &self,
        client: &dyn WorkspaceClient,
        context: &ReviewerContext,
        child_session_id: &str,
    ) -> Result<(), ReviewerContinuationRefusal> {
        if self.version != 1
            || client.workspace_id() != Some(self.workspace_id.as_str())
            || context != &self.context
            || child_session_id != self.child_session_id
            || [
                &self.workspace_id,
                &self.context.ticket_id,
                &self.context.merge_request_id,
                &self.capability_token,
                &self.child_session_id,
                &self.request_event_id,
                &self.subject_ref,
            ]
            .iter()
            .any(|value| value.trim().is_empty() || value.chars().any(char::is_control))
        {
            return Err(ReviewerContinuationRefusal::IdentityMismatch);
        }
        Ok(())
    }

    /// Exact hook immediately before sending input to this retained Reviewer
    /// session. Legacy/missing bindings must refuse, not register a replacement.
    /// The compact API currently exposes only the latest attempt: exact request
    /// ID equality is required; a later request never substitutes for this one.
    pub fn check_continuation(
        &self,
        client: &dyn WorkspaceClient,
        expected_context: &ReviewerContext,
        expected_child_session_id: &str,
    ) -> Result<(), ReviewerContinuationRefusal> {
        self.validate_identity(client, expected_context, expected_child_session_id)?;
        let observation = observe(client, &self.context.merge_request_id)?;
        self.check_observation(&observation)
    }

    fn check_observation(
        &self,
        observation: &ReviewObservation,
    ) -> Result<(), ReviewerContinuationRefusal> {
        use ReviewerContinuationRefusal as R;
        if observation.workspace_id != self.workspace_id
            || observation.merge_request_id != self.context.merge_request_id
        {
            return Err(R::IdentityMismatch);
        }
        let attempt = observation.review_attempt.as_ref().ok_or(R::Unknown)?;
        if attempt.request_event_id != self.request_event_id {
            return Err(R::RequestChanged);
        }
        if attempt.subject_ref != self.subject_ref {
            return Err(R::SourceChanged);
        }
        match attempt.verdict {
            ReviewVerdictState::Saved { .. } => return Err(R::VerdictSaved),
            ReviewVerdictState::Unknown => return Err(R::Unknown),
            ReviewVerdictState::NotSaved => {}
        }
        match attempt.grant {
            ReviewGrantState::Revoked => return Err(R::GrantRevoked),
            ReviewGrantState::Consumed => return Err(R::GrantConsumed),
            ReviewGrantState::Unknown => return Err(R::Unknown),
            ReviewGrantState::Issued => {}
        }
        match attempt.snapshot {
            ReviewSnapshotState::Changed => return Err(R::SnapshotChanged),
            ReviewSnapshotState::Unknown => return Err(R::Unknown),
            ReviewSnapshotState::Current => {}
        }
        if observation.source.status != "known" {
            return Err(R::Unknown);
        }
        match observation.source.resolved_ref.as_deref() {
            Some(source) if source == self.subject_ref => {}
            Some(_) => return Err(R::SourceChanged),
            None => return Err(R::Unknown),
        }
        if attempt.next_action != ReviewNextAction::CorrectInputOrContinueReview {
            return Err(R::Unknown);
        }
        Ok(())
    }
}

fn observe(
    client: &dyn WorkspaceClient,
    merge_request_id: &str,
) -> Result<ReviewObservation, ReviewerContinuationRefusal> {
    use ReviewerContinuationRefusal as R;
    let workspace_id = client.workspace_id().ok_or(R::Unknown)?;
    client
        .authorize_operation(
            "merge_request.read",
            &server_api::authorization::PermissionResource::MergeRequest {
                workspace_id: workspace_id.to_owned(),
                merge_request_id: merge_request_id.to_owned(),
            },
        )
        .map_err(|_| R::Unknown)?;
    let response = client
        .execute_with_timeout(
            WorkspaceRequest::get(format!(
                "/api/w/{}/merge-requests/{}?view=summary",
                encode_workspace_path_segment(workspace_id),
                encode_workspace_path_segment(merge_request_id),
            )),
            Duration::from_secs(10),
        )
        .map_err(|_| R::Unknown)?;
    // Do not echo transport errors or malformed response bodies: they may
    // contain credentials. No fallback, polling, or registration occurs here.
    if !response.is_success() || response.body.len() > 256 * 1024 {
        return Err(R::Unknown);
    }
    serde_json::from_str(&response.body).map_err(|_| R::Unknown)
}

impl ReviewerChildWorkspaceClient {
    /// Trusted launch hook after successful request registration and before the
    /// first send. Keep a typed Arc to this client across child materialization.
    /// Pass the exact receipt ID, never an ID inferred from "latest attempt".
    /// Save the returned binding in private config before allowing first input.
    pub fn bind_registered_request(
        &self,
        child_session_id: &str,
        request_event_id: &str,
    ) -> Result<ReviewerContinuationBinding, ReviewerContinuationRefusal> {
        use ReviewerContinuationRefusal as R;
        let mut slot = self.continuation.lock().map_err(|_| R::Unknown)?;
        if slot.is_some() {
            return Err(R::IdentityMismatch);
        }
        let observation = observe(self.inner.as_ref(), &self.context.merge_request_id)?;
        let attempt = observation.review_attempt.as_ref().ok_or(R::Unknown)?;
        let binding = ReviewerContinuationBinding {
            version: 1,
            workspace_id: self.inner.workspace_id().ok_or(R::Unknown)?.to_owned(),
            context: self.context.clone(),
            capability_token: self.capability_token.clone(),
            child_session_id: child_session_id.to_owned(),
            request_event_id: request_event_id.to_owned(),
            subject_ref: attempt.subject_ref.clone(),
        };
        binding.validate_identity(self.inner.as_ref(), &self.context, child_session_id)?;
        binding.check_observation(&observation)?;
        *slot = Some(binding.clone());
        Ok(binding)
    }

    /// Load only trusted private saved config. This preserves the original
    /// capability byte-for-byte and performs no registration or grant creation.
    /// The caller must check continuation immediately before the next send.
    pub fn restore(
        inner: Arc<dyn WorkspaceClient>,
        binding: ReviewerContinuationBinding,
        expected_context: &ReviewerContext,
        expected_child_session_id: &str,
    ) -> Result<Self, ReviewerContinuationRefusal> {
        binding.validate_identity(inner.as_ref(), expected_context, expected_child_session_id)?;
        let client = Self::new(
            inner,
            binding.context.clone(),
            binding.capability_token.clone(),
        );
        *client
            .continuation
            .lock()
            .map_err(|_| ReviewerContinuationRefusal::Unknown)? = Some(binding);
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::{WorkspaceRequestMethod, WorkspaceResponse};
    use serde_json::{Value, json};
    use std::sync::Mutex;

    const SECRET: &str = "original-private-capability-sentinel";

    #[derive(Debug, Clone, Copy)]
    enum SubmitOutcome {
        Saved,
        Rejected,
        SavedResponseLost,
    }

    #[derive(Debug)]
    struct Client {
        observation: Mutex<Value>,
        requests: Mutex<Vec<WorkspaceRequest>>,
        outcome: Mutex<SubmitOutcome>,
        read_status: Mutex<u16>,
    }

    impl Client {
        fn new() -> Self {
            Self {
                observation: Mutex::new(json!({
                    "workspace_id":"ws", "merge_request_id":"MR1",
                    "source":source_observation("known", Some("source-1")),
                    "review_attempt":{
                        "request_event_id":"request-1", "subject_ref":"source-1",
                        "verdict":{"state":"not_saved"}, "grant":"issued",
                        "snapshot":"current", "next_action":"correct_input_or_continue_review"
                    }
                })),
                requests: Mutex::new(Vec::new()),
                outcome: Mutex::new(SubmitOutcome::Saved),
                read_status: Mutex::new(200),
            }
        }

        fn posts(&self) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == WorkspaceRequestMethod::Post)
                .count()
        }
    }

    impl WorkspaceClient for Client {
        fn workspace_id(&self) -> Option<&str> {
            Some("ws")
        }
        fn kind(&self) -> &str {
            "isolated-review-test"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn authorize_operation(
            &self,
            operation: &str,
            resource: &server_api::authorization::PermissionResource,
        ) -> Result<(), WorkspaceClientError> {
            assert_eq!(operation, "merge_request.read");
            assert_eq!(
                resource,
                &server_api::authorization::PermissionResource::MergeRequest {
                    workspace_id: "ws".into(),
                    merge_request_id: "MR1".into(),
                }
            );
            Ok(())
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            self.requests.lock().unwrap().push(request.clone());
            match request.method {
                WorkspaceRequestMethod::Get => {
                    assert_eq!(request.path, "/api/w/ws/merge-requests/MR1?view=summary");
                    assert!(
                        request.body.is_none(),
                        "status read must not transmit capability"
                    );
                    Ok(WorkspaceResponse {
                        status: *self.read_status.lock().unwrap(),
                        content_type: Some("application/json".into()),
                        body: self.observation.lock().unwrap().to_string(),
                    })
                }
                WorkspaceRequestMethod::Post => {
                    assert_eq!(request.path, "/api/w/ws/merge-requests/MR1/reviews");
                    match *self.outcome.lock().unwrap() {
                        SubmitOutcome::Rejected => Ok(WorkspaceResponse {
                            status: 422,
                            content_type: None,
                            body: "{}".into(),
                        }),
                        outcome => {
                            let body: Value =
                                serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
                            let mut observation = self.observation.lock().unwrap();
                            observation["review_attempt"]["verdict"] = json!({
                                "state":"saved", "event_id":"review-1", "decision":body["decision"]
                            });
                            observation["review_attempt"]["grant"] = json!("consumed");
                            observation["review_attempt"]["next_action"] = json!("do_not_resubmit");
                            if matches!(outcome, SubmitOutcome::SavedResponseLost) {
                                Err(WorkspaceClientError::Request(SECRET.into()))
                            } else {
                                Ok(WorkspaceResponse {
                                    status: 201,
                                    content_type: None,
                                    body: "{}".into(),
                                })
                            }
                        }
                    }
                }
                _ => panic!("no registration, grant mutation, or other operation is allowed"),
            }
        }
    }

    fn source_observation(status: &str, resolved_ref: Option<&str>) -> Value {
        serde_json::to_value(MergeRequestRefResponse {
            status: status.into(),
            resolved_ref: resolved_ref.map(str::to_owned),
            observed_at: "2026-12-11T00:00:00Z".into(),
            diagnostic: None,
        })
        .unwrap()
    }

    fn context() -> ReviewerContext {
        ReviewerContext {
            ticket_id: "T1".into(),
            merge_request_id: "MR1".into(),
        }
    }

    fn review(decision: &str) -> WorkspaceRequest {
        WorkspaceRequest::json(
            WorkspaceRequestMethod::Post,
            "/api/w/ws/merge-requests/MR1/reviews",
            json!({"decision":decision, "capability_token":"model-spoof"}).to_string(),
        )
    }

    fn fixture() -> (
        Arc<Client>,
        ReviewerChildWorkspaceClient,
        ReviewerContinuationBinding,
    ) {
        let inner = Arc::new(Client::new());
        let client = ReviewerChildWorkspaceClient::new(inner.clone(), context(), SECRET.into());
        let binding = client
            .bind_registered_request("session-1", "request-1")
            .unwrap();
        inner.requests.lock().unwrap().clear();
        (inner, client, binding)
    }

    #[test]
    fn missing_original_binding_refuses_without_dispatch() {
        let inner = Arc::new(Client::new());
        let client = ReviewerChildWorkspaceClient::new(inner.clone(), context(), SECRET.into());
        let error = client.execute(review("approve")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("review_continuation_missing_binding")
        );
        assert!(inner.requests.lock().unwrap().is_empty());
        assert!(!format!("{client:?}").contains(SECRET));
    }

    #[test]
    fn production_source_wire_binds_and_restores_same_session_and_original_capability() {
        let (inner, client, binding) = fixture();
        assert!(!format!("{client:?} {binding:?}").contains(SECRET));
        // Private saved config MUST retain the credential; this is not model output.
        let saved = serde_json::to_string(&binding).unwrap();
        let loaded = serde_json::from_str(&saved).unwrap();
        let restored =
            ReviewerChildWorkspaceClient::restore(inner.clone(), loaded, &context(), "session-1")
                .unwrap();
        binding
            .check_continuation(inner.as_ref(), &context(), "session-1")
            .unwrap();
        restored.execute(review("approve")).unwrap();
        let requests = inner.requests.lock().unwrap();
        assert_eq!(requests.len(), 3); // continuation GET, pre-verdict GET, single POST
        let body: Value = serde_json::from_str(requests[2].body.as_ref().unwrap()).unwrap();
        assert_eq!(body["capability_token"], SECRET);
    }

    #[test]
    fn saved_approve_or_changes_never_posts_another_verdict() {
        for decision in ["approve", "request_changes"] {
            let (inner, client, binding) = fixture();
            client.execute(review(decision)).unwrap();
            assert_eq!(
                binding.check_continuation(inner.as_ref(), &context(), "session-1"),
                Err(ReviewerContinuationRefusal::VerdictSaved)
            );
            let restored = ReviewerChildWorkspaceClient::restore(
                inner.clone(),
                binding,
                &context(),
                "session-1",
            )
            .unwrap();
            assert!(
                restored
                    .execute(review("approve"))
                    .unwrap_err()
                    .to_string()
                    .contains("review_continuation_verdict_saved")
            );
            assert_eq!(inner.posts(), 1);
        }
    }

    #[test]
    fn lost_submit_response_is_reconciled_not_reposted() {
        let (inner, client, _) = fixture();
        *inner.outcome.lock().unwrap() = SubmitOutcome::SavedResponseLost;
        let error = client.execute(review("approve")).unwrap_err();
        assert!(!error.to_string().contains(SECRET));
        assert!(
            client
                .execute(review("approve"))
                .unwrap_err()
                .to_string()
                .contains("review_continuation_verdict_saved")
        );
        assert_eq!(inner.posts(), 1);
    }

    #[test]
    fn concurrent_verdict_calls_do_not_both_pass_not_saved_check() {
        let (inner, client, _) = fixture();
        let client = Arc::new(client);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let client = client.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    client.execute(review("approve"))
                })
            })
            .collect();
        let successes = threads
            .into_iter()
            .filter_map(|thread| thread.join().unwrap().ok())
            .count();
        assert_eq!(successes, 1);
        assert_eq!(inner.posts(), 1);
    }

    #[test]
    fn rejected_input_can_continue_only_with_original_issued_current_request() {
        let (inner, client, binding) = fixture();
        *inner.outcome.lock().unwrap() = SubmitOutcome::Rejected;
        assert_eq!(client.execute(review("approve")).unwrap().status, 422);
        binding
            .check_continuation(inner.as_ref(), &context(), "session-1")
            .unwrap();
        *inner.outcome.lock().unwrap() = SubmitOutcome::Saved;
        client.execute(review("request_changes")).unwrap();
        assert_eq!(inner.posts(), 2);
    }

    #[test]
    fn stale_revoked_consumed_and_unknown_refuse_continuation_and_verdict() {
        use ReviewerContinuationRefusal as R;
        let cases = [
            ("request_event_id", json!("new-request"), R::RequestChanged),
            ("subject_ref", json!("new-source"), R::SourceChanged),
            ("verdict", json!({"state":"unknown"}), R::Unknown),
            ("grant", json!("revoked"), R::GrantRevoked),
            ("grant", json!("consumed"), R::GrantConsumed),
            ("grant", json!("unknown"), R::Unknown),
            ("snapshot", json!("changed"), R::SnapshotChanged),
            ("snapshot", json!("unknown"), R::Unknown),
            ("next_action", json!("stop_and_diagnose"), R::Unknown),
        ];
        for (field, value, expected) in cases {
            let (inner, client, binding) = fixture();
            inner.observation.lock().unwrap()["review_attempt"][field] = value;
            assert_eq!(
                binding.check_continuation(inner.as_ref(), &context(), "session-1"),
                Err(expected),
                "{field}"
            );
            let error = client.execute(review("approve")).unwrap_err();
            assert!(error.to_string().contains(&expected.to_string()));
            assert_eq!(inner.posts(), 0, "{field}");
        }
    }

    #[test]
    fn current_attempt_still_requires_known_unchanged_source() {
        for (source, expected) in [
            (
                source_observation("known", Some("moved")),
                ReviewerContinuationRefusal::SourceChanged,
            ),
            (
                source_observation("unknown", Some("source-1")),
                ReviewerContinuationRefusal::Unknown,
            ),
            (
                source_observation("known", None),
                ReviewerContinuationRefusal::Unknown,
            ),
        ] {
            let (inner, client, binding) = fixture();
            inner.observation.lock().unwrap()["source"] = source;
            assert_eq!(
                binding.check_continuation(inner.as_ref(), &context(), "session-1"),
                Err(expected)
            );
            assert!(client.execute(review("approve")).is_err());
            assert_eq!(inner.posts(), 0);
        }
    }

    #[test]
    fn malformed_source_wire_refuses_binding_and_never_dispatches_verdict() {
        for source in [
            json!({"status":"known", "resolved_ref":"source-1", "observed_at":"now"}),
            json!({"status":"known", "observed_at":"now"}),
        ] {
            let inner = Arc::new(Client::new());
            inner.observation.lock().unwrap()["source"] = source;
            let client = ReviewerChildWorkspaceClient::new(inner.clone(), context(), SECRET.into());
            assert!(matches!(
                client.bind_registered_request("session-1", "request-1"),
                Err(ReviewerContinuationRefusal::Unknown)
            ));
            assert!(client.execute(review("approve")).is_err());
            assert_eq!(inner.posts(), 0);
        }
    }

    #[test]
    fn target_or_coder_movement_does_not_change_original_review_binding() {
        let (inner, client, binding) = fixture();
        inner.observation.lock().unwrap()["target"] =
            source_observation("known", Some("moved-target"));
        inner.observation.lock().unwrap()["worker_assignment"] =
            json!({"operation_id":"new-coder"});
        binding
            .check_continuation(inner.as_ref(), &context(), "session-1")
            .unwrap();
        client.execute(review("approve")).unwrap();
        assert_eq!(inner.posts(), 1);
    }

    #[test]
    fn absent_malformed_or_failed_observation_is_unknown_and_redacted() {
        for invalid_attempt in [Value::Null, json!({"request_event_id":SECRET})] {
            let (inner, client, binding) = fixture();
            inner.observation.lock().unwrap()["review_attempt"] = invalid_attempt;
            assert_eq!(
                binding.check_continuation(inner.as_ref(), &context(), "session-1"),
                Err(ReviewerContinuationRefusal::Unknown)
            );
            let error = client.execute(review("approve")).unwrap_err();
            assert!(!error.to_string().contains(SECRET));
            assert_eq!(inner.posts(), 0);
        }
        let (inner, client, _) = fixture();
        *inner.observation.lock().unwrap() = json!({"error":SECRET});
        let error = client.execute(review("approve")).unwrap_err();
        assert!(!error.to_string().contains(SECRET));
        assert_eq!(inner.posts(), 0);
        let (inner, client, _) = fixture();
        *inner.read_status.lock().unwrap() = 503;
        assert!(client.execute(review("approve")).is_err());
        assert_eq!(inner.posts(), 0);
    }

    #[test]
    fn restore_and_continuation_cannot_switch_session_or_context() {
        let (inner, _, binding) = fixture();
        for (expected_context, session) in [
            (context(), "different-session"),
            (
                ReviewerContext {
                    ticket_id: "other-ticket".into(),
                    ..context()
                },
                "session-1",
            ),
            (
                ReviewerContext {
                    merge_request_id: "other-mr".into(),
                    ..context()
                },
                "session-1",
            ),
        ] {
            assert_eq!(
                binding.check_continuation(inner.as_ref(), &expected_context, session),
                Err(ReviewerContinuationRefusal::IdentityMismatch)
            );
            assert!(matches!(
                ReviewerChildWorkspaceClient::restore(
                    inner.clone(),
                    binding.clone(),
                    &expected_context,
                    session,
                ),
                Err(ReviewerContinuationRefusal::IdentityMismatch)
            ));
        }
        assert!(inner.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn binding_requires_exact_registration_receipt_and_never_rebinds() {
        let inner = Arc::new(Client::new());
        let client = ReviewerChildWorkspaceClient::new(inner.clone(), context(), SECRET.into());
        assert!(matches!(
            client.bind_registered_request("session-1", "not-this-receipt"),
            Err(ReviewerContinuationRefusal::RequestChanged)
        ));
        client
            .bind_registered_request("session-1", "request-1")
            .unwrap();
        assert!(matches!(
            client.bind_registered_request("session-1", "request-2"),
            Err(ReviewerContinuationRefusal::IdentityMismatch)
        ));
        assert_eq!(inner.posts(), 0);
    }
}
