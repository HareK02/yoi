//! Production editor -> BackendSubjektivHost -> shared domain API -> temporary SQLite.
//! Only the model, external authentication/admission and transport are replaced. These
//! tests cover persisted outcomes and rereads, not authentication or process-crash safety.
//! Run as part of worker's ordinary lib tests; no live database or model is used.
use super::*;
use subjektiv::api::{HostOperationContext, JobAttemptBinding, OperationError};
use subjektiv::{MemoryDraft, MemoryRecord, SubjektivStore, SurfaceAvailability};

const JOB: &str = "sqlite-surface-job";
const ATTEMPT: &str = "sqlite-surface-attempt";
const SURFACE_BODY: &str = "Keep the confirmed constraint.";

fn open_store(root: &std::path::Path) -> (feature_storage::FeatureStorage, SubjektivStore) {
    let storage = feature_storage::FeatureStorage::new(root);
    let scope = storage.scope("workspace-1").unwrap();
    let registration = SubjektivStore::register(&scope).unwrap();
    let store = SubjektivStore::open(&scope, &registration).unwrap();
    (storage, store)
}

struct SqliteFixture {
    workspace: Arc<SqliteWorkspace>,
    memory: MemoryRecord,
    storage: feature_storage::FeatureStorage,
    // Declared last so the database handles are released before the directory.
    directory: tempfile::TempDir,
}

impl SqliteFixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let (storage, store) = open_store(directory.path());
        let subject = store
            .create_subject(subjektiv::SubjectRole::new("companion").unwrap())
            .unwrap();
        let memory = store
            .create_memory(
                &subject.id,
                MemoryDraft::active(
                    CandidateKind::Constraint,
                    "synthetic confirmed constraint",
                    "Preserve the confirmed constraint during surface generation.",
                    "synthetic fixture",
                    "initial confirmed Memory",
                ),
            )
            .unwrap();
        Self {
            workspace: Arc::new(SqliteWorkspace::new(store, &subject.id)),
            memory,
            storage,
            directory,
        }
    }

    fn task(&self, submit: bool, calls: Arc<AtomicUsize>) -> SubjektivSurfaceLifecycleTask {
        sqlite_task(self.workspace.clone(), &self.memory, submit, calls)
    }

    fn reopen(&self) -> (feature_storage::FeatureStorage, SubjektivStore) {
        // Close the actual managed connections: reread must not use an in-memory projection.
        self.storage.shutdown().unwrap();
        open_store(self.directory.path())
    }
}

// Loss is injected only after api::execute has returned from the publish transaction.
// Cancellation here is deliberately too late to prove that publication never happened.
enum PostCommitFault {
    LoseResponse,
    CancelAndLoseResponse(BackgroundTaskCancellation),
}

struct SqliteWorkspace {
    store: SubjektivStore,
    context: HostOperationContext,
    prepared: Mutex<Vec<server_api::SubjektivSurfacePrepareResponse>>,
    published: Mutex<Option<(String, server_api::SubjektivSurfacePublishResponse)>>,
    failure_statuses: Mutex<Vec<u16>>,
    post_commit_fault: Mutex<Option<PostCommitFault>>,
}

impl std::fmt::Debug for SqliteWorkspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteWorkspace").finish_non_exhaustive()
    }
}

impl SqliteWorkspace {
    fn new(store: SubjektivStore, subject_id: &str) -> Self {
        // External execution authority is supplied by the fixture, not tested here.
        let context = HostOperationContext::validated_consolidation(
            &store,
            subject_id,
            Some(vec![]),
            Some(JobAttemptBinding {
                job_id: JOB.into(),
                attempt_id: ATTEMPT.into(),
            }),
        )
        .unwrap();
        Self {
            store,
            context,
            prepared: Mutex::new(Vec::new()),
            published: Mutex::new(None),
            failure_statuses: Mutex::new(Vec::new()),
            post_commit_fault: Mutex::new(None),
        }
    }
}

