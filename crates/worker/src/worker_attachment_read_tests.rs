// Real Worker/FsStore input resolution and real consumer installation. The Host
// authorization transport is replaced only to control current allow/revoke; these
// tests do not claim Backend policy or signed HTTP coverage.
#[path = "worker_attachment_read_tests/import_tests.rs"]
mod import_tests;

use super::*;
use crate::feature::builtin::{attachment_read::*, chat_invocation::AttachmentInvocationFeature};
use tools::attachment::AttachmentReadError as E;

fn commit_attachment(
    worker: &Worker<NoopClient, session_store::FsStore>,
    name: &str,
) -> protocol::UploadedFileRef {
    commit_original(worker, name, "text/plain", "雪と原本".as_bytes())
}

fn commit_original(
    worker: &Worker<NoopClient, session_store::FsStore>,
    name: &str,
    media_type: &str,
    bytes: &[u8],
) -> protocol::UploadedFileRef {
    let file = worker
        .store
        .write_uploaded_file(
            worker.session_id(),
            name,
            media_type,
            bytes,
            session_store::UploadedFileLimits::default(),
        )
        .unwrap();
    let mut segments = vec![Segment::UploadedFile { file }];
    let ids = [SessionHistoryEntryId::new()];
    worker
        .materialize_large_pastes(&mut segments, &ids, false)
        .unwrap();
    let history = worker.projected_input_history(
        &segments,
        None,
        &ids,
        &WorkerHistoryProvenance::LocalHumanInput,
    );
    worker
        .commit_entry(LogEntry::AnnotatedUserInput {
            ts: 1,
            segments: segments.clone(),
            extensions: vec![],
            history: history.iter().map(to_logged_history_entry).collect(),
        })
        .unwrap();
    let Segment::UploadedFile { file } = segments.remove(0) else {
        unreachable!()
    };
    file
}

#[tokio::test]
async fn original_read_requires_current_committed_input_and_matching_session() {
    let (_dir, worker) = rewind_test_worker().await;
    let service = worker.attachment_reader();
    let unsubmitted = worker
        .store
        .write_uploaded_file(
            worker.session_id(),
            "pending.txt",
            "text/plain",
            b"pending",
            session_store::UploadedFileLimits::default(),
        )
        .unwrap();
    assert!(matches!(
        service.read(&unsubmitted.artifact_id),
        Err(E::NotReferenced)
    ));
    let file = commit_attachment(&worker, "original.txt");
    assert_eq!(
        service.read(&file.artifact_id).unwrap().bytes,
        "雪と原本".as_bytes()
    );
    let other_session = session_store::new_session_id();
    let foreign = worker
        .store
        .write_uploaded_file(
            other_session,
            "foreign.txt",
            "text/plain",
            b"foreign",
            session_store::UploadedFileLimits::default(),
        )
        .unwrap();
    assert!(matches!(
        service.read(&foreign.artifact_id),
        Err(E::NotReferenced)
    ));
    // A current checkpoint, like rewind/compaction, removes the input binding.
    worker
        .commit_entry(LogEntry::InputSegmentsCheckpoint {
            ts: 2,
            user_segments: vec![],
        })
        .unwrap();
    assert!(matches!(
        service.read(&file.artifact_id),
        Err(E::NotReferenced)
    ));
}

#[tokio::test]
async fn original_missing_and_corruption_are_distinct_failures() {
    let (dir, worker) = rewind_test_worker().await;
    let service = worker.attachment_reader();
    let corrupt = commit_attachment(&worker, "corrupt.txt");
    let path = dir
        .path()
        .join("sessions")
        .join(worker.session_id().to_string())
        .join("artifacts/paste")
        .join(format!("{}.file.json", corrupt.artifact_id));
    std::fs::write(&path, b"not JSON").unwrap();
    assert!(matches!(
        service.read(&corrupt.artifact_id),
        Err(E::Corrupt)
    ));
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(
        service.read(&corrupt.artifact_id),
        Err(E::Missing)
    ));
}

#[derive(Debug)]
struct AttachmentAuthority(std::sync::atomic::AtomicU8);
impl WorkspaceClient for AttachmentAuthority {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace-test")
    }
    fn kind(&self) -> &str {
        "test-authority-transport"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn authorize_attachment_read(&self) -> Result<(), WorkspaceClientError> {
        use workdir::authorization::{HostAuthorizationClassification as C, HostAuthorizationFailure as F, HostAuthorizationReason as R};
        match self.0.load(Ordering::SeqCst) {
            0 => Ok(()),
            1 => Err(WorkspaceClientError::AuthorizationFailed(F::local(C::Denied, R::HostDenied))),
            _ => Err(WorkspaceClientError::Unavailable("authority transport unavailable".into())),
        }
    }
    fn execute(&self, _: WorkspaceRequest) -> Result<WorkspaceResponse, WorkspaceClientError> {
        unreachable!("only attachment authorization is expected")
    }
}

