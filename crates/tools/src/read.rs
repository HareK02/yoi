//! Source-owned line reads; retained Bash output never enters Workdir routing.

use std::sync::Arc;

use crate::bash_output::BashOutputView;
use agen::tool::{Tool, ToolDefinition, ToolError, ToolMeta, ToolOutput};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::ToolsError;
use crate::tracker::Tracker;
use workdir::{WorkdirPath, WorkdirSessionHandle, WorkdirSessionRouter};

const DESCRIPTION: &str = "Read bounded, line-numbered text. Pass stdout_source or stderr_source returned by Bash unchanged as source to read Worker-owned ephemeral output without a Workdir. Output references expire under retention/quota limits and current parent/child visibility; they are not persistent files or grants. For a Workdir file use source={kind:workdir,target_workdir,file_path}, or legacy target_workdir+file_path. Never mix source with legacy fields. Exactly one attachment permits omitting its alias. Directories cannot be read. Workdir files must be read before Write or Edit. Offset is zero-based; limit counts lines. Output pages cap at 2000 lines and 64 KiB. For a submitted Session text attachment use source={kind:session_attachment,artifact_id}. No Workdir/copy is required; each use checks current Session input binding and authority. PDF uses embedded text extraction with page labels, not native document input/OCR. PDF source cap is 2 MiB; extracted-text cap is 1 MiB. Parser working memory/time are not bounded by those caps. Retrieval decodes a bounded whole original (up to 10 MiB), independently of this response window.";

const DEFAULT_LIMIT: usize = 2000;
const PROVIDER_BYTE_LIMIT: usize = 256 * 1024;
const OUTPUT_BYTE_LIMIT: usize = 64 * 1024;

/// A coordinate, not a grant: the owning service checks each read.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReadSource {
    Workdir {
        /// Worker-local attachment alias; optional only with one attachment.
        #[serde(default)]
        target_workdir: Option<String>,
        /// Text file to read; directories are not supported.
        file_path: String,
    },
    SessionAttachment {
        /// Original referenced by a submitted input in the current Session.
        artifact_id: String,
    },
    BashOutput {
        output_id: String,
        stream: workdir::CommandStream,
    },
}

// Closed alternatives reject mixed selectors (including explicitly null fields).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum ReadParams {
    Source {
        source: ReadSource,
        /// Zero-based line offset; omitted/null means zero.
        #[serde(default)]
        offset: Option<usize>,
        /// Maximum lines; omitted/null uses the frontend default.
        #[serde(default)]
        limit: Option<usize>,
    },
    Legacy {
        /// Worker-local alias of the Workdir attachment to use.
        #[serde(default)]
        target_workdir: Option<String>,
        /// Text file to read; directories are not supported.
        file_path: String,
        /// Zero-based line offset; omitted/null means zero.
        #[serde(default)]
        offset: Option<usize>,
        /// Maximum lines; omitted/null uses the frontend default.
        #[serde(default)]
        limit: Option<usize>,
    },
}

impl ReadParams {
    fn into_parts(self) -> (ReadSource, fs_operation::text::LineReadArgs) {
        let (source, offset, limit) = match self {
            Self::Source {
                source,
                offset,
                limit,
            } => (source, offset, limit),
            Self::Legacy {
                target_workdir,
                file_path,
                offset,
                limit,
            } => (
                ReadSource::Workdir {
                    target_workdir,
                    file_path,
                },
                offset,
                limit,
            ),
        };
        (source, fs_operation::text::LineReadArgs { offset, limit })
    }
}

pub(crate) struct ReadTool {
    router: Arc<WorkdirSessionRouter>,
    tracker: Tracker,
    output: Option<BashOutputView>,
    attachments: Option<crate::attachment::AttachmentReader>,
}

