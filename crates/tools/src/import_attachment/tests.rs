//! Consumer component tests use the real router and confined local write provider.
//! Only Session service responses and post-write transport/result faults are
//! controlled here. Full Session input binding is covered by Worker integration.
use super::*;
use crate::attachment::{AttachmentContent, AttachmentReadError, AttachmentReadService};
use tempfile::TempDir;
use workdir::{LocalWorkdirSession, WorkdirAttachmentAlias, WorkdirSession, WorkdirSessionHandle};

struct Original(Vec<u8>);
impl AttachmentReadService for Original {
    fn read(&self, _: &str) -> Result<AttachmentContent, AttachmentReadError> {
        Ok(AttachmentContent {
            media_type: "application/octet-stream".into(),
            bytes: self.0.clone(),
        })
    }
}
fn router(dir: &TempDir) -> Arc<WorkdirSessionRouter> {
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach(
            WorkdirAttachmentAlias::new("primary").unwrap(),
            Arc::new(LocalWorkdirSession::new(
                manifest::Scope::writable(dir.path()).unwrap(),
                dir.path().to_path_buf(),
            )),
        )
        .unwrap();
    router
}
fn input(path: &str) -> serde_json::Value {
    serde_json::json!({"artifact_id":"original", "target_workdir":"primary", "file_path":path})
}
fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[tokio::test]
async fn copy_preserves_bytes_requires_explicit_alias_and_never_clobbers_on_retry() {
    let dir = TempDir::new().unwrap();
    let router = router(&dir);
    let second = TempDir::new().unwrap();
    router
        .attach(
            WorkdirAttachmentAlias::new("other").unwrap(),
            Arc::new(LocalWorkdirSession::new(
                manifest::Scope::writable(second.path()).unwrap(),
                second.path().to_path_buf(),
            )),
        )
        .unwrap();
    let bytes = b"\0\xff\r\n\x80binary";
    let (meta, tool) = import_attachment_tool(router, Arc::new(Original(bytes.to_vec())))();
    assert_eq!(meta.name, "ImportAttachment");
    let validator = jsonschema::validator_for(&meta.input_schema).unwrap();
    let mut args = input("sub/copy.bin");
    let mut missing = args.clone();
    missing.as_object_mut().unwrap().remove("target_workdir");
    assert!(!validator.is_valid(&missing));
    assert!(
        tool.execute(&missing.to_string(), Default::default())
            .await
            .is_err()
    );
    args["target_workdir"] = "other".into();
    assert!(validator.is_valid(&args));
    let result = tool
        .execute(&args.to_string(), Default::default())
        .await
        .unwrap();
    let result: serde_json::Value =
        serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
    assert_eq!(result["sha256"], digest(bytes));
    assert_eq!(result["target_workdir"], "other");
    assert_eq!(
        std::fs::read(second.path().join("sub/copy.bin")).unwrap(),
        bytes
    );
    assert!(!dir.path().join("sub/copy.bin").exists());
    assert!(
        tool.execute(&args.to_string(), Default::default())
            .await
            .is_err()
    );
    std::fs::write(second.path().join("sub/copy.bin"), b"edited copy").unwrap();
    assert!(
        tool.execute(&args.to_string(), Default::default())
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read(second.path().join("sub/copy.bin")).unwrap(),
        b"edited copy"
    );
}

