//! Registered Tool through the scoped reader and DriveBackend (`worker --lib`).
//! Use the native suite's in-memory Workspace transport and isolated local files;
//! inject read faults after the local provider checks access, not in the Tool.
use super::*;
use agen::tool::ToolResult;
use tempfile::TempDir;
use workdir::*;

const PRIVATE: &str = "private-source";
const CWD: &str = "private-subdir";

fn source_dir() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(CWD)).unwrap();
    dir
}

#[derive(Debug, Clone, Copy)]
enum Fault {
    None,
    Exclusive,
    Changed,
    WrongPath,
    Unavailable,
    Unknown,
}

#[derive(Debug)]
struct Source {
    local: LocalWorkdirSession,
    fault: Fault,
}

#[async_trait]
impl WorkdirSession for Source {
    fn workdir(&self) -> &Workdir {
        self.local.workdir()
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.local.capabilities()
    }
    async fn read_bytes(
        &self,
        mut request: ReadBytesRequest,
    ) -> Result<ReadBytesResult, WorkdirError> {
        request.max_bytes = request.max_bytes.min(2);
        let mut chunk = self.local.read_bytes(request).await?;
        if chunk.offset > 0 {
            match self.fault {
                Fault::Exclusive => panic!("exclusive reservation must fence provider access"),
                Fault::None => (),
                Fault::Changed => chunk.content_hash[0] ^= 1,
                Fault::WrongPath => chunk.path = WorkdirPath::new("private-other").unwrap(),
                Fault::Unavailable => {
                    return Err(WorkdirError::Unavailable("private-provider".into()));
                }
                Fault::Unknown => {
                    return Err(WorkdirError::OutcomeUnknown("private-provider".into()));
                }
            }
        }
        Ok(chunk)
    }
    async fn stat(&self, r: StatRequest) -> Result<StatResult, WorkdirError> {
        self.local.stat(r).await
    }
    async fn read(&self, r: ReadRequest) -> Result<ReadResult, WorkdirError> {
        self.local.read(r).await
    }
    async fn write(&self, r: WriteRequest) -> Result<WriteResult, WorkdirError> {
        self.local.write(r).await
    }
    async fn edit(&self, r: EditRequest) -> Result<EditResult, WorkdirError> {
        self.local.edit(r).await
    }
    async fn list(&self, r: ListRequest) -> Result<ListResult, WorkdirError> {
        self.local.list(r).await
    }
    async fn glob(&self, r: GlobRequest) -> Result<GlobResult, WorkdirError> {
        self.local.glob(r).await
    }
    async fn grep(&self, r: GrepRequest) -> Result<GrepResult, WorkdirError> {
        self.local.grep(r).await
    }
    async fn start_command(&self, r: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        self.local.start_command(r).await
    }
    async fn command_status(&self, r: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        self.local.command_status(r).await
    }
    async fn command_output(&self, r: CommandOutputRequest) -> Result<CommandOutput, WorkdirError> {
        self.local.command_output(r).await
    }
    async fn cancel_command(&self, r: CommandHandle) -> Result<(), WorkdirError> {
        self.local.cancel_command(r).await
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        self.local.close().await
    }
}

async fn save(client: Arc<Client>, dir: &TempDir, path: &str, fault: Fault) -> ToolResult {
    let scope = manifest::Scope::from_config(
        &serde_json::from_value(json!({
            "allow": [{"target": dir.path().join(CWD).join(PRIVATE), "permission": "read"}]
        }))
        .unwrap(),
    )
    .unwrap();
    let local = LocalWorkdirSession::materialized(
        dir.path().into(),
        dir.path().into(),
        manifest::SharedScope::new(scope),
        WorkdirSessionCapabilities::READ_ONLY,
    );
    let router = Arc::new(WorkdirSessionRouter::new());
    router
        .attach_at_cwd(
            WorkdirAttachmentAlias::new("source").unwrap(),
            Arc::new(Source { local, fault }),
            WorkdirPath::new(CWD).unwrap(),
        )
        .unwrap();
    let _lease = if matches!(fault, Fault::Exclusive) {
        Some(
            router
                .reserve_exclusive(&WorkdirAttachmentAlias::new("source").unwrap())
                .await
                .unwrap(),
        )
    } else {
        None
    };
    let feature = DriveFeature::new(client, router);
    let (_, definition) = feature
        .tools()
        .into_iter()
        .find(|(name, _)| *name == "DriveSaveWorkdir")
        .unwrap();
    let (_, tool) = definition();
    let input = json!({"target_workdir":"source", "path":path, "parent":reference("1"), "name":"artifact.bin"});
    match tool.execute(&input.to_string(), execution()).await {
        Ok(output) => ToolResult::from_output("save", output),
        Err(error) => ToolResult::from_error("save", error),
    }
}