#[async_trait]
impl Tool for ReadTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: ReadParams = crate::error::decode_file_input(input_json, "Read")?;
        let (source, read) = params.into_parts();
        match source {
            ReadSource::SessionAttachment { artifact_id } => {
                let service = self.attachments.as_ref().ok_or_else(|| {
                    ToolError::ExecutionFailed(
                        "Session attachment read service is not provided in this context".into(),
                    )
                })?;
                let content =
                    crate::attachment::read_attachment_text(service.clone(), artifact_id.clone())
                        .await?;
                let (offset, limit) = read.range(DEFAULT_LIMIT);
                if offset > content.lines().count()
                    || read.limit == Some(0)
                    || limit > DEFAULT_LIMIT
                {
                    return Err(ToolError::InvalidArgument(
                        "attachment line range is out of bounds; limit must be 1..=2000".into(),
                    ));
                }
                let window = content
                    .lines()
                    .skip(offset)
                    .take(limit)
                    .collect::<Vec<_>>()
                    .join("\n");
                let rendered = fs_operation::text::render_numbered(
                    &window,
                    offset,
                    content.lines().count(),
                    offset.saturating_add(limit) < content.lines().count(),
                    OUTPUT_BYTE_LIMIT,
                );
                Ok(ToolOutput {
                    summary: format!(
                        "Read {} attachment line(s) from {artifact_id}",
                        rendered.line_count
                    ),
                    content: Some(rendered.body),
                    attachments: vec![],
                })
            }
            ReadSource::BashOutput { output_id, stream } => {
                let output = self.output.as_ref().ok_or_else(|| {
                    ToolError::ExecutionFailed(
                        "Bash output reading is not available in this context".into(),
                    )
                })?;
                let (offset, limit) = read.range(DEFAULT_LIMIT);
                let (text, more) = output
                    .line_window(&output_id, stream, offset, limit)
                    .ok_or_else(|| {
                        ToolError::ExecutionFailed(
                            "Bash output not found, expired or not visible under current authority"
                                .into(),
                        )
                    })?
                    .map_err(ToolError::ExecutionFailed)?;
                // Reuse the WIP reader's bounded owner lookup; never record a file observation.
                let rendered =
                    fs_operation::text::render_numbered(&text, offset, 0, more, OUTPUT_BYTE_LIMIT);
                Ok(ToolOutput {
                    summary: format!(
                        "Read {} line(s) from Bash output {output_id}/{stream:?} (bounded page)",
                        rendered.line_count
                    ),
                    content: Some(rendered.body),
                    attachments: vec![],
                })
            }
            ReadSource::Workdir {
                target_workdir,
                file_path,
            } => {
                let selected = crate::routing::resolve_session(
                    &self.router,
                    target_workdir.as_deref(),
                    workdir::WorkdirSessionCapability::Read,
                )?;
                let tracker = self
                    .tracker
                    .scoped_attachment(&selected.alias, selected.generation);
                Ok(execute_read(
                    crate::file_target::FileTarget {
                        session: selected.session,
                        path: WorkdirPath::new_scoped(&file_path).map_err(ToolsError::from)?,
                        validator: None,
                    },
                    tracker,
                    read,
                )
                .await?
                .output)
            }
        }
    }
}

