//! Discovery component coverage with real metadata/Session stores and retention
//! ledger. Cold Runtime/head-repair integration lives in worker_backend tests.
use super::*;
use session_store::{WorkerActiveSegmentRef, WorkerMetadata, WorkerSessionStore};

fn pending(root: &Path, workspace: Option<&str>) -> (PathBuf, session_store::SessionId) {
    let worker = WorkerId::now_v7();
    let aggregate = root.join("workers").join(worker.to_string());
    let session = session_store::new_session_id();
    // No source ever existed; do not manufacture a pending state by deleting a
    // committed manifest or rolling an active pointer backwards.
    WorkerSessionStore::new(aggregate.join("session")).unwrap();
    let mut metadata = WorkerMetadata::new(
        format!("worker-runtime-{worker}"),
        Some(WorkerActiveSegmentRef::pending_segment(session)),
    );
    metadata.workspace_id = workspace.map(str::to_owned);
    tests::write_json(&aggregate.join("metadata.json"), &metadata);
    tests::write_json(
        &aggregate.join("worker.json"),
        &serde_json::json!({
            "workspace_id": workspace,
        }),
    );
    (aggregate, session)
}

pub(super) fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    collect_files(root, "test snapshot")
        .unwrap()
        .into_iter()
        .map(|(relative, path)| (relative, fs::read(path).unwrap()))
        .collect()
}

#[test]
fn pending_discovery_proves_owner_and_empty_primary_without_publishing_inventory() {
    for workspace in [None, Some("workspace-a")] {
        let root = tempfile::tempdir().unwrap();
        let (aggregate, session) = pending(root.path(), workspace);
        let before = snapshot(&aggregate);
        assert!(!sessions_require_migration(root.path()).unwrap());
        migrate_staged_sessions(root.path()).unwrap();
        assert_eq!(snapshot(&aggregate), before);
        assert!(!aggregate.join("session/session.json").exists());
        assert_eq!(aggregate_session_id(&aggregate).unwrap(), Some(session));
        assert_eq!(
            unmaterialized_session(&aggregate, "workspace-a").unwrap(),
            workspace.map(|_| session)
        );
        let worker: WorkerId = aggregate
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let provider = FsWorkerRetentionProvider::new(root.path());
        if workspace.is_none() {
            assert!(
                provider
                    .inventory("workspace-a", "runtime-a", worker)
                    .is_err()
            );
        }
    }
}

#[test]
fn pending_discovery_rejects_head_material_mismatched_owner_and_unknown_external() {
    for workspace in [None, Some("workspace-a")] {
        for case in [
            "active_head",
            "segment",
            "unknown_file",
            "owner",
            "external",
        ] {
            let root = tempfile::tempdir().unwrap();
            let (aggregate, _) = pending(root.path(), workspace);
            match case {
                "active_head" => {
                    let mut metadata: WorkerMetadata =
                        read_json(&aggregate.join("metadata.json"), "test").unwrap();
                    metadata.active.as_mut().unwrap().segment_id =
                        Some(session_store::new_segment_id());
                    tests::write_json(&aggregate.join("metadata.json"), &metadata);
                }
                "segment" => {
                    fs::create_dir_all(aggregate.join("session/segments")).unwrap();
                    fs::write(
                        aggregate.join("session/segments/unknown.jsonl"),
                        b"retained",
                    )
                    .unwrap();
                }
                "unknown_file" => {
                    fs::write(aggregate.join("session/unknown"), b"retained").unwrap()
                }
                "owner" => tests::write_json(
                    &aggregate.join("worker.json"),
                    &serde_json::json!({"workspace_id": "other-workspace"}),
                ),
                "external" => {
                    fs::create_dir_all(aggregate.join("external/unknown")).unwrap();
                    fs::write(aggregate.join("external/unknown/private"), b"retained").unwrap();
                }
                _ => unreachable!(),
            }
            let before = snapshot(&aggregate);
            assert!(
                sessions_require_migration(root.path()).is_err(),
                "{workspace:?}/{case}"
            );
            assert!(
                migrate_staged_sessions(root.path()).is_err(),
                "{workspace:?}/{case}"
            );
            assert_eq!(snapshot(&aggregate), before, "{workspace:?}/{case}");
        }
    }
}

#[test]
fn pending_discovery_cannot_revive_erasure_or_turn_a_pin_into_source_or_delete_permission() {
    use session_store::retention::{SessionDeletionIntent, SessionRetentionPin};
    for workspace in [None, Some("workspace-a")] {
        let root = tempfile::tempdir().unwrap();
        let (aggregate, session) = pending(root.path(), workspace);
        let retention = runtime_session_retention(root.path());
        let pin = SessionRetentionPin(uuid::Uuid::now_v7());
        assert!(matches!(retention.pin(session, pin.clone(), || Ok(false)),
            Err(session_store::StoreError::SessionSourceMissing(id)) if id == session));
        retention
            .retain_before_publication(session, pin.clone())
            .unwrap();
        let before = snapshot(&aggregate);
        assert!(!sessions_require_migration(root.path()).unwrap());
        migrate_staged_sessions(root.path()).unwrap();
        assert_eq!(retention.pins(session).unwrap(), vec![pin.clone()]);
        assert!(
            matches!(retention.delete(session, SessionDeletionIntent::Ordinary, || -> Result<(), session_store::StoreError> {
            panic!("discovery must not release the pending Session's pin")
        }), Err(session_store::StoreError::SessionPinned(id)) if id == session)
        );
        assert_eq!(snapshot(&aggregate), before);
        retention.release(session, pin).unwrap();
        retention
            .delete(session, SessionDeletionIntent::ErasePermanently, || Ok(()))
            .unwrap();
        assert!(!sessions_require_migration(root.path()).unwrap());
        migrate_staged_sessions(root.path()).unwrap();
        assert!(
            matches!(retention.ensure_live(session), Err(session_store::StoreError::SessionErased(id)) if id == session)
        );
        assert_eq!(snapshot(&aggregate), before);
    }
}
