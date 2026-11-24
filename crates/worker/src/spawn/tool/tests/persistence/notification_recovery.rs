//! Production child file Store + ordinary Spawn/Bash, with a deterministic
//! filesystem fault only around the lifecycle projection append. Receiver
//! reconstruction uses the existing real Worker admission/receipt fixture.
use super::*;

#[derive(Clone)]
struct HeldEffectModel {
    audit: ModelAudit,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl LlmClient for HeldEffectModel {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        let call = self.audit.calls.fetch_add(1, Ordering::SeqCst);
        self.audit.requests.lock().unwrap().push(request);
        let mut events = if call == 0 {
            self.entered.notify_one();
            self.release.acquire().await.unwrap().forget();
            vec![
                LlmEvent::tool_use_start(0, "one-effect", "Bash"),
                LlmEvent::tool_input_delta(
                    0,
                    r#"{"target_workdir":"checkout","cwd":".","command":"printf 'effect\\n' >> notification-effect.txt","timeout":2000}"#,
                ),
                LlmEvent::tool_use_stop(0),
            ]
        } else {
            vec![
                LlmEvent::text_block_start(0),
                LlmEvent::text_delta(0, "durable child answer"),
                LlmEvent::text_block_stop(0, None),
            ]
        };
        events.push(LlmEvent::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }));
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

struct RestoreSegment {
    path: PathBuf,
    backup: PathBuf,
}
impl Drop for RestoreSegment {
    fn drop(&mut self) {
        std::fs::remove_dir(&self.path).unwrap();
        std::fs::rename(&self.backup, &self.path).unwrap();
    }
}

#[tokio::test]
async fn committed_terminal_recovers_missing_source_after_rejected_or_unknown_parent_acceptance() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for accepted_reply_lost in [false, true] {
            let fixture = PersistenceFixture::new();
            let audit = DeliveryAudit::new(&fixture);
            let receiver_model = ModelAudit::default();
            let mut receiver = NotificationParent::open(&fixture, &receiver_model, false).await;
            let receiver_session = receiver.worker.session_id();
            let target = if accepted_reply_lost {
                receiver.target(&audit, true)
            } else {
                audit.recording_target(true)
            };
            let mut parent = fixture.open_with_target(target);
            let model = HeldEffectModel {
                audit: fixture.model.clone(),
                entered: Arc::default(),
                release: Arc::new(tokio::sync::Semaphore::new(0)),
            };
            parent.tool.internal_client_override = Some(Box::new(model.clone()));
            parent.spawn("source-append-failure", true).await.unwrap();
            model.entered.notified().await;
            let row = parent.persistence.get("child").unwrap().unwrap();
            let active = parent
                .persistence
                .read_child_metadata(row.id)
                .unwrap()
                .active
                .unwrap();
            let path = fixture
                .namespace()
                .join("children")
                .join(row.id.to_string())
                .join("session/segments")
                .join(format!("{}.jsonl", active.segment_id.unwrap()));
            let backup = path.with_extension("saved");
            let injected = Arc::new(AtomicUsize::new(0));
            let fired = injected.clone();
            parent
                .registry
                .get_internal("child")
                .unwrap()
                .session
                .fail_next_lifecycle_source_append(move || {
                    // Terminal commit has already succeeded. The real Store now
                    // receives IsADirectory for only the following Extension append.
                    std::fs::rename(&path, &backup).unwrap();
                    std::fs::create_dir(&path).unwrap();
                    fired.fetch_add(1, Ordering::SeqCst);
                    Box::new(RestoreSegment { path, backup })
                });
            model.release.add_permits(1);
            audit.changed.notified().await;
            idle(&parent).await;
            assert_eq!(injected.load(Ordering::SeqCst), 1);
            let saved = committed(&parent);
            assert_eq!(saved.inputs, 1);
            assert_eq!(saved.runs, 1);
            assert_eq!(fixture.calls(), 2);
            let effect = fixture.temp.path().join("checkout/notification-effect.txt");
            assert_eq!(std::fs::read_to_string(&effect).unwrap(), "effect\n");
            assert!(
                lifecycle_sources(&parent.persistence, saved.child_id).is_empty(),
                "actual source projection append failed, not a fake callback error"
            );
            let attempt = audit.attempts()[0].clone();
            let source = attempt["source_id"].as_str().unwrap().to_owned();
            assert!(attempt["message"].as_str().unwrap().contains("RunFinished"));
            assert!(
                attempt["message"]
                    .as_str()
                    .unwrap()
                    .contains(&row.initial_input_id)
            );
            assert!(
                attempt["message"]
                    .as_str()
                    .unwrap()
                    .contains("source_recorded=true")
            );
            assert_eq!(notification_cursor(&parent.persistence, row.id), None);
            if accepted_reply_lost {
                receiver.commit_notifications().await;
                assert_eq!(receiver.notification_count(&source), 1);
            }
            parent.shutdown().await;
            receiver.close().await;

            let mut receiver = NotificationParent::open(&fixture, &receiver_model, true).await;
            assert_eq!(receiver.worker.session_id(), receiver_session);
            let parent = fixture.open_with_target(receiver.target(&audit, false));
            parent.tool.restore_children().await.unwrap();
            idle(&parent).await;
            assert_eq!(committed(&parent), saved);
            let recovered = audit
                .attempts()
                .into_iter()
                .filter(|entry| entry["source_id"] == source && entry["returned_error"] == false)
                .collect::<Vec<_>>();
            assert_eq!(recovered.len(), 1);
            assert_eq!(
                recovered[0]["message"], attempt["message"],
                "live and rebuilt canonical source must have identical receipt body"
            );
            assert_eq!(recovered[0]["new_receipt"], !accepted_reply_lost);
            receiver.commit_notifications().await;
            assert_eq!(receiver.notification_count(&source), 1);
            // Exercise the actual admission receipt again even after its history
            // commit; the Feature cursor is not a substitute for this fence.
            let event = crate::internal_worker::terminal_sources(
                &saved.session_id,
                &parent
                    .registry
                    .get_internal("child")
                    .unwrap()
                    .session
                    .entries(),
            )
            .into_iter()
            .next()
            .unwrap();
            receiver
                .target(&audit, false)
                .notify_lifecycle_once("child", &event)
                .unwrap();
            assert_eq!(audit.attempts().last().unwrap()["new_receipt"], false);
            assert!(receiver.worker.notify_buffer_handle().is_empty());
            parent.tool.restore_children().await.unwrap();
            parent.shutdown().await;
            let attempts = audit.attempts();
            let parent = fixture.open_with_target(receiver.target(&audit, false));
            parent.tool.restore_children().await.unwrap();
            assert_eq!(
                audit.attempts(),
                attempts,
                "cursor/source reconstruction survives another reopen"
            );
            assert_eq!(committed(&parent), saved);
            assert_eq!(
                fixture.calls(),
                2,
                "neither the child input nor its Tool/model are replayed"
            );
            assert_eq!(std::fs::read_to_string(effect).unwrap(), "effect\n");
            assert_eq!(receiver.notification_count(&source), 1);
            parent.shutdown().await;
            receiver.close().await;
        }
    })
    .await
    .expect("terminal-source recovery must finish without polling or sleeps");
}