#[tokio::test]
async fn interrupted_source_reads_disclose_only_safe_causes_and_never_dispatch() {
    let dir = source_dir();
    std::fs::write(dir.path().join(CWD).join(PRIVATE), b"private-body").unwrap();
    std::fs::File::create(dir.path().join(CWD).join("private-denied"))
        .unwrap()
        .set_len(DRIVE_FILE_MAX_BYTES as u64 + 1)
        .unwrap();
    let client = Client::new();
    let mut inaccessible = Vec::new();
    for (path, fault, reason) in [
        ("private-denied", Fault::None, "source_inaccessible"),
        ("private-missing", Fault::None, "source_inaccessible"),
        (PRIVATE, Fault::Exclusive, "source_inaccessible"),
        (PRIVATE, Fault::Changed, "source_changed"),
        (PRIVATE, Fault::WrongPath, "source_invalid_response"),
        (PRIVATE, Fault::Unavailable, "source_provider_failure"),
        (PRIVATE, Fault::Unknown, "source_provider_failure"),
        (PRIVATE, Fault::None, "source_read_limit"),
    ] {
        if reason == "source_read_limit" {
            std::fs::File::create(dir.path().join(CWD).join(PRIVATE))
                .unwrap()
                .set_len(DRIVE_FILE_MAX_BYTES as u64 + 1)
                .unwrap();
        }
        let result = save(client.clone(), &dir, path, fault).await;
        assert!(result.is_error);
        assert!(
            result
                .summary
                .contains("Drive upload not sent for this attempt")
        );
        let wire = serde_json::to_string(&result).unwrap();
        assert!(!wire.contains("private-") && !wire.contains("request_id"));
        let report: Value = serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
        assert_eq!(report["failure"]["reason"], reason);
        assert_eq!(report["result"]["mutation"]["kind"], "upload_not_sent");
        if reason == "source_inaccessible" {
            inaccessible.push(wire);
        }
    }
    assert_eq!(inaccessible[0], inaccessible[1]);
    assert_eq!(inaccessible[0], inaccessible[2]);
    let state = client.0.lock().unwrap();
    assert!(state.requests.is_empty() && state.authorizations.is_empty());
    assert!(state.uploads.is_empty());
}

#[tokio::test]
async fn upload_response_loss_checks_only_the_original_receipt_without_repeating() {
    let dir = source_dir();
    std::fs::write(dir.path().join(CWD).join(PRIVATE), b"abcde").unwrap();
    for (lose, hide) in [(false, false), (true, false), (true, true)] {
        let client = Client::new();
        {
            let mut state = client.0.lock().unwrap();
            state.lose_next_response = lose;
            state.hide_next_receipt = hide;
        }
        let result = save(client.clone(), &dir, PRIVATE, Fault::None).await;
        let state = client.0.lock().unwrap();
        assert_eq!(state.uploads.len(), 1);
        let (query, bytes) = &state.uploads[0];
        assert_eq!(bytes, b"abcde");
        let id = &query.request_id;
        assert!(state.receipts.contains_key(id));
        assert_eq!(state.requests.len(), if lose { 2 } else { 1 });
        if lose {
            assert!(state.requests[1].ends_with(&format!("/requests/{id}")));
        }
        let value: Value = serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
        assert_eq!(result.is_error, hide);
        if hide {
            assert_eq!(
                value["result"]["mutation"],
                json!({"kind":"outcome_unknown","request_id":id})
            );
            assert!(result.summary.contains(id) && result.summary.contains("do not resend"));
            assert!(!result.summary.contains("not sent"));
        } else {
            assert_eq!(value["request_id"], *id);
        }
    }
}

#[tokio::test]
async fn destination_denial_is_not_a_source_failure_and_never_uploads() {
    let dir = source_dir();
    std::fs::write(dir.path().join(CWD).join(PRIVATE), b"private-body").unwrap();
    let client = Client::new();
    client.0.lock().unwrap().write = false;
    let result = save(client.clone(), &dir, PRIVATE, Fault::None).await;
    assert!(result.is_error);
    let report: Value = serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
    assert_eq!(report["failure"]["reason"], "authorization_denied");
    assert_eq!(report["result"]["mutation"]["kind"], "not_reported");
    assert!(!serde_json::to_string(&result).unwrap().contains("private-"));
    let state = client.0.lock().unwrap();
    assert!(state.uploads.is_empty() && state.requests.is_empty());
}