impl WorkspaceClient for SqliteWorkspace {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace-1")
    }

    fn kind(&self) -> &str {
        "sqlite-surface-fixture"
    }

    fn is_available(&self) -> bool {
        true
    }

    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if let Some(response) = crate::subjektiv::test_subject_authorization_response(
            &request,
            "workspace-1",
            &[
                "memory.surface.prepare",
                "memory.surface.supply",
                "memory.surface.publish",
                "memory.surface.fail",
            ],
        ) {
            return Ok(response);
        }
        assert!(request.path.ends_with("/subjektiv/memory"));
        let input: server_api::SubjektivMemoryBackendRequest =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        use server_api::SubjektivMemoryBackendOperation as Op;
        let publishing_generation = match &input.operation {
            Op::PublishSurface(input) => Some(input.generation_id.clone()),
            _ => None,
        };
        let failing = matches!(&input.operation, Op::FailSurface(_));
        assert!(matches!(
            &input.operation,
            Op::PrepareSurface(_) | Op::PublishSurface(_) | Op::FailSurface(_)
        ));
        // Use the production operation conversion, job/generation checks, transaction,
        // and exact failure-confirmation logic rather than reimplementing them here.
        let result = subjektiv::api::execute(&self.store, &self.context, input.operation);
        match result {
            Ok(response) => {
                use server_api::SubjektivMemoryBackendResponse as Response;
                match &response {
                    Response::SurfacePrepared(prepared) => {
                        self.prepared.lock().unwrap().push(prepared.clone());
                    }
                    Response::SurfacePublished(published) => {
                        *self.published.lock().unwrap() =
                            Some((publishing_generation.unwrap(), published.clone()));
                        if let Some(fault) = self.post_commit_fault.lock().unwrap().take() {
                            if let PostCommitFault::CancelAndLoseResponse(cancellation) = fault {
                                cancellation.cancel();
                            }
                            return Err(WorkspaceClientError::Request(
                                "injected response loss after committed publication".into(),
                            ));
                        }
                    }
                    _ => {}
                }
                if failing {
                    self.failure_statuses.lock().unwrap().push(200);
                }
                Ok(WorkspaceResponse {
                    content_type: Some("application/json".into()),
                    status: 200,
                    body: serde_json::to_string(&response).unwrap(),
                })
            }
            Err(error) => {
                let status = match &error {
                    OperationError::Conflict(_) => 409,
                    OperationError::PermissionDenied(_) => 403,
                    OperationError::SubjectNotFound(_) => 404,
                    OperationError::InvalidInput(_) => 400,
                    OperationError::Store(_) | OperationError::Storage(_) => 500,
                };
                if failing {
                    self.failure_statuses.lock().unwrap().push(status);
                }
                Ok(WorkspaceResponse {
                    content_type: None,
                    status,
                    body: serde_json::json!({"message": error.to_string()}).to_string(),
                })
            }
        }
    }
}

#[derive(Clone)]
struct SqliteEditorClient {
    memory_ref: subjektiv::MemoryChangeRef,
    submit: bool,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl LlmClient for SqliteEditorClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(
            call < if self.submit { 2 } else { 1 },
            "finite script exhausted"
        );
        let events = if self.submit && call == 0 {
            // The editor must actually receive the real, prepared Memory change.
            let input = serde_json::to_string(&request.items).unwrap();
            assert!(input.contains(&self.memory_ref.memory_id));
            assert!(input.contains(&self.memory_ref.change_id));
            vec![
                LlmEvent::tool_use_start(0, "sqlite-submit", "SubmitMemorySurface"),
                LlmEvent::tool_input_delta(
                    0,
                    serde_json::json!({"points": [{
                        "body_md": SURFACE_BODY,
                        "memory_refs": [self.memory_ref.clone()]
                    }]})
                    .to_string(),
                ),
                LlmEvent::tool_use_stop(0),
                LlmEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                }),
            ]
        } else {
            if self.submit {
                assert!(
                    request.items.iter().any(|item| matches!(
                        item,
                        agen::llm_client::Item::ToolResult {
                            is_error: false,
                            ..
                        }
                    )),
                    "normal finish must follow accepted structured submission"
                );
            }
            vec![
                LlmEvent::text_block_start(0),
                LlmEvent::text_delta(0, "finished"),
                LlmEvent::text_block_stop(0, None),
                LlmEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                }),
            ]
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

