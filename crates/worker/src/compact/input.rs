//! Pure compaction input projection and summary validation.
//!
//! Input metadata, not text markers, selects the inherited summary and retained
//! material. Projection keeps entry identity attached to every surviving item.

use std::collections::HashMap;
use std::path::PathBuf;

use agen::{EngineError, HistoryEntry, Item};
use protocol::ErrorCode;

use crate::compact::diagnostic::CompactFailureCapture;
use crate::session_history::SessionHistoryMetadata;
use crate::worker::{WorkerError, WorkerRunResult};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompactionImageReference {
    pub(crate) target_workdir: Option<String>,
    pub(crate) path: String,
}

#[derive(serde::Deserialize)]
pub(crate) struct ViewImageCallArguments {
    #[serde(default)]
    target_workdir: Option<String>,
    path: String,
}

/// Remove binary bodies from the immutable capture exposed to the compactor.
pub(crate) fn project_compactor_capture_attachments<A>(entries: &mut [HistoryEntry<A>]) -> usize {
    let mut projected = 0;
    for entry in entries {
        if let Item::ToolResult { attachments, .. } = &mut entry.item
            && !attachments.is_empty()
        {
            attachments.clear();
            projected += 1;
        }
    }
    projected
}

/// Remove every durable binary attachment from the compacted tail and preserve
/// re-readable ViewImage origins as related-file references.
pub(crate) fn project_compaction_attachments<'a>(
    items: impl IntoIterator<Item = &'a mut Item>,
    default_workdir_alias: Option<&str>,
) -> Vec<CompactionImageReference> {
    let items = items.into_iter().collect::<Vec<_>>();
    let view_image_calls = items
        .iter()
        .filter_map(|item| match &**item {
            Item::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } if name == "ViewImage" => serde_json::from_str::<ViewImageCallArguments>(arguments)
                .ok()
                .map(|arguments| {
                    (
                        call_id.clone(),
                        CompactionImageReference {
                            target_workdir: arguments
                                .target_workdir
                                .or_else(|| default_workdir_alias.map(str::to_string)),
                            path: arguments.path,
                        },
                    )
                }),
            _ => None,
        })
        .collect::<HashMap<_, _>>();

    let mut references = Vec::new();
    for item in items {
        let Item::ToolResult {
            call_id,
            attachments,
            ..
        } = item
        else {
            continue;
        };
        if attachments.is_empty() {
            continue;
        }
        attachments.clear();
        if let Some(reference) = view_image_calls.get(call_id)
            && !references.contains(reference)
        {
            references.push(reference.clone());
        }
    }
    references
}

pub(crate) fn build_related_file_message(
    references: &[PathBuf],
    image_references: &[CompactionImageReference],
) -> Option<Item> {
    if references.is_empty() && image_references.is_empty() {
        return None;
    }

    let mut lines = Vec::with_capacity(references.len() + image_references.len());
    for reference in references {
        let path = reference.display().to_string();
        if image_references
            .iter()
            .any(|image| image.target_workdir.is_none() && image.path == path)
        {
            continue;
        }
        lines.push(format!("- {path}"));
    }
    for reference in image_references {
        match reference.target_workdir.as_deref() {
            Some(target_workdir) => lines.push(format!(
                "- {} (image; use ViewImage with target_workdir {:?})",
                reference.path, target_workdir
            )),
            None => lines.push(format!("- {} (image; use ViewImage)", reference.path)),
        }
    }

    Some(Item::system_message(format!(
        "[Related files — contents not included]\n{}\n\
         Use Read for text files and ViewImage for image references when their current contents \
         are needed.",
        lines.join("\n")
    )))
}

pub(crate) fn summary_shrink_prompt(
    summary_tokens: u64,
    summary_max_tokens: u64,
    summary_target_tokens: u64,
) -> String {
    format!(
        "Your `write_summary` output is too large (≈{summary_tokens} tokens; max \
         {summary_max_tokens}). Rewrite it now with `write_summary`, preserving the \
         same five sections. Compress duplicate explanations and old work details \
         first; preserve ongoing goals and user directives from the initial summary \
         and segment, including scope, prohibitions, completion conditions and \
         exception-reporting duties. Apply explicit later changes/retractions and \
         retain uncertainty; do not replace the original request with recovery \
         procedures or recent progress. Target ≈{summary_target_tokens} tokens."
    )
}