pub(crate) async fn execute_read(
    target: crate::file_target::FileTarget,
    tracker: Tracker,
    read: fs_operation::text::LineReadArgs,
) -> Result<crate::checkout::CheckoutToolOutput, crate::WorkdirToolError> {
    let (offset, limit) = read.range(DEFAULT_LIMIT);
    let path = &target.path;
    tracing::debug!(path = %path, offset, limit, "Read");
    let (result, validator) = target.read(offset, limit, PROVIDER_BYTE_LIMIT).await?;
    tracker.record_workdir_observation(path, result.content_hash, result.total_lines);
    // Source/response bounds were enforced by the streaming provider. Lossy
    // UTF-8 conversion is the existing Tool presentation contract; rendering
    // below independently bounds its possible byte expansion.
    let text = fs_operation::text::read(
        String::from_utf8_lossy(&result.bytes).into_owned(),
        Default::default(),
    )
    .map_err(crate::error::text_error)?;
    let rendered = render_provider_read(
        &text.content,
        result.start_line,
        result.total_lines,
        result.truncated,
    );
    let summary = if rendered.truncated {
        format!(
            "Read {} line(s) [{}..{}] of {} from {}",
            rendered.line_count,
            offset.saturating_add(1),
            offset.saturating_add(rendered.line_count),
            rendered.total_lines,
            path
        )
    } else {
        format!("Read {} line(s) from {}", rendered.line_count, path)
    };
    Ok(crate::checkout::CheckoutToolOutput {
        output: ToolOutput {
            summary,
            content: Some(rendered.body),
            attachments: Vec::new(),
        },
        paths: Vec::new(),
        listing: None,
        validator,
    })
}

fn render_provider_read(
    text: &str,
    start_line: usize,
    total_lines: usize,
    truncated: bool,
) -> fs_operation::text::Rendered {
    fs_operation::text::render_numbered(
        text,
        start_line,
        total_lines,
        truncated,
        PROVIDER_BYTE_LIMIT,
    )
}

/// Factory for the `Read` tool bound to one compatibility session.
pub fn read_tool(session: WorkdirSessionHandle, tracker: Tracker) -> ToolDefinition {
    routed_read_tool(crate::routing::singleton_router(session), tracker)
}

pub fn routed_read_tool(router: Arc<WorkdirSessionRouter>, tracker: Tracker) -> ToolDefinition {
    read_definition(router, tracker, None, None)
}

pub fn routed_read_tool_with_output(
    router: Arc<WorkdirSessionRouter>,
    tracker: Tracker,
    output: BashOutputView,
) -> ToolDefinition {
    read_definition(router, tracker, Some(output), None)
}

pub fn routed_read_tool_with_attachments(
    router: Arc<WorkdirSessionRouter>,
    tracker: Tracker,
    output: Option<BashOutputView>,
    attachments: crate::attachment::AttachmentReader,
) -> ToolDefinition {
    read_definition(router, tracker, output, Some(attachments))
}

// Provider Tool contracts require an object root with discoverable properties.
// Retain the derived closed alternatives as constraints; exposing their union
// at the root does not relax mixed-selector rejection.
fn input_schema() -> serde_json::Value {
    let mut schema =
        serde_json::to_value(schemars::schema_for!(ReadParams)).expect("Read schema serialization");
    let mut properties = serde_json::Map::new();
    for variant in schema["anyOf"].as_array().expect("Read input alternatives") {
        properties.extend(
            variant["properties"]
                .as_object()
                .expect("Read object alternative")
                .clone(),
        );
    }
    schema["type"] = serde_json::json!("object");
    schema["properties"] = serde_json::Value::Object(properties);
    schema
}

