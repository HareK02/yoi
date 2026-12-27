//! Legacy operation files are inert. Current originals and Subject ownership survive reopen.
use super::tests::write_json;
use super::*;
use crate::execution::*;
use crate::identity::WorkerRef;
use crate::interaction::WorkerInput;
use crate::{FsRuntimeStoreOptions, Runtime, RuntimeWorkspaceScope};
use serde_json::{Value, json};
use session_store::Store;
use std::sync::Arc;

const LEGACY_SUCCESS: &str = include_str!("fixtures/legacy-removal-success.json");

struct NoHistoricalStop;

impl WorkerExecutionBackend for NoHistoricalStop {
    fn backend_id(&self) -> &str {
        "legacy-removal-fixture"
    }
    fn preflight_subject_delete_worker(
        &self,
        _: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        Ok(())
    }
    fn fence_subject_delete_worker(
        &self,
        _: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        Ok(())
    }
    fn confirm_subject_delete_worker_absent(
        &self,
        _: &runtime_api::SubjectDeleteWorkerRequest,
    ) -> Result<(), String> {
        Ok(())
    }
    fn spawn_worker(&self, _: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
        panic!("must not recreate a removed Worker")
    }
    fn dispatch_input(&self, _: &WorkerRef, _: WorkerInput) -> WorkerExecutionResult {
        panic!("must not dispatch to a removed Worker")
    }
    fn stop_worker_operation(&self, _: WorkerExecutionStopRequest) -> WorkerExecutionResult {
        panic!("settled state must not issue Stop")
    }
    fn subject_delete_worker_stop(
        &self,
        _: &runtime_api::SubjectDeleteWorkerRequest,
        _: WorkerExecutionStopRequest,
        _: Option<&WorkerExecutionTermination>,
    ) -> Result<WorkerExecutionResult, String> {
        panic!("settled state must not reconcile Stop")
    }
    fn reconcile_termination_receipt(
        &self,
        _: &WorkerRef,
        _: &WorkerExecutionTermination,
    ) -> Result<Option<WorkerExecutionTermination>, String> {
        panic!("completed removal must not re-attest historical Stop")
    }
}

fn old_receipt(
    root: &Path,
    index: u8,
    disposition: SessionDisposition,
) -> (
    WorkerRetentionExecutionRequest,
    runtime_api::SubjectDeleteWorkerRequest,
) {
    let mut wire: Value = serde_json::from_str(LEGACY_SUCCESS).unwrap();
    let worker: WorkerId = format!("00000000-0000-7000-8000-{index:012}")
        .parse()
        .unwrap();
    let operation = format!("legacy-removal-{index}");
    let fingerprint = format!("legacy-retention-fingerprint-{index}");
    let archive = format!("legacy-archive-{index}");
    for field in ["request", "result"] {
        wire[field]["worker_id"] = json!(worker);
        wire[field]["operation_id"] = json!(operation);
        wire[field]["input_fingerprint"] = json!(fingerprint);
        wire[field]["session_disposition"] = json!(disposition);
    }
    if disposition == SessionDisposition::Archive {
        wire["request"]["archive_id"] = json!(archive);
        let manifest = &mut wire["result"]["archive"];
        manifest["source_worker_id"] = json!(worker);
        manifest["operation_id"] = json!(operation);
        manifest["input_fingerprint"] = json!(fingerprint);
        manifest["archive_id"] = json!(archive);
        let archive_root = root.join("archives/workers").join(&archive);
        let session: session_store::SessionId = format!("10000000-0000-4000-8000-{index:012}")
            .parse()
            .unwrap();
        let store = session_store::WorkerSessionStore::new(archive_root.join("session")).unwrap();
        store
            .create_segment(
                session,
                session_store::new_segment_id(),
                &[session_store::LogEntry::AnnotatedSegmentStart {
                    ts: 1,
                    session_id: session,
                    system_prompt: None,
                    config: Default::default(),
                    history: vec![],
                    forked_from: None,
                    compacted_from: None,
                }],
            )
            .unwrap();
        manifest["source_session_id"] = json!(session);
        let (bytes, count) = file_summary(
            &collect_files(&archive_root.join("session"), "fixture archive").unwrap(),
            "fixture archive",
        )
        .unwrap();
        manifest["content_bytes"] = json!(bytes);
        manifest["content_file_count"] = json!(count);
        write_json(&archive_root.join("manifest.json"), manifest);
    } else {
        wire["request"]["archive_id"] = Value::Null;
        wire["result"]["archive"] = Value::Null;
    }
    let request: WorkerRetentionExecutionRequest =
        serde_json::from_value(wire["request"].clone()).unwrap();
    write_json(
        &root
            .join("retention/operations")
            .join(format!("{operation}.json")),
        &wire,
    );
    let deletion = runtime_api::SubjectDeleteWorkerRequest {
        workspace_id: request.workspace_id.clone(),
        worker_id: worker,
        create_fingerprint: format!("original-allocation-{index}"),
        operation_id: format!("subject-delete-{index}"),
    };
    (request, deletion)
}