fn sqlite_task(
    workspace: Arc<SqliteWorkspace>,
    memory: &MemoryRecord,
    submit: bool,
    calls: Arc<AtomicUsize>,
) -> SubjektivSurfaceLifecycleTask {
    let mut task = test_task(workspace, calls.clone());
    task.client = Box::new(SqliteEditorClient {
        memory_ref: subjektiv::MemoryChangeRef {
            memory_id: memory.id.clone(),
            change_id: memory.change_id.clone(),
        },
        submit,
        calls,
    });
    task
}

fn job_result(memory: &MemoryRecord, surface: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "subject_id": memory.subject_id,
        "candidate_ids": [],
        "surface": surface,
    })
}

fn assert_memory_retained(store: &SubjektivStore, original: &MemoryRecord) {
    let saved = store
        .memory(&original.subject_id, &original.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(saved).unwrap(),
        serde_json::to_value(original).unwrap()
    );
}

fn assert_ready_retained(
    store: &SubjektivStore,
    memory: &MemoryRecord,
    published: &server_api::SubjektivSurfacePublishResponse,
) {
    assert_memory_retained(store, memory);
    let resident = store.resident_surface(&memory.subject_id).unwrap();
    assert_eq!(resident.availability, SurfaceAvailability::Ready);
    let snapshot = resident.snapshot.unwrap();
    assert_eq!(snapshot.id, published.snapshot_id);
    assert_eq!(
        snapshot.built_from_memory_fingerprint,
        published.built_from_memory_fingerprint
    );
    assert_eq!(snapshot.body_md, SURFACE_BODY);
    assert_eq!(
        snapshot.memory_refs,
        vec![subjektiv::MemoryChangeRef {
            memory_id: memory.id.clone(),
            change_id: memory.change_id.clone(),
        }]
    );
}

#[tokio::test]
async fn finished_editor_publishes_sqlite_snapshot_and_reopened_lifecycle_reuses_ready() {
    let fixture = SqliteFixture::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let outcome = fixture
        .task(true, calls.clone())
        .generate(None, BackgroundTaskCancellation::default(), None)
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcome["availability"], "ready");
    let (generation_id, published) = fixture.workspace.published.lock().unwrap().clone().unwrap();
    let prepared = fixture.workspace.prepared.lock().unwrap()[0].clone();
    assert_eq!(generation_id, prepared.generation_id);
    assert_eq!(outcome["generation_id"], generation_id);
    assert_eq!(outcome["memory_fingerprint"], prepared.memory_fingerprint);
    assert_eq!(outcome["snapshot_id"], published.snapshot_id);
    assert!(
        fixture
            .workspace
            .failure_statuses
            .lock()
            .unwrap()
            .is_empty()
    );

    let (_storage, reopened) = fixture.reopen();
    assert_ready_retained(&reopened, &fixture.memory, &published);
    subjektiv::job::validate_result(
        &reopened,
        &fixture.memory.subject_id,
        &[],
        JOB,
        ATTEMPT,
        &job_result(&fixture.memory, outcome),
    )
    .unwrap();
    let workspace = Arc::new(SqliteWorkspace::new(reopened, &fixture.memory.subject_id));
    let reread = sqlite_task(workspace.clone(), &fixture.memory, true, calls.clone())
        .generate(None, BackgroundTaskCancellation::default(), None)
        .await
        .unwrap();
    assert_eq!(reread["snapshot_id"], published.snapshot_id);
    assert_ne!(reread["generation_id"], generation_id);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "ready reread must not rerun the editor"
    );
    assert!(workspace.published.lock().unwrap().is_none());
    subjektiv::job::validate_result(
        &workspace.store,
        &fixture.memory.subject_id,
        &[],
        JOB,
        ATTEMPT,
        &job_result(&fixture.memory, reread),
    )
    .unwrap();
}

