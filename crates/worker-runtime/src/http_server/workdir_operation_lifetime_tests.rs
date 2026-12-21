//! Integration boundary: authenticated Runtime HTTP sessions, the production Profile
//! factory, Git materializer, and Local provider. No occupancy or resource owner is faked;
//! no Worker/model is launched. Git and command execution use isolated temporary roots.
//! Run in the ordinary HTTP-enabled lib suite on Linux (mount-safe cleanup and FIFO gate).

#![cfg(target_os = "linux")]

use super::*;
use crate::RuntimeOptions;
use crate::catalog::{
    MaterializerKind, RepositorySelector, WorkingDirectoryRepository, WorkingDirectoryStatusKind,
};
use crate::worker_backend::{ProfileRuntimeWorkerFactory, WorkerRuntimeExecutionBackend};
use crate::working_directory::{RuntimeGitMaterializer, WorkingDirectoryMaterializer};
use axum::body::to_bytes;
use std::future::Future;
use std::path::Path;
use tower::ServiceExt;
use workdir::{StatRequest, WorkdirPath};

struct Fixture {
    router: Router,
    runtime: Runtime,
    session_path: String,
    working_directory_id: String,
    checkout: PathBuf,
    root: tempfile::TempDir,
}

impl Fixture {
    async fn new(profile_policy: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        git(&source, &["init"]);
        git(&source, &["config", "user.email", "test@example.invalid"]);
        git(&source, &["config", "user.name", "Yoi Test"]);
        std::fs::write(source.join("README.md"), "clean\n").unwrap();
        git(&source, &["add", "README.md"]);
        git(&source, &["commit", "-m", "init"]);
        let materializer = RuntimeGitMaterializer::new(root.path().join("workdirs"))
            .with_command_host(workdir::CommandHost::unconfined());
        let binding = materializer
            .create(&WorkingDirectoryRequest {
                repository: WorkingDirectoryRepository {
                    id: "repo".into(),
                    provider: "git".into(),
                    source: server_api::RepositorySource {
                        kind: server_api::RepositorySourceKind::LocalPath,
                        uri: source.display().to_string(),
                    },
                    source_fingerprint: "sha256:test".into(),
                    selector: Some(RepositorySelector::from("HEAD")),
                },
                display_name: None,
                materializer: MaterializerKind::RuntimeGitClone,
                backend_workdir_id: None,
                materialization: None,
            })
            .unwrap();
        let working_directory_id = binding.working_directory.id.clone();
        let checkout = binding.root().to_owned();
        drop(binding);
        let factory = ProfileRuntimeWorkerFactory::new(root.path().join("workers"))
            .with_runtime_store_dir(root.path().join("runtime"));
        let backend = WorkerRuntimeExecutionBackend::new(factory)
            .unwrap()
            .with_working_directory_materializer(materializer);
        let runtime =
            Runtime::with_execution_backend(RuntimeOptions::default(), Arc::new(backend)).unwrap();
        let router = runtime_http_router(runtime.clone(), "lifetime-token".into());
        let mut open = OpenWorkdirSessionRequest::default();
        if profile_policy {
            open.source_policy = Some(workdir::http::ProviderWorkdirSourcePolicy {
                authority_id: "lifetime-test-profile".into(),
                allow: vec![workdir::WorkdirToolScopeRule {
                    target: WorkdirPath::root(),
                    permission: workdir::WorkdirToolScopePermission::Write,
                    recursive: true,
                    symlink_policy: Default::default(),
                }],
                deny: vec![],
                capabilities: workdir::WorkdirSessionCapabilities::ALL,
            });
        }
        let response = bounded(router.clone().oneshot(request(
            "POST",
            &format!("/v1/working-directories/{working_directory_id}/sessions"),
            &serde_json::to_string(&open).unwrap(),
        )))
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let opened: OpenWorkdirSessionResponse = decode(response).await;
        assert_eq!(opened.workdir_id.as_str(), working_directory_id);
        Self {
            router,
            runtime,
            session_path: format!("/v1/workdir-sessions/{}", opened.session_id.as_str()),
            working_directory_id,
            checkout,
            root,
        }
    }

    async fn response(&self, operation: WorkdirSessionOperation) -> Response {
        let body = serde_json::to_string(&WorkdirSessionOperationRequest {
            operation_ref: None,
            operation,
        })
        .unwrap();
        bounded(self.router.clone().oneshot(request(
            "POST",
            &format!("{}/operations", self.session_path),
            &body,
        )))
        .await
        .unwrap()
    }

