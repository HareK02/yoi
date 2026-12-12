//! Explicit, binary-safe copies from the Session read service to an existing
//! authorized Workdir route. Neither a service handle nor an alias grants access.
//!
//! Absence of an overwrite hash means create-new, including on exact retry. An
//! explicit hash fences replacement using the provider's existing write contract;
//! it is not a durable replay key. No automatic retry or rollback is attempted.
//! After lost responses/IO errors/forced close, inspect the selected destination
//! and compare its SHA-256 before deciding what to do. A matching file proves
//! content, not which call created it. Arbitrary external editors are not locked
//! by the provider's preimage check; this is not an external-writer transaction.
//!
//! One pipeline per installed tool owns at most a 10 MiB original. The service
//! additionally allocates bounded replay/JSON/base64 buffers (see attachment).
//! Bytes move into WriteRequest without a consumer clone. Provider-specific write
//! ceilings may be smaller; the consumer never chunks around them. Remote JSON
//! encoding can need up to four bytes per source byte plus framing. Replacement
//! hashes use a fixed-size provider buffer rather than retaining the preimage;
//! ordinary local providers may still scan an unbounded total destination length.
//! These bounds are not a process-heap or cancellation-latency guarantee. The
//! semaphore travels through spawn_blocking so forced close cannot admit more
//! reads while an uncancellable decode still runs. No content cache is retained.
//!
//! Acknowledged cooperative cancellation before write admission prevents the
//! write. Unregistered calls reject cancellation rather than claiming a stop.
//! Once the provider write is dispatched, await its actual result: cancellation
//! is not rollback. A forced close has unknown outcome. Dropping a read task cannot
//! cause a later write; only this async continuation dispatches mutations.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use agen::tool::{Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolMeta, ToolOutput};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use workdir::{
    ContentHash, WorkdirPath, WorkdirSessionCapability, WorkdirSessionRouter, WriteRequest,
};

use crate::attachment::AttachmentReader;

const MAX_IMPORT_BYTES: usize = 10 * 1024 * 1024;
const DESCRIPTION: &str = "Copy one current Session attachment original (<=10 MiB, subject to smaller destination provider limits) into an explicitly selected Workdir alias and logical path. Original bytes stay unchanged; no base64 relay. Default is create-new: existing destinations conflict, including exact retries. To explicitly replace a file, supply its observed SHA-256 as overwrite_expected_sha256; changed/missing files conflict. Both current Session read and existing Workdir write authorization apply. No auto-retry: after interruption/unknown outcome inspect destination bytes/digest before resubmitting. Acknowledged cancellation before write admission prevents writing; after admission the provider may commit. Unregistered cancellation is not confirmed. No exactly-once or external-editor transaction guarantee.";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ImportParams {
    /// Original reference delivered by this Session's committed input.
    artifact_id: String,
    /// Explicit Worker-local Workdir attachment alias; never an implicit selection.
    target_workdir: String,
    /// Ordinary file path in the selected attachment's current logical coordinates.
    file_path: String,
    /// Explicit replacement only: SHA-256 of the destination preimage, 64 hex digits.
    #[serde(default)]
    overwrite_expected_sha256: Option<String>,
}

#[derive(Serialize)]
struct ImportResult {
    artifact_id: String,
    target_workdir: String,
    attachment_generation: u64,
    file_path: WorkdirPath,
    sha256: String,
    bytes_written: usize,
    created: bool,
}

type Executions = Arc<Mutex<HashMap<String, (String, Arc<AtomicBool>)>>>;
struct ExecutionGuard {
    executions: Executions,
    id: String,
}
impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        self.executions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

struct ImportAttachmentTool {
    router: Arc<WorkdirSessionRouter>,
    reader: AttachmentReader,
    pipeline: Arc<Semaphore>,
    executions: Executions,
}

fn parse_hash(value: &str) -> Result<ContentHash, ToolError> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ToolError::InvalidArgument(
            "overwrite_expected_sha256 must contain exactly 64 hex digits".into(),
        ));
    }
    let mut hash = [0; 32];
    for (i, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).expect("validated hex");
    }
    Ok(hash)
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<(), ToolError> {
    if cancelled.load(Ordering::Acquire) {
        Err(ToolError::Cancelled(
            "Attachment import cancelled before write dispatch; no destination write was sent"
                .to_string()
                .into(),
        ))
    } else {
        Ok(())
    }
}

