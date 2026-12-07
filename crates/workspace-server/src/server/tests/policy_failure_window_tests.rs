//! Public owner policy mutation races signed creation at deterministic admission
//! checkpoints. Real routing, SQLite reservation/grant binding and authorization
//! run unchanged; the existing Workdirless Runtime is only the execution boundary.
//! These tests prove dispatch exclusion, not real model input or OS crash recovery.
use super::*;
use rusqlite::OptionalExtension;
use server_api::launch_policy::{
    WorkerLaunchPolicy, WorkerLaunchPolicyAction, WorkerLaunchPolicyMutation,
    WorkerLaunchPolicyReceipt,
};
use std::sync::Condvar;
use std::time::Duration;

const WATCHDOG: Duration = Duration::from_secs(20);

struct LaunchGate {
    reached: tokio::sync::Notify,
    released: Mutex<bool>,
    release: Condvar,
}

impl LaunchGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reached: tokio::sync::Notify::new(),
            released: Mutex::new(false),
            release: Condvar::new(),
        })
    }

    fn hold(&self) {
        self.reached.notify_one();
        let (released, timeout) = self
            .release
            .wait_timeout_while(self.released.lock().unwrap(), WATCHDOG, |done| !*done)
            .unwrap();
        assert!(
            *released && !timeout.timed_out(),
            "launch checkpoint watchdog"
        );
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.release.notify_all();
    }
}