#[tokio::test]
async fn committed_publish_response_loss_and_late_cancel_do_not_confirm_failure_or_erase_ready() {
    for cancel_after_commit in [false, true] {
        let fixture = SqliteFixture::new();
        let cancellation = BackgroundTaskCancellation::default();
        *fixture.workspace.post_commit_fault.lock().unwrap() = Some(if cancel_after_commit {
            PostCommitFault::CancelAndLoseResponse(cancellation.clone())
        } else {
            PostCommitFault::LoseResponse
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let outcome = fixture
            .task(true, calls.clone())
            .generate(None, cancellation.clone(), None)
            .await;
        assert!(
            outcome.is_err(),
            "lost response plus rejected failure is not a confirmed outcome"
        );
        assert_eq!(cancellation.is_cancelled(), cancel_after_commit);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // FailSurface runs its real protected-ready check, returning conflict rather
        // than a fabricated failed_confirmed response to the lifecycle.
        assert_eq!(
            *fixture.workspace.failure_statuses.lock().unwrap(),
            vec![409]
        );
        let (generation_id, published) =
            fixture.workspace.published.lock().unwrap().clone().unwrap();
        let prepared = fixture.workspace.prepared.lock().unwrap()[0].clone();
        assert_eq!(generation_id, prepared.generation_id);

        let (_storage, reopened) = fixture.reopen();
        assert_ready_retained(&reopened, &fixture.memory, &published);
        let recovered =
            subjektiv::job::lookup_result(&reopened, &fixture.memory.subject_id, &[], JOB, ATTEMPT)
                .unwrap()
                .unwrap();
        assert_eq!(recovered["surface"]["availability"], "ready");
        assert_eq!(recovered["surface"]["generation_id"], generation_id);
        assert_eq!(recovered["surface"]["snapshot_id"], published.snapshot_id);
        // lookup_result enriches its validated result with candidate_dispositions;
        // validate_result accepts the original, strict model-result envelope.
        let recovered = job_result(&fixture.memory, recovered["surface"].clone());
        subjektiv::job::validate_result(
            &reopened,
            &fixture.memory.subject_id,
            &[],
            JOB,
            ATTEMPT,
            &recovered,
        )
        .unwrap();
        assert!(
            subjektiv::job::validate_result(
                &reopened,
                &fixture.memory.subject_id,
                &[],
                JOB,
                "different-attempt",
                &recovered,
            )
            .is_err(),
            "ready result must remain bound to its generation's Job attempt"
        );
        let false_failed = job_result(
            &fixture.memory,
            serde_json::json!({
                "availability": "failed", "generation_id": generation_id,
                "memory_fingerprint": prepared.memory_fingerprint, "reason_code": "publish_failed",
            }),
        );
        assert!(
            subjektiv::job::validate_result(
                &reopened,
                &fixture.memory.subject_id,
                &[],
                JOB,
                ATTEMPT,
                &false_failed,
            )
            .is_err(),
            "a failure diagnostic/receipt cannot override committed ready state"
        );
    }
}

#[tokio::test]
async fn missing_output_persists_generation_bound_failure_without_deleting_confirmed_memory() {
    let fixture = SqliteFixture::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let outcome = fixture
        .task(false, calls.clone())
        .generate(None, BackgroundTaskCancellation::default(), None)
        .await
        .unwrap();
    assert_eq!(outcome["availability"], "failed");
    assert_eq!(outcome["reason_code"], "editor_failed");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(fixture.workspace.published.lock().unwrap().is_none());
    assert_eq!(
        *fixture.workspace.failure_statuses.lock().unwrap(),
        vec![200]
    );
    let (_storage, reopened) = fixture.reopen();
    assert_memory_retained(&reopened, &fixture.memory);
    let resident = reopened
        .resident_surface(&fixture.memory.subject_id)
        .unwrap();
    assert_eq!(resident.availability, SurfaceAvailability::Failed);
    assert!(resident.snapshot.is_none());
    let result = job_result(&fixture.memory, outcome);
    subjektiv::job::validate_result(
        &reopened,
        &fixture.memory.subject_id,
        &[],
        JOB,
        ATTEMPT,
        &result,
    )
    .unwrap();
    let fresh = reopened
        .prepare_job_surface_generation(&fixture.memory.subject_id, Some((JOB, ATTEMPT)))
        .unwrap();
    let mut unreceipted = result.clone();
    unreceipted["surface"]["generation_id"] = fresh.id.into();
    assert!(
        subjektiv::job::validate_result(
            &reopened,
            &fixture.memory.subject_id,
            &[],
            JOB,
            ATTEMPT,
            &unreceipted,
        )
        .is_err(),
        "same fingerprint does not give a fresh generation another generation's failure receipt"
    );
}