fn read_definition(
    router: Arc<WorkdirSessionRouter>,
    tracker: Tracker,
    output: Option<BashOutputView>,
    attachments: Option<crate::attachment::AttachmentReader>,
) -> ToolDefinition {
    Arc::new(move || {
        let schema_value = input_schema();
        let meta = ToolMeta::new("Read")
            .description(DESCRIPTION)
            .input_schema(schema_value);
        let tool: Arc<dyn Tool> = Arc::new(ReadTool {
            router: router.clone(),
            tracker: tracker.clone(),
            output: output.clone(),
            attachments: attachments.clone(),
        });
        (meta, crate::workdir_audit::with_receipts(tool))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifest::Scope;
    use tempfile::TempDir;
    use workdir::LocalWorkdirSession;

    fn setup() -> (TempDir, WorkdirSessionHandle, Tracker) {
        let dir = TempDir::new().unwrap();
        let session: WorkdirSessionHandle = Arc::new(LocalWorkdirSession::new(
            Scope::writable(dir.path()).unwrap(),
            dir.path().to_path_buf(),
        ));
        (dir, session, Tracker::new())
    }

    #[test]
    fn read_numbering_and_unicode_expansion_keep_rendered_output_bounded() {
        for text in [
            "\n".repeat(PROVIDER_BYTE_LIMIT),
            "界".repeat(PROVIDER_BYTE_LIMIT),
            "\u{1}".repeat(PROVIDER_BYTE_LIMIT),
        ] {
            let rendered = render_provider_read(&text, 0, text.lines().count(), false);
            assert!(rendered.body.len() <= PROVIDER_BYTE_LIMIT);
            assert!(serde_json::to_vec(&rendered.body).unwrap().len() < 2 * 1024 * 1024);
        }
        let rendered = render_provider_read(
            &"\n".repeat(PROVIDER_BYTE_LIMIT),
            0,
            PROVIDER_BYTE_LIMIT,
            false,
        );
        assert!(rendered.truncated);
        assert!(rendered.line_count < PROVIDER_BYTE_LIMIT);
        assert!(
            rendered
                .body
                .contains("truncated at rendered output byte limit")
        );
    }

    #[tokio::test]
    async fn read_tool_basic_records_history() {
        let (dir, fs, tracker) = setup();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "alpha\nbeta\ngamma\n").unwrap();

        let def = read_tool(fs, tracker.clone());
        let (meta, tool) = def();
        assert_eq!(meta.name, "Read");

        let input = serde_json::json!({ "file_path": file.file_name().unwrap().to_str().unwrap() });
        let out = tool
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap();
        assert!(out.summary.contains("Read 3 line(s)"));
        let body = out.content.unwrap();
        assert!(body.contains("     1\talpha"));
        assert!(body.contains("     3\tgamma"));

        // History recorded
        assert!(
            tracker
                .scoped_attachment(&workdir::WorkdirAttachmentAlias::new("workdir").unwrap(), 0,)
                .expected_workdir_hash(&WorkdirPath::new("a.txt").unwrap())
                .is_ok()
        );
    }

    #[tokio::test]
    async fn read_tool_offset_limit() {
        let (dir, fs, tracker) = setup();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "1\n2\n3\n4\n5\n").unwrap();

        let def = read_tool(fs, tracker);
        let (_, tool) = def();
        let input = serde_json::json!({
            "file_path": file.file_name().unwrap().to_str().unwrap(),
            "offset": 1,
            "limit": 2,
        });
        let out = tool
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap();
        assert!(out.summary.contains("[2..3] of 5"));
        let body = out.content.unwrap();
        assert!(body.contains("     2\t2"));
        assert!(body.contains("     3\t3"));
    }

    #[tokio::test]
    async fn read_tool_missing_file() {
        let (_dir, fs, tracker) = setup();
        let def = read_tool(fs, tracker);
        let (_, tool) = def();
        let input = serde_json::json!({
            "file_path": "nope.txt"
        });
        let err = tool
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap_err();
        crate::workdir_error::assert_report(err, "execution_failed", "not_found");
    }

    #[tokio::test]
    async fn read_tool_bad_json() {
        let (_dir, fs, tracker) = setup();
        let def = read_tool(fs, tracker);
        let (_, tool) = def();
        let err = tool
            .execute("not json", Default::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgument(_)));
    }

    #[test]
    fn read_schema_and_decoder_reject_mixed_and_malformed_sources() {
        let schema = input_schema();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let source =
            serde_json::json!({"kind":"bash_output","output_id":"retained","stream":"stdout"});
        for input in [
            serde_json::json!({}),
            serde_json::json!({"source":null,"file_path":"a"}),
            serde_json::json!({"source":source,"target_workdir":null}),
            serde_json::json!({"source":source,"file_path":null}),
            serde_json::json!({"source":source,"file_path":"a"}),
            serde_json::json!({"source":{"kind":"bash_output","output_id":"retained","stream":"order"}}),
            serde_json::json!({"source":{"kind":"bash_output","output_id":"retained","stream":"stdout","file_path":"a"}}),
            serde_json::json!({"source":{"kind":"workdir","file_path":"a","output_id":"retained"}}),
            serde_json::json!({"source":source,"offset":-1}),
            serde_json::json!({"source":source,"limit":1.5}),
        ] {
            assert!(!validator.is_valid(&input), "schema accepted {input}");
            assert!(
                crate::error::decode_file_input::<ReadParams>(&input.to_string(), "Read").is_err(),
                "decoder accepted {input}"
            );
        }
        for raw in [
            r#"{"file_path":"a","file_path":"b"}"#,
            r#"{"source":{"kind":"bash_output","output_id":"a","output_id":"b","stream":"stdout"}}"#,
        ] {
            assert!(crate::error::decode_file_input::<ReadParams>(raw, "Read").is_err());
        }
        for input in [
            serde_json::json!({"file_path":"a","target_workdir":null,"offset":null,"limit":null}),
            serde_json::json!({"source":{"kind":"workdir","file_path":"a"}}),
            serde_json::json!({"source":source,"offset":0,"limit":0}),
        ] {
            assert!(validator.is_valid(&input), "schema rejected {input}");
            assert!(
                crate::error::decode_file_input::<ReadParams>(&input.to_string(), "Read").is_ok()
            );
        }
    }

    #[tokio::test]
    async fn retained_read_reuses_owner_page_and_render_bounds_without_attachments() {
        let view = BashOutputView::new();
        let mut writer = view.begin().unwrap();
        writer.append(
            workdir::CommandStream::Stdout,
            "x\n".repeat(2001).as_bytes(),
        );
        writer.append(workdir::CommandStream::Stderr, &vec![0xff; 32 * 1024]);
        let metadata = writer.finish(crate::bash_output::OutputTerminal {
            status: None,
            exit_code: None,
            process_failure: None,
            signal: None,
            resource_outcome: None,
            output_collection: None,
            transport_complete: false,
        });
        let (_, tool) = routed_read_tool_with_output(
            Arc::new(WorkdirSessionRouter::new()),
            Tracker::new(),
            view.clone(),
        )();
        let source = ReadSource::BashOutput {
            output_id: metadata.id.clone(),
            stream: workdir::CommandStream::Stdout,
        };
        let input = serde_json::json!({"source":source,"limit":usize::MAX});
        let result = tool
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap();
        assert_eq!(result.content.unwrap().lines().count(), 2000);
        let input = serde_json::json!({"source":source,"offset":2000,"limit":1});
        let result = tool
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap();
        assert!(result.content.unwrap().contains("2001\tx"));
        let source = ReadSource::BashOutput {
            output_id: metadata.id.clone(),
            stream: workdir::CommandStream::Stderr,
        };
        let result = tool
            .execute(
                &serde_json::json!({"source":source}).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let body = result.content.unwrap();
        assert!(body.len() <= OUTPUT_BYTE_LIMIT);
        assert!(body.contains("[truncated at rendered output byte limit]"));
        let mut long = view.begin().unwrap();
        long.append(
            workdir::CommandStream::Stdout,
            &vec![b'x'; OUTPUT_BYTE_LIMIT + 1],
        );
        let metadata = long.finish(crate::bash_output::OutputTerminal {
            status: None,
            exit_code: None,
            process_failure: None,
            signal: None,
            resource_outcome: None,
            output_collection: None,
            transport_complete: false,
        });
        let source = ReadSource::BashOutput {
            output_id: metadata.id,
            stream: workdir::CommandStream::Stdout,
        };
        let err = tool
            .execute(
                &serde_json::json!({"source":source}).to_string(),
                Default::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ExecutionFailed(_)));
        assert!(err.to_string().contains("64 KiB"));
    }
}
