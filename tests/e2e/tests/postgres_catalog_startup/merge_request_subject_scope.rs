//! Exact MR scopes appear in retained native grants; current Worker Control
//! assignments express keys, not per-MR scopes. Stage that compatibility input
//! only. Ownership and MR reads/effects always use signed HTTP. SQLite also
//! uses the real Subject lifecycle routes; the normal PG selector does not
//! mount those routes, so PG stages the corresponding retained catalog state.

use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

use super::{
    IsolatedWorkerRuntime, Method, REPOSITORY, RUNTIME_ID, SignedWorker, StatusCode, TARGET, Value,
    json, scenario_json,
};
use server_api::{
    SubjectBodyDisposition, SubjectBodyMutationResponse, SubjectBodyResponse,
    authorization::{
        CurrentSubjectPolicy, PermissionResource, ScopedPermission, SubjectPermissions,
        WorkerExecutionGrant,
    },
    subject_policy::{
        SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation,
        SubjectPermissionPolicyMutationResponse, SubjectPermissionPolicyResponse,
    },
};
use yoi_workspace_server::{
    FeatureStorage,
    policy_config::{AdoptedSubjectPolicy, AssignmentSource},
    subjektiv::{CanonicalPermissionSource, SubjectRole, SubjektivStore},
};

const READ: &str = "merge_request.read";
const COMMENT: &str = "merge_request.comment";
const OUTSIDE_MARKER: &str = "Discussion marker private to the second MR";
const COMMENT_BODY: &str = "Discussion appended by the exact-scope Subject Worker";

fn native_store(catalog: &Path, workspace: &str) -> (FeatureStorage, SubjektivStore) {
    let storage = FeatureStorage::for_server_database(catalog).unwrap();
    let scope = storage.workspace(workspace).unwrap();
    let registration = SubjektivStore::register(&scope).unwrap();
    let store = SubjektivStore::open(&scope, &registration).unwrap();
    (storage, store)
}

pub(super) fn create_subject(catalog: &Path, workspace: &str) -> String {
    let (_storage, store) = native_store(catalog, workspace);
    store
        .create_subject(SubjectRole::new("mr-scope-fixture").unwrap())
        .unwrap()
        .id
}

struct SavedPolicySnapshot {
    workspace: String,
    subject: String,
    policy: SubjectPermissions,
}

impl CanonicalPermissionSource for SavedPolicySnapshot {
    fn subject_permissions(
        &self,
        workspace: &str,
        subject: &str,
    ) -> yoi_workspace_server::subjektiv::Result<Option<SubjectPermissions>> {
        assert_eq!(
            (workspace, subject),
            (self.workspace.as_str(), self.subject.as_str())
        );
        Ok(Some(self.policy.clone()))
    }
}

use worker_runtime::catalog::{ConfigBundleRef, ProfileSourceArchiveSource};

#[derive(Clone, serde::Deserialize)]
struct CapturedProfile {
    profile_source: ProfileSourceArchiveSource,
    config_bundle: Option<ConfigBundleRef>,
}

// Reuse the ordinary Coder creation's product-selected profile archive. Store
// only its profile descriptors, never request auth or the rest of the body.
#[derive(Clone, Default)]
pub(super) struct ProfileCapture(Arc<OnceLock<CapturedProfile>>);

