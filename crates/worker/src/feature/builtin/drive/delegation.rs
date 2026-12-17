//! Boundary that blocks Drive capabilities for parent-owned Internal SubWorkers.
//!
//! Internal children have no independent Backend Drive identity/grant. Parent grants, effective
//! Profiles, and Reviewer attestations therefore grant no child authority. Spawn disables Drive
//! after resolving every Profile selector; this wrapper also rejects JSON/binary Drive operations
//! through the shared Workspace client. Non-Drive operations and Reviewer attestations remain;
//! no identity, grant, or authorization cache is created. Future internal delegation will require
//! scope no broader than the parent's, bound to a child identity, and Backend reauthorization.

use std::{sync::Arc, time::Duration};

use crate::worker::{
    ReviewerContext, WorkerWorkspaceContext, WorkspaceBinaryRequest, WorkspaceBinaryResponse,
    WorkspaceClient, WorkspaceClientError, WorkspacePromptCatalogResolution, WorkspaceRequest,
    WorkspaceResponse, WorkspaceServerOperation, WorkspaceWorkerDiscoveryRequest,
};

/// Removes Drive authority without changing the selected client's other authority or behavior.
/// Install outside any Reviewer client so its trusted review submission attestation is preserved.
#[derive(Debug)]
pub(crate) struct InternalChildWorkspaceClient {
    inner: Arc<dyn WorkspaceClient>,
}

impl InternalChildWorkspaceClient {
    pub(crate) fn new(inner: Arc<dyn WorkspaceClient>) -> Self {
        Self { inner }
    }

    fn check_path(path: &str) -> Result<(), WorkspaceClientError> {
        // Classify the route, not the method: even readonly Drive access must not inherit the
        // parent's identity. Decode route segments and normalize dot segments before checking,
        // so transport/router normalization cannot turn an allowed alias into a Drive request.
        let path = path.split(['?', '#']).next().unwrap_or(path);
        let mut decoded = Vec::with_capacity(path.len());
        // HTTP URL parsers discard literal tabs/newlines before route normalization.
        let bytes: Vec<_> = path
            .bytes()
            .filter(|byte| !matches!(byte, b'\t' | b'\r' | b'\n'))
            .collect();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%'
                && index + 2 < bytes.len()
                && let (Some(high), Some(low)) =
                    (hex_digit(bytes[index + 1]), hex_digit(bytes[index + 2]))
            {
                decoded.push(high * 16 + low);
                index += 3;
            } else {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
        let decoded = String::from_utf8_lossy(&decoded).replace('\\', "/");
        let mut segments = Vec::new();
        for segment in decoded.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    segments.pop();
                }
                segment => segments.push(segment),
            }
        }
        if matches!(segments.as_slice(), ["api", "w", _, "drive", ..]) {
            return Err(WorkspaceClientError::Unavailable(
                "Internal SubWorker Drive access denied: no identity-bound Backend-approved child scope; explicit internal Drive delegation is not supported".into(),
            ));
        }
        Ok(())
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Keep Workspace identity and prompt context, but never inherit Drive authority.
pub(crate) fn restrict_internal_child_drive(
    context: WorkerWorkspaceContext,
) -> WorkerWorkspaceContext {
    WorkerWorkspaceContext::with_client(
        context.workspace_id().cloned(),
        Arc::new(InternalChildWorkspaceClient::new(context.client_handle())),
    )
}

impl WorkspaceClient for InternalChildWorkspaceClient {
    fn workspace_id(&self) -> Option<&str> {
        self.inner.workspace_id()
    }
    fn kind(&self) -> &str {
        self.inner.kind()
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }

    fn authorize_operation(
        &self,
        operation: &str,
        resource: &server_api::authorization::PermissionResource,
    ) -> Result<(), WorkspaceClientError> {
        self.inner.authorize_operation(operation, resource)
    }

    fn authorize_operation_scope(
        &self,
        operation: &str,
        resource: &server_api::authorization::PermissionResource,
    ) -> Result<Option<server_api::authorization::PermissionResource>, WorkspaceClientError> {
        self.inner.authorize_operation_scope(operation, resource)
    }

