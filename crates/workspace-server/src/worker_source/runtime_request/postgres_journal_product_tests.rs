//! Ordinary finite Journal recording through signed HTTP and a private PostgreSQL catalog.
//! Runtime transport and canonical capture are real. Only Worker execution is doubled:
//! the test supplies the child callbacks itself, with no controller, model, or Stop receipt.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    http::{Method, StatusCode},
    response::IntoResponse,
};
use feature_permissions::{
    NamespaceId, NamespacePermissions, PermissionAssignment, PermissionKey, PermissionReference,
    WorkspaceId,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use server_api::{
    SubjektivRecordSessionRequest, SubjektivRecordSessionResponse,
    subject_policy::{SubjectPermissionPolicyAction, SubjectPermissionPolicyMutation},
};
use session_store::{
    LogEntry, LoggedContentPart, LoggedHistoryEntry, LoggedItem, LoggedRole,
    LoggedSessionHistoryEntryId, LoggedSessionHistoryMetadata, LoggedSessionHistoryOrigin, Store,
    WorkerAggregateStore, WorkerMetadataStore, WorkerSessionStore,
    capture::{CaptureBody, RecordingPosition, SessionCapture},
};
use subjektiv::{
    SubjectRole,
    journal::{
        JournalAction, JournalEntryState, JournalHostContext, JournalOperation, JournalReceipt,
        recording::{JournalInput, capture_ranges},
        transport::{
            JournalJobCompletion, JournalJobRequest, JournalJobResponse, JournalRecordingReason,
            JournalRecordingRequest, JournalRecordingResponse,
        },
    },
};
use tokio::time::{sleep, timeout};
use worker_runtime::{
    FsRuntimeStoreOptions, Runtime, RuntimeWorkspaceScope,
    auth::{
        RUNTIME_REQUEST_SOURCE_PROOF_HEADER, RuntimeIdentityMaterial, RuntimeRequestSourceSigner,
        WORKSPACE_REQUEST_PERMISSION, unix_now_seconds,
    },
    catalog::{CreateWorkerRequest, ProfileSelector, ProfileSourceArchiveSource, WorkspaceApiRef},
    http_server::{WorkspaceRuntimeHttpAuth, runtime_http_router_with_workspace_auth},
    identity::WorkerId,
    profile_archive::{ProfileSourceArchive, ProfileSourceArchiveInput},
    retention::runtime_session_retention,
    workspace_issuer::{
        InMemoryWorkspaceClaimReplayProtection, WorkspaceCapabilityVerifier,
        WorkspaceIssuerTrustRecord, WorkspaceIssuerTrustState,
    },
};

use super::{
    backend_jobs::read_current_job_attempt,
    subject_policy::mutate,
    subject_session_tests::{
        ExecutionDouble, OWNER, RUNTIME, catalog_with_signers, endpoint, seed_body,
    },
};
use crate::{
    backend_job::{
        BackendJobAttemptState, BackendJobState, JobResultApplicationDisposition, result_digest,
    },
    server::{CatalogLaunch, postgres_test_router_at},
    store::BackendJobRecordingScope,
    worker_source::runtime_request::postgres_tests::pg_fixture::PgFixture,
    workspace_signing_identity::{FsWorkspaceSigningMaterialStore, public_key_fingerprint},
};

const PROFILE: &str = "builtin:companion";
const SOURCE_TEXT: &str = "Synthetic request: record the pending handoff.";
const WAIT: Duration = Duration::from_secs(10);

struct SignedHttp<'a> {
    client: reqwest::Client,
    signer: RuntimeRequestSourceSigner,
    backend: &'a str,
    workspace: &'a str,
}

impl SignedHttp<'_> {
    async fn post(
        &self,
        path: &str,
        worker: &str,
        payload: &impl Serialize,
    ) -> (StatusCode, String) {
        let path = format!("/api/w/{}{path}", self.workspace);
        let bytes = serde_json::to_vec(payload).unwrap();
        // Every semantic replay gets a fresh proof: reusing the JTI would test
        // the authentication replay guard, not the Journal admission contract.
        let proof = self
            .signer
            .issue(
                self.backend,
                self.workspace,
                Some(worker),
                WORKSPACE_REQUEST_PERMISSION,
                "POST",
                &path,
                &bytes,
                i64::try_from(unix_now_seconds()).unwrap(),
                30,
            )
            .unwrap();
        let response = self
            .client
            .post(format!("{}{path}", self.backend))
            .header(RUNTIME_REQUEST_SOURCE_PROOF_HEADER, proof)
            .header("content-type", "application/json")
            .body(bytes)
            .send()
            .await
            .unwrap();
        (response.status(), response.text().await.unwrap())
    }

    async fn ok<T: DeserializeOwned>(
        &self,
        path: &str,
        worker: &str,
        payload: &impl Serialize,
    ) -> T {
        let (status, body) = self.post(path, worker, payload).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        serde_json::from_str(&body).unwrap_or_else(|error| panic!("{path}: {error}: {body}"))
    }
}

