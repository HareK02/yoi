//! Bounded model-facing access to session-owned large paste artifacts.

use std::sync::Arc;

use agen::tool::{Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolMeta, ToolOutput};
use async_trait::async_trait;
use protocol::PasteArtifactRef;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use session_store::{SessionId, Store, StoreError};

const MAX_QUERY_BYTES: usize = 256;
const DEFAULT_SEARCH_RESULTS: usize = 20;
const MAX_SEARCH_RESULTS: usize = 100;
const MAX_SNIPPET_CHARS: usize = 300;
const DEFAULT_READ_BYTES: usize = 8 * 1024;
const MAX_READ_BYTES: usize = 16 * 1024;

const SEARCH_DESCRIPTION: &str = "Search one large pasted-input or submitted text attachment artifact owned by the current Worker. Returns bounded matching line snippets; never returns the whole artifact. PDF uses page-labelled embedded text extraction, not OCR/native document input (2 MiB source, 1 MiB extracted text; parser heap/time not hard-bounded).";
const READ_DESCRIPTION: &str = "Read a bounded UTF-8 byte range from one large pasted-input or submitted text attachment artifact owned by the current Worker. Use next_offset for repeated calls instead of requesting the whole artifact. PDF offsets address extracted page-labelled text, not original bytes; extraction is not OCR/native document input (2 MiB source, 1 MiB extracted text; parser heap/time not hard-bounded).";