impl ProfileCapture {
    pub(super) fn layer(self, app: axum::Router) -> axum::Router {
        app.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let capture = self.clone();
                async move {
                    if request.method() != Method::POST || request.uri().path() != "/v1/workers" {
                        return next.run(request).await;
                    }
                    let (parts, body) = request.into_parts();
                    let bytes = axum::body::to_bytes(body, 16 * 1024 * 1024).await.unwrap();
                    let input: CapturedProfile = serde_json::from_slice(&bytes)
                        .expect("expected the product-selected profile descriptors");
                    let _ = capture.0.set(input);
                    next.run(axum::extract::Request::from_parts(
                        parts,
                        axum::body::Body::from(bytes),
                    ))
                    .await
                }
            },
        ))
    }

    async fn spawn_saved_worker(
        &self,
        isolated: &IsolatedWorkerRuntime,
        control: &SignedWorker<'_>,
    ) -> String {
        // Workspace creation would persist a key-only core grant, which would
        // take precedence over the compatibility grant under test. Exercise
        // the real private Runtime and stage only the historical server enroll.
        use worker_runtime::{
            RuntimeWorkspaceScope,
            catalog::{CreateWorkerRequest, ProfileSelector},
        };
        let scope = RuntimeWorkspaceScope::new(control.workspace, control.backend);
        let workspace_api = worker_runtime::catalog::WorkspaceApiRef {
            workspace_id: control.workspace.into(),
            base_url: control.backend.into(),
        };
        let runtime = isolated.runtime.clone();
        let worker_id = protocol::WorkerId::now_v7();
        let expected_id = worker_id.to_string();
        let profile = self
            .0
            .get()
            .expect("ordinary Coder creation profile descriptors")
            .clone();
        let live = tokio::task::spawn_blocking(move || {
            runtime.create_worker_scoped(
                &scope,
                CreateWorkerRequest {
                    worker_id,
                    profile: ProfileSelector::Builtin("builtin:coder".into()),
                    display_name: Some("Exact MR scope fixture".into()),
                    create_fingerprint: "exact-mr-scope-fixture".into(),
                    profile_source: profile.profile_source,
                    config_bundle: profile.config_bundle,
                    initial_input: None,
                    workdir_attachment_requests: vec![],
                    workdir_attachments: vec![],
                    worker_observation_enabled: false,
                    worker_observation_grants: vec![],
                    workspace_api: Some(workspace_api),
                    memory_settings: None,
                    plugin_execution: None,
                    feature_initialization: Default::default(),
                    backend_job: None,
                },
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(live.worker_id.to_string(), expected_id);
        assert_eq!(live.workspace_id.as_deref(), Some(control.workspace));
        expected_id
    }
}

pub(super) struct Case<'a> {
    pub(super) admin: &'a str,
    pub(super) subject: &'a str,
    pub(super) catalog: &'a Path,
    pub(super) db: Option<&'a tokio_postgres::Client>,
}

fn policy_action(allow_mr: bool) -> SubjectPermissionPolicyAction {
    let execution: AssignmentSource = serde_json::from_value(json!({"namespaces":[
        {"namespace":"session", "keys":["session.record"]},
        {"namespace":"journal", "keys":["journal.startup.read", "journal.startup.supply"]},
        {"namespace":"memory", "keys":["memory.resident.read", "memory.resident.supply"]}
    ]}))
    .unwrap();
    let delegation: AssignmentSource = serde_json::from_value(if allow_mr {
        json!({"namespaces":[{"namespace":"merge_request", "keys":[READ, COMMENT]}]})
    } else {
        json!({"namespaces":[]})
    })
    .unwrap();
    SubjectPermissionPolicyAction::Replace {
        execution: execution.assignment(),
        delegation: delegation.assignment(),
    }
}

impl Case<'_> {
    fn subject_url(&self, control: &SignedWorker<'_>) -> String {
        format!(
            "{}/api/w/{}/subjektiv/subjects/{}",
            control.backend, control.workspace, self.subject,
        )
    }

    async fn seed_pg_body_and_policy(
        &self,
        db: &tokio_postgres::Client,
        workspace: &str,
        permissions: &[ScopedPermission],
    ) -> (String, String, String) {
        // Match the saved-scoped conversion fixture on the adopted baseline:
        // a positive singleton generation identifies the retained origin.
        let worker = uuid::Uuid::now_v7().to_string();
        let singleton =
            yoi_workspace_server::subjektiv::subject_worker_singleton_key(self.subject).unwrap();
        db.execute(
            "INSERT INTO yoi_catalog.worker_create_reservations
             (workspace_id,allocation_key,worker_id,runtime_id,create_fingerprint,state,
              created_at,updated_at,singleton_key,singleton_generation)
             VALUES ($1,$2,$2,$3,'saved-body-fixture','created','1','1',$4,1)",
            &[&workspace, &worker, &RUNTIME_ID, &singleton],
        )
        .await
        .unwrap();
        db.execute(
            "INSERT INTO yoi_catalog.worker_singleton_owners
             (workspace_id,singleton_key,runtime_id,worker_id,generation,created_at,updated_at)
             VALUES ($1,$2,$3,$4,1,'1','1')",
            &[&workspace, &singleton, &RUNTIME_ID, &worker],
        )
        .await
        .unwrap();
        let change = uuid::Uuid::now_v7().to_string();
        let raw = self.adopted_policy(&change, permissions.to_vec());
        db.execute(
            "INSERT INTO yoi_catalog.workspace_configuration_policies
             (workspace_id,subject_id,policy_json) VALUES ($1,$2,$3)",
            &[&workspace, &self.subject, &raw],
        )
        .await
        .unwrap();
        (change, RUNTIME_ID.into(), worker)
    }

    fn adopted_policy(&self, change_id: &str, delegation: Vec<ScopedPermission>) -> String {
        let policy = CurrentSubjectPolicy::from_legacy(SubjectPermissions {
            change_id: change_id.into(),
            execution: vec![],
            delegation,
        })
        .unwrap();
        serde_json::to_string(&AdoptedSubjectPolicy::from_current(self.subject, &policy)).unwrap()
    }

    async fn install_saved_grant(
        &self,
        control: &SignedWorker<'_>,
        allowed_id: &str,
        worker: &str,
    ) -> String {
        let workspace = control.workspace;
        let permissions = [READ, COMMENT]
            .into_iter()
            .map(|operation| ScopedPermission {
                operation: operation.into(),
                resource: PermissionResource::MergeRequest {
                    workspace_id: workspace.into(),
                    merge_request_id: allowed_id.into(),
                },
            })
            .collect::<Vec<_>>();
        let (change_id, origin_runtime_id, origin_worker_id) = if let Some(db) = self.db {
            self.seed_pg_body_and_policy(db, workspace, &permissions)
                .await
        } else {
            self.install_sqlite_policy_and_start_body(control).await
        };
        // The synthetic snapshot is only an input to the immutable legacy
        // writer. The Server uses its real current policy, not this adapter.
        let (_storage, store) = native_store(self.catalog, workspace);
        store
            .with_canonical_permission_source(Arc::new(SavedPolicySnapshot {
                workspace: workspace.into(),
                subject: self.subject.into(),
                policy: SubjectPermissions {
                    change_id: change_id.clone(),
                    execution: vec![],
                    delegation: permissions.clone(),
                },
            }))
            .bind_worker_execution_grant(&WorkerExecutionGrant {
                subject_id: self.subject.into(),
                origin_runtime_id,
                origin_worker_id,
                source_change_id: change_id.clone(),
                runtime_id: RUNTIME_ID.into(),
                worker_id: worker.into(),
                profile: "builtin:coder".into(),
                profile_digest: "legacy-exact-mr-scope-fixture".into(),
                permissions,
                redelegation: vec![],
            })
            .unwrap();
        // These grants predate Worker creation reservations, so provision only
        // the historical leaf registration here, without any core grant.
        if let Some(db) = self.db {
            assert_eq!(db.execute(
                "INSERT INTO yoi_catalog.worker_registry
                 (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
                 VALUES ($1,$2,$3,'Saved MR scope fixture','normal','1','1')",
                &[&workspace, &RUNTIME_ID, &worker],
            ).await.unwrap(), 1);
        } else {
            let sqlite = rusqlite::Connection::open_with_flags(
                self.catalog,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            )
            .unwrap();
            sqlite.busy_timeout(super::WAIT).unwrap();
            assert_eq!(sqlite.execute(
                "INSERT INTO worker_registry
                 (workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
                 VALUES (?1,?2,?3,'Saved MR scope fixture','normal','1','1')",
                rusqlite::params![workspace, RUNTIME_ID, worker],
            ).unwrap(), 1);
        }
        change_id
    }

    async fn revoke(&self, control: &SignedWorker<'_>, change_id: &str) {
        if let Some(db) = self.db {
            let new_id = uuid::Uuid::now_v7().to_string();
            let raw = self.adopted_policy(&new_id, vec![]);
            assert_eq!(
                db.execute(
                    "UPDATE yoi_catalog.workspace_configuration_policies SET policy_json=$3
                 WHERE workspace_id=$1 AND subject_id=$2 AND policy_json::jsonb->>'change_id'=$4",
                    &[&control.workspace, &self.subject, &raw, &change_id],
                )
                .await
                .unwrap(),
                1,
                "replace the exact fixture policy generation"
            );
            return;
        }
        let policy_url = format!("{}/permission-policy", self.subject_url(control));
        let updated: SubjectPermissionPolicyMutationResponse = serde_json::from_value(
            scenario_json(
                control.http.put(&policy_url).bearer_auth(self.admin).json(
                    &SubjectPermissionPolicyMutation {
                        operation_id: "revoke-exact-mr-grant-policy".into(),
                        expected_change_id: Some(change_id.into()),
                        action: policy_action(false),
                    },
                ),
                StatusCode::OK,
            )
            .await,
        )
        .unwrap();
        let current = updated
            .change_id
            .expect("saved revocation policy change ID");
        assert_ne!(current, change_id);
        assert_eq!(
            updated.policy.expect("saved revocation policy").change_id,
            current
        );
        let readback: SubjectPermissionPolicyResponse = serde_json::from_value(
            scenario_json(
                control.http.get(&policy_url).bearer_auth(self.admin),
                StatusCode::OK,
            )
            .await,
        )
        .unwrap();
        assert_eq!(readback.change_id.as_deref(), Some(current.as_str()));
    }

    async fn install_sqlite_policy_and_start_body(
        &self,
        control: &SignedWorker<'_>,
    ) -> (String, String, String) {
        let subject_url = self.subject_url(control);
        let policy_url = format!("{subject_url}/permission-policy");
        let previous: SubjectPermissionPolicyResponse = serde_json::from_value(
            scenario_json(
                control.http.get(&policy_url).bearer_auth(self.admin),
                StatusCode::OK,
            )
            .await,
        )
        .unwrap();
        assert!(previous.can_manage);
        assert_eq!(
            previous.change_id.as_deref(),
            previous
                .policy
                .as_ref()
                .map(|policy| policy.change_id.as_str())
        );
        let inserted: SubjectPermissionPolicyMutationResponse = serde_json::from_value(
            scenario_json(
                control.http.put(&policy_url).bearer_auth(self.admin).json(
                    &SubjectPermissionPolicyMutation {
                        operation_id: "exact-mr-grant-policy".into(),
                        expected_change_id: previous.change_id,
                        action: policy_action(true),
                    },
                ),
                StatusCode::OK,
            )
            .await,
        )
        .unwrap();
        let change = inserted.change_id.expect("saved MR policy change ID");
        assert_eq!(inserted.policy.expect("saved MR policy").change_id, change);

        let body_url = format!("{subject_url}/body");
        let before = scenario_json(
            control.http.get(&body_url).bearer_auth(self.admin),
            StatusCode::OK,
        )
        .await;
        assert_eq!(before["can_start"], true);
        assert!(before["current"].is_null());
        let started: SubjectBodyMutationResponse = serde_json::from_value(scenario_json(
            control.http.post(format!("{body_url}/start")).bearer_auth(self.admin)
                .json(&json!({"request_id":"exact-mr-grant-body", "expected_current":before["current"],
                             "expected_observation_token":before["observation"]["worker"]["restore_observation_token"]})),
            StatusCode::OK,
        ).await).unwrap();
        assert_eq!(started.disposition, SubjectBodyDisposition::Accepted);
        let body: SubjectBodyResponse = serde_json::from_value(
            scenario_json(
                control
                    .http
                    .get(format!("{subject_url}/body"))
                    .bearer_auth(self.admin),
                StatusCode::OK,
            )
            .await,
        )
        .unwrap();
        assert_eq!(
            body.current,
            started.body.expect("accepted body observation").current
        );
        assert_eq!(&body.subject_id, self.subject);
        let body = body.current.expect("current MR fixture Subject body");
        (change, body.runtime_id, body.worker_id)
    }

    pub(super) async fn run(
        &self,
        control: &SignedWorker<'_>,
        allowed: &Value,
        open: &Value,
        runtime: &IsolatedWorkerRuntime,
        profile: &ProfileCapture,
    ) {
        let workspace = control.workspace;
        let allowed_id = allowed["merge_request_id"].as_str().unwrap();
        let worker = profile.spawn_saved_worker(runtime, control).await;
        let change = self.install_saved_grant(control, allowed_id, &worker).await;
        let limited = SignedWorker {
            worker: &worker,
            ..*control
        };
        let base = format!("{}/api/w/{workspace}", control.backend);
        let outside_ticket = scenario_json(
            control.http.post(format!("{base}/tickets")).bearer_auth(self.admin).json(&json!({
                "title":"Outside the Subject MR scope", "body":"A valid MR in the same Workspace",
                "kind":"task", "priority":"P2", "labels":[], "risk_flags":[],
                "targets":[{"repository_key":REPOSITORY, "access":"read_write", "ref_selector":TARGET}]
            })),
            StatusCode::OK,
        ).await;
        let mut outside_open = open.clone();
        outside_open["summary"] = json!(OUTSIDE_MARKER);
        let outside = scenario_json(
            control.request(
                Method::POST,
                &format!(
                    "/tickets/{}/merge-request",
                    outside_ticket["resource_key"].as_str().unwrap()
                ),
                Some(&outside_open),
            ),
            StatusCode::OK,
        )
        .await;
        let outside_id = outside["merge_request_id"].as_str().unwrap();
        assert_ne!(outside_id, allowed_id);

        let owned = async |mr: &Value, operation: &str| {
            let id = mr["merge_request_id"].as_str().unwrap();
            let initial = &mr["thread"][0];
            assert_eq!(initial["kind"], "worker_assigned");
            assert_eq!(initial["worker"]["worker_id"], control.worker);
            let owner = scenario_json(
                control.request(
                    Method::PUT,
                    &format!("/merge-requests/{id}/worker"),
                    Some(&json!({
                        "operation_id":operation,
                        "expected_operation_id":initial["operation_id"],
                        "worker":{"runtime_id":RUNTIME_ID, "worker_id":worker},
                    })),
                ),
                StatusCode::OK,
            )
            .await;
            assert_eq!(owner["worker"]["worker_id"], worker);
            assert_eq!(owner["operation_id"], operation);
            owner
        };
        // Ownership cannot be mistaken for resource authority: the limited
        // identity is the current owner of *both* MRs with a valid write CAS.
        let allowed_owner = owned(allowed, "subject-owns-allowed-mr").await;
        let outside_owner = owned(&outside, "subject-owns-outside-mr").await;
        let allowed_path = format!("/merge-requests/{allowed_id}");
        let outside_path = format!("/merge-requests/{outside_id}");
        let allowed_thread = format!("{allowed_path}/thread");
        let outside_thread = format!("{outside_path}/thread");
        let inspect = async |path: &str| {
            scenario_json(control.request(Method::GET, path, None), StatusCode::OK).await
        };
        let allowed_before = inspect(&allowed_thread).await;
        let outside_before = inspect(&outside_thread).await;
        assert!(outside_before.to_string().contains(OUTSIDE_MARKER));
        let read = scenario_json(
            limited.request(Method::GET, &format!("{allowed_path}?view=detail"), None),
            StatusCode::OK,
        )
        .await;
        assert_eq!(read["merge_request_id"], allowed_id);
        assert_eq!(read["thread"], allowed_before);
        assert_eq!(
            scenario_json(
                limited.request(Method::GET, &allowed_thread, None),
                StatusCode::OK
            )
            .await,
            allowed_before,
        );

        let comment = |operation, owner: &Value| {
            json!({
                "operation_id":operation,
                "expected_owner_operation_id":owner["operation_id"],
                "body":COMMENT_BODY,
            })
        };
        let allowed_comments = format!("{allowed_path}/comments");
        let positive = comment("subject-in-scope-comment", &allowed_owner);
        let receipt = scenario_json(
            limited.request(Method::POST, &allowed_comments, Some(&positive)),
            StatusCode::OK,
        )
        .await;
        assert!(receipt["event_id"].as_str().is_some());
        assert_eq!(receipt["operation_id"], positive["operation_id"]);
        assert_eq!(receipt["body"], COMMENT_BODY);
        assert_eq!(
            receipt["author"],
            json!({"runtime_id":RUNTIME_ID, "worker_id":worker})
        );
        let mut expected = allowed_before;
        let mut event = receipt;
        event["kind"] = json!("comment");
        expected.as_array_mut().unwrap().push(event);
        assert_eq!(inspect(&allowed_thread).await, expected);

        let deny = async |method, path: &str, input: Option<&Value>| {
            let denial =
                scenario_json(limited.request(method, path, input), StatusCode::FORBIDDEN).await;
            for field in ["thread", "summary", "items", "event_id"] {
                assert!(
                    denial.get(field).is_none(),
                    "denial returned protected MR evidence"
                );
            }
            assert!(!denial.to_string().contains(OUTSIDE_MARKER));
        };
        deny(Method::GET, &format!("{outside_path}?view=detail"), None).await;
        deny(Method::GET, &outside_thread, None).await;
        deny(
            Method::POST,
            &format!("{outside_path}/comments"),
            Some(&comment("subject-outside-comment", &outside_owner)),
        )
        .await;
        assert_eq!(inspect(&outside_thread).await, outside_before);

        self.revoke(control, &change).await;
        deny(Method::GET, &format!("{allowed_path}?view=detail"), None).await;
        deny(Method::GET, &allowed_thread, None).await;
        // A fresh write and an exact operation replay must both reauthorize.
        deny(
            Method::POST,
            &allowed_comments,
            Some(&comment("subject-revoked-comment", &allowed_owner)),
        )
        .await;
        deny(Method::POST, &allowed_comments, Some(&positive)).await;
        assert_eq!(inspect(&allowed_thread).await, expected);
        assert_eq!(inspect(&outside_thread).await, outside_before);
    }
}