fn read_value(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn legacy_operation_files_do_not_control_absence_or_subject_ownership() {
    let root = tempfile::tempdir().unwrap();
    let (stopped, _, _) = super::runtime_v5_tests::runtime_fixture(root.path(), 21);
    let mut saved = read_value(&root.path().join("runtime.json"));
    let mut children = Vec::new();
    for index in 1..=4 {
        let (request, deletion) = old_receipt(
            root.path(),
            index,
            if index == 3 {
                SessionDisposition::Purge
            } else {
                SessionDisposition::Archive
            },
        );
        let path = root
            .path()
            .join("retention/operations")
            .join(format!("{}.json", request.operation_id));
        match index {
            1 => fs::remove_file(&path).unwrap(),
            2 => fs::write(&path, b"invalid").unwrap(),
            3 => {
                let mut wire = read_value(&path);
                wire["result"]["source_removed"] = json!(false);
                write_json(&path, &wire);
            }
            _ => (),
        }
        let mut fence = json!({"request": deletion, "response": null});
        if index == 4 {
            fence["canonical_removal"] = json!({"request": request, "receipt_sha256": "legacy"});
        }
        saved["subject_delete_worker_fences"][deletion.worker_id.to_string()] = fence;
        children.push((request, deletion, path.clone(), fs::read(&path).ok()));
    }
    write_json(&root.path().join("runtime.json"), &saved);
    let options = FsRuntimeStoreOptions::new(root.path()).with_runtime_id("runtime-a");
    let scope = RuntimeWorkspaceScope::new("workspace-a", "owner-a");
    for _ in 0..2 {
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(NoHistoricalStop),
        )
        .unwrap();
        runtime.bind_runtime_identity("runtime-a").unwrap();
        let stopped_deletion = runtime_api::SubjectDeleteWorkerRequest {
            workspace_id: "workspace-a".into(),
            worker_id: stopped,
            create_fingerprint: "runtime-v5-fixture".into(),
            operation_id: "delete-old-stopped".into(),
        };
        assert!(
            !runtime
                .subject_delete_worker_scoped(&scope, stopped_deletion)
                .unwrap()
                .originals_absent
        );
        for (request, deletion, path, before) in &children {
            let observed = runtime
                .reconcile_completed_worker_retention_scoped(&scope, request)
                .unwrap()
                .unwrap();
            assert!(observed.source_removed);
            assert_eq!(
                observed.archive.as_ref().map(|m| &m.archive_id),
                request.archive_id.as_ref()
            );
            let response = runtime
                .subject_delete_worker_scoped(&scope, deletion.clone())
                .unwrap();
            assert!(response.originals_absent);
            assert_eq!(fs::read(path).ok().as_ref(), before.as_ref());
            let mut changed = deletion.clone();
            changed.create_fingerprint.push_str("-changed");
            assert!(
                runtime
                    .subject_delete_worker_scoped(&scope, changed)
                    .is_err()
            );
            assert!(
                runtime
                    .subject_delete_worker_scoped(
                        &RuntimeWorkspaceScope::new("workspace-b", "owner-a"),
                        deletion.clone()
                    )
                    .is_err()
            );
        }
    }
}

#[test]
fn not_started_subject_consumer_never_requests_shutdown_or_fabricates_stop() {
    let root = tempfile::tempdir().unwrap();
    let (worker, _, _) =
        super::runtime_v5_tests::runtime_fixture(root.path(), crate::fs_store::SCHEMA_VERSION);
    let path = root
        .path()
        .join("workers")
        .join(worker.to_string())
        .join("worker.json");
    let mut wire = read_value(&path);
    wire["execution_state"]["state"] = json!("not_started");
    wire["execution_state"]["execution"]["binding"] = Value::Null;
    write_json(&path, &wire);
    let options = FsRuntimeStoreOptions::new(root.path()).with_runtime_id("runtime-a");
    let scope = RuntimeWorkspaceScope::new("workspace-a", "owner-a");
    let deletion = runtime_api::SubjectDeleteWorkerRequest {
        workspace_id: "workspace-a".into(),
        worker_id: worker,
        create_fingerprint: "runtime-v5-fixture".into(),
        operation_id: "delete-not-started".into(),
    };
    for _ in 0..2 {
        let runtime = Runtime::with_fs_store_and_execution_backend(
            options.clone(),
            Arc::new(NoHistoricalStop),
        )
        .unwrap();
        assert!(
            !runtime
                .subject_delete_worker_scoped(&scope, deletion.clone())
                .unwrap()
                .originals_absent
        );
        assert!(
            runtime
                .execution_termination(&WorkerRef::new(worker))
                .unwrap()
                .is_none()
        );
        assert!(!root.path().join("retention/operations").exists());
    }
}