#[derive(Clone)]
struct ArtifactAccess<St: Store + Clone> {
    store: St,
    session_id: SessionId,
    attachments: Option<tools::attachment::AttachmentReader>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SearchInputArtifactInput {
    /// Opaque artifact id from a pasted-input or submitted text attachment reference.
    artifact_id: String,
    /// Literal case-sensitive text to find.
    query: String,
    /// Maximum matching lines to return (1..=100).
    max_results: Option<usize>,
}

#[derive(Debug, Serialize)]
struct SearchInputArtifactOutput {
    artifact_id: String,
    matches: Vec<SearchMatch>,
    truncated: bool,
}

#[derive(Debug, Serialize)]
struct SearchMatch {
    line: u64,
    byte_offset: u64,
    snippet: String,
}

struct SearchInputArtifactTool<St: Store + Clone> {
    access: ArtifactAccess<St>,
}

#[async_trait]
impl<St> Tool for SearchInputArtifactTool<St>
where
    St: Store + Clone + Send + Sync + 'static,
{
    async fn execute(
        &self,
        input_json: &str,
        _context: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let input: SearchInputArtifactInput =
            serde_json::from_str(input_json).map_err(|error| {
                ToolError::InvalidArgument(format!("invalid SearchInputArtifact input: {error}"))
            })?;
        if input.query.is_empty() || input.query.len() > MAX_QUERY_BYTES {
            return Err(ToolError::InvalidArgument(
                "query must contain 1..=256 UTF-8 bytes".to_string(),
            ));
        }
        let max_results = input
            .max_results
            .unwrap_or(DEFAULT_SEARCH_RESULTS)
            .clamp(1, MAX_SEARCH_RESULTS);
        let (paste_reference, content) =
            read_artifact_text(&self.access, &input.artifact_id).await?;
        if paste_reference.is_none()
            && input
                .max_results
                .is_some_and(|n| n == 0 || n > MAX_SEARCH_RESULTS)
        {
            return Err(ToolError::InvalidArgument(
                "max_results must be 1..=100".into(),
            ));
        }
        let mut matches = Vec::new();
        let mut truncated = false;
        let mut byte_offset = 0_u64;
        for (index, raw_line) in content.split_inclusive('\n').enumerate() {
            let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
            if line.contains(&input.query) {
                if matches.len() == max_results {
                    truncated = true;
                    break;
                }
                matches.push(SearchMatch {
                    line: index as u64 + 1,
                    byte_offset,
                    snippet: truncate_chars(line, MAX_SNIPPET_CHARS),
                });
            }
            byte_offset += raw_line.len() as u64;
        }
        json_output(
            format!("Found {} matching input-file line(s).", matches.len()),
            &SearchInputArtifactOutput {
                artifact_id: input.artifact_id,
                matches,
                truncated,
            },
        )
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReadInputArtifactInput {
    /// Opaque artifact id from a pasted-input or submitted text attachment reference.
    artifact_id: String,
    /// UTF-8 byte offset to start reading. Defaults to 0 and must be a character boundary.
    offset: Option<u64>,
    /// Maximum UTF-8 bytes to return (4..=16384). Defaults to 8192.
    max_bytes: Option<usize>,
}

#[derive(Debug, Serialize)]
struct ReadInputArtifactOutput {
    artifact_id: String,
    offset: u64,
    content: String,
    next_offset: Option<u64>,
    truncated: bool,
}

struct ReadInputArtifactTool<St: Store + Clone> {
    access: ArtifactAccess<St>,
}

#[async_trait]
impl<St> Tool for ReadInputArtifactTool<St>
where
    St: Store + Clone + Send + Sync + 'static,
{
    async fn execute(
        &self,
        input_json: &str,
        _context: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let input: ReadInputArtifactInput = serde_json::from_str(input_json).map_err(|error| {
            ToolError::InvalidArgument(format!("invalid ReadInputArtifact input: {error}"))
        })?;
        let offset = input.offset.unwrap_or(0);
        let max_bytes = input
            .max_bytes
            .unwrap_or(DEFAULT_READ_BYTES)
            .clamp(4, MAX_READ_BYTES);
        let (paste_reference, content) =
            read_artifact_text(&self.access, &input.artifact_id).await?;
        if paste_reference.is_none()
            && input
                .max_bytes
                .is_some_and(|n| !(4..=MAX_READ_BYTES).contains(&n))
        {
            return Err(ToolError::InvalidArgument(
                "max_bytes must be 4..=16384".into(),
            ));
        }
        let offset = usize::try_from(offset).map_err(|_| {
            ToolError::InvalidArgument("offset exceeds the artifact size".to_string())
        })?;
        if offset > content.len() || !content.is_char_boundary(offset) {
            return Err(ToolError::InvalidArgument(
                "offset must be a UTF-8 character boundary within the artifact".to_string(),
            ));
        }
        let mut end = offset.saturating_add(max_bytes).min(content.len());
        while end > offset && !content.is_char_boundary(end) {
            end -= 1;
        }
        let output = content[offset..end].to_string();
        let next_offset = (end < content.len()).then_some(end as u64);
        let truncated = next_offset.is_some();

        json_output(
            format!("Read {} input-file byte(s).", output.len()),
            &ReadInputArtifactOutput {
                artifact_id: input.artifact_id,
                offset: offset as u64,
                content: output,
                next_offset,
                truncated,
            },
        )
    }
}

pub(crate) fn search_input_artifact_tool_with_attachments<St>(
    store: St,
    session_id: SessionId,
    attachments: tools::attachment::AttachmentReader,
) -> ToolDefinition
where
    St: Store + Clone + Send + Sync + 'static,
{
    Arc::new(move || {
        let schema = serde_json::to_value(schemars::schema_for!(SearchInputArtifactInput))
            .unwrap_or_else(|_| serde_json::json!({}));
        let meta = ToolMeta::new("SearchInputArtifact")
            .description(SEARCH_DESCRIPTION)
            .input_schema(schema);
        let tool: Arc<dyn Tool> = Arc::new(SearchInputArtifactTool {
            access: ArtifactAccess {
                store: store.clone(),
                session_id,
                attachments: Some(attachments.clone()),
            },
        });
        (meta, tool)
    })
}

pub(crate) fn read_input_artifact_tool_with_attachments<St>(
    store: St,
    session_id: SessionId,
    attachments: tools::attachment::AttachmentReader,
) -> ToolDefinition
where
    St: Store + Clone + Send + Sync + 'static,
{
    Arc::new(move || {
        let schema = serde_json::to_value(schemars::schema_for!(ReadInputArtifactInput))
            .unwrap_or_else(|_| serde_json::json!({}));
        let meta = ToolMeta::new("ReadInputArtifact")
            .description(READ_DESCRIPTION)
            .input_schema(schema);
        let tool: Arc<dyn Tool> = Arc::new(ReadInputArtifactTool {
            access: ArtifactAccess {
                store: store.clone(),
                session_id,
                attachments: Some(attachments.clone()),
            },
        });
        (meta, tool)
    })
}

fn json_output(summary: String, value: &impl Serialize) -> Result<ToolOutput, ToolError> {
    let content = serde_json::to_string(value)
        .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
    Ok(ToolOutput {
        summary,
        content: Some(content),
        attachments: Vec::new(),
    })
}

async fn read_artifact_text<St: Store + Clone>(
    access: &ArtifactAccess<St>,
    artifact_id: &str,
) -> Result<(Option<PasteArtifactRef>, String), ToolError> {
    match access
        .store
        .read_paste_artifact(access.session_id, artifact_id)
    {
        Ok((reference, content)) => Ok((Some(reference), content)),
        Err(StoreError::PasteArtifactNotFound(_)) => {
            let service = access.attachments.as_ref().ok_or_else(|| {
                input_error(
                    Some(artifact_id),
                    "paste not found in this Session; attachment read service not provided",
                )
            })?;
            let content =
                tools::attachment::read_attachment_text(service.clone(), artifact_id.into())
                    .await
                    .map_err(|error| fallback_error(artifact_id, error))?;
            Ok((None, content))
        }
        Err(error) => Err(input_error(Some(artifact_id), paste_failure(error))),
    }
}

fn paste_failure(error: StoreError) -> &'static str {
    match error {
        StoreError::Io(_) => "paste storage I/O failure",
        StoreError::Serde(_) => "stored paste JSON could not be decoded",
        StoreError::PasteArtifactIntegrity(_) => "paste failed its integrity check",
        StoreError::Corrupt { .. } => "Session store integrity failure during paste lookup",
        StoreError::PasteArtifactUnsupported => "paste storage unsupported",
        _ => "paste storage unavailable",
    }
}

fn fallback_error(artifact_id: &str, error: tools::attachment::AttachmentReadError) -> ToolError {
    use tools::attachment::AttachmentReadError as E;
    // Do not forward arbitrary provider strings or imply a binding on denied lookups.
    let cause = match error {
        E::PermissionDenied(_) => {
            return input_error(
                None,
                "paste lookup unsuccessful; attachment permission denied",
            );
        }
        E::NotReferenced => {
            return input_error(
                None,
                "paste lookup unsuccessful; no current Session input attachment reference",
            );
        }
        E::Unavailable(_) => "attachment authority check, service or storage unavailable".into(),
        E::Unsupported(_) => {
            "unsupported attachment content; use ViewImage for supported images".into()
        }
        E::Corrupt => "attachment input integrity or UTF-8 check failed".into(),
        E::Missing
        | E::TooLarge
        | E::ReadTaskFailed
        | E::PdfSourceTooLarge
        | E::PdfExtraction(_)
        | E::PdfTextTooLarge
        | E::NoReadableText => error.to_string(),
    };
    input_error(
        Some(artifact_id),
        &format!("paste not found in this Session; attachment fallback: {cause}"),
    )
}

fn input_error(artifact_id: Option<&str>, cause: &str) -> ToolError {
    // Echo only canonical request IDs, never a path, stored value or decoder message.
    let request = artifact_id
        .filter(|id| uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == *id))
        .unwrap_or("(see tool call)");
    ToolError::ExecutionFailed(format!(
        "Requested artifact_id={request}: {cause}; no text returned by this call. Check the original reference in the current Session input and prior tool results for ranges already read."
    ))
}

fn truncate_chars(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let truncated = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use agen::tool::ToolExecutionContext;
    use session_store::{FsStore, PasteArtifactLimits, Store, new_session_id};

    use super::*;

    #[tokio::test]
    async fn search_and_read_are_bounded_and_owner_scoped() {
        let temp = tempfile::TempDir::new().unwrap();
        let store = FsStore::new(temp.path()).unwrap();
        let owner = new_session_id();
        let other = new_session_id();
        let content = (0..700)
            .map(|index| format!("line {index}: needle {}", "x".repeat(80)))
            .collect::<Vec<_>>()
            .join("\n");
        let artifact = store
            .write_paste_artifact(owner, "entry-1", &content, PasteArtifactLimits::default())
            .unwrap();

        let search = SearchInputArtifactTool {
            access: ArtifactAccess {
                store: store.clone(),
                session_id: owner,
                attachments: None,
            },
        };
        let searched = search
            .execute(
                &serde_json::json!({
                    "artifact_id": artifact.artifact_id,
                    "query": "needle",
                    "max_results": 3
                })
                .to_string(),
                ToolExecutionContext::default(),
            )
            .await
            .unwrap();
        let searched: serde_json::Value =
            serde_json::from_str(searched.content.as_deref().unwrap()).unwrap();
        assert_eq!(searched["matches"].as_array().unwrap().len(), 3);
        assert_eq!(searched["artifact_id"], artifact.artifact_id);
        assert_eq!(searched["truncated"], true);

        let read = ReadInputArtifactTool {
            access: ArtifactAccess {
                store: store.clone(),
                session_id: owner,
                attachments: None,
            },
        };
        let read_output = read
            .execute(
                &serde_json::json!({
                    "artifact_id": artifact.artifact_id,
                    "offset": 2,
                    "max_bytes": 999999
                })
                .to_string(),
                ToolExecutionContext::default(),
            )
            .await
            .unwrap();
        let read_output: serde_json::Value =
            serde_json::from_str(read_output.content.as_deref().unwrap()).unwrap();
        assert!(read_output["content"].as_str().unwrap().len() <= MAX_READ_BYTES);
        assert_eq!(read_output["artifact_id"], artifact.artifact_id);
        assert_eq!(read_output["offset"], 2);
        assert_eq!(read_output["truncated"], true);
        assert!(read_output["next_offset"].as_u64().is_some());

        let foreign = ArtifactAccess {
            store,
            session_id: other,
            attachments: None,
        };
        let error = both_errors(foreign.clone(), &artifact.artifact_id).await;
        assert!(error.contains("paste not found") && error.contains("not provided"));
        assert!(error.contains(&artifact.artifact_id));
        let invalid = both_errors(foreign, "../private\n").await;
        assert!(!invalid.contains("private"));
    }

    async fn both_errors(access: ArtifactAccess<FsStore>, id: &str) -> String {
        let input = serde_json::json!({"artifact_id": id, "query": "needle"}).to_string();
        let read = ReadInputArtifactTool {
            access: access.clone(),
        };
        let search = SearchInputArtifactTool { access };
        let message = read
            .execute(&input, Default::default())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            message,
            search
                .execute(&input, Default::default())
                .await
                .unwrap_err()
                .to_string()
        );
        message
    }

