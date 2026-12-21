//! Real Subject-to-Worker assignment checks for the isolated Body Start fixture.
//!
//! Include from `subject_body_start.rs` with
//! `#[path = "subject_delegation_helpers.rs"] mod subject_delegation_helpers;`.
//! Keep the body's existing Session, Journal, Memory, and Drive execution keys;
//! add `worker.create` in the `worker` execution namespace before spawning and
//! retain it across the policy replacements. In the separate `drive` delegation
//! namespace, allow `drive.metadata` and `drive.read_text`. To test continuity,
//! remove only `drive.read_text` from delegation (keep metadata as a positive
//! control), then restore it. The original child must still be denied text after
//! regrant; a fresh child issued under the restored policy can read it. The
//! parent's direct Drive access is governed by execution, not delegation.

use super::{IsolatedWorkerRuntime, checked_json, expect_drive_denied, observed_body};
use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use server_api::{
    BrowserCreateWorkerResponse, CreateWorkspaceWorkerRequest, DriveEntry, DriveReadTextResponse,
    SubjectBodyResponse,
    authorization::{
        OperationAuthorizationRequest, OperationAuthorizationResponse, PermissionResource,
    },
    launch_policy::WorkerCreationAuthorization,
};
use worker_runtime::auth::{
    RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeRequestSourceSigner, WORKSPACE_REQUEST_PERMISSION,
};
use yoi_workspace_server::policy_config::AssignmentSource;

const CHILD_PROFILE: &str = "builtin:coder";
const DRIVE_READ_TEXT: &str = "drive.read_text";
const DRIVE_METADATA: &str = "drive.metadata";

pub(super) struct SubjectDelegation<'a> {
    http: &'a Client,
    backend: &'a str,
    runtime: &'a IsolatedWorkerRuntime,
    signer: RuntimeRequestSourceSigner,
    workspace: &'a str,
    body_worker: &'a str,
}

impl<'a> SubjectDelegation<'a> {
    pub(super) fn new(
        http: &'a Client,
        backend: &'a str,
        runtime: &'a IsolatedWorkerRuntime,
        body: &'a SubjectBodyResponse,
    ) -> Self {
        let (current, _) = observed_body(body, &body.workspace_id, &body.subject_id);
        assert_eq!(current.runtime_id, runtime.runtime_key.identity_id);
        Self {
            http,
            backend,
            runtime,
            signer: RuntimeRequestSourceSigner::from_identity(&runtime.runtime_key),
            workspace: &body.workspace_id,
            body_worker: &current.worker_id,
        }
    }