#[tokio::test]
async fn explicit_overwrite_is_fenced_by_the_exact_supplied_preimage_hash() {
    let dir = TempDir::new().unwrap();
    let (_, tool) = import_attachment_tool(router(&dir), Arc::new(Original(b"new".to_vec())))();
    std::fs::write(dir.path().join("existing"), b"old").unwrap();
    let mut args = input("existing");
    args["overwrite_expected_sha256"] = digest(b"old").into();
    tool.execute(&args.to_string(), Default::default())
        .await
        .unwrap();
    assert_eq!(std::fs::read(dir.path().join("existing")).unwrap(), b"new");
    // The same request cannot silently adopt the new preimage on exact retry.
    assert!(
        tool.execute(&args.to_string(), Default::default())
            .await
            .is_err()
    );
    std::fs::write(dir.path().join("existing"), b"other edit").unwrap();
    assert!(
        tool.execute(&args.to_string(), Default::default())
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read(dir.path().join("existing")).unwrap(),
        b"other edit"
    );
    args["file_path"] = "absent".into();
    assert!(
        tool.execute(&args.to_string(), Default::default())
            .await
            .is_err()
    );
    assert!(!dir.path().join("absent").exists());
    args["overwrite_expected_sha256"] = "broken".into();
    assert!(matches!(
        tool.execute(&args.to_string(), Default::default()).await,
        Err(ToolError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn scope_symlinks_and_closed_connections_cannot_redirect_import() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).unwrap();
    let router = router(&dir);
    let selected = router.resolve(Some("primary")).unwrap();
    let (_, tool) = import_attachment_tool(router.clone(), Arc::new(Original(b"bytes".to_vec())))();
    for path in ["../outside", "/absolute", "escape/file"] {
        assert!(
            tool.execute(&input(path).to_string(), Default::default())
                .await
                .is_err(),
            "{path}"
        );
    }
    assert!(!outside.path().join("file").exists());
    selected.session.close().await.unwrap();
    assert!(
        tool.execute(&input("copy").to_string(), Default::default())
            .await
            .is_err()
    );
    assert!(!dir.path().join("copy").exists());
}

struct Rejected;
impl AttachmentReadService for Rejected {
    fn read(&self, id: &str) -> Result<AttachmentContent, AttachmentReadError> {
        Err(match id {
            "foreign" => AttachmentReadError::NotReferenced,
            "missing" => AttachmentReadError::Missing,
            "corrupt" => AttachmentReadError::Corrupt,
            "denied" => AttachmentReadError::PermissionDenied("revoked".into()),
            "large" => AttachmentReadError::TooLarge,
            _ => AttachmentReadError::Unavailable("unavailable".into()),
        })
    }
}
#[tokio::test]
async fn source_errors_never_touch_existing_or_new_destinations() {
    let dir = TempDir::new().unwrap();
    let (_, tool) = import_attachment_tool(router(&dir), Arc::new(Rejected))();
    std::fs::write(dir.path().join("existing"), b"unchanged").unwrap();
    for id in [
        "foreign", "missing", "corrupt", "denied", "large", "offline",
    ] {
        let mut args = input("copy");
        args["artifact_id"] = id.into();
        assert!(
            tool.execute(&args.to_string(), Default::default())
                .await
                .is_err()
        );
        args["file_path"] = "existing".into();
        args["overwrite_expected_sha256"] = digest(b"unchanged").into();
        assert!(
            tool.execute(&args.to_string(), Default::default())
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(dir.path().join("existing")).unwrap(),
            b"unchanged"
        );
        assert!(!dir.path().join("copy").exists());
    }
}

struct PausedOriginal {
    started: tokio::sync::Notify,
    gate: (Mutex<bool>, std::sync::Condvar),
}
impl PausedOriginal {
    fn new() -> Self {
        Self {
            started: Default::default(),
            gate: (Mutex::new(false), Default::default()),
        }
    }
    fn release(&self) {
        *self.gate.0.lock().unwrap() = true;
        self.gate.1.notify_all();
    }
}
impl AttachmentReadService for PausedOriginal {
    fn read(&self, _: &str) -> Result<AttachmentContent, AttachmentReadError> {
        self.started.notify_one();
        let _guard = self
            .gate
            .1
            .wait_while(self.gate.0.lock().unwrap(), |released| !*released)
            .unwrap();
        Ok(AttachmentContent {
            media_type: "text/plain".into(),
            bytes: b"original".to_vec(),
        })
    }
}
#[tokio::test]
async fn cancel_during_read_prevents_write_and_releases_the_pipeline() {
    let dir = TempDir::new().unwrap();
    let reader = Arc::new(PausedOriginal::new());
    let (_, tool) = import_attachment_tool(router(&dir), reader.clone())();
    let ctx = ToolExecutionContext::new("read", "batch", 0);
    let execution = tokio::spawn({
        let tool = tool.clone();
        let ctx = ctx.clone();
        async move { tool.execute(&input("copy").to_string(), ctx).await }
    });
    reader.started.notified().await;
    tool.cancel_execution(&ctx).await.unwrap();
    reader.release();
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), execution)
            .await
            .unwrap()
            .unwrap(),
        Err(ToolError::Cancelled(_))
    ));
    assert!(!dir.path().join("copy").exists());
    tool.execute(
        &input("copy").to_string(),
        ToolExecutionContext::new("next", "batch", 1),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(dir.path().join("copy")).unwrap(), b"original");
}