/// Select only the Host's typed summary, never a marker in ordinary content.
/// Invalid/duplicate Host summaries are a broken seed contract, not permission
/// to silently omit inherited instructions.
pub(crate) fn initial_compaction_summary(
    entries: &[HistoryEntry<SessionHistoryMetadata>],
) -> Result<Option<String>, WorkerError> {
    let mut summaries = entries.iter().filter(|entry| {
        crate::session_history::compaction_use(&entry.annotation)
            == session_store::InputCompactionUse::OpeningSummary
    });
    let Some(entry) = summaries.next() else {
        return Ok(None);
    };
    if summaries.next().is_some() {
        return Err(WorkerError::InvalidState(
            "multiple Host compaction summaries in active history".into(),
        ));
    }
    if !matches!(
        &entry.item,
        Item::Message {
            role: agen::Role::System,
            ..
        }
    ) {
        return Err(WorkerError::InvalidState(
            "Host compaction summary must be a system message".into(),
        ));
    }
    let body = entry
        .item
        .as_text()
        .and_then(|text| text.strip_prefix(crate::session_history::COMPACTION_SUMMARY_HEADER))
        .ok_or_else(|| {
            WorkerError::InvalidState("Host compaction summary header is missing".into())
        })?;
    Ok(Some(body.to_string()))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SummaryInputOptions {
    pub(crate) overview_target_tokens: u64,
    pub(crate) overview_warning_tokens: u64,
    pub(crate) overview_deadline_tokens: u64,
    pub(crate) summary_target_tokens: u64,
}

#[derive(Debug)]
pub(crate) struct SummaryInputBuild {
    pub(crate) text: String,
    pub(crate) overview_tokens: u64,
    pub(crate) warning_exceeded: bool,
    pub(crate) deadline_fallback_used: bool,
}

/// Build mandatory full Host-summary input plus a bounded prefix overview,
/// recently-touched files and current tasks. Overview budgets never apply to
/// the summary; the complete request is checked by the compaction interceptor.
pub(crate) fn build_summary_input(
    items: &[Item],
    initial_summary: Option<&str>,
    default_refs: &[PathBuf],
    task_snapshot: Option<&str>,
    options: SummaryInputOptions,
) -> SummaryInputBuild {
    let overview = build_summary_overview(
        items,
        options.overview_target_tokens,
        options.overview_deadline_tokens,
    );
    let overview_tokens = estimate_text_tokens(overview.len());
    let warning_exceeded =
        options.overview_warning_tokens > 0 && overview_tokens > options.overview_warning_tokens;
    let deadline_fallback_used =
        options.overview_deadline_tokens > 0 && overview_tokens > options.overview_deadline_tokens;
    let overview = if deadline_fallback_used {
        build_coarse_summary_overview(items, options.overview_deadline_tokens)
    } else {
        overview
    };
    let overview_tokens = estimate_text_tokens(overview.len());

    let mut out = String::new();
    out.push_str(&format!(
        "Summarise this session into a structured summary of about {} tokens and \
         nominate files the next session needs. The conversation below is a \
         bounded overview/index, not the full transcript. A separately supplied initial \
         compaction summary is complete, mandatory source material. Preserve ongoing \
         user goals and directives from it and from this segment's user messages; \
         confirm important wording with exploration rather than reconstructing the \
         request from recent progress. Retained tail entries remain verbatim in the \
         next session and are outside this prefix overview. Use tools to inspect \
         current files when deciding auto-read/reference output.\n\n",
        options.summary_target_tokens
    ));
    if let Some(summary) = initial_summary {
        out.push_str("## Initial compaction summary (full text)\n");
        out.push_str(summary);
        out.push_str("\n\n## End initial compaction summary\n\n");
    }
    if !default_refs.is_empty() {
        out.push_str(
            "These files were touched recently in this session. Use `read_file` \
             on text files as needed, then call `mark_read_required` for UTF-8 text \
             whose contents the next session must have. Call `add_reference` for images, \
             binary files, and files it should know about by name only.\n\n## Referenced files\n",
        );
        for p in default_refs {
            out.push_str("- ");
            out.push_str(&p.display().to_string());
            out.push('\n');
        }
        out.push('\n');
    }
    if let Some(task_snapshot) = task_snapshot {
        out.push_str(
            "## Current Session TaskStore\n\
             This is a bounded view of current tasks. Use it as source material for the \
             summary, especially active (pending/inprogress) tasks, but not as a \
             replacement for user goals, directives or completion conditions. Do not edit tasks \
             from the compact worker.\n",
        );
        out.push_str(task_snapshot);
        out.push_str("\n\n");
    }
    out.push_str("## Conversation overview/index\n");
    out.push_str(&overview);
    out.push_str("\n\nWhen you are done, call `write_summary` with the final 5-section text.");

    SummaryInputBuild {
        text: out,
        overview_tokens,
        warning_exceeded,
        deadline_fallback_used,
    }
}

pub(crate) fn build_summary_overview(
    items: &[Item],
    target_tokens: u64,
    deadline_tokens: u64,
) -> String {
    let target_bytes = token_budget_bytes(target_tokens).max(1024);
    let deadline_bytes = token_budget_bytes(deadline_tokens).max(target_bytes);
    let mut out = String::new();
    write_overview_header(items, &mut out);
    out.push_str("\n## Recent user/assistant/system messages\n");

    let mut selected = Vec::new();
    let mut omitted_messages = 0usize;
    for (idx, item) in items.iter().enumerate().rev() {
        let Some(entry) = message_overview_entry(idx, item, 2_000) else {
            continue;
        };
        let projected = out
            .len()
            .saturating_add(selected.iter().map(String::len).sum::<usize>())
            .saturating_add(entry.len())
            .saturating_add(2);
        if projected > target_bytes && !selected.is_empty() {
            omitted_messages += 1;
            continue;
        }
        selected.push(entry);
        if projected >= target_bytes {
            break;
        }
    }
    selected.reverse();
    for entry in selected {
        out.push_str(&entry);
        out.push_str("\n\n");
    }
    if omitted_messages > 0 {
        out.push_str(&format!(
            "[Overview omitted {omitted_messages} older message(s) to stay near target.]\n\n"
        ));
    }

    append_tool_index(items, &mut out, target_bytes, deadline_bytes);
    out
}

pub(crate) fn build_coarse_summary_overview(items: &[Item], deadline_tokens: u64) -> String {
    let deadline_bytes = token_budget_bytes(deadline_tokens).max(1024);
    let mut out = String::new();
    write_overview_header(items, &mut out);
    out.push_str("\n## Coarse recent message index\n");
    for (idx, item) in items.iter().enumerate().rev() {
        let Some(entry) = message_overview_entry(idx, item, 240) else {
            continue;
        };
        if out.len().saturating_add(entry.len()).saturating_add(2) > deadline_bytes {
            break;
        }
        out.push_str(&entry);
        out.push_str("\n\n");
    }
    out
}

pub(crate) fn write_overview_header(items: &[Item], out: &mut String) {
    let mut messages = 0usize;
    let mut tool_calls = 0usize;
    let mut tool_results = 0usize;
    let mut reasoning = 0usize;
    for item in items {
        match item {
            Item::Message { .. } => messages += 1,
            Item::AssistantResponseBoundary { .. } => {}
            Item::ToolCall { .. } => tool_calls += 1,
            Item::ToolResult { .. } => tool_results += 1,
            Item::Reasoning { .. } => reasoning += 1,
        }
    }
    out.push_str(&format!(
        "Items summarized: {} total; {messages} message(s), {tool_calls} tool call(s), \
         {tool_results} tool result(s), {reasoning} reasoning item(s). Tool call \
         arguments, tool result full content, and reasoning bodies are omitted from \
         this initial input.\n",
        items.len()
    ));
}

pub(crate) fn append_tool_index(
    items: &[Item],
    out: &mut String,
    target_bytes: usize,
    deadline_bytes: usize,
) {
    let mut entries = Vec::new();
    for (idx, item) in items.iter().enumerate().rev() {
        match item {
            Item::ToolCall { name, .. } => entries.push(format!("[{idx} ToolCall] {name}")),
            Item::ToolResult { summary, .. } => entries.push(format!(
                "[{idx} ToolResult] {}",
                truncate_chars(summary, 240)
            )),
            _ => {}
        }
        if entries.len() >= 24 {
            break;
        }
    }
    if entries.is_empty() {
        return;
    }
    entries.reverse();
    out.push_str("## Recent tool index (content omitted)\n");
    for entry in entries {
        let projected = out.len().saturating_add(entry.len()).saturating_add(1);
        if projected > deadline_bytes || (projected > target_bytes && out.contains("ToolResult")) {
            out.push_str("[Additional tool index entries omitted.]\n");
            break;
        }
        out.push_str(&entry);
        out.push('\n');
    }
}

pub(crate) fn message_overview_entry(idx: usize, item: &Item, max_chars: usize) -> Option<String> {
    let Item::Message { role, content, .. } = item else {
        return None;
    };
    let role_label = match role {
        agen::Role::User => "User",
        agen::Role::Assistant => "Assistant",
        agen::Role::System => "System",
    };
    let text: String = content
        .iter()
        .map(|p| p.as_text())
        .collect::<Vec<_>>()
        .join("");
    Some(format!(
        "[{idx} {role_label}] {}",
        truncate_chars(&text, max_chars)
    ))
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out = text.chars().take(max_chars).collect::<String>();
    out.push_str("… [truncated]");
    out
}

pub(crate) fn estimate_text_tokens(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(4)
}

pub(crate) fn token_budget_bytes(tokens: u64) -> usize {
    tokens.saturating_mul(4).min(usize::MAX as u64) as usize
}

pub(crate) fn ensure_compaction_internal_turn_succeeded(
    outcome: Option<crate::internal_worker::InternalWorkerTurnOutcome>,
    capture: &CompactFailureCapture,
) -> Result<(), WorkerError> {
    use crate::internal_worker::InternalWorkerTurnOutcome;

    match &outcome {
        Some(InternalWorkerTurnOutcome::Completed(WorkerRunResult::Finished)) => capture.clear(),
        Some(InternalWorkerTurnOutcome::Completed(WorkerRunResult::LimitReached)) => {
            capture.record_fallback("turn_limit")
        }
        Some(InternalWorkerTurnOutcome::Completed(WorkerRunResult::Interrupted {
            code, ..
        })) => capture.record_fallback(match code {
            ErrorCode::ProviderError => "provider_interrupted",
            ErrorCode::ToolError => "tool_interrupted",
            _ => "engine_interrupted",
        }),
        Some(InternalWorkerTurnOutcome::Completed(WorkerRunResult::Paused)) => {
            capture.record_fallback("unexpected_pause")
        }
        Some(InternalWorkerTurnOutcome::Failed { .. }) => capture.record_fallback("worker_failed"),
        None => capture.record_fallback("missing_turn_outcome"),
        _ => {}
    }
    match outcome {
        Some(InternalWorkerTurnOutcome::Completed(WorkerRunResult::Finished)) => Ok(()),
        Some(InternalWorkerTurnOutcome::Completed(WorkerRunResult::LimitReached)) => {
            Err(WorkerError::Engine(EngineError::Aborted(
                "compactor Internal Worker reached its turn limit".to_string(),
            )))
        }
        Some(InternalWorkerTurnOutcome::Completed(WorkerRunResult::Interrupted {
            message,
            ..
        })) => Err(WorkerError::Engine(EngineError::Aborted(message))),
        Some(InternalWorkerTurnOutcome::Completed(
            WorkerRunResult::Cancelled | WorkerRunResult::RolledBack,
        )) => Err(WorkerError::CompactCancelled),
        Some(InternalWorkerTurnOutcome::Completed(WorkerRunResult::Paused)) => Err(
            WorkerError::InvalidState("compactor Internal Worker paused unexpectedly".to_string()),
        ),
        Some(InternalWorkerTurnOutcome::Failed { message }) => {
            Err(WorkerError::InvalidState(message))
        }
        None => Err(WorkerError::InvalidState(
            "compactor Internal Worker stopped without a typed turn outcome".to_string(),
        )),
    }
}
