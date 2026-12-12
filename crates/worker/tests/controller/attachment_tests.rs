//! Production Controller upload → typed input → installed attachment consumers →
//! next model Request. Only the LLM transport is scripted; storage, Feature service
//! resolution, input binding and tools are real. No Workdir is attached or copied.
//! Runs as a child of `controller_test` with its isolated restore environment.

#[path = "attachment_tests/import_tests.rs"]
mod import_tests;

use super::*;
use agen::tool::Attachment;
use serde_json::{Value, json};
use worker::{BootstrappedWorker, PromptCatalogSource, WorkerBootstrap, WorkerBootstrapLayout};

/// Derive tool arguments from the reference actually delivered to the model,
/// rather than teaching the script an out-of-band upload ID.
#[derive(Clone)]
struct AttachmentClient {
    steps: Arc<Vec<AttachmentStep>>,
    captured: Arc<Mutex<Vec<Request>>>,
}

struct AttachmentStep {
    name: &'static str,
    file_name: &'static str,
    arguments: Value,
}

impl AttachmentStep {
    fn new(name: &'static str, file_name: &'static str, arguments: Value) -> Self {
        Self {
            name,
            file_name,
            arguments,
        }
    }
}

impl AttachmentClient {
    fn new(steps: Vec<AttachmentStep>) -> Self {
        Self {
            steps: Arc::new(steps),
            captured: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requests(&self) -> Vec<Request> {
        self.captured.lock().unwrap().clone()
    }
}

fn delivered_artifact_id(request: &Request, file_name: &str) -> String {
    let marker = format!("[Attached file {file_name} stored as input artifact ");
    request
        .items
        .iter()
        .filter_map(Item::as_text)
        .find_map(|text| {
            text.split_once(&marker)
                .and_then(|(_, rest)| rest.split_once(':'))
                .map(|(id, _)| id.to_owned())
        })
        .unwrap_or_else(|| panic!("model did not receive the attachment reference for {file_name}"))
}

#[async_trait]
impl LlmClient for AttachmentClient {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        let mut captured = self.captured.lock().unwrap();
        let index = captured.len();
        let events = if let Some(step) = self.steps.get(index) {
            let mut arguments = step.arguments.clone();
            if !step.file_name.is_empty() {
                let id = delivered_artifact_id(&request, step.file_name);
                if matches!(step.name, "Read" | "ViewImage") {
                    arguments["source"] = json!({"kind": "session_attachment", "artifact_id": id});
                } else {
                    arguments["artifact_id"] = json!(id);
                }
            }
            vec![
                LlmEvent::tool_use_start(0, format!("attachment-{index}"), step.name),
                LlmEvent::tool_input_delta(0, arguments.to_string()),
                LlmEvent::tool_use_stop(0),
                LlmEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                }),
            ]
        } else {
            assert_eq!(index, self.steps.len(), "unexpected extra model request");
            simple_text_events()
        };
        captured.push(request);
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

type AttachmentStore =
    CombinedStore<session_store::WorkerSessionStore, session_store::WorkerAggregateStore>;

struct AttachmentFixture {
    root: tempfile::TempDir,
    runtime_base: PathBuf,
    manifest: WorkerManifest,
}

impl AttachmentFixture {
    fn new() -> Self {
        let (root, runtime_base) = owned_relative_runtime_base();
        let mut manifest = WorkerManifest::from_toml(MANIFEST_TOML).unwrap();
        manifest.worker.name = format!(
            "attachment-{}",
            root.path().file_name().unwrap().to_string_lossy()
        );
        manifest.scope = Default::default();
        manifest.feature.image.enabled = true;
        manifest.model.scheme = Some(manifest::SchemeKind::OpenaiChat);
        manifest.model.auth = Some(manifest::AuthRef::None);
        let mut capability = agen::llm_client::capability::ModelCapability::minimal();
        capability.vision = true;
        capability.tool_calling = agen::llm_client::capability::ToolCallingSupport::Sequential;
        manifest.model.capability = Some(capability);
        Self {
            root,
            runtime_base,
            manifest,
        }
    }

    /// Each call reopens the on-disk stores, including during cold restoration.
    fn store(&self) -> AttachmentStore {
        CombinedStore::new(
            session_store::WorkerSessionStore::new(self.root.path().join("session")).unwrap(),
            session_store::WorkerAggregateStore::new(
                self.root.path(),
                self.manifest.worker.name.clone(),
            )
            .unwrap(),
        )
    }

    fn bootstrap(&self, client: AttachmentClient) -> WorkerBootstrap<AttachmentStore> {
        WorkerBootstrap::new(
            self.manifest.clone(),
            self.store(),
            PromptCatalogSource::builtins_only(),
            WorkerWorkspaceContext::local_filesystem(None),
            WorkerFilesystemAuthority::None,
            WorkerBootstrapLayout::Direct {
                runtime_base: self.runtime_base.clone(),
            },
        )
        .with_model_client(client)
    }