// Adapt the Runtime Session-material fixture: this creates only a retained catalog
// entry and one committed Session segment. The real Runtime router must resolve that
// Worker, Workspace, Session and segment before it can return canonical public bytes.
fn seed_retained_session(
    runtime: &Runtime,
    runtime_root: &Path,
    scope: &RuntimeWorkspaceScope,
) -> (String, String, String) {
    let worker = WorkerId::now_v7();
    let archive = ProfileSourceArchive::build(ProfileSourceArchiveInput {
        id: "journal-body-fixture".into(),
        entrypoints: BTreeMap::from([(PROFILE.into(), "profiles/body.dcdl".into())]),
        imports: Default::default(),
        sources: BTreeMap::from([("profiles/body.dcdl".into(), "{}".into())]),
    })
    .unwrap();
    runtime
        .create_worker_scoped(
            scope,
            CreateWorkerRequest {
                worker_id: worker,
                create_fingerprint: "fixture-create".into(),
                profile: ProfileSelector::Builtin(PROFILE.into()),
                display_name: None,
                profile_source: ProfileSourceArchiveSource::Embedded { archive },
                config_bundle: None,
                initial_input: None,
                workdir_attachment_requests: vec![],
                workdir_attachments: vec![],
                worker_observation_enabled: false,
                worker_observation_grants: vec![],
                workspace_api: Some(WorkspaceApiRef {
                    workspace_id: scope.workspace_id.clone(),
                    base_url: scope.server_id.clone(),
                }),
                memory_settings: None,
                feature_initialization: Default::default(),
                plugin_execution: None,
                backend_job: None,
            },
        )
        .unwrap();
    let aggregate = runtime_root.join("workers").join(worker.to_string());
    let session = session_store::new_session_id();
    let segment = session_store::new_segment_id();
    WorkerSessionStore::new_with_retention(
        aggregate.join("session"),
        runtime_session_retention(runtime_root),
    )
    .unwrap()
    .create_segment(
        session,
        segment,
        &[
            LogEntry::AnnotatedSegmentStart {
                ts: 1,
                session_id: session,
                system_prompt: None,
                config: Default::default(),
                history: vec![],
                forked_from: None,
                compacted_from: None,
            },
            LogEntry::Invoke {
                ts: 2,
                trigger: protocol::InvokeKind::UserSend,
            },
            LogEntry::AnnotatedUserInput {
                ts: 3,
                segments: vec![],
                extensions: vec![],
                history: vec![LoggedHistoryEntry {
                    item: LoggedItem::Message {
                        role: LoggedRole::User,
                        content: vec![LoggedContentPart::Text {
                            text: SOURCE_TEXT.into(),
                        }],
                    },
                    metadata: LoggedSessionHistoryMetadata {
                        input_metadata: None,
                        entry_id: LoggedSessionHistoryEntryId("fixture-user-input".into()),
                        origin: LoggedSessionHistoryOrigin::LocalHumanInput,
                        derivation: None,
                    },
                }],
            },
            LogEntry::RunCancelled {
                ts: 4,
                entry_id: None,
            },
        ],
    )
    .unwrap();
    let name = format!("worker-runtime-{worker}");
    WorkerAggregateStore::new(&aggregate, &name)
        .unwrap()
        .write(
            &session_store::WorkerMetadata::new(
                &name,
                Some(session_store::WorkerActiveSegmentRef::active_segment(
                    session, segment,
                )),
            )
            .with_workspace_id(&scope.workspace_id),
        )
        .unwrap();
    (worker.to_string(), session.to_string(), segment.to_string())
}

fn permission_grant(namespace: &str, keys: &[&str]) -> PermissionReference {
    PermissionReference::Namespace(NamespacePermissions {
        namespace: NamespaceId::parse(namespace).unwrap(),
        keys: keys
            .iter()
            .map(|key| PermissionKey::parse(*key).unwrap())
            .collect(),
    })
}

async fn execute(
    http: &SignedHttp<'_>,
    worker: &str,
    operation: &JournalOperation,
) -> JournalReceipt {
    let JournalJobResponse::Saved(receipt) = http
        .ok(
            "/subjektiv/journal/job",
            worker,
            &JournalJobRequest::Execute {
                operation: operation.clone(),
            },
        )
        .await
    else {
        panic!("expected saved Journal operation: {}", operation.request_id);
    };
    receipt
}

#[derive(Default)]
struct LostCreateTraffic {
    creates: AtomicUsize,
    accepted_create_replies_lost: AtomicUsize,
    submits: AtomicUsize,
    stops: AtomicUsize,
    wrong_workspace_receipt: AtomicBool,
    looked_up_workers: Mutex<Vec<String>>,
}

impl LostCreateTraffic {
    async fn intercept(
        &self,
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        if request.method() != Method::POST {
            return next.run(request).await;
        }
        let path = request.uri().path();
        if path == "/v1/workers" {
            self.creates.fetch_add(1, Ordering::Relaxed);
            let response = next.run(request).await;
            if response.status().is_success() {
                // The actual Runtime saved the Worker and its receipt. Only
                // the successful HTTP reply is lost at this boundary.
                self.accepted_create_replies_lost
                    .fetch_add(1, Ordering::Relaxed);
                return (
                    StatusCode::BAD_GATEWAY,
                    "fixture lost accepted create reply",
                )
                    .into_response();
            }
            return response;
        }
        if let Some(operation) = path.strip_prefix("/v1/workers/") {
            if operation.ends_with("/input") {
                self.submits.fetch_add(1, Ordering::Relaxed);
            } else if operation.ends_with("/stop") || operation.ends_with("/stop/admit") {
                self.stops.fetch_add(1, Ordering::Relaxed);
            } else if operation.ends_with("/creation/lookup") {
                let (parts, body) = next.run(request).await.into_parts();
                assert_eq!(
                    parts.status,
                    StatusCode::OK,
                    "real Runtime create receipt lookup"
                );
                let bytes = axum::body::to_bytes(body, 256 * 1024).await.unwrap();
                let mut receipt: runtime_api::BackendJobWorkerCreationLookupResponse =
                    serde_json::from_slice(&bytes).unwrap();
                let worker = receipt
                    .worker
                    .as_mut()
                    .expect("original accepted Worker receipt");
                self.looked_up_workers
                    .lock()
                    .unwrap()
                    .push(worker.worker_id.to_string());
                if self.wrong_workspace_receipt.load(Ordering::Relaxed) {
                    worker.workspace_id = Some("foreign-journal-fixture-workspace".into());
                    return axum::Json(receipt).into_response();
                }
                return axum::response::Response::from_parts(parts, axum::body::Body::from(bytes));
            }
        }
        next.run(request).await
    }