struct ReleaseOnDrop(Arc<LaunchGate>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

async fn mutate_policy(
    f: &Fixture,
    operation: &str,
    before: Option<&WorkerLaunchPolicy>,
    action: WorkerLaunchPolicyAction,
) -> WorkerLaunchPolicy {
    let mutation = WorkerLaunchPolicyMutation {
        operation_key: operation.into(),
        policy_id: before
            .map_or("failure-window", |p| p.policy_id.as_str())
            .into(),
        expected: before.map(WorkerLaunchPolicy::observation),
        action,
    };
    let path = format!("/api/w/{TEST_WORKSPACE_ID}/worker-launch-policies");
    let (status, body) = response(
        &f.api,
        human_request(
            &f.owner,
            "POST",
            &path,
            Some(serde_json::to_value(mutation).unwrap()),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_value::<WorkerLaunchPolicyReceipt>(body)
        .unwrap()
        .policy
}

async fn create_policy(f: &Fixture) -> WorkerLaunchPolicy {
    let policy = mutate_policy(
        f,
        "create-window-policy",
        None,
        WorkerLaunchPolicyAction::Create {
            name: "Failure window".into(),
            allowed_profiles: vec!["builtin:coder".into()],
            child_permissions: key_assignment(&["ticket.query"]),
        },
    )
    .await;
    owner_subject_policy(
        &f.api,
        &f.owner,
        &f.subject,
        key_assignment(&["worker.create", "worker.launch.failure-window"]),
    )
    .await;
    policy
}

fn replace(policy: &WorkerLaunchPolicy) -> WorkerLaunchPolicyAction {
    WorkerLaunchPolicyAction::ReplaceAuthorization {
        allowed_profiles: policy.allowed_profiles.clone(),
        child_permissions: policy.child_permissions.clone(),
    }
}

fn bound_policy_launch(
    f: &Fixture,
) -> Option<(
    server_api::authorization::CoreWorkerExecutionGrant,
    worker_runtime::config_bundle::ConfigBundle,
)> {
    // Reopen SQLite independently: the checkpoint must follow a committed grant
    // AND immutable bundle binding, not merely an in-memory reservation count.
    let store = SqliteWorkspaceStore::open_for_test(&f.api.config.database_path).unwrap();
    let worker: Option<String> = store.with_conn(|connection| {
        Ok(connection.query_row(
            "SELECT worker_id FROM core_worker_execution_grants WHERE workspace_id=?1 AND policy_id='failure-window'",
            [TEST_WORKSPACE_ID], |row| row.get(0),
        ).optional()?)
    }).unwrap();
    worker.map(|worker| {
        let launch = store
            .bound_core_worker_profile(
                TEST_WORKSPACE_ID,
                &RuntimeWorkerRef::new(&f.source.runtime_id, &worker),
            )
            .unwrap()
            .unwrap();
        assert_eq!(launch.0.worker_id, worker);
        assert_eq!(launch.0.workspace_id, TEST_WORKSPACE_ID);
        assert_eq!(launch.0.profile_digest, launch.1.computed_digest());
        launch
    })
}

fn assert_policy_diagnosis(diagnosis: &str) {
    assert!(
        [
            "Launch policy is revoked, deleted or has a different authorization key",
            "stale or inactive launch policy authorization key"
        ]
        .iter()
        .any(|cause| diagnosis.contains(cause)),
        "unrelated failure: {diagnosis}"
    );
}

fn assert_policy_invalidated(status: StatusCode, body: &Value) {
    assert!(!status.is_success(), "{body}");
    // Resolution and retained-lineage validation diagnose the same owning
    // invalidation at different boundaries; do not prescribe T831 classification.
    assert_policy_diagnosis(&body.to_string());
}

async fn query_tickets(
    f: &Fixture,
    client: Arc<RouterClient>,
) -> std::result::Result<Value, String> {
    // Exercise the Worker Feature's public Tool -> live authorization -> actual
    // Ticket query path, not the separate browser/member query transport.
    let (host, installed) = ticket_worker_host(
        &f._dir.path().join(format!("query-{}", Uuid::now_v7())),
        client,
    )
    .await;
    assert!(installed);
    let server = host.engine().tool_server_handle();
    server.flush_pending();
    let tool = server.get_tool("QueryTicket").unwrap().1;
    tokio::task::spawn_blocking(move || {
        futures::executor::block_on(tool.execute(r#"{"limit":1}"#, ToolExecutionContext::direct()))
    })
    .await
    .unwrap()
    .map(value)
    .map_err(|error| error.to_string())
}

async fn assert_ticket_query_denied(f: &Fixture, worker: &RuntimeWorkerRef) {
    use workdir::authorization::{
        HostAuthorizationClassification, HostAuthorizationReason, HostAuthorizationVerification,
    };

    let client = f.client(worker);
    let tool_error = query_tickets(f, client.clone()).await.unwrap_err();
    assert_eq!(
        *client.requests.lock().unwrap(),
        vec![("POST".into(), authorization_path())],
        "denied Tool must stop at Host authorization, before Ticket query"
    );
    // The Tool renders a sanitized error, not the Host's private policy cause.
    // Inspect the same live signed authorization boundary's closed diagnostic;
    // provider/transport/unavailable failures must not count as policy denial.
    let (status, body) = f.check(worker, &query_permission()).await;
    let response: server_api::RepositoryApiError = serde_json::from_value(body).unwrap();
    let diagnostic = response
        .authorization
        .expect("typed Host authorization failure");
    assert_eq!(status, StatusCode::FORBIDDEN, "{diagnostic:?}");
    assert_eq!(
        diagnostic.classification,
        HostAuthorizationClassification::Denied
    );
    assert_eq!(diagnostic.reason, HostAuthorizationReason::HostDenied);
    assert_eq!(
        diagnostic.verification,
        HostAuthorizationVerification::RequestVerified
    );
    assert!(diagnostic.request_ref.is_some());
    assert!(
        tool_error.contains(diagnostic.reason.as_str()),
        "{tool_error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn policy_mutation_before_reserve_after_bind_and_before_dispatch_excludes_initial_input() {
    for checkpoint in [
        WorkerLaunchCheckpoint::BeforeReservation,
        WorkerLaunchCheckpoint::Bound,
        WorkerLaunchCheckpoint::BeforeDispatchAuthorization,
    ] {
        for revoke in [false, true] {
            let mut f = Fixture::new().await;
            let policy = create_policy(&f).await;
            let before = creation_record_counts(&f);
            let calls = f.runtime.spawn_requests().len();
            let gate = LaunchGate::new();
            let _release = ReleaseOnDrop(gate.clone());
            let held = gate.clone();
            f.api.worker_launch_checkpoint = Some(Arc::new(move |stage| {
                if stage == checkpoint {
                    held.hold();
                }
            }));
            let mut request = policy_create_request(&f.source.runtime_id, "racing-create", &policy);
            request["initial_submit"] =
                json!([{"kind":"text", "content":"protected initial input"}]);
            let api = f.api.clone();
            let identity = f.identity.clone();
            let source = f.source.clone();
            let submitted = request.clone();
            let launch = tokio::spawn(async move {
                response(
                    &api,
                    runtime_source_request(
                        &identity,
                        Some(&source.worker_id),
                        "POST",
                        &format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers"),
                        serde_json::to_vec(&submitted).unwrap(),
                    ),
                )
                .await
            });
            tokio::time::timeout(WATCHDOG, gate.reached.notified())
                .await
                .unwrap();
            assert_eq!(f.runtime.spawn_requests().len(), calls);
            let bound = creation_record_counts(&f);
            let saved_launch = bound_policy_launch(&f);
            if checkpoint == WorkerLaunchCheckpoint::BeforeReservation {
                assert_eq!(bound, before, "no child reserved yet");
                assert!(saved_launch.is_none());
            } else {
                assert_ne!(bound, before, "child already reserved");
                let (grant, _) = saved_launch
                    .as_ref()
                    .expect("committed core grant and bundle");
                assert_eq!(grant.assignment, policy.child_permissions);
                assert!(
                    matches!(&grant.source, server_api::authorization::CoreWorkerGrantSource::LaunchPolicy { policy_id, policy_authorization_key, .. }
                    if policy_id == &policy.policy_id && policy_authorization_key == &policy.authorization_key)
                );
            }
            let current = mutate_policy(
                &f,
                "invalidate-window-policy",
                Some(&policy),
                if revoke {
                    WorkerLaunchPolicyAction::Revoke
                } else {
                    replace(&policy)
                },
            )
            .await;
            gate.release();
            let (status, body) = tokio::time::timeout(WATCHDOG, launch)
                .await
                .unwrap()
                .unwrap();
            assert_policy_invalidated(status, &body);
            assert_eq!(bound_policy_launch(&f), saved_launch);
            assert_eq!(
                f.runtime.spawn_requests().len(),
                calls,
                "no protected input may reach Runtime"
            );
            f.api.worker_launch_checkpoint = None;
            // Repeating identical policy content creates a new identity, never a
            // way to refresh the old operation's grant during exact recovery.
            let restored =
                mutate_policy(&f, "same-content-new-key", Some(&current), replace(&policy)).await;
            assert_ne!(restored.authorization_key, policy.authorization_key);
            let records = creation_record_counts(&f);
            let (status, body) = f.spawn(&f.source, request).await;
            if checkpoint == WorkerLaunchCheckpoint::BeforeDispatchAuthorization {
                // This boundary conclusively compensated the undispatched
                // allocation; exact recovery must retain that terminal receipt.
                assert_eq!(status, StatusCode::CONFLICT, "{body}");
                assert!(
                    body.to_string()
                        .contains("original Worker create allocation was terminally removed"),
                    "{body}"
                );
            } else {
                assert_policy_invalidated(status, &body);
            }
            assert_eq!(bound_policy_launch(&f), saved_launch);
            assert_eq!(creation_record_counts(&f), records);
            assert_eq!(f.runtime.spawn_requests().len(), calls);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn accepted_policy_child_retains_identity_but_update_and_delete_deny_new_effects() {
    let f = Fixture::new().await;
    let policy = create_policy(&f).await;
    let child = f.policy_child("accepted-before-update", &policy).await;
    let saved = f.core_grant(&child);
    assert!(query_tickets(&f, f.client(&child)).await.is_ok());
    let calls = f.runtime.spawn_requests().len();
    let updated = mutate_policy(&f, "replace-accepted", Some(&policy), replace(&policy)).await;
    assert_ne!(updated.authorization_key, policy.authorization_key);
    assert_ticket_query_denied(&f, &child).await;
    assert_eq!(f.core_grant(&child), saved);
    let records = creation_record_counts(&f);
    let (status, body) = f
        .spawn(
            &f.source,
            policy_create_request(&f.source.runtime_id, "accepted-before-update", &policy),
        )
        .await;
    assert_policy_invalidated(status, &body);
    assert_eq!(creation_record_counts(&f), records);
    assert_eq!(f.runtime.spawn_requests().len(), calls);
    let current = f.policy_child("accepted-current-key", &updated).await;
    assert!(query_tickets(&f, f.client(&current)).await.is_ok());
    mutate_policy(
        &f,
        "delete-accepted",
        Some(&updated),
        WorkerLaunchPolicyAction::Delete,
    )
    .await;
    assert_ticket_query_denied(&f, &current).await;
    assert_ticket_query_denied(&f, &child).await;
    assert_eq!(f.core_grant(&child), saved);
}