    fn signed(
        &self,
        worker_id: &str,
        method: Method,
        suffix: &str,
        body: Option<Vec<u8>>,
    ) -> RequestBuilder {
        let target = format!("/api/w/{}/{suffix}", self.workspace);
        let proof = self
            .signer
            .issue(
                self.backend,
                self.workspace,
                Some(worker_id),
                WORKSPACE_REQUEST_PERMISSION,
                method.as_str(),
                &target,
                body.as_deref().unwrap_or_default(),
                chrono::Utc::now().timestamp(),
                60,
            )
            .unwrap();
        // Reuse the fixture's finite-timeout, no-retry client, without a bearer.
        let request = self
            .http
            .request(method, format!("{}{target}", self.backend))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof);
        match body {
            Some(bytes) => request
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(bytes),
            None => request,
        }
    }

    async fn assert_operation(
        &self,
        worker_id: &str,
        operation: &str,
        resource: PermissionResource,
        allowed: bool,
        stage: &str,
    ) {
        let input = OperationAuthorizationRequest {
            operation: operation.into(),
            resource,
        };
        let request = self.signed(
            worker_id,
            Method::POST,
            "authorization/check",
            Some(serde_json::to_vec(&input).unwrap()),
        );
        let stage = format!("{stage}: {operation} authorization");
        if allowed {
            let response: OperationAuthorizationResponse =
                checked_json(request, StatusCode::OK, &stage).await;
            assert_eq!(response.scope, Some(input.resource), "{stage}");
        } else {
            let response: Value = checked_json(request, StatusCode::FORBIDDEN, &stage).await;
            let auth = &response["authorization"];
            assert_eq!(auth["classification"], "denied", "{stage}: {response}");
            assert_eq!(
                auth["reason"], "host_authorization_denied",
                "{stage}: {response}"
            );
            assert_eq!(
                auth["verification"], "request_verified",
                "{stage}: {response}"
            );
        }
    }

    async fn assert_can_create(&self, stage: &str) {
        self.assert_operation(
            self.body_worker,
            "worker.create",
            PermissionResource::Workspace {
                workspace_id: self.workspace.into(),
            },
            true,
            stage,
        )
        .await;
    }

    fn spawn_request(&self, operation_id: &str) -> RequestBuilder {
        let selected: AssignmentSource = serde_json::from_value(json!({
            "namespaces": [{ "namespace": "drive", "keys": [DRIVE_READ_TEXT, DRIVE_METADATA] }]
        }))
        .unwrap();
        let input = CreateWorkspaceWorkerRequest {
            runtime_id: self.runtime.runtime_key.identity_id.clone(),
            display_name: "Subject-delegated Drive reader".into(),
            singleton_key: None,
            profile: Some(CHILD_PROFILE.into()),
            initial_submit: Vec::new(),
            workdir_attachments: Vec::new(),
            feature_connections: Default::default(),
            control_operation_id: Some(operation_id.into()),
            authorization: WorkerCreationAuthorization::Assignment {
                assignment: Some(selected.assignment()),
            },
        };
        self.signed(
            self.body_worker,
            Method::POST,
            "worker-control/workers",
            Some(serde_json::to_vec(&input).unwrap()),
        )
    }

    /// Call once per new launch intent. A transport or unknown result fails
    /// the fixture; it never retries or substitutes another launch.
    pub(super) async fn spawn(&self, stage: &str) -> BrowserCreateWorkerResponse {
        self.assert_can_create(stage).await;
        let before = self.runtime.runtime.list_workers().unwrap();
        let operation_id = format!("subject-drive-child-{}", uuid::Uuid::now_v7());
        let child: BrowserCreateWorkerResponse = checked_json(
            self.spawn_request(&operation_id),
            StatusCode::OK,
            &format!("{stage}: spawn {operation_id}"),
        )
        .await;
        assert_eq!(child.workspace_id, self.workspace, "{stage}");
        assert_eq!(
            child.runtime_id, self.runtime.runtime_key.identity_id,
            "{stage}"
        );
        assert_eq!(child.worker.runtime_id, child.runtime_id, "{stage}");
        assert_eq!(child.worker.worker_id, child.worker_id, "{stage}");
        assert_eq!(
            child.worker.profile.as_deref(),
            Some(CHILD_PROFILE),
            "{stage}"
        );
        assert!(child.worker.singleton_key.is_none(), "{stage}");
        assert_ne!(child.worker_id, self.body_worker, "{stage}");
        assert!(
            before
                .iter()
                .all(|worker| worker.worker_id.to_string() != child.worker_id),
            "{stage}: spawn did not return a new Worker"
        );
        let after = self.runtime.runtime.list_workers().unwrap();
        assert_eq!(after.len(), before.len() + 1, "{stage}: one real spawn");
        let live = after
            .iter()
            .find(|worker| worker.worker_id.to_string() == child.worker_id)
            .unwrap_or_else(|| panic!("{stage}: registered child not present in Runtime"));
        assert_eq!(
            live.workspace_id.as_deref(),
            Some(self.workspace),
            "{stage}"
        );
        assert_eq!(
            live.lifecycle,
            protocol::WorkerLifecycleState::Active,
            "{stage}"
        );
        child
    }

    /// With `worker.create` still allowed and only delegated text removed,
    /// the same explicit assignment cannot create a new child.
    pub(super) async fn assert_spawn_denied(&self, stage: &str) {
        self.assert_can_create(stage).await;
        let before = self.runtime.runtime.list_workers().unwrap().len();
        let operation_id = format!("subject-drive-denied-{}", uuid::Uuid::now_v7());
        let response: Value = checked_json(
            self.spawn_request(&operation_id),
            StatusCode::FORBIDDEN,
            &format!("{stage}: denied spawn {operation_id}"),
        )
        .await;
        assert!(
            response["message"]
                .as_str()
                .is_some_and(|message| message.contains(
                    "explicit Worker assignment exceeds source delegation bound: drive.read_text"
                )),
            "{stage}: expected a delegation-bound denial, got {response}"
        );
        assert_eq!(
            self.runtime.runtime.list_workers().unwrap().len(),
            before,
            "{stage}"
        );
    }

    /// Exercise both the permission check and actual Drive effect under the
    /// returned child's identity. Reuse the same receipt across policy changes
    /// and Server restart; only the fresh child has a different receipt.
    pub(super) async fn assert_drive_access(
        &self,
        child: &BrowserCreateWorkerResponse,
        file: &DriveEntry,
        expected_text: Option<&str>,
        stage: &str,
    ) {
        assert_eq!(child.workspace_id, self.workspace, "{stage}");
        assert_eq!(file.entry.workspace_id, self.workspace, "{stage}");
        let resource = PermissionResource::DriveEntry {
            workspace_id: file.entry.workspace_id.clone(),
            node_id: file.entry.node_id.clone(),
        };
        let worker = &child.worker_id;
        let query = format!(
            "entry_workspace_id={}&id={}",
            self.workspace, file.entry.node_id
        );
        self.assert_operation(worker, DRIVE_METADATA, resource.clone(), true, stage)
            .await;
        let metadata: DriveEntry = checked_json(
            self.signed(
                worker,
                Method::GET,
                &format!("drive/metadata?{query}"),
                None,
            ),
            StatusCode::OK,
            &format!("{stage}: child Drive metadata"),
        )
        .await;
        assert_eq!(&metadata, file, "{stage}");

        self.assert_operation(
            worker,
            DRIVE_READ_TEXT,
            resource,
            expected_text.is_some(),
            stage,
        )
        .await;
        let read = self.signed(
            worker,
            Method::GET,
            &format!("drive/read-text?{query}&max_bytes=4096"),
            None,
        );
        let stage = format!("{stage}: child Drive read text");
        if let Some(text) = expected_text {
            let response: DriveReadTextResponse = checked_json(read, StatusCode::OK, &stage).await;
            assert_eq!(&response.entry, file, "{stage}");
            assert_eq!(response.text, text, "{stage}");
            assert!(!response.truncated, "{stage}");
        } else {
            expect_drive_denied(read, "read_text", &stage).await;
        }
    }
}
