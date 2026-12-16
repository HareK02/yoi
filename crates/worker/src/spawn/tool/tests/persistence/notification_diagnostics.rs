//! Observe the production callback and restore paths with isolated Feature stores.
//! Only the model and parent transport are replaced. Inspect existing evidence;
//! never invoke delivery to find out whether the parent accepted a source.
use super::*;
use sha2::{Digest, Sha256};

struct Warnings {
    file: std::fs::File,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Warnings {
    fn capture() -> Self {
        let file = tempfile::tempfile().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(file.try_clone().unwrap())
            .finish();
        Self {
            file,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    fn only(self) -> Value {
        let mut records = self.read();
        assert_eq!(records.len(), 1);
        records.pop().unwrap()
    }

    fn read(mut self) -> Vec<Value> {
        use std::io::{Read, Seek};
        self.file.rewind().unwrap();
        let mut text = String::new();
        self.file.read_to_string(&mut text).unwrap();
        text.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["fields"].take())
            .filter(|fields| {
                fields["message"] == "SubWorker lifecycle notification reconciliation failed"
            })
            .collect()
    }
}

async fn registered(parent: ParentGeneration, operation: &str) -> (uuid::Uuid, String) {
    *parent.tool.creation_fault.lock().unwrap() = Some(CreationCheckpoint::Registered);
    let error = parent.spawn(operation, true).await.unwrap_err();
    assert!(error.to_string().contains("injected creation checkpoint"));
    let id = parent.persistence.get("child").unwrap().unwrap().id;
    let active = parent
        .persistence
        .read_child_metadata(id)
        .unwrap()
        .active
        .unwrap();
    parent.shutdown().await;
    (id, active.session_id.to_string())
}

#[tokio::test]
async fn missing_cursor_source_keeps_restore_outcome_and_same_name_generations_distinct() {
    let fixture = PersistenceFixture::new();
    let old = registered(fixture.open(), "old").await;
    fixture.open().persistence.request_stop(old.0).unwrap();
    let new = registered(fixture.open(), "new").await;
    let audit = DeliveryAudit::new(&fixture);
    let parent = fixture.open_with_target(audit.recording_target(false));
    let cursor = "private-missing-cursor";
    for id in [old.0, new.0] {
        parent.persistence.mark_notified(id, cursor).unwrap();
    }
    let warnings = Warnings::capture();
    parent.tool.restore_children().await.unwrap();
    parent.tool.restore_children().await.unwrap();
    let records = warnings.read();
    assert_eq!(records.len(), 4);
    for (child, routes) in [
        (&old, ["Stopped", "Stopped"]),
        (&new, ["Restored", "Existing"]),
    ] {
        let mut found = records
            .iter()
            .filter(|r| r["child_id"] == child.0.to_string());
        for route in routes {
            let record = found.next().unwrap();
            assert_eq!(record["route"], route);
            assert_eq!(record["child_session_id"], child.1);
            assert_eq!(record["stage"], "CursorLookup");
            assert_eq!(record["acceptance"], "not_attempted");
            assert_eq!(record["cursor_sha256"], digest(cursor));
            assert!(!record.to_string().contains(cursor));
        }
        assert_eq!(
            notification_cursor(&parent.persistence, child.0).as_deref(),
            Some(cursor)
        );
    }
    assert!(parent.persistence.row(new.0).unwrap().last_error.is_none());
    assert_eq!(
        parent
            .registry
            .get_internal("child")
            .unwrap()
            .session
            .status(),
        WorkerStatus::Idle
    );
    assert!(audit.attempts().is_empty());
    assert_eq!(fixture.calls(), 0);
    parent.shutdown().await;
}

#[tokio::test]
async fn failed_restore_and_unreadable_source_are_independent() {
    let fixture = PersistenceFixture::new();
    let (id, session) = registered(fixture.open(), "before-revocation").await;
    fixture
        .sessions
        .detach(&workdir::WorkdirAttachmentAlias::new("checkout").unwrap())
        .await
        .unwrap();
    fixture.attach("replacement", WorkdirSessionCapabilities::ALL);
    let audit = DeliveryAudit::new(&fixture);
    let parent = fixture.open_with_target(audit.recording_target(false));
    let previous = notification_cursor(&parent.persistence, id);
    append_source(&parent, id, json!({"session_id": "private-invalid-source"}));
    let warnings = Warnings::capture();
    parent.tool.restore_children().await.unwrap();
    let record = warnings.only();
    assert_eq!(record["route"], "RestoreFailed");
    assert_eq!(record["stage"], "Sources");
    assert_eq!(record["acceptance"], "not_attempted");
    assert_eq!(record["child_session_id"], session);
    assert!(!record.to_string().contains("private-invalid-source"));
    let row = parent.persistence.row(id).unwrap();
    assert!(row.last_error.unwrap().contains("attachment identity"));
    assert_eq!(row.last_notified_source, previous);
    assert!(audit.attempts().is_empty());
    assert_eq!(fixture.calls(), 0);
    parent.shutdown().await;
}

fn append_source(parent: &ParentGeneration, id: uuid::Uuid, payload: Value) {
    let active = parent
        .persistence
        .read_child_metadata(id)
        .unwrap()
        .active
        .unwrap();
    parent
        .persistence
        .child_store(id, false)
        .unwrap()
        .append(
            active.session_id,
            active.segment_id.unwrap(),
            &LogEntry::Extension {
                ts: 10,
                domain: "internal_worker_lifecycle".into(),
                payload,
            },
        )
        .unwrap();
}

fn assert_receipt(receiver: &NotificationParent, session: &str, source: &str) {
    let entries = receiver
        .store
        .read_all(receiver.worker.session_id(), receiver.worker.segment_id())
        .unwrap();
    let state = session_store::collect_state(&entries);
    let (_, checkpoint) = state
        .extensions
        .iter()
        .rev()
        .find(|(domain, _)| domain == "worker.pending_activations.v1")
        .unwrap();
    let receipts = checkpoint["notification_receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(
        receipts[0]["source_namespace"],
        format!("sub_worker:{session}")
    );
    assert_eq!(receipts[0]["notification_request_id"], source);
}

#[tokio::test]
async fn live_lost_reply_is_unconfirmed_despite_saved_receipt() {
    let fixture = PersistenceFixture::new();
    let audit = DeliveryAudit::new(&fixture);
    let receiver = NotificationParent::open(&fixture, &ModelAudit::default(), false).await;
    let parent = fixture.open_with_target(receiver.target(&audit, true));
    let warnings = Warnings::capture();
    // The shutdown callback is the sole producer; no input is admitted.
    let (id, _) = registered(parent, "lost-reply").await;
    let record = warnings.only();
    let parent = fixture.open();
    let sources = lifecycle_sources(&parent.persistence, id);
    assert_eq!(sources.len(), 1);
    let event = &sources[0];
    assert_eq!(record["route"], "Live");
    assert_eq!(record["stage"], "ParentAcceptance");
    assert_eq!(record["acceptance"], "unconfirmed");
    assert_eq!(record["child_session_id"], event.session_id);
    assert_eq!(record["source_sha256"], digest(&event.source_id));
    assert!(!record.to_string().contains(&event.source_id));
    assert_receipt(&receiver, &event.session_id, &event.source_id);
    assert_eq!(notification_cursor(&parent.persistence, id), None);
    assert_eq!(audit.attempts().len(), 1);
    assert_eq!(fixture.calls(), 0);
    parent.shutdown().await;
}

fn digest(value: &str) -> String {
    Sha256::digest(value)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[tokio::test]
async fn cursor_write_failure_retains_confirmed_parent_acceptance() {
    let fixture = PersistenceFixture::new();
    let (id, session) = registered(fixture.open(), "before-stop").await;
    let audit = DeliveryAudit::new(&fixture);
    let receiver = NotificationParent::open(&fixture, &ModelAudit::default(), false).await;
    let ParentNotificationTarget::Durable(accept) = receiver.target(&audit, false) else {
        unreachable!()
    };
    let registry = fixture.namespace().join("registry.json");
    let path = registry.clone();
    let parent =
        fixture.open_with_target(ParentNotificationTarget::Durable(Arc::new(move |method| {
            accept(method)?;
            // Only the real cursor publication fails, after admission returned.
            std::fs::rename(&path, path.with_extension("held"))?;
            std::fs::create_dir(&path)
        })));
    let previous = notification_cursor(&parent.persistence, id).unwrap();
    let source = "private-source";
    append_source(
        &parent,
        id,
        json!({"session_id":session,"source_id":source,"input_id":"private-input", "timestamp_ms":10,"fact":"RunFinished","source_recorded":true}),
    );
    parent.persistence.request_stop(id).unwrap();
    let warnings = Warnings::capture();
    parent.tool.restore_children().await.unwrap();
    let record = warnings.only();
    assert_eq!(record["route"], "Stopped");
    assert_eq!(record["stage"], "CursorSave");
    assert_eq!(record["acceptance"], "confirmed");
    assert_eq!(record["child_id"], id.to_string());
    assert_eq!(record["child_session_id"], session);
    assert_eq!(record["source_sha256"], digest(source));
    assert_eq!(record["cursor_sha256"], digest(&previous));
    assert!(!record.to_string().contains("private-"));
    std::fs::remove_dir(&registry).unwrap();
    std::fs::rename(registry.with_extension("held"), &registry).unwrap();
    assert_eq!(
        lifecycle_sources(&parent.persistence, id)
            .last()
            .unwrap()
            .source_id,
        source
    );
    assert_receipt(&receiver, &session, source);
    assert_eq!(notification_cursor(&parent.persistence, id), Some(previous));
    assert_eq!(audit.attempts().len(), 1);
    assert_eq!(fixture.calls(), 0);
    parent.shutdown().await;
}