    async fn operation(&self, operation: WorkdirSessionOperation) -> WorkdirSessionOperationResult {
        let response = self.response(operation).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), 256 * 1024).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice(&body).unwrap()
    }

    fn cleanup(&self) {
        let result = self
            .runtime
            .cleanup_working_directory(&self.working_directory_id)
            .expect("idle HTTP session must not prevent materializer cleanup");
        assert_eq!(result.summary.status, WorkingDirectoryStatusKind::NotFound);
        assert!(
            !self.checkout.exists(),
            "cleanup must remove the real checkout"
        );
    }

    async fn assert_stale_stat_rejected(&self) {
        let response = self.response(stat()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let error: WorkdirTransportError = decode(response).await;
        assert_eq!(error.code, WorkdirTransportErrorCode::NotFound);
        assert_eq!(
            error.failure_reason,
            Some(workdir::WorkdirFailureReason::WorkingDirectoryNotFound),
        );
    }
}

fn git(path: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn request(method: &str, path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer lifetime-token")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(10), future)
        .await
        .expect("HTTP operation lifetime probe must not hang")
}

async fn decode<T: serde::de::DeserializeOwned>(response: Response) -> T {
    serde_json::from_slice(&to_bytes(response.into_body(), 256 * 1024).await.unwrap()).unwrap()
}

fn stat() -> WorkdirSessionOperation {
    WorkdirSessionOperation::Stat(StatRequest {
        path: WorkdirPath::new("README.md").unwrap(),
    })
}

#[tokio::test(flavor = "current_thread")]
async fn idle_http_session_allows_cleanup_and_rejects_stale_filesystem_use_without_delete() {
    // Both factory entry points must pass passive bindings to the Local provider.
    for profile_policy in [false, true] {
        let fixture = Fixture::new(profile_policy).await;
        assert!(matches!(
            fixture.operation(stat()).await,
            WorkdirSessionOperationResult::Stat(_)
        ));
        fixture.cleanup();
        fixture.assert_stale_stat_rejected().await;
        // Deliberately no DELETE: cleanup must not depend on client cooperation.
    }
}

struct CommandGate {
    file: std::fs::File,
    path: PathBuf,
}

impl CommandGate {
    fn new(root: &Path) -> Self {
        use std::os::unix::ffi::OsStrExt;
        let path = root.join("command-release.fifo");
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is NUL-terminated and remains valid for this call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // Linux permits a read/write FIFO opener without a peer. Holding this
        // descriptor makes release nonblocking, including assertion-unwind cleanup.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        Self { file, path }
    }

    fn release(&mut self) {
        use std::io::Write;
        self.file.write_all(b"go\n").unwrap();
    }
}

impl Drop for CommandGate {
    fn drop(&mut self) {
        use std::io::Write;
        let _ = self.file.write_all(b"go\n");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn running_http_command_blocks_cleanup_but_completion_releases_live_session_with_output() {
    let fixture = Fixture::new(false).await;
    let mut gate = CommandGate::new(fixture.root.path());
    let quoted_fifo = format!("'{}'", gate.path.to_string_lossy().replace('\'', "'\\''"));
    let command = workdir::CommandRequest {
        start_id: uuid::Uuid::now_v7().to_string(),
        command: format!(
            "printf 'running\\n'; IFS= read -r release < {quoted_fifo}; printf 'finished\\n'"
        ),
        timeout_secs: 10,
        transport_byte_budget: workdir::MAX_COMMAND_TRANSPORT_BYTES,
        cwd: WorkdirPath::root(),
        tool_call_id: None,
    };
    let WorkdirSessionOperationResult::CommandStart(handle) = fixture
        .operation(WorkdirSessionOperation::CommandStart(command))
        .await
    else {
        panic!("expected command handle");
    };
    let mut cursor = 0;
    let mut running = Vec::new();
    bounded(async {
        while !running.ends_with(b"running\n") {
            let WorkdirSessionOperationResult::CommandOutput(page) = fixture
                .operation(WorkdirSessionOperation::CommandOutput(
                    workdir::CommandOutputRequest {
                        handle: handle.clone(),
                        cursor,
                        limit: workdir::MAX_COMMAND_READ_BYTES,
                        wait: true,
                    },
                ))
                .await
            else {
                panic!("expected readiness output");
            };
            assert!(page.terminal.is_none(), "command must wait on its FIFO");
            for chunk in page.chunks {
                running.extend(chunk.bytes);
            }
            cursor = page.next_cursor;
        }
    })
    .await;
    assert_eq!(
        fixture
            .operation(WorkdirSessionOperation::CommandStatus(handle.clone()))
            .await,
        WorkdirSessionOperationResult::CommandStatus(workdir::CommandStatus::Running)
    );
    let error = fixture
        .runtime
        .cleanup_working_directory(&fixture.working_directory_id)
        .expect_err("the real command supervisor must retain materializer occupancy");
    assert!(
        matches!(error, RuntimeError::WorkingDirectory(ref d)
            if d.code == "working_directory_cleanup_resource_busy"),
        "{error:?}"
    );
    assert!(fixture.checkout.exists());
    gate.release();

    let (last_request, last_page, finished) = bounded(async {
        let mut finished = Vec::new();
        loop {
            let request = workdir::CommandOutputRequest {
                handle: handle.clone(),
                cursor,
                limit: workdir::MAX_COMMAND_READ_BYTES,
                wait: true,
            };
            let WorkdirSessionOperationResult::CommandOutput(page) = fixture
                .operation(WorkdirSessionOperation::CommandOutput(request.clone()))
                .await
            else {
                panic!("expected terminal output");
            };
            for chunk in &page.chunks {
                finished.extend_from_slice(&chunk.bytes);
            }
            cursor = page.next_cursor;
            if let Some(terminal) = &page.terminal {
                assert_eq!(terminal.status, workdir::CommandStatus::Completed);
                assert_eq!(terminal.exit_code, Some(0));
                break (request, page, finished);
            }
        }
    })
    .await;
    assert_eq!(finished, b"finished\n");
    fixture.cleanup();
    // The same HTTP handle still serves retained output/status after its tree is gone.
    assert_eq!(
        fixture
            .operation(WorkdirSessionOperation::CommandOutput(last_request))
            .await,
        WorkdirSessionOperationResult::CommandOutput(last_page)
    );
    assert_eq!(
        fixture
            .operation(WorkdirSessionOperation::CommandStatus(handle))
            .await,
        WorkdirSessionOperationResult::CommandStatus(workdir::CommandStatus::Completed)
    );
    fixture.assert_stale_stat_rejected().await;
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_discard_routes_through_authenticated_runtime_and_real_materializer() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new(false).await;
    let record = fixture
        .checkout
        .parent()
        .unwrap()
        .join("materialization.json");
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    // Reconstruct the old on-disk partial state; do not call the implementation
    // to set up the condition this HTTP entry is expected to resolve.
    value["working_directory"]["status"] = "cleanup_pending".into();
    std::fs::write(&record, serde_json::to_vec(&value).unwrap()).unwrap();
    std::fs::remove_dir_all(fixture.checkout.join(".git")).unwrap();
    std::fs::remove_file(fixture.checkout.join("README.md")).unwrap();
    let generated = fixture.checkout.join("target/generated");
    std::fs::create_dir_all(&generated).unwrap();
    std::fs::write(generated.join("residue"), "test output").unwrap();
    std::fs::set_permissions(&generated, std::fs::Permissions::from_mode(0o500)).unwrap();
    let path = format!("/v1/working-directories/{}", fixture.working_directory_id);
    let ordinary = bounded(fixture.router.clone().oneshot(request("DELETE", &path, "")))
        .await
        .unwrap();
    assert_eq!(ordinary.status(), StatusCode::CONFLICT);
    assert!(generated.join("residue").exists());
    let confirmed_path = format!("{path}?discard_partial=true");
    let mut denied = request("DELETE", &confirmed_path, "");
    denied.headers_mut().remove("authorization");
    let denied = bounded(fixture.router.clone().oneshot(denied))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert!(generated.join("residue").exists());
    let confirmed = bounded(
        fixture
            .router
            .clone()
            .oneshot(request("DELETE", &confirmed_path, "")),
    )
    .await
    .unwrap();
    let status = confirmed.status();
    let body = to_bytes(confirmed.into_body(), 256 * 1024).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let removed: RuntimeHttpWorkingDirectoryResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        removed.working_directory.summary.status,
        WorkingDirectoryStatusKind::NotFound
    );
    assert!(!record.exists());
    assert!(!fixture.checkout.exists());
}