#[tokio::test]
async fn pdf_extraction_diagnostics_require_current_authority_even_for_the_same_original() {
    use tools::attachment::{PdfExtractionError, read_attachment_text};
    let (_dir, mut worker) = rewind_test_worker().await;
    let file = commit_original(
        &worker,
        "sample.pdf",
        "application/pdf",
        b"%PDF-1.7\nprivate",
    );
    let authority = Arc::new(AttachmentAuthority(std::sync::atomic::AtomicU8::new(0)));
    worker.workspace_context = WorkerWorkspaceContext::with_client(
        Some(WorkspaceId::new("workspace-test").unwrap()),
        authority.clone(),
    );
    let service = worker.attachment_reader();
    assert!(matches!(
        read_attachment_text(service.clone(), file.artifact_id.clone()).await,
        Err(E::PdfExtraction(PdfExtractionError::Load))
    ));
    authority.0.store(1, Ordering::SeqCst);
    let mut denied = Vec::new();
    for id in [file.artifact_id, uuid::Uuid::now_v7().to_string()] {
        let error = read_attachment_text(service.clone(), id).await.unwrap_err();
        assert!(matches!(error, E::PermissionDenied(_)));
        denied.push(error.to_string());
    }
    assert_eq!(denied[0], denied[1]);
    assert!(!denied[0].contains("PDF") && !denied[0].contains("private"));
}

#[tokio::test]
async fn acquired_service_and_retained_model_supply_recheck_current_authority() {
    let (_dir, mut worker) = rewind_test_worker().await;
    let file = commit_attachment(&worker, "authorized.txt");
    let authority = Arc::new(AttachmentAuthority(std::sync::atomic::AtomicU8::new(0)));
    worker.workspace_context = WorkerWorkspaceContext::with_client(
        Some(WorkspaceId::new("workspace-test").unwrap()),
        authority.clone(),
    );
    let service = worker.attachment_reader();
    assert!(service.read(&file.artifact_id).is_ok());
    worker
        .protected_inputs
        .lock()
        .unwrap()
        .kinds
        .insert(ProtectedInputKind::SessionAttachments);
    let supply = worker.protected_input_supply();
    assert!(supply.authorize(std::iter::empty()).await.is_ok());
    authority.0.store(1, Ordering::SeqCst);
    assert!(matches!(
        service.read(&file.artifact_id),
        Err(E::PermissionDenied(_))
    ));
    assert!(
        supply.authorize(std::iter::empty()).await.is_err(),
        "cached content cannot bypass revoked supply authority"
    );
    authority.0.store(2, Ordering::SeqCst);
    assert!(matches!(service.read(&file.artifact_id), Err(E::Unavailable(_))));
    assert!(supply.authorize(std::iter::empty()).await.is_err());
    let loc = worker.segment_state.location();
    let entries = worker
        .store
        .read_all(loc.session_id, loc.segment_id)
        .unwrap();
    let restored = ProtectedInputProvenance::restore(&entries, &[], None).unwrap();
    assert!(
        restored
            .kinds
            .contains(&ProtectedInputKind::SessionAttachments)
    );
}

fn consumer(
    worker: &Worker<NoopClient, session_store::FsStore>,
) -> AttachmentReadConsumers<session_store::FsStore> {
    AttachmentReadConsumers {
        store: worker.store.clone(),
        session_id: worker.session_id(),
        router: Arc::new(workdir::WorkdirSessionRouter::new()),
        tracker: tools::Tracker::new(),
        bash_output: None,
        image: true,
        workdir_read: false,
        wip: false,
    }
}

