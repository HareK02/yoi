//! Production upload/Submit/model tool → Feature require/provide → Session
//! reader → routed local write → ordinary Read/Bash. Only the LLM is scripted;
//! all files and commands are isolated in owned temporary directories.
use super::*;
use session_store::Store;
use sha2::{Digest, Sha256};

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[tokio::test]
async fn selected_originals_import_as_normal_files_without_changing_session_bytes() {
    let fixture = AttachmentFixture::new();
    let destination = tempfile::TempDir::new().unwrap();
    let untouched = tempfile::TempDir::new().unwrap();
    let client = AttachmentClient::new(vec![
        AttachmentStep::new(
            "ImportAttachment",
            "日本語.txt",
            json!({"target_workdir":"chosen", "file_path":"copied.txt"}),
        ),
        AttachmentStep::new(
            "ImportAttachment",
            "pixel.png",
            json!({"target_workdir":"chosen", "file_path":"copied.png"}),
        ),
        AttachmentStep::new(
            "ImportAttachment",
            "pages.pdf",
            json!({"target_workdir":"chosen", "file_path":"copied.pdf"}),
        ),
        AttachmentStep::new(
            "Read",
            "",
            json!({"target_workdir":"chosen", "file_path":"copied.txt"}),
        ),
        AttachmentStep::new(
            "Bash",
            "",
            json!({"target_workdir":"chosen", "cwd":".", "command":"sha256sum copied.txt copied.png copied.pdf; printf 'copy-only edit' > copied.txt", "timeout":10}),
        ),
        AttachmentStep::new("Read", "日本語.txt", json!({"limit":100})),
    ]);
    let router = Arc::new(workdir::WorkdirSessionRouter::new());
    for (alias, dir) in [("chosen", &destination), ("other", &untouched)] {
        let session = LocalWorkdirSession::new(
            manifest::Scope::writable(dir.path()).unwrap(),
            dir.path().to_path_buf(),
        )
        .with_command_host(workdir::CommandHost::unconfined())
        .unwrap();
        router
            .attach(
                workdir::WorkdirAttachmentAlias::new(alias).unwrap(),
                Arc::new(session),
            )
            .unwrap();
    }
    let mut prepared = fixture.bootstrap(client.clone()).prepare().await.unwrap();
    let session_id = prepared.worker().session_id();
    prepared.worker_mut().bind_workdir_sessions(router);
    let running = RunningAttachments(Some(prepared.start().await.unwrap()));
    let png = tiny_png();
    let pdf = two_page_attachment_pdf();
    let mut originals = Vec::new();
    for (name, mime, bytes) in [
        ("日本語.txt", "text/plain", JAPANESE_TEXT.as_bytes()),
        ("pixel.png", "image/png", png.as_slice()),
        ("pages.pdf", "application/pdf", pdf.as_slice()),
    ] {
        originals.push((
            running.handle().upload_file(name, mime, bytes).unwrap(),
            bytes,
        ));
    }
    running
        .submit(
            "import-originals",
            originals
                .iter()
                .map(|(file, _)| protocol::Segment::UploadedFile { file: file.clone() })
                .collect(),
        )
        .await;
    let requests = client.requests();
    assert_eq!(requests.len(), 7);
    for (i, (_, original)) in originals.iter().enumerate() {
        let (result, _) = tool_result(&requests[i + 1], i);
        let result: Value = serde_json::from_str(result).unwrap();
        assert_eq!(result["sha256"], sha256(original));
        assert_eq!(result["bytes_written"], original.len());
        assert_eq!(result["target_workdir"], "chosen");
        assert_eq!(result["created"], true);
    }
    assert!(tool_result(&requests[4], 3).0.contains("添付の日本語"));
    let command = tool_result(&requests[5], 4).0;
    for (_, original) in &originals {
        assert!(command.contains(&sha256(original)), "{command}");
    }
    assert!(tool_result(&requests[6], 5).0.contains("添付の日本語"));
    assert_eq!(
        std::fs::read(destination.path().join("copied.png")).unwrap(),
        png
    );
    assert_eq!(
        std::fs::read(destination.path().join("copied.pdf")).unwrap(),
        pdf
    );
    assert_eq!(
        std::fs::read(destination.path().join("copied.txt")).unwrap(),
        b"copy-only edit"
    );
    assert_eq!(std::fs::read_dir(untouched.path()).unwrap().count(), 0);
    let (entries, _) = running.handle().sink.subscribe_with_snapshot();
    for (original, bytes) in &originals {
        let bound = entries
            .iter()
            .find_map(|entry| match entry {
                LogEntry::AnnotatedUserInput { segments, .. } => {
                    segments.iter().find_map(|segment| match segment {
                        protocol::Segment::UploadedFile { file }
                            if file.artifact_id == original.artifact_id =>
                        {
                            Some(file)
                        }
                        _ => None,
                    })
                }
                _ => None,
            })
            .expect("committed typed attachment binding");
        assert!(bound.source_entry_id.is_some());
        assert_eq!(
            fixture
                .store()
                .read_uploaded_file(session_id, bound)
                .unwrap(),
            *bytes
        );
    }
    running.stop().await;
}