    async fn start(&self, client: AttachmentClient) -> RunningAttachments {
        let prepared = self.bootstrap(client).prepare().await.unwrap();
        assert!(prepared.worker().workdir_session().is_none());
        RunningAttachments(Some(prepared.start().await.unwrap()))
    }

    async fn restore(&self, client: AttachmentClient) -> RunningAttachments {
        let prepared = self
            .bootstrap(client)
            .prepare_restored(&self.manifest.worker.name)
            .await
            .unwrap();
        assert!(prepared.worker().workdir_session().is_none());
        RunningAttachments(Some(prepared.start().await.unwrap()))
    }
}

/// Also abort the owned Controller task on assertion failure before releasing
/// the fixture's temporary Session/socket tree.
struct RunningAttachments(Option<BootstrappedWorker>);

impl RunningAttachments {
    fn handle(&self) -> &WorkerHandle {
        &self.0.as_ref().unwrap().handle
    }

    async fn submit(&self, request_id: &str, input: Vec<protocol::Segment>) {
        let mut rx = self.handle().subscribe();
        self.handle()
            .send(Method::Submit {
                submission_request_id: request_id.into(),
                input,
            })
            .await
            .unwrap();
        assert!(
            drain_until(&mut rx, std::time::Duration::from_secs(5), |event| {
                matches!(
                    event,
                    Event::RunEnd {
                        result: protocol::RunResult::Finished
                    }
                )
            })
            .await,
            "attachment tool turn did not finish"
        );
    }

    async fn stop(mut self) {
        let controller = self.0.take().unwrap();
        controller
            .handle
            .send(Method::Shutdown {
                command: worker_command(&controller.handle),
            })
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), controller.shutdown)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            controller.controller_task,
        )
        .await
        .unwrap()
        .unwrap();
    }
}

impl Drop for RunningAttachments {
    fn drop(&mut self) {
        if let Some(controller) = &self.0 {
            controller.controller_task.abort();
        }
    }
}

fn tool_result(request: &Request, index: usize) -> (&str, &[Attachment]) {
    let expected = format!("attachment-{index}");
    request
        .items
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                call_id,
                summary,
                content,
                is_error,
                attachments,
                ..
            } if call_id.as_str() == expected => {
                assert!(!is_error, "{summary}: {content:?}");
                Some((
                    content.as_deref().unwrap_or(summary),
                    attachments.as_slice(),
                ))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("next model Request did not contain result for {expected}"))
}

const JAPANESE_TEXT: &str = "前書き\n添付の日本語を検索する\n終わり\n";

// A complete 1×1 PNG, not merely an image signature accepted by MIME sniffing.
const TINY_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII=";

fn tiny_png() -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(TINY_PNG_BASE64)
        .unwrap()
}

fn assert_image_result(request: &Request, index: usize, bytes: &[u8]) {
    let (_, attachments) = tool_result(request, index);
    assert_eq!(attachments.len(), 1);
    let Attachment::Image(image) = &attachments[0];
    assert_eq!(image.mime_type(), "image/png");
    assert_eq!(
        image.data(),
        bytes,
        "model must receive the exact original bytes"
    );
}

#[tokio::test]
async fn submitted_text_reference_reaches_read_search_and_byte_read_without_workdir() {
    let fixture = AttachmentFixture::new();
    let client = AttachmentClient::new(vec![
        AttachmentStep::new("Read", "日本語.txt", json!({"offset": 1, "limit": 1})),
        AttachmentStep::new(
            "SearchInputArtifact",
            "日本語.txt",
            json!({"query": "日本語", "max_results": 1}),
        ),
        AttachmentStep::new(
            "ReadInputArtifact",
            "日本語.txt",
            json!({"offset": 0, "max_bytes": 9}),
        ),
    ]);
    let running = fixture.start(client.clone()).await;
    let file = running
        .handle()
        .upload_file("日本語.txt", "text/plain", JAPANESE_TEXT.as_bytes())
        .unwrap();
    running
        .submit(
            "text-attachment",
            vec![protocol::Segment::UploadedFile { file: file.clone() }],
        )
        .await;
    let requests = client.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        delivered_artifact_id(&requests[0], "日本語.txt"),
        file.artifact_id
    );
    assert!(
        !requests[0]
            .items
            .iter()
            .filter_map(Item::as_text)
            .any(|text| text.contains(JAPANESE_TEXT)),
        "upload must initially be a reference, not inline original content"
    );
    assert_eq!(
        tool_result(&requests[1], 0).0,
        "     2\t添付の日本語を検索する\n"
    );
    let search: Value = serde_json::from_str(tool_result(&requests[2], 1).0).unwrap();
    assert_eq!(search["artifact_id"], file.artifact_id);
    assert_eq!(search["matches"][0]["line"], 2);
    assert_eq!(search["matches"][0]["byte_offset"], "前書き\n".len());
    assert_eq!(search["matches"][0]["snippet"], "添付の日本語を検索する");
    let read: Value = serde_json::from_str(tool_result(&requests[3], 2).0).unwrap();
    assert_eq!(read["artifact_id"], file.artifact_id);
    assert_eq!(read["content"], "前書き");
    assert_eq!(read["next_offset"], 9);
    assert_eq!(read["truncated"], true);
    running.stop().await;
}