#[async_trait]
impl Tool for ImportAttachmentTool {
    async fn execute(
        &self,
        input: &str,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: ImportParams = serde_json::from_str(input).map_err(|e| {
            ToolError::InvalidArgument(format!("invalid ImportAttachment input: {e}"))
        })?;
        let path = WorkdirPath::new(&params.file_path).map_err(crate::ToolsError::from)?;
        let expected_hash = params
            .overwrite_expected_sha256
            .as_deref()
            .map(parse_hash)
            .transpose()?;
        let selected = crate::routing::resolve_session(
            &self.router,
            Some(&params.target_workdir),
            WorkdirSessionCapability::Write,
        )?;
        let id = ctx.execution_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut executions = self
                .executions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if executions.contains_key(&id) {
                return Err(ToolError::InvalidArgument(
                    "attachment import execution is already running; no retry was started".into(),
                ));
            }
            executions.insert(id.clone(), (ctx.call_id, cancelled.clone()));
        }
        let _guard = ExecutionGuard {
            executions: self.executions.clone(),
            id,
        };
        let permit =
            self.pipeline.clone().acquire_owned().await.map_err(|_| {
                ToolError::ExecutionFailed("attachment import pipeline closed".into())
            })?;
        check_cancelled(&cancelled)?;
        let reader = self.reader.clone();
        let artifact_id = params.artifact_id.clone();
        let (original, _permit) =
            tokio::task::spawn_blocking(move || (reader.read(&artifact_id), permit))
                .await
                .map_err(|_| {
                    ToolError::ExecutionFailed(
                        "attachment read task failed; no destination write was sent".into(),
                    )
                })?;
        check_cancelled(&cancelled)?;
        let original = original?;
        if original.bytes.len() > MAX_IMPORT_BYTES {
            return Err(crate::attachment::AttachmentReadError::TooLarge.into());
        }
        let bytes = original.bytes.len();
        let sha256 = Sha256::digest(&original.bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        // The retained routed session rejects revocation/rebinding, and its
        // authorization wrapper/provider recheck write authority and confinement.
        check_cancelled(&cancelled)?;
        let result = selected
            .session
            .write(WriteRequest {
                path: path.clone(),
                content: original.bytes,
                expected_hash,
            })
            .await
            .map_err(|e| {
                crate::WorkdirToolError::operation(
                    workdir::failure::WorkdirFailureOperation::Write,
                    e,
                )
            })?;
        if result.bytes_written != bytes || result.created != expected_hash.is_none() {
            return Err(crate::WorkdirToolError::operation(workdir::failure::WorkdirFailureOperation::Write,
                workdir::WorkdirError::OutcomeUnknown("provider returned an inconsistent import write result; inspect destination before retry".into())).into());
        }
        let result = ImportResult {
            artifact_id: params.artifact_id,
            target_workdir: selected.alias.to_string(),
            attachment_generation: selected.generation,
            file_path: path,
            sha256,
            bytes_written: bytes,
            created: result.created,
        };
        Ok(ToolOutput {
            summary: format!(
                "Copied attachment {} to {}:{} ({} bytes, SHA-256 {}); Session original unchanged",
                result.artifact_id, result.target_workdir, result.file_path, bytes, result.sha256
            ),
            content: Some(serde_json::to_string(&result).expect("import result serialization")),
            attachments: vec![],
        })
    }

    async fn cancel(&self, call_id: &str) -> Result<(), ToolError> {
        let mut found = false;
        for (call, cancelled) in self
            .executions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            if call == call_id {
                cancelled.store(true, Ordering::Release);
                found = true;
            }
        }
        if found {
            Ok(())
        } else {
            Err(ToolError::ExecutionFailed(
                "attachment import is not registered; cancellation cannot be confirmed".into(),
            ))
        }
    }
    async fn cancel_execution(&self, ctx: &ToolExecutionContext) -> Result<(), ToolError> {
        if let Some((_, cancelled)) = self
            .executions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&ctx.execution_id())
        {
            cancelled.store(true, Ordering::Release);
            Ok(())
        } else {
            Err(ToolError::ExecutionFailed(
                "attachment import is not registered; cancellation cannot be confirmed".into(),
            ))
        }
    }
}

/// Only the import consumer needs both the original service and the existing
/// authorized router. Regular Read/Write constructors remain independent.
pub fn import_attachment_tool(
    router: Arc<WorkdirSessionRouter>,
    reader: AttachmentReader,
) -> ToolDefinition {
    let tool: Arc<dyn Tool> = crate::workdir_audit::with_receipts(Arc::new(ImportAttachmentTool {
        router,
        reader,
        pipeline: Arc::new(Semaphore::new(1)),
        executions: Default::default(),
    }));
    Arc::new(move || {
        (
            ToolMeta::new("ImportAttachment")
                .description(DESCRIPTION)
                .input_schema(
                    serde_json::to_value(schemars::schema_for!(ImportParams))
                        .expect("import schema"),
                ),
            tool.clone(),
        )
    })
}

#[cfg(test)]
mod tests;
