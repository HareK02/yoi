//! Runtime observation -> read-only Local provider, with only the blocking opener
//! gated to prove removal exclusion. No Worker or repository credential fixture.
#![cfg(target_os = "linux")]
use super::*;
use crate::execution::{
    WorkerExecutionBackend, WorkerExecutionResult, WorkerExecutionSpawnRequest,
    WorkerExecutionSpawnResult,
};
use crate::identity::WorkerRef;
use crate::interaction::WorkerInput;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use workdir::{LocalWorkdirSession, Workdir, WorkdirSessionCapabilities, WorkdirSessionHandle};

struct Backend {
    root: std::path::PathBuf,
    calls: AtomicUsize,
    gate: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
}
impl WorkerExecutionBackend for Backend {
    fn backend_id(&self) -> &str {
        "capacity-only"
    }
    fn spawn_worker(&self, _: WorkerExecutionSpawnRequest) -> WorkerExecutionSpawnResult {
        panic!("observation must not create/restore a Worker")
    }
    fn dispatch_input(&self, _: &WorkerRef, _: WorkerInput) -> WorkerExecutionResult {
        panic!("observation must not dispatch Worker input")
    }
    fn open_workdir_session(
        &self,
        _: &str,
    ) -> Result<WorkdirSessionHandle, crate::working_directory::WorkingDirectoryDiagnostic> {
        panic!("ordinary credential-bearing opener must not run")
    }
    fn open_workdir_observation_session(
        &self,
        id: &str,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some((entered, release)) = self.gate.lock().unwrap().take() {
            entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        Ok(Arc::new(LocalWorkdirSession::materialized_bound(
            Workdir::new(id),
            self.root.clone(),
            self.root.clone(),
            manifest::SharedScope::new(
                manifest::Scope::from_config(&manifest::ScopeConfig {
                    allow: vec![manifest::ScopeRule {
                        target: self.root.clone(),
                        permission: manifest::Permission::Read,
                        recursive: true,
                        symlink_policy: manifest::SymlinkPolicy::Resolved,
                    }],
                    deny: vec![],
                })
                .unwrap(),
            ),
            WorkdirSessionCapabilities::READ_ONLY,
        )))
    }
}
fn request() -> FilesystemCapacityRequest {
    FilesystemCapacityRequest {
        path: workdir::WorkdirPath::root(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observation_uses_readonly_opener_retains_removal_reservation_and_never_creates_workers() {
    let root = tempfile::tempdir().unwrap();
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let backend = Arc::new(Backend {
        root: root.path().into(),
        calls: AtomicUsize::new(0),
        gate: Mutex::new(Some((entered, gate))),
    });
    let runtime =
        Runtime::with_execution_backend(crate::RuntimeOptions::default(), backend.clone()).unwrap();
    let owner = RuntimeWorkspaceScope::new("workspace-a", "server-a");
    runtime
        .lock()
        .unwrap()
        .ensure_workspace_owner(&owner, true)
        .unwrap();
    let observer = runtime.clone();
    let owner_clone = owner.clone();
    let task = tokio::spawn(async move {
        observer
            .working_directory_filesystem_capacity_scoped(&owner_clone, "capacity-id", request())
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(runtime.cleanup_working_directory("capacity-id"), Err(crate::error::RuntimeError::WorkingDirectory(ref e)) if e.code == "working_directory_cleanup_resource_busy")
    );
    assert!(runtime.list_workers_scoped(&owner).unwrap().is_empty());
    release.send(()).unwrap();
    let capacity = task.await.unwrap().unwrap();
    assert!(capacity.total_bytes.get() > 0);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert!(runtime.list_workers_scoped(&owner).unwrap().is_empty());
    assert!(
        !matches!(runtime.cleanup_working_directory("capacity-id"), Err(crate::error::RuntimeError::WorkingDirectory(ref e)) if e.code == "working_directory_cleanup_resource_busy")
    );
    let wrong_owner = RuntimeWorkspaceScope::new("workspace-a", "different-server");
    let error = runtime
        .working_directory_filesystem_capacity_scoped(&wrong_owner, "capacity-id", request())
        .await
        .unwrap_err();
    assert_eq!(
        error.failure_reason(),
        Some(WorkdirFailureReason::RuntimeOwnerMismatch)
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}