    #[tokio::test]
    async fn damaged_paste_reports_the_read_stage_without_switching_sources() {
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let store = FsStore::new(temp.path()).unwrap();
        let session_id = new_session_id();
        let artifact = store
            .write_paste_artifact(
                session_id,
                "private-entry",
                "private",
                PasteArtifactLimits::default(),
            )
            .unwrap();
        let id = &artifact.artifact_id;
        let path = temp
            .path()
            .join(session_id.to_string())
            .join("artifacts/paste")
            .join(format!("{id}.json"));
        let access = ArtifactAccess {
            store,
            session_id,
            attachments: Some(Arc::new(
                crate::feature::builtin::attachment_read::BoundAttachmentReader {
                    read: Arc::new(|_| {
                        Ok(tools::attachment::AttachmentContent {
                            media_type: "text/plain".into(),
                            bytes: b"wrong source".to_vec(),
                        })
                    }),
                },
            )),
        };
        fs::write(
            &path,
            serde_json::json!({"reference": artifact, "content": "changed"}).to_string(),
        )
        .unwrap();
        let mismatch = both_errors(access.clone(), id).await;
        fs::write(&path, br#"{"reference":"private"}"#).unwrap();
        let decode = both_errors(access.clone(), id).await;
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let io = both_errors(access, id).await;
        assert_ne!(decode, io);
        for (error, cause) in [(mismatch, "integrity"), (decode, "JSON"), (io, "I/O")] {
            assert!(error.contains(cause) && error.contains(id), "{error}");
            assert!(error.contains("no text returned") && error.contains("Session input"));
            assert!(!error.contains("private") && !error.contains(&session_id.to_string()));
        }
    }

    #[test]
    fn unsupported_store_and_untrusted_provider_details_are_safe() {
        use tools::attachment::AttachmentReadError as E;
        assert!(paste_failure(StoreError::PasteArtifactUnsupported).contains("unsupported"));
        for error in [
            E::Unsupported("private".into()),
            E::Unavailable("private".into()),
            E::PermissionDenied("private".into()),
        ] {
            let message = fallback_error("private", error).to_string();
            assert!(!message.contains("private"));
        }
    }
}