    fn assert_one_create_only(&self) {
        assert_eq!(self.creates.load(Ordering::Relaxed), 1, "create POSTs");
        assert_eq!(self.accepted_create_replies_lost.load(Ordering::Relaxed), 1);
        assert_eq!(self.submits.load(Ordering::Relaxed), 0, "Submit POSTs");
        assert_eq!(self.stops.load(Ordering::Relaxed), 0, "Stop POSTs");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResultPath {
    LivePost,
    RestartBeforePost,
    RestartBeforeCheckpoint,
    RestartAfterLostCreate,
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_finite_journal_recording_dispatches_one_child_and_applies_saved_checkpoint() {
    run_finite_journal_recording(ResultPath::LivePost).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn journal_restart_recovers_saved_completion_before_result_post() {
    run_finite_journal_recording(ResultPath::RestartBeforePost).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn journal_restart_preserves_incomplete_checkpoint_without_replay() {
    run_finite_journal_recording(ResultPath::RestartBeforeCheckpoint).await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn journal_restart_binds_only_original_worker_when_accepted_create_reply_is_lost() {
    run_finite_journal_recording(ResultPath::RestartAfterLostCreate).await;
}

async fn run_finite_journal_recording(result_path: ResultPath) {
    let lose_create = result_path == ResultPath::RestartAfterLostCreate;
    let traffic = Arc::new(LostCreateTraffic::default());
    let mut pg = PgFixture::start().await;
    let config = pg.config();
    let data = tempfile::tempdir().unwrap();
    let native_root = data.path().canonicalize().unwrap();
    let signing_root = native_root.join("signers");
    let material = Arc::new(FsWorkspaceSigningMaterialStore::new(signing_root.clone()));
    let (mut catalog, workspace, observer) = catalog_with_signers(&config, material.clone()).await;
    let db = &observer.client;
    std::fs::create_dir_all(native_root.join("server/feature-storage")).unwrap();
    catalog
        .bind_drive_storage(Some(native_root.clone()), true)
        .await
        .unwrap();
    let native = catalog
        .native_subjects
        .as_ref()
        .unwrap()
        .open(&workspace)
        .unwrap();
    let subject = native
        .create_subject(SubjectRole::new("Finite Journal fixture").unwrap())
        .unwrap()
        .id;
    let identity = catalog
        .enrollment_identity(&workspace, material.as_ref())
        .await
        .unwrap();
    let runtime_identity = RuntimeIdentityMaterial::generate(RUNTIME).unwrap();
    let runtime_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let runtime_address = runtime_listener.local_addr().unwrap();
    let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_address = backend_listener.local_addr().unwrap();
    // Keep the same backend endpoint for the attached restart and its signed callbacks.
    let backend_socket = backend_listener.into_std().unwrap();
    let backend_listener =
        tokio::net::TcpListener::from_std(backend_socket.try_clone().unwrap()).unwrap();
    let backend = format!("http://{backend_address}");
    db.execute(
        "UPDATE workspace_runtime_bindings SET base_url=$3,public_key=$4,public_key_fingerprint=$5
         WHERE workspace_id=$1 AND runtime_id=$2",
        &[
            &workspace,
            &RUNTIME,
            &format!("http://{runtime_address}"),
            &runtime_identity.public_key,
            &public_key_fingerprint(&runtime_identity.public_key).unwrap(),
        ],
    )
    .await
    .unwrap();
    let now = chrono::Utc::now().timestamp();
    let verifier = WorkspaceCapabilityVerifier::new(
        vec![WorkspaceIssuerTrustRecord {
            workspace_id: workspace.clone(),
            backend_url: backend.clone(),
            key_id: identity.key_id,
            algorithm: identity.algorithm,
            public_key: identity.public_key.unwrap(),
            public_key_fingerprint: identity.public_key_fingerprint.unwrap(),
            trust_id: "isolated-journal-fixture".into(),
            state: WorkspaceIssuerTrustState::Active,
            registered_at_unix: now,
            updated_at_unix: now,
        }],
        Arc::new(InMemoryWorkspaceClaimReplayProtection::default()),
    )
    .unwrap();
    let execution = Arc::new(ExecutionDouble {
        config_signer: RuntimeRequestSourceSigner::from_identity(&runtime_identity),
        allocations: Default::default(),
        submits: Default::default(),
        stops: Default::default(),
        journal: true,
    });
    let runtime_root = native_root.join("runtime");
    std::fs::create_dir(&runtime_root).unwrap();
    let runtime = Runtime::with_fs_store_and_execution_backend(
        FsRuntimeStoreOptions::new(&runtime_root).with_runtime_id(RUNTIME),
        execution.clone(),
    )
    .unwrap();
    runtime.bind_runtime_identity(RUNTIME).unwrap();
    let (body_worker, session, segment) = seed_retained_session(
        &runtime,
        &runtime_root,
        &RuntimeWorkspaceScope::new(&workspace, &backend),
    );
    let body = seed_body(db, &workspace, &subject, &body_worker, "created").await;
    db.execute(
        "INSERT INTO worker_registry (workspace_id,runtime_id,worker_id,display_name,profile,retention_state,created_at,updated_at)
         VALUES ($1,$2,$3,'Journal body fixture',$4,'normal','1','1')",
        &[&workspace, &RUNTIME, &body_worker, &PROFILE],
    ).await.unwrap();
    let registry = worker::feature::permissions::builtin_permission_registry(
        WorkspaceId::parse(&workspace).unwrap(),
    )
    .unwrap();
    let policy = SubjectPermissionPolicyMutation {
        operation_id: "authorize-journal-fixture".into(),
        expected_change_id: None,
        action: SubjectPermissionPolicyAction::Replace {
            execution: PermissionAssignment {
                grants: vec![
                    permission_grant("session", &["session.record"]),
                    permission_grant(
                        "journal",
                        &[
                            "journal.recording.request",
                            "journal.job.input.read",
                            "journal.job.input.supply",
                            "journal.state.read",
                            "journal.entry.create",
                            "journal.position.update",
                            "journal.checkpoint",
                            "journal.operation.query",
                            "journal.finish",
                        ],
                    ),
                ],
                ..Default::default()
            },
            delegation: Default::default(),
        },
    };
    catalog
        .pool()
        .transact(async |tx| {
            mutate(tx, &workspace, OWNER, &subject, &policy, registry.host()).await
        })
        .await
        .unwrap();
    let catalog_observer = super::catalog::PostgresCatalog::open(
        endpoint(&config),
        super::catalog::OpenCatalog::Existing,
    )
    .await
    .unwrap();
    let runtime_router = runtime_http_router_with_workspace_auth(
        runtime,
        None,
        WorkspaceRuntimeHttpAuth {
            verifier,
            runtime_id: RUNTIME.into(),
        },
    );
    let runtime_router = if lose_create {
        runtime_router.layer(axum::middleware::from_fn({
            let traffic = traffic.clone();
            move |request, next| {
                let traffic = traffic.clone();
                async move { traffic.intercept(request, next).await }
            }
        }))
    } else {
        runtime_router
    };
    let mut runtime_servers = tokio::task::JoinSet::new();
    runtime_servers
        .spawn(async move { axum::serve(runtime_listener, runtime_router).await.unwrap() });
    let mut listeners = tokio::task::JoinSet::new();
    let app = postgres_test_router_at(
        CatalogLaunch::postgres(catalog, signing_root.clone(), Some(runtime_address)),
        backend_address,
    )
    .await;
    listeners.spawn(async move { axum::serve(backend_listener, app).await.unwrap() });
    let http = SignedHttp {
        client: reqwest::Client::builder()
            .no_proxy()
            .timeout(WAIT)
            .build()
            .unwrap(),
        signer: RuntimeRequestSourceSigner::from_identity(&runtime_identity),
        workspace: &workspace,
        backend: &backend,
    };
    let attributed: SubjektivRecordSessionResponse = http
        .ok(
            "/subjektiv/sessions",
            &body_worker,
            &SubjektivRecordSessionRequest {
                session_id: session.clone(),
                create_if_missing: true,
            },
        )
        .await;
    assert_eq!(
        (attributed.subject_id, attributed.session_id),
        (subject.clone(), session.clone())
    );
    let attrs = native.subject_session_attributions(&subject).unwrap();
    let [attr] = attrs.as_slice() else {
        panic!("expected exactly one attributed Session");
    };
    assert_eq!(
        (attr.runtime_id.as_str(), &attr.worker_id, &attr.session_id),
        (RUNTIME, &body_worker, &session)
    );
    let host = JournalHostContext::validated_session(&native, attr.clone()).unwrap();
    let writer_binding = host.writer_binding_id().unwrap();
    assert!(execution.allocations.lock().unwrap().is_empty());
    assert!(execution.submits.lock().unwrap().is_empty());
    let recording = JournalRecordingRequest {
        reason: JournalRecordingReason::RunCommitted,
    };
    assert_eq!(
        http.ok::<JournalRecordingResponse>(
            "/subjektiv/journal/recording",
            &body_worker,
            &recording
        )
        .await,
        JournalRecordingResponse::Accepted
    );

    let finite_input = async || {
        let row = db.query_one(
            "SELECT i.job_id,i.scope_json,i.scope_digest,i.chunk_count,i.total_bytes,j.current_attempt
             FROM backend_job_recording_inputs i JOIN backend_jobs j USING (workspace_id,job_id)
             WHERE i.workspace_id=$1", &[&workspace],
        ).await.unwrap();
        let host_job: String = row.get(0);
        let scope: BackendJobRecordingScope = serde_json::from_str(row.get(1)).unwrap();
        let scope_digest: String = row.get(2);
        assert_eq!(row.get::<_, i32>(3), 1);
        assert_eq!(
            row.get::<_, i64>(5),
            0,
            "finite owner is not a Runtime Job attempt"
        );
        let chunk = db
            .query_one(
                "SELECT chunk_index,capture_json,capture_digest FROM backend_job_recording_chunks
             WHERE workspace_id=$1 AND job_id=$2",
                &[&workspace, &host_job],
            )
            .await
            .unwrap();
        assert_eq!(chunk.get::<_, i32>(0), 0);
        let capture_json: String = chunk.get(1);
        assert_eq!(row.get::<_, i32>(4) as usize, capture_json.len());
        (
            host_job,
            scope,
            scope_digest,
            capture_json,
            chunk.get::<_, String>(2),
        )
    };
    let before_replay = finite_input().await;
    let (host_job, scope, _, capture_json, _) = &before_replay;
    assert_eq!(
        (&scope.subject_id, &scope.session_id, &scope.worker),
        (&subject, &session, &body.worker)
    );
    assert_eq!(scope.binding_id, writer_binding);
    assert_eq!(scope.start, RecordingPosition::default());
    let capture: SessionCapture = serde_json::from_str(capture_json).unwrap();
    assert_eq!(capture.session_id(), session);
    assert_eq!(capture.segment_id(), segment);
    assert_eq!(
        scope.end,
        RecordingPosition {
            canonical_order: capture.view_entry_count(),
            byte_offset: 0
        }
    );
    assert!(scope.end.canonical_order > 0);
    assert!(capture.entries().any(|entry| matches!(&entry.body,
        CaptureBody::CanonicalPublic { text, .. } if text.contains(SOURCE_TEXT))));

    // Wait for durable finite-child membership plus either confirmed dispatch
    // or the fault boundary after the original Runtime accepted create.
    let (job, attempt) = timeout(WAIT, async {
        loop {
            let row = db.query_one(
                "SELECT current_child_job_id FROM backend_job_recording_inputs WHERE workspace_id=$1 AND job_id=$2",
                &[&workspace, host_job],
            ).await.unwrap();
            if let Some(child_job) = row.get::<_, Option<String>>(0) {
                if let Some((job, attempt)) = catalog_observer.pool().transact(async |tx| {
                    read_current_job_attempt(tx, &workspace, &child_job).await
                }).await.unwrap() {
                    if attempt.dispatched_at.is_some()
                        || (lose_create && traffic.accepted_create_replies_lost.load(Ordering::Relaxed) > 0)
                    {
                        break (job, attempt);
                    }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("finite Journal child did not reach the selected fixture boundary");
    let child_job = &job.request.job_id;
    assert_eq!(job.request.source_worker.as_ref(), Some(&body.worker));
    let grant = job.request.grants.subjektiv_journal.as_ref().unwrap();
    assert_eq!(
        (
            &grant.subject_id,
            &grant.session_id,
            grant.binding_id.as_str()
        ),
        (&subject, &session, writer_binding)
    );
    let input = JournalInput::decode(&job.request.input).unwrap();
    assert_eq!(input.capture, capture);
    assert_eq!(grant.selected_ranges, capture_ranges(&capture).unwrap());
    assert!(!grant.selected_ranges.is_empty());
    assert_eq!(input.selected_ranges, grant.selected_ranges);
    let open_catalog = async || {
        let mut restarted = super::catalog::PostgresCatalog::open(
            endpoint(&config),
            super::catalog::OpenCatalog::Existing,
        )
        .await
        .unwrap();
        restarted
            .bind_drive_storage(Some(native_root.clone()), false)
            .await
            .unwrap();
        restarted
    };
    // Run ordinary startup, without a live Runtime or a process-local Job owner.
    let reopen = async || {
        drop(
            postgres_test_router_at(
                CatalogLaunch::postgres(open_catalog().await, signing_root.clone(), None),
                backend_address,
            )
            .await,
        );
        Arc::new(open_catalog().await)
    };
    let current = async || {
        catalog_observer
            .pool()
            .transact(async |tx| read_current_job_attempt(tx, &workspace, child_job).await)
            .await
            .unwrap()
            .unwrap()
    };
    let assert_finite_child = async || {
        let membership = db.query_one(
            "SELECT host_job_id,child_job_id FROM backend_job_recording_children WHERE workspace_id=$1",
            &[&workspace],
        ).await.unwrap();
        assert_eq!(
            (
                membership.get::<_, String>(0),
                membership.get::<_, String>(1)
            ),
            (host_job.clone(), child_job.clone())
        );
        let row = db.query_one(
            "SELECT (SELECT count(*) FROM backend_jobs WHERE workspace_id=$1),
                    (SELECT count(*) FROM backend_job_attempts WHERE workspace_id=$1),
                    (SELECT current_child_job_id FROM backend_job_recording_inputs WHERE workspace_id=$1 AND job_id=$2)",
            &[&workspace, host_job],
        ).await.unwrap();
        assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (2, 1));
        assert_eq!(
            row.get::<_, Option<String>>(2).as_deref(),
            Some(child_job.as_str())
        );
    };
    if lose_create {
        assert_eq!(job.state, BackendJobState::Pending);
        assert_eq!(attempt.state, BackendJobAttemptState::Dispatching);
        assert!(attempt.worker.is_none());
        assert!(attempt.runtime_run_id.is_none());
        assert!(attempt.dispatched_at.is_none());
        traffic.assert_one_create_only();
        assert!(traffic.looked_up_workers.lock().unwrap().is_empty());
        let allocations = execution.allocations.lock().unwrap().clone();
        assert_eq!(allocations.len(), 1);
        let worker_id = allocations[0].worker_id.to_string();
        let key = crate::backend_job::allocation_key(&attempt.attempt_id);
        let create_state = async || {
            let row = db
                .query_one(
                    "SELECT runtime_id,worker_id,state FROM worker_create_reservations
                 WHERE workspace_id=$1 AND allocation_key=$2",
                    &[&workspace, &key],
                )
                .await
                .unwrap();
            assert_eq!(row.get::<_, &str>(0), RUNTIME);
            assert_eq!(row.get::<_, &str>(1), worker_id);
            row.get::<_, String>(2)
        };
        let generation = native
            .active_journal_generation(&host, &grant.journal_id)
            .unwrap()
            .unwrap();
        assert_eq!(generation.job.attempt_id, attempt.attempt_id);
        assert_eq!(generation.selected_ranges, grant.selected_ranges);
        assert_eq!(create_state().await, "reserved");
        assert_finite_child().await;

        // Shut down the original Server listener, not the Runtime which owns
        // the accepted create. Fresh startup must use the saved PG preimage.
        listeners.shutdown().await;
        let reopen_attached = async || {
            postgres_test_router_at(
                CatalogLaunch::postgres(
                    open_catalog().await,
                    signing_root.clone(),
                    Some(runtime_address),
                ),
                backend_address,
            )
            .await
        };
        traffic
            .wrong_workspace_receipt
            .store(true, Ordering::Relaxed);
        drop(reopen_attached().await);
        assert_eq!(
            traffic.looked_up_workers.lock().unwrap().as_slice(),
            &[worker_id.clone()]
        );
        assert_eq!(current().await, (job.clone(), attempt.clone()));
        assert_eq!(create_state().await, "reserved");
        traffic.assert_one_create_only();

        // Pass through the same real lookup unaltered. This proves the original
        // Worker identity, not a Submit receipt or a live Host admission.
        traffic
            .wrong_workspace_receipt
            .store(false, Ordering::Relaxed);
        let app = reopen_attached().await;
        assert_eq!(
            traffic.looked_up_workers.lock().unwrap().as_slice(),
            &[worker_id.clone(), worker_id.clone()]
        );
        let (saved, recovered) = current().await;
        let mut expected = attempt.clone();
        expected.worker = Some(worker_runtime::identity::RuntimeWorkerRef::new(
            RUNTIME, &worker_id,
        ));
        expected.updated_at.clone_from(&recovered.updated_at);
        assert_eq!((saved, recovered), (job.clone(), expected.clone()));
        assert_eq!(create_state().await, "created");

        let backend_listener = tokio::net::TcpListener::from_std(backend_socket).unwrap();
        listeners.spawn(async move { axum::serve(backend_listener, app).await.unwrap() });
        let (status, denial) = http
            .post(
                "/subjektiv/journal/job",
                &worker_id,
                &JournalJobRequest::ReadState,
            )
            .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "create receipt is not Host admission: {denial}"
        );
        // The original Server stopped its native executor with the listener.
        // Reopen the same physical fixture instead of reading a closed handle.
        let observed_catalog = open_catalog().await;
        let reopened_native = observed_catalog
            .native_subjects
            .as_ref()
            .unwrap()
            .open(&workspace)
            .unwrap();
        assert_eq!(
            reopened_native
                .active_journal_generation(&host, &grant.journal_id)
                .unwrap(),
            Some(generation)
        );
        assert_eq!(finite_input().await, before_replay);
        assert_finite_child().await;
        assert_eq!(current().await, (job.clone(), expected));
        assert_eq!(
            execution.allocations.lock().unwrap().as_slice(),
            allocations.as_slice()
        );
        assert!(execution.submits.lock().unwrap().is_empty());
        assert_eq!(execution.stops.load(Ordering::Relaxed), 0);
        traffic.assert_one_create_only();
        listeners.shutdown().await;
        runtime_servers.shutdown().await;
        pg.stop();
        return;
    }

    let worker = attempt.worker.as_ref().unwrap();
    assert_ne!(worker, &body.worker);
    assert_eq!(worker.runtime_id, RUNTIME);
    let assert_one_child = async || {
        assert_finite_child().await;
        let allocations = execution.allocations.lock().unwrap();
        let submits = execution.submits.lock().unwrap();
        assert_eq!(allocations.len(), 1);
        assert_eq!(allocations[0].worker_id.to_string(), worker.worker_id);
        assert_eq!(
            submits.as_slice(),
            &[(
                allocations[0].clone(),
                attempt.runtime_run_id.clone().unwrap()
            )]
        );
    };
    assert_one_child().await;
    assert_eq!(
        http.ok::<JournalRecordingResponse>(
            "/subjektiv/journal/recording",
            &body_worker,
            &recording
        )
        .await,
        JournalRecordingResponse::NoNewSources
    );
    assert_eq!(finite_input().await, before_replay);
    assert_one_child().await;

    let assert_no_settlement = async || {
        let row = db.query_one(
            "SELECT (SELECT count(*) FROM backend_job_execution_fences WHERE workspace_id=$1 AND job_id=$2),
                    (SELECT count(*) FROM notification_sources WHERE workspace_id=$1 AND role='backend_job')",
            &[&workspace, child_job],
        ).await.unwrap();
        assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (0, 0));
        assert_eq!(execution.stops.load(Ordering::Relaxed), 0);
        assert_one_child().await;
    };

    let worker_id = &worker.worker_id;
    let (denied, denial) = http
        .post(
            "/subjektiv/journal/job",
            &body_worker,
            &JournalJobRequest::ReadState,
        )
        .await;
    assert_eq!(
        denied,
        StatusCode::FORBIDDEN,
        "the producer is not the child: {denial}"
    );
    let JournalJobResponse::State(state) = http
        .ok(
            "/subjektiv/journal/job",
            worker_id,
            &JournalJobRequest::ReadState,
        )
        .await
    else {
        panic!("missing child Journal state");
    };
    assert_eq!(state.selected_ranges, grant.selected_ranges);
    assert_eq!(state.initial_journal.state_token, input.initial_state_token);
    assert_eq!(state.current_journal.id, grant.journal_id);
    assert!(state.current_open.is_none());
    let record = JournalOperation {
        request_id: "record-handoff".into(),
        expected_state: state.current_journal.state_token,
        action: JournalAction::Create {
            title: "Fixture handoff".into(),
            body: "A handoff was requested, but is not complete.".into(),
            ongoing: "Handoff pending".into(),
            state: JournalEntryState::Open,
            source_end: None,
            correction_refs: vec![],
        },
        covered_ranges: grant.selected_ranges.clone(),
    };
    let entry = execute(&http, worker_id, &record).await;
    assert!(entry.entry_id.is_some());
    let position = execute(
        &http,
        worker_id,
        &JournalOperation {
            request_id: "save-position".into(),
            expected_state: entry.state_token.clone(),
            action: JournalAction::UpdatePosition {
                current_position: "Handoff still pending".into(),
            },
            covered_ranges: vec![],
        },
    )
    .await;
    if result_path == ResultPath::RestartBeforeCheckpoint {
        // A saved record and position do not attest reflection or completion.
        let before_restart = current().await;
        let before_native = native
            .journal_resume_state(&host, &grant.journal_id)
            .unwrap();
        assert_eq!(before_restart.0.state, BackendJobState::Pending);
        assert_eq!(before_restart.1.state, BackendJobAttemptState::Dispatched);
        assert!(before_restart.1.result.is_none());
        assert_ne!(
            (before_native.0.process_order, before_native.0.process_byte),
            (scope.end.canonical_order, scope.end.byte_offset),
        );
        listeners.shutdown().await;
        runtime_servers.shutdown().await;
        let restarted = reopen().await;
        assert_eq!(current().await, before_restart);
        assert!(
            restarted
                .advance_recording_parent(workspace.clone(), host_job.clone())
                .await
                .unwrap()
                .is_none()
        );
        let native = restarted
            .native_subjects
            .as_ref()
            .unwrap()
            .open(&workspace)
            .unwrap();
        let generation = native
            .active_journal_generation(&host, &grant.journal_id)
            .unwrap()
            .unwrap();
        assert_eq!(generation.id, state.generation_id);
        assert_eq!(
            native
                .journal_resume_state(&host, &grant.journal_id)
                .unwrap(),
            before_native
        );
        assert_no_settlement().await;

        // Closing that generation does not supply a completion receipt either.
        // This explicitly cancels the fixture generation, not its PG attempt.
        native
            .close_journal_generation(&host, &generation.id, &generation.job)
            .unwrap();
        let restarted = reopen().await;
        assert_eq!(current().await, before_restart);
        let native = restarted
            .native_subjects
            .as_ref()
            .unwrap()
            .open(&workspace)
            .unwrap();
        assert!(
            native
                .active_journal_generation(&host, &grant.journal_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            native
                .journal_resume_state(&host, &grant.journal_id)
                .unwrap(),
            before_native
        );
        assert_no_settlement().await;
        pg.stop();
        return;
    }
    let checkpoint = JournalOperation {
        request_id: "checkpoint-handoff".into(),
        expected_state: position.state_token.clone(),
        action: JournalAction::Checkpoint {
            record_operation_ids: vec![record.request_id.clone()],
        },
        covered_ranges: grant.selected_ranges.clone(),
    };
    let saved = execute(&http, worker_id, &checkpoint).await;
    assert_eq!(execute(&http, worker_id, &checkpoint).await, saved);
    assert_eq!(saved.generation_id, state.generation_id);
    assert_eq!(
        (saved.process_order, saved.process_byte),
        (scope.end.canonical_order, scope.end.byte_offset)
    );
    for receipt in [&entry, &position, &saved] {
        assert_eq!(
            native
                .query_journal_operation(&host, &grant.journal_id, &receipt.request_id)
                .unwrap()
                .as_ref(),
            Some(receipt)
        );
    }
    let coverage = native
        .read_journal_operation_coverage(&host, &grant.journal_id, &checkpoint.request_id, 0, 8)
        .unwrap();
    assert_eq!(coverage.items, grant.selected_ranges);
    assert!(coverage.next.is_none());
    let entries = native
        .list_journal_entries(&host, &grant.journal_id, None, 8)
        .unwrap();
    let [open] = entries.items.as_slice() else {
        panic!("expected one saved open entry");
    };
    assert_eq!(Some(&open.id), entry.entry_id.as_ref());
    assert_eq!(open.state, JournalEntryState::Open);
    assert_eq!(open.title, "Fixture handoff");
    let (journal, open_entry) = native
        .journal_resume_state(&host, &grant.journal_id)
        .unwrap();
    let open_entry = open_entry.unwrap();
    assert_eq!(open_entry.id, open.id);
    assert_eq!(
        open_entry.body,
        "A handoff was requested, but is not complete."
    );
    assert_eq!(journal.current_position, "Handoff still pending");
    assert_eq!(
        (journal.process_order, journal.process_byte),
        (saved.process_order, saved.process_byte)
    );
    assert_eq!(journal.state_token, saved.state_token);
    let completion = JournalJobCompletion {
        generation_id: saved.generation_id,
        state_token: saved.state_token,
        process_order: saved.process_order,
        process_byte: saved.process_byte,
    };
    if result_path == ResultPath::RestartBeforePost {
        // Even a fully reflected selection is not yet a saved completion.
        let before_finish = current().await;
        Arc::new(open_catalog().await)
            .recover_unsent_journal_job_results(&workspace)
            .await
            .unwrap();
        assert_eq!(current().await, before_finish);
        assert_eq!(before_finish.0.state, BackendJobState::Pending);
        assert_eq!(
            native
                .active_journal_generation(&host, &grant.journal_id)
                .unwrap()
                .unwrap()
                .id,
            completion.generation_id,
        );
        assert_no_settlement().await;
    }
    assert_eq!(
        http.ok::<JournalJobCompletion>("/subjektiv/journal/finish", worker_id, &json!({}))
            .await,
        completion
    );

    let result = serde_json::to_value(&completion).unwrap();
    let digest = result_digest(&result, job.request.limits.max_result_bytes)
        .unwrap()
        .0;
    if result_path == ResultPath::LivePost {
        let expected = job::receipt::ResultIdentity {
            workspace_id: workspace.clone(),
            job_id: child_job.clone(),
            attempt_id: attempt.attempt_id.clone(),
            input_digest: attempt.input_digest.clone(),
            submission_digest: digest.clone(),
        };
        let receipt = http
            .ok::<job::receipt::ResultReceipt>(
                "/workers/self/backend-job-result",
                worker_id,
                &job::receipt::SubmitResult {
                    dispatch_id: "journal-result-fixture".into(),
                    expected: expected.clone(),
                    result: result.clone(),
                },
            )
            .await;
        assert_eq!(
            receipt,
            job::receipt::ResultReceipt::Accepted { identity: expected }
        );
        assert_eq!(current().await.0.state, BackendJobState::Finalizing);
    } else {
        let (before_restart, unsent) = current().await;
        assert_eq!(before_restart.state, BackendJobState::Pending);
        assert_eq!(unsent.state, BackendJobAttemptState::Dispatched);
        assert!(unsent.result.is_none());
        assert!(
            native
                .active_journal_generation(&host, &grant.journal_id)
                .unwrap()
                .is_none()
        );
        assert_no_settlement().await;
    }

    listeners.shutdown().await;
    runtime_servers.shutdown().await;
    if result_path == ResultPath::RestartBeforePost {
        // Historical membership alone does not authorize even a real completion.
        let before = current().await;
        assert_eq!(
            db.execute(
                "UPDATE backend_job_recording_inputs SET current_child_job_id=NULL
             WHERE workspace_id=$1 AND job_id=$2 AND current_child_job_id=$3",
                &[&workspace, host_job, child_job],
            )
            .await
            .unwrap(),
            1
        );
        reopen().await;
        assert_eq!(current().await, before);
        assert_eq!(
            db.execute(
                "UPDATE backend_job_recording_inputs SET current_child_job_id=$3
             WHERE workspace_id=$1 AND job_id=$2 AND current_child_job_id IS NULL",
                &[&workspace, host_job, child_job],
            )
            .await
            .unwrap(),
            1
        );
        assert_no_settlement().await;
    }
    let restarted = reopen().await;
    let (finalizing, applied) = current().await;
    assert_eq!(finalizing.state, BackendJobState::Finalizing);
    assert_eq!(applied.state, BackendJobAttemptState::Completed);
    assert_eq!(applied.attempt_id, attempt.attempt_id);
    assert_eq!(applied.worker, attempt.worker);
    assert_eq!(applied.runtime_run_id, attempt.runtime_run_id);
    assert_eq!(applied.input_digest, attempt.input_digest);
    assert_eq!(applied.result, Some(result));
    assert_eq!(applied.result_digest, Some(digest));
    assert_eq!(finalizing.result_digest, applied.result_digest);
    assert_eq!(
        applied.result_application_disposition,
        Some(JobResultApplicationDisposition::Applied)
    );
    assert!(applied.result_application_recorded_at.is_some());
    assert!(applied.worker_cleanup_completed_at.is_none());
    assert_no_settlement().await;
    assert_eq!(finite_input().await, before_replay);
    if result_path == ResultPath::RestartBeforePost {
        reopen().await;
        assert_eq!(current().await, (finalizing, applied.clone()));
        assert_no_settlement().await;
    }
    let state = async |id: &str| {
        db.query_one(
            "SELECT state FROM backend_jobs WHERE workspace_id=$1 AND job_id=$2",
            &[&workspace, &id],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    assert_eq!(state(child_job).await, "finalizing");
    assert!(
        restarted
            .advance_recording_parent(workspace.clone(), host_job.clone())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(state(host_job).await, "pending");
    assert_one_child().await;
    assert_eq!(db.query_one("SELECT count(*) FROM notification_sources WHERE workspace_id=$1 AND role='backend_job'", &[&workspace]).await.unwrap().get::<_,i64>(0), 0);

    // Fixture-only preimage representing cleanup already durably confirmed by
    // an independent owner. This tests PG settlement, not a product Stop, an
    // inference from historical termination, or a remote cleanup integration.
    db.execute("UPDATE backend_job_attempts SET worker_cleanup_state='completed',worker_cleanup_completed_at=$4
        WHERE workspace_id=$1 AND job_id=$2 AND attempt_id=$3 AND worker_cleanup_state='pending'",
        &[&workspace, child_job, &applied.attempt_id, &chrono::Utc::now().to_rfc3339()]).await.unwrap();
    let restarted = reopen().await;
    assert_eq!(state(child_job).await, "completed");
    assert!(
        restarted
            .advance_recording_parent(workspace.clone(), host_job.clone())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(state(host_job).await, "completed");
    let handling = db
        .query_one(
            "SELECT h.state,d.reason FROM backend_job_result_handling h
        JOIN notification_sources s ON s.workspace_id=h.workspace_id AND s.role='backend_job'
        JOIN notification_decisions d ON d.source_sequence=s.sequence
        WHERE h.workspace_id=$1 AND h.job_id=$2 AND h.attempt_id=$3",
            &[&workspace, child_job, &applied.attempt_id],
        )
        .await
        .unwrap();
    assert_eq!(
        (handling.get::<_, &str>(0), handling.get::<_, &str>(1)),
        ("completed", "no_recipient")
    );
    assert_one_child().await;
    assert_eq!(execution.stops.load(Ordering::Relaxed), 0);
    pg.stop();
}