#[tokio::test]
async fn submitted_image_reference_view_image_delivers_exact_bytes_without_workdir() {
    let fixture = AttachmentFixture::new();
    let client = AttachmentClient::new(vec![AttachmentStep::new(
        "ViewImage",
        "pixel.png",
        json!({}),
    )]);
    let running = fixture.start(client.clone()).await;
    let bytes = tiny_png();
    let file = running
        .handle()
        .upload_file("pixel.png", "image/png", &bytes)
        .unwrap();
    running
        .submit(
            "image-attachment",
            vec![protocol::Segment::UploadedFile { file: file.clone() }],
        )
        .await;
    let requests = client.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        delivered_artifact_id(&requests[0], "pixel.png"),
        file.artifact_id
    );
    assert_image_result(&requests[1], 0, &bytes);
    running.stop().await;
}

/// Same minimal uncompressed PDF structure used by the WebFetch extraction
/// fixture; exercising the Controller requires an original uploaded document.
fn two_page_attachment_pdf() -> Vec<u8> {
    let stream = |text: &str| {
        let content = format!("BT /F1 24 Tf 72 720 Td ({text}) Tj ET");
        format!(
            "<< /Length {} >>\nstream\n{}\nendstream",
            content.len(),
            content
        )
        .into_bytes()
    };
    let objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        stream("First page attachment text"),
        stream("Second page searchable text"),
    ];
    let mut pdf = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend(object);
        pdf.extend(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        pdf.extend(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

#[tokio::test]
async fn submitted_pdf_reference_reaches_page_labelled_text_and_search_without_workdir() {
    let fixture = AttachmentFixture::new();
    let client = AttachmentClient::new(vec![
        AttachmentStep::new("Read", "pages.pdf", json!({"limit": 100})),
        AttachmentStep::new(
            "SearchInputArtifact",
            "pages.pdf",
            json!({"query": "Second page searchable", "max_results": 1}),
        ),
    ]);
    let running = fixture.start(client.clone()).await;
    let file = running
        .handle()
        .upload_file("pages.pdf", "application/pdf", &two_page_attachment_pdf())
        .unwrap();
    running
        .submit(
            "pdf-attachment",
            vec![protocol::Segment::UploadedFile { file }],
        )
        .await;
    let requests = client.requests();
    assert_eq!(requests.len(), 3);
    let text = tool_result(&requests[1], 0).0;
    assert!(text.contains("## Page 1"), "{text}");
    assert!(text.contains("First page attachment text"), "{text}");
    assert!(text.contains("## Page 2"), "{text}");
    assert!(text.contains("Second page searchable text"), "{text}");
    let search: Value = serde_json::from_str(tool_result(&requests[2], 1).0).unwrap();
    assert_eq!(search["matches"].as_array().unwrap().len(), 1);
    assert!(
        search["matches"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("Second page searchable text")
    );
    running.stop().await;
}

#[tokio::test]
async fn cold_controller_restore_reads_historical_text_and_image_references_without_workdir() {
    let fixture = AttachmentFixture::new();
    let original = fixture.start(AttachmentClient::new(vec![])).await;
    let bytes = tiny_png();
    let text = original
        .handle()
        .upload_file("history.txt", "text/plain", JAPANESE_TEXT.as_bytes())
        .unwrap();
    let image = original
        .handle()
        .upload_file("history.png", "image/png", &bytes)
        .unwrap();
    let pdf = original
        .handle()
        .upload_file("history.pdf", "application/pdf", &two_page_attachment_pdf())
        .unwrap();
    original
        .submit(
            "historical-uploads",
            vec![
                protocol::Segment::UploadedFile { file: pdf.clone() },
                protocol::Segment::UploadedFile { file: text.clone() },
                protocol::Segment::UploadedFile {
                    file: image.clone(),
                },
            ],
        )
        .await;
    original.stop().await;

    let client = AttachmentClient::new(vec![
        AttachmentStep::new("Read", "history.txt", json!({"offset": 1, "limit": 1})),
        AttachmentStep::new("ViewImage", "history.png", json!({})),
        AttachmentStep::new("Read", "history.pdf", json!({})),
    ]);
    let restored = fixture.restore(client.clone()).await;
    // No re-upload or new UploadedFile segment: tools must resolve the saved
    // typed input after every original Controller and store handle was dropped.
    restored
        .submit(
            "read-history",
            vec![protocol::Segment::text("Read the earlier attachments")],
        )
        .await;
    let requests = client.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        delivered_artifact_id(&requests[0], "history.txt"),
        text.artifact_id
    );
    assert_eq!(
        delivered_artifact_id(&requests[0], "history.png"),
        image.artifact_id
    );
    assert_eq!(
        tool_result(&requests[1], 0).0,
        "     2\t添付の日本語を検索する\n"
    );
    assert_image_result(&requests[2], 1, &bytes);
    assert!(
        tool_result(&requests[3], 2)
            .0
            .contains("Second page searchable text")
    );
    restored.stop().await;
}