    fn authorize_network_operation(
        &self,
        operation: &str,
        url: &str,
    ) -> Result<(), WorkspaceClientError> {
        self.inner.authorize_network_operation(operation, url)
    }

    fn authorize_feature_activation(&self, feature: &str) -> Result<(), WorkspaceClientError> {
        self.inner.authorize_feature_activation(feature)
    }

    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        Self::check_path(&request.path)?;
        self.inner.execute(request)
    }

    fn execute_with_timeout(
        &self,
        request: WorkspaceRequest,
        timeout: Duration,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        Self::check_path(&request.path)?;
        self.inner.execute_with_timeout(request, timeout)
    }

    fn execute_binary(
        &self,
        request: WorkspaceBinaryRequest,
    ) -> Result<WorkspaceBinaryResponse, WorkspaceClientError> {
        Self::check_path(&request.path)?;
        self.inner.execute_binary(request)
    }

    fn execute_binary_with_timeout(
        &self,
        request: WorkspaceBinaryRequest,
        timeout: Duration,
    ) -> Result<WorkspaceBinaryResponse, WorkspaceClientError> {
        Self::check_path(&request.path)?;
        self.inner.execute_binary_with_timeout(request, timeout)
    }

    fn execute_server_operation(
        &self,
        operation: WorkspaceServerOperation,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.inner.execute_server_operation(operation)
    }

    fn current_prompt_projection(
        &self,
    ) -> Result<Option<WorkspacePromptCatalogResolution>, WorkspaceClientError> {
        self.inner.current_prompt_projection()
    }

    fn list_workspace_workers(
        &self,
        request: WorkspaceWorkerDiscoveryRequest,
    ) -> Result<server_api::WorkspaceWorkerDiscoveryPage, WorkspaceClientError> {
        self.inner.list_workspace_workers(request)
    }

    fn execute_worker_remove(
        &self,
        target_runtime_id: &str,
        target_worker_id: &str,
        reason: &str,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        self.inner
            .execute_worker_remove(target_runtime_id, target_worker_id, reason)
    }

    fn review_target(&self) -> Option<crate::worker::ReviewTarget> {
        self.inner.review_target()
    }

    fn execute_review(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, crate::worker::ReviewDispatchError> {
        Self::check_path(&request.path)
            .map_err(|_| crate::worker::ReviewDispatchError::Preparation)?;
        self.inner.execute_review(request)
    }

    fn reviewer_context(&self) -> Option<&ReviewerContext> {
        self.inner.reviewer_context()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::{ReviewerChildWorkspaceClient, WorkspaceRequestMethod};
    use std::sync::Mutex;

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Json(WorkspaceRequest, Option<Duration>),
        Binary(WorkspaceBinaryRequest, Option<Duration>),
        Projection,
        Discovery(WorkspaceWorkerDiscoveryRequest),
        Remove(String, String, String),
        Server,
    }

    #[derive(Debug, Default)]
    struct RecordingClient {
        calls: Mutex<Vec<Call>>,
        responses: Mutex<std::collections::VecDeque<WorkspaceResponse>>,
    }

    impl RecordingClient {
        fn response(&self, call: Call) -> Result<WorkspaceResponse, WorkspaceClientError> {
            self.calls.lock().unwrap().push(call);
            Ok(self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(WorkspaceResponse {
                    content_type: None,
                    status: 202,
                    body: "forwarded".into(),
                }))
        }
        fn binary_response(
            &self,
            call: Call,
        ) -> Result<WorkspaceBinaryResponse, WorkspaceClientError> {
            self.calls.lock().unwrap().push(call);
            Ok(WorkspaceBinaryResponse {
                content_type: Some("application/octet-stream".into()),
                status: 206,
                body: vec![0, 255],
            })
        }
    }

    impl WorkspaceClient for RecordingClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("ws")
        }
        fn kind(&self) -> &str {
            "recording"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            self.response(Call::Json(request, None))
        }
        fn execute_with_timeout(
            &self,
            request: WorkspaceRequest,
            timeout: Duration,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            self.response(Call::Json(request, Some(timeout)))
        }
        fn execute_binary(
            &self,
            request: WorkspaceBinaryRequest,
        ) -> Result<WorkspaceBinaryResponse, WorkspaceClientError> {
            self.binary_response(Call::Binary(request, None))
        }
        fn execute_binary_with_timeout(
            &self,
            request: WorkspaceBinaryRequest,
            timeout: Duration,
        ) -> Result<WorkspaceBinaryResponse, WorkspaceClientError> {
            self.binary_response(Call::Binary(request, Some(timeout)))
        }
        fn current_prompt_projection(
            &self,
        ) -> Result<Option<WorkspacePromptCatalogResolution>, WorkspaceClientError> {
            self.calls.lock().unwrap().push(Call::Projection);
            Err(WorkspaceClientError::Request("projection marker".into()))
        }
        fn list_workspace_workers(
            &self,
            request: WorkspaceWorkerDiscoveryRequest,
        ) -> Result<server_api::WorkspaceWorkerDiscoveryPage, WorkspaceClientError> {
            self.calls.lock().unwrap().push(Call::Discovery(request));
            Err(WorkspaceClientError::Request("discovery marker".into()))
        }
        fn execute_worker_remove(
            &self,
            runtime: &str,
            worker: &str,
            reason: &str,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            self.response(Call::Remove(runtime.into(), worker.into(), reason.into()))
        }
        fn execute_server_operation(
            &self,
            _: WorkspaceServerOperation,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            self.response(Call::Server)
        }
    }

    fn binary(method: WorkspaceRequestMethod, path: &str) -> WorkspaceBinaryRequest {
        WorkspaceBinaryRequest {
            method,
            path: path.into(),
            body: Some(vec![0, 128, 255]),
            max_response_bytes: 17,
        }
    }

    #[test]
    fn internal_children_preserve_explicit_standalone_network_authority() {
        let parent = WorkerWorkspaceContext::local_filesystem(None);
        let child = restrict_internal_child_drive(parent.clone());
        for (operation, url) in [
            (
                "web.search",
                "https://api.search.brave.com/res/v1/web/search",
            ),
            ("web.fetch", "https://example.com/page?key=value%20here"),
        ] {
            parent
                .client()
                .authorize_network_operation(operation, url)
                .unwrap();
            child
                .client()
                .authorize_network_operation(operation, url)
                .unwrap();
        }
        assert!(child.workspace_id().is_none());
    }

    #[derive(Debug)]
    struct NetworkAuthority {
        outcome: Mutex<Option<workdir::authorization::HostAuthorizationFailure>>,
        calls: Mutex<Vec<(String, String)>>,
    }

    impl WorkspaceClient for NetworkAuthority {
        fn workspace_id(&self) -> Option<&str> {
            Some("ws")
        }
        fn kind(&self) -> &str {
            "network-authority"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn authorize_operation(
            &self,
            _: &str,
            _: &server_api::authorization::PermissionResource,
        ) -> Result<(), WorkspaceClientError> {
            panic!("network authority must not fall back to generic authorization")
        }
        fn authorize_network_operation(
            &self,
            operation: &str,
            url: &str,
        ) -> Result<(), WorkspaceClientError> {
            self.calls
                .lock()
                .unwrap()
                .push((operation.into(), url.into()));
            match *self.outcome.lock().unwrap() {
                None => Ok(()),
                Some(failure) => Err(WorkspaceClientError::AuthorizationFailed(failure)),
            }
        }
        fn execute(&self, _: WorkspaceRequest) -> Result<WorkspaceResponse, WorkspaceClientError> {
            panic!("network hook must not perform a Workspace request through the wrapper")
        }
    }

    #[test]
    fn internal_children_forward_exact_network_checks_and_live_failures() {
        use workdir::authorization::{
            HostAuthorizationClassification as C, HostAuthorizationFailure as F,
            HostAuthorizationReason as R,
        };
        let parent = Arc::new(NetworkAuthority {
            outcome: Mutex::new(None),
            calls: Mutex::default(),
        });
        let child = InternalChildWorkspaceClient::new(parent.clone());
        for outcome in [
            None,
            Some(F::local(C::Denied, R::HostDenied)),
            Some(F::local(C::Denied, R::Expired)),
            Some(F::local(C::Denied, R::InvalidSignature)),
            Some(F::local(C::Unavailable, R::HostUnavailable)),
            Some(F::local(C::OutcomeUnknown, R::OutcomeUnknown)),
        ] {
            *parent.outcome.lock().unwrap() = outcome;
            for (operation, url) in [
                ("web.search", "https://provider.example/search?lang=ja%2DJP"),
                ("web.fetch", "https://example.com/a%2Fb?q=1#part"),
            ] {
                let direct = parent.authorize_network_operation(operation, url);
                let forwarded = child.authorize_network_operation(operation, url);
                match (outcome, &forwarded) {
                    (None, Ok(())) => {}
                    (Some(expected), Err(WorkspaceClientError::AuthorizationFailed(actual))) => {
                        assert_eq!(&expected, actual)
                    }
                    _ => panic!("network outcome changed: {outcome:?} -> {forwarded:?}"),
                }
                assert_eq!(
                    direct.map_err(|e| e.to_string()),
                    forwarded.map_err(|e| e.to_string())
                );
                let calls = parent.calls.lock().unwrap();
                assert_eq!(
                    &calls[calls.len() - 2..],
                    &[
                        (operation.into(), url.into()),
                        (operation.into(), url.into())
                    ]
                );
            }
        }
    }

    #[test]
    fn internal_children_do_not_turn_unknown_or_disconnected_contexts_into_standalone() {
        use crate::worker::{WorkspaceId, marker_workspace_client};
        let id = WorkspaceId::new("ws").unwrap();
        for parent in [
            WorkerWorkspaceContext::with_client(None, marker_workspace_client(None, "unknown")),
            WorkerWorkspaceContext::unavailable(Some(id.clone()), "disconnected"),
            WorkerWorkspaceContext::local_filesystem(Some(id)),
        ] {
            let child = restrict_internal_child_drive(parent.clone());
            for operation in ["web.search", "web.fetch"] {
                let direct = parent
                    .client()
                    .authorize_network_operation(operation, "https://example.com/");
                let forwarded = child
                    .client()
                    .authorize_network_operation(operation, "https://example.com/");
                assert!(direct.is_err());
                assert_eq!(
                    direct.map_err(|e| e.to_string()),
                    forwarded.map_err(|e| e.to_string())
                );
            }
        }
    }

    #[test]
    fn internal_children_deny_all_drive_transports_without_parent_side_effects() {
        let inner = Arc::new(RecordingClient::default());
        for reviewer in [false, true] {
            let selected: Arc<dyn WorkspaceClient> = if reviewer {
                Arc::new(ReviewerChildWorkspaceClient::new(
                    inner.clone(),
                    ReviewerContext {
                        ticket_id: "T1".into(),
                        merge_request_id: "MR1".into(),
                    },
                    "attestation".into(),
                ))
            } else {
                inner.clone()
            };
            let client = InternalChildWorkspaceClient::new(selected);
            for path in [
                "/api/w/ws/drive",
                "/api/w/ws/drive?limit=1",
                "/api/w/other/drive/root",
                "/api/w/ws/drive/read-chunk?id=1",
                "/api/w/ws/drive/upload",
                "/api/w/ws/drive/requests/request-id",
                "/api/w/ws/%64rive/root",
                "/api/w/ws/tickets/../drive/root",
                "/api/w/ws/tickets/%2e%2e/drive/root",
                "/api/w/ws%2fdrive/root",
                "/api/w/ws/dr\tive/root",
                "/api/w/ws/dri\r\nve/root",
            ] {
                for method in [
                    WorkspaceRequestMethod::Get,
                    WorkspaceRequestMethod::Post,
                    WorkspaceRequestMethod::Put,
                    WorkspaceRequestMethod::Patch,
                    WorkspaceRequestMethod::Delete,
                ] {
                    let request = WorkspaceRequest::json(method, path, "{}");
                    for result in [
                        client.execute(request.clone()),
                        client.execute_with_timeout(request, Duration::from_secs(2)),
                    ] {
                        assert!(
                            matches!(result, Err(WorkspaceClientError::Unavailable(message)) if message.contains("Drive access denied")),
                            "path={path}, reviewer={reviewer}"
                        );
                    }
                    for result in [
                        client.execute_binary(binary(method, path)),
                        client.execute_binary_with_timeout(
                            binary(method, path),
                            Duration::from_secs(2),
                        ),
                    ] {
                        assert!(
                            matches!(result, Err(WorkspaceClientError::Unavailable(message)) if message.contains("Drive access denied")),
                            "path={path}, reviewer={reviewer}"
                        );
                    }
                }
            }
        }
        assert!(inner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn non_drive_requests_preserve_payloads_deadlines_and_special_operations() {
        let inner = Arc::new(RecordingClient::default());
        let client = InternalChildWorkspaceClient::new(inner.clone());
        let request = WorkspaceRequest::json(
            WorkspaceRequestMethod::Post,
            "/api/w/ws/tickets/query",
            "{\"query\":\"drive\"}",
        );
        let bytes = binary(WorkspaceRequestMethod::Put, "/api/w/ws/files/content");
        let timeout = Duration::from_millis(37);
        let expected = WorkspaceResponse {
            content_type: None,
            status: 202,
            body: "forwarded".into(),
        };
        assert_eq!(client.execute(request.clone()).unwrap(), expected);
        assert_eq!(
            client
                .execute_with_timeout(request.clone(), timeout)
                .unwrap(),
            expected
        );
        let expected_bytes = WorkspaceBinaryResponse {
            content_type: Some("application/octet-stream".into()),
            status: 206,
            body: vec![0, 255],
        };
        assert_eq!(
            client.execute_binary(bytes.clone()).unwrap(),
            expected_bytes
        );
        assert_eq!(
            client
                .execute_binary_with_timeout(bytes.clone(), timeout)
                .unwrap(),
            expected_bytes
        );
        assert!(
            matches!(client.current_prompt_projection(), Err(WorkspaceClientError::Request(message)) if message == "projection marker")
        );
        let discovery = WorkspaceWorkerDiscoveryRequest {
            cursor: Some("next".into()),
            limit: 3,
            query: Some("coder".into()),
        };
        assert!(
            matches!(client.list_workspace_workers(discovery.clone()), Err(WorkspaceClientError::Request(message)) if message == "discovery marker")
        );
        assert_eq!(
            client
                .execute_worker_remove("runtime", "worker", "reason")
                .unwrap(),
            expected
        );
        assert_eq!(
            client
                .execute_server_operation(WorkspaceServerOperation::WorkerControlList)
                .unwrap(),
            expected
        );
        assert_eq!(client.workspace_id(), Some("ws"));
        assert_eq!(client.kind(), "recording");
        assert!(client.is_available());
        assert_eq!(
            *inner.calls.lock().unwrap(),
            vec![
                Call::Json(request.clone(), None),
                Call::Json(request, Some(timeout)),
                Call::Binary(bytes.clone(), None),
                Call::Binary(bytes, Some(timeout)),
                Call::Projection,
                Call::Discovery(discovery),
                Call::Remove("runtime".into(), "worker".into(), "reason".into()),
                Call::Server,
            ]
        );
    }

    #[test]
    fn drive_restriction_preserves_reviewer_context_and_review_attestation() {
        let inner = Arc::new(RecordingClient::default());
        let context = ReviewerContext {
            ticket_id: "T1".into(),
            merge_request_id: "MR1".into(),
        };
        let authorization = serde_json::json!({"scope": {
            "kind": "merge_request", "workspace_id": "ws", "merge_request_id": "MR1"
        }});
        let observation = serde_json::json!({
            "workspace_id": "ws", "merge_request_id": "MR1",
            "source":server_api::MergeRequestRefResponse {
                        status: "known".into(), resolved_ref: Some("source-1".into()),
                        observed_at: "2026-12-11T00:00:00Z".into(), diagnostic: None
                    },
            "review_attempt": {
                "request_event_id": "request-1", "subject_ref": "source-1",
                "verdict": {"state": "not_saved"}, "grant": "issued",
                "snapshot": "current", "next_action": "correct_input_or_continue_review"
            }
        });
        *inner.responses.lock().unwrap() =
            [&authorization, &observation, &authorization, &observation]
                .into_iter()
                .map(|body| WorkspaceResponse {
                    content_type: None,
                    status: 200,
                    body: body.to_string(),
                })
                .collect();
        let reviewer = Arc::new(ReviewerChildWorkspaceClient::new(
            inner.clone(),
            context.clone(),
            "trusted-token".into(),
        ));
        reviewer
            .bind_registered_request("reviewer-session", "request-1")
            .unwrap();
        let client = InternalChildWorkspaceClient::new(reviewer);
        assert_eq!(client.reviewer_context(), Some(&context));
        assert_eq!(client.kind(), "runtime-reviewer-child");
        let request = WorkspaceRequest::json(
            WorkspaceRequestMethod::Post,
            "/api/w/ws/merge-requests/MR1/reviews",
            "{\"verdict\":\"approve\"}",
        );
        // Reviewer timeout execution uses its existing JSON attestation path, not raw parent access.
        client
            .execute_with_timeout(request, Duration::from_secs(1))
            .unwrap();
        let calls = inner.calls.lock().unwrap();
        let [
            Call::Json(binding_auth, Some(binding_auth_timeout)),
            Call::Json(binding_read, Some(binding_read_timeout)),
            Call::Json(verdict_auth, Some(verdict_auth_timeout)),
            Call::Json(verdict_read, Some(verdict_read_timeout)),
            Call::Json(request, None),
        ] = calls.as_slice()
        else {
            panic!("unexpected calls: {calls:?}")
        };
        for (auth, read, auth_timeout, read_timeout) in [
            (
                binding_auth,
                binding_read,
                binding_auth_timeout,
                binding_read_timeout,
            ),
            (
                verdict_auth,
                verdict_read,
                verdict_auth_timeout,
                verdict_read_timeout,
            ),
        ] {
            assert_eq!(auth.method, WorkspaceRequestMethod::Post);
            assert_eq!(auth.path, "/api/w/ws/authorization/check");
            let body: serde_json::Value =
                serde_json::from_str(auth.body.as_ref().unwrap()).unwrap();
            assert_eq!(body["operation"], "merge_request.read");
            assert_eq!(body["resource"], authorization["scope"]);
            assert_eq!(read.method, WorkspaceRequestMethod::Get);
            assert_eq!(read.path, "/api/w/ws/merge-requests/MR1?view=summary");
            assert!(read.body.is_none());
            assert_eq!(*auth_timeout, Duration::from_secs(10));
            assert_eq!(*read_timeout, Duration::from_secs(10));
        }
        assert_eq!(request.method, WorkspaceRequestMethod::Post);
        assert_eq!(request.path, "/api/w/ws/merge-requests/MR1/reviews");
        let body: serde_json::Value = serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(body["capability_token"], "trusted-token");
        assert_eq!(body["verdict"], "approve");
        drop(calls);
        let count = inner.calls.lock().unwrap().len();
        assert!(
            client
                .execute(WorkspaceRequest::json(
                    WorkspaceRequestMethod::Delete,
                    "/api/w/ws/tickets/T1",
                    "{}"
                ))
                .is_err()
        );
        assert_eq!(inner.calls.lock().unwrap().len(), count);
    }
}