#[tokio::test]
async fn revocation_during_source_read_does_not_reselect_a_replacement_alias() {
    let dir = TempDir::new().unwrap();
    let reader = Arc::new(PausedOriginal::new());
    let router = router(&dir);
    let (_, tool) = import_attachment_tool(router.clone(), reader.clone())();
    let execution = tokio::spawn(async move {
        tool.execute(&input("copy").to_string(), Default::default())
            .await
    });
    reader.started.notified().await;
    // Closing the selected session models a connection that expires during IO.
    router
        .resolve(Some("primary"))
        .unwrap()
        .session
        .close()
        .await
        .unwrap();
    reader.release();
    assert!(execution.await.unwrap().is_err());
    assert!(!dir.path().join("copy").exists());
}

#[derive(Debug)]
struct FaultyWrite {
    local: LocalWorkdirSession,
    short: bool,
}
#[async_trait]
impl WorkdirSession for FaultyWrite {
    fn workdir(&self) -> &workdir::Workdir {
        self.local.workdir()
    }
    fn capabilities(&self) -> workdir::WorkdirSessionCapabilities {
        self.local.capabilities()
    }
    async fn stat(
        &self,
        r: workdir::StatRequest,
    ) -> Result<workdir::StatResult, workdir::WorkdirError> {
        self.local.stat(r).await
    }
    async fn read(
        &self,
        r: workdir::ReadRequest,
    ) -> Result<workdir::ReadResult, workdir::WorkdirError> {
        self.local.read(r).await
    }
    async fn write(&self, r: WriteRequest) -> Result<workdir::WriteResult, workdir::WorkdirError> {
        let mut result = self.local.write(r).await?;
        if self.short {
            result.bytes_written -= 1;
            Ok(result)
        } else {
            Err(workdir::WorkdirError::OutcomeUnknown(
                "response lost after commit".into(),
            ))
        }
    }
    async fn edit(
        &self,
        r: workdir::EditRequest,
    ) -> Result<workdir::EditResult, workdir::WorkdirError> {
        self.local.edit(r).await
    }
    async fn list(
        &self,
        r: workdir::ListRequest,
    ) -> Result<workdir::ListResult, workdir::WorkdirError> {
        self.local.list(r).await
    }
    async fn glob(
        &self,
        r: workdir::GlobRequest,
    ) -> Result<workdir::GlobResult, workdir::WorkdirError> {
        self.local.glob(r).await
    }
    async fn grep(
        &self,
        r: workdir::GrepRequest,
    ) -> Result<workdir::GrepResult, workdir::WorkdirError> {
        self.local.grep(r).await
    }
    async fn start_command(
        &self,
        r: workdir::CommandRequest,
    ) -> Result<workdir::CommandHandle, workdir::WorkdirError> {
        self.local.start_command(r).await
    }
    async fn command_status(
        &self,
        r: workdir::CommandHandle,
    ) -> Result<workdir::CommandStatus, workdir::WorkdirError> {
        self.local.command_status(r).await
    }
    async fn command_output(
        &self,
        r: workdir::CommandOutputRequest,
    ) -> Result<workdir::CommandOutput, workdir::WorkdirError> {
        self.local.command_output(r).await
    }
    async fn cancel_command(&self, r: workdir::CommandHandle) -> Result<(), workdir::WorkdirError> {
        self.local.cancel_command(r).await
    }
    async fn close(&self) -> Result<(), workdir::WorkdirError> {
        self.local.close().await
    }
}
#[tokio::test]
async fn lost_or_inconsistent_write_confirmation_is_never_reported_as_success_or_retried() {
    for short in [false, true] {
        let dir = TempDir::new().unwrap();
        let session: WorkdirSessionHandle = Arc::new(FaultyWrite {
            local: LocalWorkdirSession::new(
                manifest::Scope::writable(dir.path()).unwrap(),
                dir.path().to_path_buf(),
            ),
            short,
        });
        let router = Arc::new(WorkdirSessionRouter::new());
        router
            .attach(WorkdirAttachmentAlias::new("primary").unwrap(), session)
            .unwrap();
        let (_, tool) = import_attachment_tool(router, Arc::new(Original(b"complete".to_vec())))();
        assert!(
            tool.execute(&input("copy").to_string(), Default::default())
                .await
                .is_err()
        );
        // Reconciliation uses actual durable bytes, not the lost response.
        assert_eq!(std::fs::read(dir.path().join("copy")).unwrap(), b"complete");
        std::fs::write(dir.path().join("copy"), b"other edit").unwrap();
        assert!(
            tool.execute(&input("copy").to_string(), Default::default())
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(dir.path().join("copy")).unwrap(),
            b"other edit"
        );
    }
}

