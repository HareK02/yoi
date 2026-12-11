//! Admission-before-Invoke recovery through the real saved child and Worker
//! admission owner. No registry rows, receipt JSON, or child Sessions are forged.
use super::*;

#[tokio::test]
async fn committed_pending_admission_reopens_paused_until_explicit_same_input() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let saved = {
            let parent = fixture.open();
            parent.spawn("pending-restore-child", false).await.unwrap();
            idle(&parent).await;
            let saved = committed(&parent);
            parent.shutdown().await;
            saved
        };
        let request = "accepted-before-command-delivery";
        let text = "Continue only after explicit input recovery.";
        let submission_id = {
            let persistence = SubWorkerPersistence::root(Arc::new(FeatureExternalStorage::open(fixture.namespace()).unwrap())).unwrap();
            let store = persistence.child_store(saved.child_id, false).unwrap();
            let mut manifest = fixture.manifest.clone();
            manifest.worker.name = "child".into();
            let mut worker = Worker::<Box<dyn LlmClient>, _>::prepare_restored_from_worker_metadata_with_context_and_model_client(
                "child", manifest, store.clone(), PromptCatalogSource::builtins_only(),
                crate::worker::WorkerWorkspaceContext::local_filesystem(None), WorkerFilesystemAuthority::None,
                Some(Box::new(fixture.model.clone())),
            ).await.unwrap().activate_internal().await.unwrap();
            // Stop before actor construction/command delivery, after the exact
            // production admission owner has durably accepted the input.
            let accepted = worker.pending_submission_handle().accept(request.into(), vec![protocol::Segment::text(text)], false).unwrap();
            worker.stop_feature_runtime_report("pending admission owner closed").await.unwrap();
            accepted.submission_id
        };
        for _ in 0..2 {
            let parent = fixture.open();
            parent.tool.restore_children().await.unwrap();
            let record = parent.registry.get_internal("child").unwrap();
            assert_eq!(record.session.session_id_string(), saved.session_id);
            assert_eq!(record.session.status(), WorkerStatus::Paused);
            assert_eq!(record.session.protocol_snapshot().status, protocol::WorkerStatus::Paused);
            assert_eq!(fixture.calls(), 1, "no automatic execution while reconstructing accepted input");
            drop(record);
            parent.shutdown().await;
        }
        let parent = fixture.open();
        parent.tool.restore_children().await.unwrap();
        let record = parent.registry.get_internal("child").unwrap();
        assert_eq!(record.session.status(), WorkerStatus::Paused);
        let accepted = record.session.send_with_id(request.into(), text.into()).await.unwrap();
        assert_eq!(accepted.submission_id, submission_id);
        assert_eq!(record.session.wait_until_idle().await, WorkerStatus::Paused);
        let entries = record.session.entries();
        assert_eq!(entries.iter().filter(|entry| matches!(entry, LogEntry::AnnotatedUserInput { segments, .. } if segments.iter().any(|segment| matches!(segment, protocol::Segment::Text { content } if content == text)))).count(), 0);
        assert_eq!(fixture.calls(), 1, "exact accepted replay does not implicitly Resume a paused Controller");
        drop(record);
        parent.shutdown().await;
    }).await.expect("saved admission must require explicit recovery without polling");
}