#[tokio::test]
async fn direct_consumer_dependency_is_typed_declared_and_required() {
    use crate::feature::{
        FeatureDescriptor, FeatureInstallContext, FeatureInstallError, FeatureModule,
        FeatureRegistryBuilder,
    };
    let (_dir, worker) = rewind_test_worker().await;
    let file = commit_attachment(&worker, "consumer.txt");
    let mut tools = Vec::new();
    let report = FeatureRegistryBuilder::new()
        .with_module(consumer(&worker))
        .install_into_pending(&mut tools, &mut crate::hook::HookRegistryBuilder::default());
    assert!(report.error_message().contains("session-attachment-read"));
    assert!(tools.is_empty());
    struct Undeclared(AttachmentReadConsumers<session_store::FsStore>);
    impl FeatureModule for Undeclared {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor::builtin("undeclared-reader", "Undeclared")
        }
        fn install(
            &self,
            context: &mut FeatureInstallContext<'_>,
        ) -> Result<(), FeatureInstallError> {
            self.0.install(context)
        }
    }
    let report = FeatureRegistryBuilder::new()
        .with_module(AttachmentInvocationFeature {
            reader: worker.attachment_reader(),
        })
        .with_module(Undeclared(consumer(&worker)))
        .install_into_pending(&mut tools, &mut crate::hook::HookRegistryBuilder::default());
    assert!(report.has_errors());
    assert!(report.error_message().contains("undeclared"));
    assert!(tools.is_empty());
    let report = FeatureRegistryBuilder::new()
        .with_module(consumer(&worker))
        .with_module(AttachmentInvocationFeature {
            reader: worker.attachment_reader(),
        })
        .install_into_pending(&mut tools, &mut crate::hook::HookRegistryBuilder::default());
    assert!(!report.has_errors(), "{}", report.error_message());
    let (_, read) = tools
        .iter()
        .find_map(|definition| {
            let (meta, tool) = definition();
            (meta.name == "Read").then_some((meta, tool))
        })
        .unwrap();
    let output = read.execute(&serde_json::json!({"source":{"kind":"session_attachment","artifact_id":file.artifact_id}}).to_string(), Default::default()).await.unwrap();
    assert!(output.content.unwrap().contains("雪と原本"));
}

#[tokio::test]
async fn input_tools_diagnose_attachment_fallback_only_with_current_authority() {
    use crate::paste_artifact_tool::{
        read_input_artifact_tool_with_attachments, search_input_artifact_tool_with_attachments,
    };
    let (dir, mut worker) = rewind_test_worker().await;
    let file = commit_original(
        &worker,
        "private.pdf",
        "application/pdf",
        b"%PDF-1.7\nprivate",
    );
    let authority = Arc::new(AttachmentAuthority(std::sync::atomic::AtomicU8::new(0)));
    worker.workspace_context = WorkerWorkspaceContext::with_client(
        Some(WorkspaceId::new("workspace-test").unwrap()),
        authority.clone(),
    );
    let service = worker.attachment_reader();
    let (_, read) = read_input_artifact_tool_with_attachments(
        worker.store.clone(),
        worker.session_id(),
        service.clone(),
    )();
    let (_, search) = search_input_artifact_tool_with_attachments(
        worker.store.clone(),
        worker.session_id(),
        service,
    )();
    let failure = async |id: &str| {
        let input = serde_json::json!({"artifact_id": id, "query": "needle"}).to_string();
        let error = read
            .execute(&input, Default::default())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            search
                .execute(&input, Default::default())
                .await
                .unwrap_err()
                .to_string()
        );
        assert!(!error.contains("private"));
        error
    };
    let id = &file.artifact_id;
    let pdf = failure(id).await;
    assert!(
        pdf.contains(id)
            && pdf.contains("paste not found")
            && pdf.contains("could not load the document")
    );
    let unknown = uuid::Uuid::now_v7().to_string();
    let path = dir
        .path()
        .join("sessions")
        .join(worker.session_id().to_string())
        .join("artifacts/paste")
        .join(format!("{id}.file.json"));
    std::fs::write(&path, b"private").unwrap();
    let corrupt = failure(id).await;
    assert!(corrupt.contains(id) && corrupt.contains("integrity"));
    std::fs::remove_file(&path).unwrap();
    let missing = failure(id).await;
    assert!(missing.contains(id) && missing.contains("original is missing"));
    let absent = failure(&unknown).await;
    assert!(absent.contains("no current Session input attachment reference"));
    assert_eq!(absent, failure("../private").await);
    authority.0.store(1, Ordering::SeqCst);
    let denied = failure(id).await;
    assert!(denied.contains("permission denied") && !denied.contains("PDF"));
    assert_eq!(denied, failure(&unknown).await);
    authority.0.store(2, Ordering::SeqCst);
    let unavailable = failure(id).await;
    assert!(unavailable.contains("unavailable") && !unavailable.contains("missing"));
}