#[tokio::test]
async fn forced_close_during_decode_cannot_dispatch_a_later_write() {
    let dir = TempDir::new().unwrap();
    let reader = Arc::new(PausedOriginal::new());
    let (_, tool) = import_attachment_tool(router(&dir), reader.clone())();
    let execution = tokio::spawn({
        let tool = tool.clone();
        async move {
            tool.execute(&input("abandoned").to_string(), Default::default())
                .await
        }
    });
    reader.started.notified().await;
    execution.abort();
    assert!(execution.await.unwrap_err().is_cancelled());
    reader.release();
    // The next copy waits for the same bounded blocking-read permit, proving
    // the first decode has relinquished its resources without dispatching IO.
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tool.execute(
            &input("next").to_string(),
            ToolExecutionContext::new("next", "batch", 1),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!dir.path().join("abandoned").exists());
    assert_eq!(std::fs::read(dir.path().join("next")).unwrap(), b"original");
}

#[tokio::test]
async fn source_size_limit_rejects_excess_before_writing_and_accepts_the_boundary() {
    let dir = TempDir::new().unwrap();
    let router = router(&dir);
    for (size, success) in [(MAX_IMPORT_BYTES + 1, false), (MAX_IMPORT_BYTES, true)] {
        let (_, tool) =
            import_attachment_tool(router.clone(), Arc::new(Original(vec![0xff; size])))();
        let result = tool
            .execute(&input("bounded").to_string(), Default::default())
            .await;
        assert_eq!(result.is_ok(), success, "{result:?}");
    }
    assert_eq!(
        std::fs::metadata(dir.path().join("bounded")).unwrap().len(),
        MAX_IMPORT_BYTES as u64
    );
}

#[tokio::test]
async fn destination_provider_bounds_and_read_only_capabilities_are_not_bypassed() {
    for writable in [false, true] {
        let dir = TempDir::new().unwrap();
        let workdir = workdir::Workdir::new("bounded-destination");
        let limits = workdir::BoundedReadLimits::EXTERNAL_DEFAULT;
        let session = if writable {
            LocalWorkdirSession::external_read_write(workdir, dir.path(), limits)
        } else {
            LocalWorkdirSession::external_read_only(workdir, dir.path(), limits)
        }
        .unwrap();
        let router = Arc::new(WorkdirSessionRouter::new());
        router
            .attach(
                WorkdirAttachmentAlias::new("primary").unwrap(),
                Arc::new(session),
            )
            .unwrap();
        let (_, tool) = import_attachment_tool(
            router,
            Arc::new(Original(vec![
                0xff;
                workdir::external::MAX_EXTERNAL_WRITE_BYTES
                    + 1
            ])),
        )();
        assert!(
            tool.execute(&input("bounded").to_string(), Default::default())
                .await
                .is_err()
        );
        assert!(!dir.path().join("bounded").exists());
    }
}