#[tokio::test]
async fn import_publication_is_local_to_filesystem_write_and_never_required_by_direct_read() {
    for (filesystem, write) in [(false, false), (false, true), (true, false)] {
        let mut fixture = AttachmentFixture::new();
        fixture.manifest.feature.filesystem.enabled = filesystem;
        fixture.manifest.feature.filesystem_write.enabled = write;
        let client = AttachmentClient::new(vec![]);
        let running = fixture.start(client.clone()).await;
        running
            .submit(
                "surface",
                vec![protocol::Segment::text("Inspect tool composition")],
            )
            .await;
        let requests = client.requests();
        let names = request_tool_names(&requests[0]);
        assert!(!names.iter().any(|name| name == "ImportAttachment"));
        assert!(!names.iter().any(|name| name == "Write"));
        assert!(names.iter().any(|name| name == "Read"));
        running.stop().await;
    }
}

#[tokio::test]
async fn model_pending_cancel_and_restore_preserve_attachment_import_composition() {
    async fn config(handle: &WorkerHandle, method: Method) -> protocol::ConfigResponse {
        let request = match &method {
            Method::ConfigList { request_id }
            | Method::ConfigGet { request_id, .. }
            | Method::ConfigSet { request_id, .. } => request_id.clone(),
            _ => unreachable!(),
        };
        let mut events = handle.subscribe();
        handle.send(method).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Event::ConfigResult { request_id, result } = events.recv().await.unwrap() {
                    if request_id == request {
                        break result;
                    }
                }
            }
        })
        .await
        .unwrap()
    }
    let fixture = AttachmentFixture::new();
    let client = AttachmentClient::new(vec![]);
    let running = fixture.start(client.clone()).await;
    let protocol::ConfigResponse::Listed { settings } = config(
        running.handle(),
        Method::ConfigList {
            request_id: "combined-list".into(),
        },
    )
    .await
    else {
        panic!("model owner discovery");
    };
    let descriptor = settings
        .into_iter()
        .find(|setting| setting.key == "core.model")
        .expect("model owner installed alongside attachment Features");
    let protocol::ConfigResponse::Value { state } = config(
        running.handle(),
        Method::ConfigGet {
            request_id: "combined-get".into(),
            key: descriptor.key.clone(),
        },
    )
    .await
    else {
        panic!("effective state");
    };
    let alternative = descriptor
        .choices
        .into_iter()
        .find(|choice| choice.value != state.effective["ref"])
        .expect("Runtime catalog alternative");
    let protocol::ConfigResponse::Value { state: pending } = config(
        running.handle(),
        Method::ConfigSet {
            request_id: "combined-select".into(),
            key: descriptor.key.clone(),
            value: alternative.value.clone(),
            expected_state_sequence: state.state_sequence,
        },
    )
    .await
    else {
        panic!("pending selection");
    };
    assert_eq!(pending.effective, state.effective);
    assert_eq!(pending.pending.unwrap()["ref"], alternative.value);
    let protocol::ConfigResponse::Value { state: cancelled } = config(
        running.handle(),
        Method::ConfigSet {
            request_id: "combined-cancel".into(),
            key: descriptor.key.clone(),
            value: state.effective.clone(),
            expected_state_sequence: pending.state_sequence,
        },
    )
    .await
    else {
        panic!("cancel selection");
    };
    assert_eq!(cancelled.pending, None);
    running
        .submit(
            "combined-first",
            vec![protocol::Segment::text(
                "Inspect installed tools after model selection cancellation",
            )],
        )
        .await;
    assert!(
        request_tool_names(&client.requests()[0])
            .iter()
            .any(|name| name == "ImportAttachment")
    );
    let (entries, _) = running.handle().sink.subscribe_with_snapshot();
    assert!(!entries.iter().any(|entry|matches!(entry,LogEntry::Extension {domain,..} if domain=="worker.configuration.applied.v1")));
    running.stop().await;
    let restored_client = AttachmentClient::new(vec![]);
    let restored = fixture.restore(restored_client.clone()).await;
    let protocol::ConfigResponse::Value { state: reopened } = config(
        restored.handle(),
        Method::ConfigGet {
            request_id: "combined-restored".into(),
            key: descriptor.key,
        },
    )
    .await
    else {
        panic!("restored state");
    };
    assert_eq!(reopened, cancelled);
    restored
        .submit(
            "combined-after-restore",
            vec![protocol::Segment::text("Inspect restored composition")],
        )
        .await;
    assert!(
        request_tool_names(&restored_client.requests()[0])
            .iter()
            .any(|name| name == "ImportAttachment")
    );
    restored.stop().await;
}
