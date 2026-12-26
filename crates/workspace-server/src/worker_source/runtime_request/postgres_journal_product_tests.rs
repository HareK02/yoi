//! Ordinary finite Journal recording through signed HTTP and a private PostgreSQL catalog.
//! Runtime transport and canonical capture are real. Only Worker execution is doubled:
//! the test supplies the child callbacks itself, with no controller, model, or Stop receipt.

use std::{collections::BTreeMap, path::Path, sync::Arc, sync::atomic::Ordering, time::Duration};

use axum::http::StatusCode;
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
    backend_job::{BackendJobState, JobResultApplicationDisposition, result_digest},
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

#[tokio::test]
#[ignore = "requires the private PostgreSQL 17 fixture"]
async fn signed_finite_journal_recording_dispatches_one_child_and_applies_saved_checkpoint() {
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
    let mut listeners = tokio::task::JoinSet::new();
    listeners.spawn(async move { axum::serve(runtime_listener, runtime_router).await.unwrap() });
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

    // Admission schedules the finite Host owner. Wait for durable membership and
    // confirmed dispatch, not just the execution double's in-memory counters.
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
                    if attempt.dispatched_at.is_some() { break (job, attempt); }
                }
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("finite Journal child not dispatched");
    let child_job = &job.request.job_id;
    let worker = attempt.worker.as_ref().unwrap();
    assert_ne!(worker, &body.worker);
    assert_eq!(worker.runtime_id, RUNTIME);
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
    let assert_one_child = async || {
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
    assert_eq!(
        http.ok::<JournalJobCompletion>("/subjektiv/journal/finish", worker_id, &json!({}))
            .await,
        completion
    );

    let result = serde_json::to_value(&completion).unwrap();
    let expected = job::receipt::ResultIdentity {
        workspace_id: workspace.clone(),
        job_id: child_job.clone(),
        attempt_id: attempt.attempt_id.clone(),
        input_digest: attempt.input_digest.clone(),
        submission_digest: result_digest(&result, job.request.limits.max_result_bytes)
            .unwrap()
            .0,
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
    let (finalizing, applied) = catalog_observer
        .pool()
        .transact(async |tx| read_current_job_attempt(tx, &workspace, child_job).await)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finalizing.state, BackendJobState::Finalizing);
    assert_eq!(applied.attempt_id, attempt.attempt_id);
    assert_eq!(applied.result, Some(result));
    assert!(applied.result_digest.is_some());
    assert_eq!(finalizing.result_digest, applied.result_digest);
    assert_eq!(
        applied.result_application_disposition,
        Some(JobResultApplicationDisposition::Applied)
    );
    assert!(applied.result_application_recorded_at.is_some());
    assert!(applied.worker_cleanup_completed_at.is_none());
    assert_eq!(
        db.query_one(
            "SELECT count(*) FROM backend_job_execution_fences WHERE workspace_id=$1 AND job_id=$2",
            &[&workspace, child_job],
        )
        .await
        .unwrap()
        .get::<_, i64>(0),
        0,
        "Applied is not independent execution-release evidence"
    );
    assert_one_child().await;
    assert_eq!(execution.stops.load(Ordering::Relaxed), 0);

    listeners.abort_all();
    while listeners.join_next().await.is_some() {}
    // Reopen via ordinary startup, without a live Runtime owner. A saved
    // result does not allow the finite parent to select another prefix.
    let open = async || {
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
    let reopen = async || {
        drop(
            postgres_test_router_at(
                CatalogLaunch::postgres(open().await, signing_root.clone(), None),
                backend_address,
            )
            .await,
        );
        Arc::new(open().await)
    };
    let state = async |id: &str| {
        db.query_one(
            "SELECT state FROM backend_jobs WHERE workspace_id=$1 AND job_id=$2",
            &[&workspace, &id],
        )
        .await
        .unwrap()
        .get::<_, String>(0)
    };
    let restarted = reopen().await;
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
