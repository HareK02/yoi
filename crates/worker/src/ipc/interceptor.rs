//! Worker-owned `Interceptor` implementation.
//!
//! Bridges Host-owned request preparation and durable notification append with the
//! public `HookRegistry`. Internal mechanisms run first and have full
//! mutable access via the `Interceptor` trait. Hooks then receive
//! event-specific read-only contexts and only return control-flow
//! decisions (continue / skip / abort / pause).

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agen::Item;
use agen::UsageRecord;
use agen::interceptor::{
    AssistantTurnEndContext, Interceptor, InterceptorError, InterceptorErrorCategory,
    InterceptorResult, PendingHistoryAppendsContext, PostToolAction, PreLlmRequestContext,
    PreRequestAction, PreToolAction, PromptAction, PromptSubmitContext, ToolCallInfo,
    ToolResultInfo, TurnEndAction,
};
use agen::tool::ToolOutput;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use tracing::{info, warn};

use crate::compact::metrics_tracker::MetricsTracker;
use crate::compact::state::{AutomaticCompactDecision, CompactState};
use crate::compact::usage_tracker::{UsageTracker, persist_pending_usage};
use session_store::{SystemItem, segment_log};

use crate::hook::{
    HookEventKind, HookPostToolAction, HookPreRequestAction, HookPreToolAction, HookPromptAction,
    HookRegistry, HookTurnEndAction, PreRequestContext, PreRequestInfo, PromptSubmitInfo,
    RegisteredHook, SystemItemAppendHandle, ToolCallSummary, ToolResultSummary, TurnEndInfo,
};
use crate::ipc::notify_buffer::{NotifyBuffer, build_system_item_with_provenance};
use crate::prompt::catalog::PromptCatalog;
use crate::session_history::SessionHistoryMetadata;
use crate::worker::{
    DurableNotificationCommitter, SystemItemCommitter, SystemPromptContributionSource,
};
use agen::HistoryEntry;
use agen::token_counter::total_tokens;

/// Maximum number of bytes copied into `TurnEndInfo::final_text_preview`.
const FINAL_TEXT_PREVIEW_LIMIT: usize = 512;
const INLINE_HOOK_CHAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

async fn call_hook_before_deadline<E: HookEventKind>(
    hook: &RegisteredHook<E>,
    input: &E::Input,
    deadline: tokio::time::Instant,
) -> Result<Option<E::Output>, InterceptorError> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(InterceptorError::new(
            InterceptorErrorCategory::Policy,
            "Worker hook chain exceeded its host-enforced lifecycle deadline",
        ));
    }
    tokio::time::timeout(remaining, hook.call_optional(input))
        .await
        .map_err(|_| {
            InterceptorError::new(
                InterceptorErrorCategory::Policy,
                "Worker hook chain exceeded its host-enforced lifecycle deadline",
            )
        })?
        .map_err(|error| {
            InterceptorError::new(InterceptorErrorCategory::Dependency, error.to_string())
        })
}

pub(crate) struct WorkerInterceptor {
    request_shape: Option<crate::hook::RequestShape>,
    registry: Arc<HookRegistry>,
    compact_state: Option<Arc<CompactState>>,
    /// Shared view of the cumulative UsageRecord timeline. Used with the
    /// per-request `context` to estimate current occupancy for threshold
    /// checks. `None` when compaction is disabled (both thresholds unset).
    usage_history: Option<Arc<Mutex<Vec<UsageRecord>>>>,
    /// In-flight usage records observed during the current run but not yet
    /// persisted into `usage_history`. Subsequent tool-loop LLM calls must
    /// see these records during pre-request safety accounting.
    usage_tracker: Option<Arc<UsageTracker>>,
    /// Metrics produced synchronously while projecting the request (notably
    /// prune.fire/skip). Flushed before the matching request usage so metric
    /// correlation order remains stable at the in-run commit boundary.
    metrics_tracker: Option<Arc<MetricsTracker>>,
    /// Pending-notification buffer drained into `worker.history`
    /// via [`Self::pending_history_appends`] just before the next LLM
    /// request. The Engine `extend`s these into its persistent history
    /// so the LLM has a visible trigger for any reaction it commits.
    pending_notifies: NotifyBuffer,
    /// Submit-scoped stash of resolver-produced typed system items.
    /// Drained inside `on_prompt_submit`, committed as
    /// `LogEntry::AnnotatedSystemItem` entries through `log_writer`, and
    /// returned to the worker as `Item::system_message` via
    /// `PromptAction::ContinueWith`. Populated by `Worker::run`
    /// immediately before handing off to the worker.
    pending_attachments: Arc<Mutex<Vec<SystemItem>>>,
    /// Prompt catalog used to render pending notification entries into the
    /// same system-message text that will be persisted in history.
    prompts: Arc<ArcSwap<PromptCatalog>>,
    /// Workspace scope associated with Prompt projection provenance.
    prompt_workspace_id: Option<String>,
    /// Type-erased commit handle. The interceptor uses it to commit
    /// `LogEntry::AnnotatedSystemItem` entries directly (sync) before
    /// returning the corresponding `Item::system_message`s up to the
    /// worker. `None` in tests / `Worker::new` paths where no writer is
    /// attached.
    log_writer: Option<Arc<dyn SystemItemCommitter>>,
    notification_committer: Option<Arc<dyn DurableNotificationCommitter>>,
    resident_context_source: Option<Arc<dyn SystemPromptContributionSource>>,
    protected_input_supply: crate::worker::ProtectedInputSupply,
    pending_committed_history: Arc<Mutex<VecDeque<HistoryEntry<SessionHistoryMetadata>>>>,
    /// Next turn index assigned by `on_prompt_submit`.
    next_turn_index: AtomicUsize,
    /// Tool calls observed in the current turn (reset on each new prompt).
    tool_calls_this_turn: AtomicUsize,
}

const THRESHOLD_COMPACT_BLOCKED_DIAGNOSTIC: &str =
    "automatic compaction could not make the provider request context safe";

impl WorkerInterceptor {
    #[cfg(test)]
    pub(crate) fn new(
        registry: Arc<HookRegistry>,
        compact_state: Option<Arc<CompactState>>,
        usage_history: Option<Arc<Mutex<Vec<UsageRecord>>>>,
        pending_notifies: NotifyBuffer,
        pending_attachments: Arc<Mutex<Vec<SystemItem>>>,
        prompts: Arc<ArcSwap<PromptCatalog>>,
        log_writer: Option<Arc<dyn SystemItemCommitter>>,
    ) -> Self {
        Self::new_with_history_queue(
            registry,
            compact_state,
            usage_history,
            pending_notifies,
            pending_attachments,
            prompts,
            log_writer,
            Arc::new(Mutex::new(VecDeque::new())),
        )
    }

    pub(crate) fn new_with_history_queue(
        registry: Arc<HookRegistry>,
        compact_state: Option<Arc<CompactState>>,
        usage_history: Option<Arc<Mutex<Vec<UsageRecord>>>>,
        pending_notifies: NotifyBuffer,
        pending_attachments: Arc<Mutex<Vec<SystemItem>>>,
        prompts: Arc<ArcSwap<PromptCatalog>>,
        log_writer: Option<Arc<dyn SystemItemCommitter>>,
        pending_committed_history: Arc<Mutex<VecDeque<HistoryEntry<SessionHistoryMetadata>>>>,
    ) -> Self {
        Self {
            request_shape: None,
            registry,
            compact_state,
            usage_history,
            usage_tracker: None,
            metrics_tracker: None,
            pending_notifies,
            pending_attachments,
            prompts,
            prompt_workspace_id: None,
            log_writer,
            notification_committer: None,
            resident_context_source: None,
            protected_input_supply: Default::default(),
            pending_committed_history,
            next_turn_index: AtomicUsize::new(0),
            tool_calls_this_turn: AtomicUsize::new(0),
        }
    }

    pub(crate) fn with_request_shape(mut self, shape: crate::hook::RequestShape) -> Self {
        self.request_shape = Some(shape);
        self
    }

    pub(crate) fn with_notification_committer(
        mut self,
        committer: Option<Arc<dyn DurableNotificationCommitter>>,
    ) -> Self {
        self.notification_committer = committer;
        self
    }

    pub(crate) fn with_usage_tracker(mut self, usage_tracker: Arc<UsageTracker>) -> Self {
        self.usage_tracker = Some(usage_tracker);
        self
    }

    pub(crate) fn with_metrics_tracker(mut self, metrics_tracker: Arc<MetricsTracker>) -> Self {
        self.metrics_tracker = Some(metrics_tracker);
        self
    }

    pub(crate) fn with_resident_context_source(
        mut self,
        source: Option<Arc<dyn SystemPromptContributionSource>>,
    ) -> Self {
        self.protected_input_supply
            .set_prompt_source(source.clone());
        self.resident_context_source = source;
        self
    }

    pub(crate) fn with_protected_input_supply(
        mut self,
        supply: crate::worker::ProtectedInputSupply,
    ) -> Self {
        self.protected_input_supply = supply;
        self
    }

    pub(crate) fn with_prompt_workspace_id(mut self, workspace_id: Option<String>) -> Self {
        self.prompt_workspace_id = workspace_id;
        self
    }

    /// Commit each `SystemItem` as its own `LogEntry::AnnotatedSystemItem`
    /// entry through the attached writer (no-op when no writer is
    /// wired). Sync — writes complete before the matching
    /// `Item::system_message`s reach the worker via
    /// `ContinueWith` / `pending_history_appends`, so on-disk order
    /// matches worker-history order.
    fn commit_system_items_with_extensions(
        &self,
        items: &[(
            SystemItem,
            Vec<session_store::SessionExtension>,
            Option<session_store::LoggedSessionHistoryOrigin>,
        )],
    ) -> Result<(), session_store::StoreError> {
        let Some(writer) = self.log_writer.as_ref() else {
            return Ok(());
        };
        for (item, extensions, history_provenance) in items {
            writer.commit_system_item_with_extensions_then(
                item.clone(),
                extensions.clone(),
                history_provenance.clone(),
                &mut |entry| {
                    self.pending_committed_history
                        .lock()
                        .expect("pending committed history poisoned")
                        .push_back(entry.clone());
                    if let Some(source) = self.resident_context_source.as_ref() {
                        source.system_item_committed(item, &entry.annotation);
                    }
                },
            )?;
        }
        Ok(())
    }

    fn commit_system_items(&self, items: &[SystemItem]) -> Result<(), session_store::StoreError> {
        self.commit_system_items_with_extensions(
            &items
                .iter()
                .cloned()
                .map(|item| (item, Vec::new(), None))
                .collect::<Vec<_>>(),
        )
    }

    fn commit_system_entries(
        &self,
        entries: &[session_store::LoggedSystemHistoryEntry],
    ) -> Result<(), session_store::StoreError> {
        let Some(writer) = &self.log_writer else {
            return Ok(());
        };
        for entry in entries {
            writer.commit_annotated_system_item_then(
                entry.clone(),
                Vec::new(),
                &mut |history| {
                    self.pending_committed_history
                        .lock()
                        .expect("pending committed history poisoned")
                        .push_back(history.clone());
                    if let Some(source) = &self.resident_context_source {
                        source.system_item_committed(&entry.item, &history.annotation);
                    }
                },
            )?;
        }
        Ok(())
    }

    // Both request phases use this same render/provenance/commit/requeue path.
    fn append_pending_notifications(
        &self,
        ready: Option<&crate::hook::RequestReadyContext>,
    ) -> InterceptorResult<Vec<Item>> {
        let drained = self.pending_notifies.drain();
        if drained.is_empty() {
            return Ok(Vec::new());
        }

        let prompts = self.prompts.load_full();
        let projection = prompts.projection();
        let provenance = session_store::PromptRenderProvenance {
            workspace_id: self.prompt_workspace_id.clone(),

            source_digest: projection.source_digest.clone(),
            projection_digest: projection.catalog_digest.clone(),
            logical_name: "internal.notify_wrapper".to_string(),
        };
        let mut system_items = Vec::with_capacity(drained.len());
        for entry in &drained {
            match build_system_item_with_provenance(entry, &prompts, Some(provenance.clone())) {
                Ok(item) => system_items.push(item),
                Err(error) => {
                    self.pending_notifies.requeue_front(drained);
                    return Err(InterceptorError::new(
                        InterceptorErrorCategory::Dependency,
                        format!("failed to render notify_wrapper: {error}"),
                    ));
                }
            }
        }
        if let Some(ready) = ready {
            if let Err(error) = ready.validate_notifications(&system_items) {
                self.pending_notifies.requeue_front(drained);
                return Err(InterceptorError::new(
                    InterceptorErrorCategory::Policy,
                    error.to_string(),
                ));
            }
        }
        let mut items = Vec::with_capacity(drained.len());
        let mut remaining = drained.into_iter();
        for item in system_items {
            let entry = remaining.next().expect("rendered notification must exist");
            let committed = if let Some(identity) = entry.notification_commit() {
                match self.notification_committer.as_ref() {
                    Some(committer) => {
                        committer.commit_notification(identity, item, entry.history_provenance())
                    }
                    None => Err(session_store::StoreError::Io(std::io::Error::other(
                        "durable notification commit authority is missing",
                    ))),
                }
            } else {
                self.commit_system_items_with_extensions(&[(
                    item.clone(),
                    Vec::new(),
                    entry.history_provenance(),
                )])
                .map(|()| {
                    items.push(item.to_history_item());
                    None
                })
            };
            match committed {
                Ok(Some(history)) => {
                    items.push(history.item.clone());
                    self.pending_committed_history
                        .lock()
                        .expect("pending committed history poisoned")
                        .push_back(history);
                }
                Ok(None) => {}
                Err(error) => {
                    self.pending_notifies
                        .requeue_front(std::iter::once(entry).chain(remaining).collect());
                    return Err(InterceptorError::new(
                        InterceptorErrorCategory::Dependency,
                        format!("session persistence failed: {error}"),
                    ));
                }
            }
        }
        Ok(items)
    }

    fn current_turn_index(&self) -> usize {
        self.next_turn_index
            .load(Ordering::Relaxed)
            .saturating_sub(1)
    }

    /// Estimate current input-token occupancy for `context`, projected
    /// through the shared UsageRecord timeline. Returns `None` when
    /// `usage_history` is not attached (compaction fully disabled).
    fn estimated_tokens(&self, context: &[Item]) -> Option<u64> {
        self.usage_history.as_ref()?;
        Some(total_tokens(context, &self.request_usage_records()).tokens)
    }

    fn request_usage_records(&self) -> Vec<UsageRecord> {
        let mut records = self
            .usage_history
            .as_ref()
            .map(|history| history.lock().expect("usage_history poisoned").clone())
            .unwrap_or_default();
        if let Some(tracker) = &self.usage_tracker {
            records.extend(tracker.records());
        }
        records
    }

    fn request_compact_decision(
        &self,
        current_tokens: Option<u64>,
        context: &[Item],
    ) -> AutomaticCompactDecision {
        let Some(state) = self.compact_state.as_ref() else {
            return AutomaticCompactDecision::Continue;
        };
        let current = current_tokens.unwrap_or(0);
        let decision = state.evaluate_request(current);
        if !matches!(decision, AutomaticCompactDecision::Continue) {
            let shape = context_shape(context);
            info!(
                input_tokens = current,
                ?decision,
                items_len = shape.items_len,
                items_json_bytes = shape.items_json_bytes,
                reasoning_items = shape.reasoning_items,
                reasoning_encrypted_content_count = shape.reasoning_encrypted_content_count,
                reasoning_encrypted_content_bytes = shape.reasoning_encrypted_content_bytes,
                "Between-requests automatic compaction decision"
            );
        }
        decision
    }

    fn decision_action(&self, decision: AutomaticCompactDecision) -> Option<PreRequestAction> {
        match decision {
            AutomaticCompactDecision::Continue => None,
            AutomaticCompactDecision::Start(_) => Some(PreRequestAction::Yield),
            AutomaticCompactDecision::Block(block) => {
                if let Some(state) = &self.compact_state {
                    state.record_request_block(block);
                }
                Some(PreRequestAction::Cancel(
                    THRESHOLD_COMPACT_BLOCKED_DIAGNOSTIC.to_string(),
                ))
            }
        }
    }
    fn try_persist_metric(writer: &Arc<dyn SystemItemCommitter>, metric: &session_metrics::Metric) {
        let payload = serde_json::to_value(metric).expect("Metric is Serialize");
        if writer
            .commit_log_entry(session_store::LogEntry::Extension {
                ts: segment_log::now_millis(),
                domain: session_metrics::DOMAIN.into(),
                payload,
            })
            .is_err()
        {
            warn!(name = %metric.name, "failed to record session metric; dropping");
        }
    }

    fn persist_completed_request_usage(&self) -> InterceptorResult<()> {
        let Some(tracker) = self.usage_tracker.as_ref() else {
            return Ok(());
        };
        tracker.request_completed();

        let (Some(writer), Some(usage_history)) =
            (self.log_writer.as_ref(), self.usage_history.as_ref())
        else {
            // Low-level Worker tests may omit the type-erased writer. Their
            // terminal persist_turn remains the durable fallback.
            return Ok(());
        };
        if let Some(metrics_tracker) = self.metrics_tracker.as_ref() {
            for metric in metrics_tracker.drain() {
                Self::try_persist_metric(writer, &metric);
            }
        }

        persist_pending_usage(
            tracker,
            usage_history,
            self.compact_state.as_deref(),
            |entry, after_commit, post_metrics| {
                writer.commit_usage_boundary(entry, after_commit, post_metrics)
            },
        )
        .map_err(|error| {
            InterceptorError::new(
                InterceptorErrorCategory::Dependency,
                format!("usage persistence failed: {error}"),
            )
        })?;
        Ok(())
    }

    fn attach_prompt_provenance(&self, items: &mut [SystemItem]) {
        let prompts = self.prompts.load();
        let projection = prompts.projection();
        let provenance = |logical_name: &str| session_store::PromptRenderProvenance {
            workspace_id: self.prompt_workspace_id.clone(),

            source_digest: projection.source_digest.clone(),
            projection_digest: projection.catalog_digest.clone(),
            logical_name: logical_name.to_string(),
        };
        for item in items {
            match item {
                SystemItem::TaskReminder {
                    prompt_provenance, ..
                } if prompt_provenance.is_none() => {
                    *prompt_provenance = Some(provenance("internal.task_reminder"));
                }
                SystemItem::Interrupt {
                    prompt_provenance, ..
                } if prompt_provenance.is_none() => {
                    *prompt_provenance = Some(provenance("internal.interrupt_system_note"));
                }
                _ => {}
            }
        }
    }
}

#[async_trait]
impl Interceptor<SessionHistoryMetadata> for WorkerInterceptor {
    fn unavailable_tool_message(&self, name: &str) -> String {
        crate::feature::builtin::ticket::retired_request_diagnostic(name)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Tool not found: {name}"))
    }

    fn logical_tool_call_id(&self, annotation: &SessionHistoryMetadata) -> Option<String> {
        Some(annotation.entry_id.0.clone())
    }

    fn supports_early_tool_dispatch(&self) -> bool {
        self.registry.on_turn_end.is_empty()
    }

    async fn on_prompt_submit(
        &self,
        context: PromptSubmitContext<'_, SessionHistoryMetadata>,
    ) -> InterceptorResult<PromptAction> {
        let item = context.item;
        let turn_index = self.next_turn_index.fetch_add(1, Ordering::Relaxed);
        self.tool_calls_this_turn.store(0, Ordering::Relaxed);

        let info = PromptSubmitInfo {
            input_text: extract_message_text(item).unwrap_or_default(),
            turn_index,
        };
        let deadline = tokio::time::Instant::now() + INLINE_HOOK_CHAIN_TIMEOUT;
        let mut cancellations = Vec::new();
        for hook in &self.registry.on_prompt_submit {
            let Some(action) = call_hook_before_deadline(hook, &info, deadline).await? else {
                continue;
            };
            if let HookPromptAction::Cancel(reason) = action {
                cancellations.push(reason);
            }
        }
        cancellations.sort();
        if let Some(reason) = cancellations.into_iter().next() {
            return Ok(PromptAction::Cancel(reason));
        }
        let mut extras: Vec<SystemItem> = std::mem::take(
            &mut *self
                .pending_attachments
                .lock()
                .expect("pending_attachments poisoned"),
        );
        // Preparations can commit before Engine receives the user prompt. The
        // annotation queue alone does not materialize their model-visible items:
        // return them through the normal prompt lifecycle, without recommitting.
        // The annotator consumes their original IDs/provenance as Engine appends.
        let mut prepared_items = self
            .pending_committed_history
            .lock()
            .expect("pending committed history poisoned")
            .iter()
            .map(|entry| entry.item.clone())
            .collect::<Vec<_>>();
        Ok(if extras.is_empty() {
            if prepared_items.is_empty() {
                PromptAction::Continue
            } else {
                PromptAction::ContinueWith(prepared_items)
            }
        } else {
            // Commit the typed system items first, then hand the
            // matching `Item::system_message`s to the worker. Sync
            // commits land BEFORE the worker pushes its
            // `Item::system_message`s, so on-disk order matches
            // worker-history order.
            self.attach_prompt_provenance(&mut extras);
            let items: Vec<Item> = extras.iter().map(SystemItem::to_history_item).collect();
            match self.commit_system_items(&extras) {
                Ok(()) => {
                    prepared_items.extend(items);
                    PromptAction::ContinueWith(prepared_items)
                }
                Err(error) => PromptAction::Cancel(format!("session persistence failed: {error}")),
            }
        })
    }

    async fn pending_history_appends(
        &self,
        _context: PendingHistoryAppendsContext<'_, SessionHistoryMetadata>,
    ) -> InterceptorResult<Vec<Item>> {
        self.append_pending_notifications(None)
    }

    async fn pre_llm_request(
        &self,
        context: PreLlmRequestContext<'_, SessionHistoryMetadata>,
    ) -> InterceptorResult<PreRequestAction> {
        self.protected_input_supply
            .authorize(context.history.iter().map(|entry| &entry.annotation))
            .await
            .map_err(|reason| {
                InterceptorError::new(
                    InterceptorErrorCategory::Dependency,
                    format!("protected input supply rejected: {reason}"),
                )
            })?;
        let context = context.items;
        let initial_tokens = self.estimated_tokens(context);
        if let Some(action) =
            self.decision_action(self.request_compact_decision(initial_tokens, context))
        {
            return Ok(action);
        }
        let info = PreRequestInfo {
            item_count: context.len(),
            estimated_tokens: initial_tokens,
            turn_index: self.current_turn_index(),
            tool_calls_this_turn: self.tool_calls_this_turn.load(Ordering::Relaxed),
        };
        let pending_hook_system_items = Arc::new(Mutex::new(Vec::new()));
        let system_item_sink = self
            .log_writer
            .as_ref()
            .map(|_| SystemItemAppendHandle::new(Arc::clone(&pending_hook_system_items)));
        let hook_context = PreRequestContext::new(info, system_item_sink);
        let deadline = tokio::time::Instant::now() + INLINE_HOOK_CHAIN_TIMEOUT;
        let mut cancellations = Vec::new();
        let mut should_yield = false;
        for hook in &self.registry.pre_llm_request {
            let Some(action) = call_hook_before_deadline(hook, &hook_context, deadline).await?
            else {
                continue;
            };

            match action {
                HookPreRequestAction::Continue => {}
                HookPreRequestAction::Yield => should_yield = true,
                HookPreRequestAction::Cancel(reason) => cancellations.push(reason),
            }
        }
        cancellations.sort();
        if let Some(reason) = cancellations.into_iter().next() {
            return Ok(PreRequestAction::Cancel(reason));
        }
        if should_yield {
            if let Some(state) = &self.compact_state {
                match state.claim_hook_yield() {
                    AutomaticCompactDecision::Start(_) => {}
                    AutomaticCompactDecision::Block(block) => {
                        state.record_request_block(block);
                        return Ok(PreRequestAction::Cancel(
                            THRESHOLD_COMPACT_BLOCKED_DIAGNOSTIC.to_string(),
                        ));
                    }
                    AutomaticCompactDecision::Continue => {
                        return Ok(PreRequestAction::Cancel(
                            THRESHOLD_COMPACT_BLOCKED_DIAGNOSTIC.to_string(),
                        ));
                    }
                }
            }
            return Ok(PreRequestAction::Yield);
        }

        let mut system_items: Vec<session_store::LoggedSystemHistoryEntry> = std::mem::take(
            &mut *pending_hook_system_items
                .lock()
                .expect("pending hook system-item queue poisoned"),
        );
        for entry in &mut system_items {
            self.attach_prompt_provenance(std::slice::from_mut(&mut entry.item));
        }
        // Hooks may add protected input or revoke authority while preparing this
        // request. Check their complete output before it can reach the provider,
        // not only the history that existed before the hooks ran.
        self.protected_input_supply
            .authorize_pending(system_items.iter().map(|entry| &entry.metadata))
            .await
            .map_err(|reason| {
                InterceptorError::new(
                    InterceptorErrorCategory::Dependency,
                    format!("protected input supply rejected: {reason}"),
                )
            })?;
        let mut appended_items: Vec<Item> = system_items
            .iter()
            .map(|entry| entry.item.to_history_item())
            .collect();
        let effective_context = if appended_items.is_empty() {
            Cow::Borrowed(context.as_slice())
        } else {
            let mut effective = context.clone();
            effective.extend(appended_items.clone());
            Cow::Owned(effective)
        };
        let current_tokens = self.estimated_tokens(effective_context.as_ref());

        let compact_decision =
            self.request_compact_decision(current_tokens, effective_context.as_ref());
        if !matches!(compact_decision, AutomaticCompactDecision::Continue) {
            if let Err(error) = self.commit_system_entries(&system_items) {
                return Ok(PreRequestAction::Cancel(format!(
                    "session persistence failed: {error}"
                )));
            }
            return Ok(match compact_decision {
                AutomaticCompactDecision::Start(_) if !appended_items.is_empty() => {
                    PreRequestAction::YieldWith(appended_items)
                }
                AutomaticCompactDecision::Start(_) => PreRequestAction::Yield,
                AutomaticCompactDecision::Block(block) => {
                    if let Some(state) = &self.compact_state {
                        state.record_request_block(block);
                    }
                    PreRequestAction::Cancel(THRESHOLD_COMPACT_BLOCKED_DIAGNOSTIC.to_string())
                }
                AutomaticCompactDecision::Continue => unreachable!(),
            });
        }

        if !self.registry.request_ready.is_empty() {
            let records = self.request_usage_records();
            let ready = crate::hook::RequestReadyContext::new(
                total_tokens(effective_context.as_ref(), &records).tokens,
                !records.is_empty(),
                self.request_shape.clone(),
                self.prompts.load_full(),
                self.log_writer.is_some(),
            );
            let deadline = tokio::time::Instant::now() + INLINE_HOOK_CHAIN_TIMEOUT;
            let mut cancellations = Vec::new();
            for hook in &self.registry.request_ready {
                let result = call_hook_before_deadline(hook, &ready, deadline).await;
                // Retain accepted notifications even on a later gate failure. The
                // normal queue preserves them if rendering or persistence fails.
                let accepted = ready.take_notifications();
                if !accepted.is_empty() {
                    // Preserve already-queued notifications and hook registration order.
                    let mut queued = self.pending_notifies.drain();
                    queued.extend(accepted);
                    self.pending_notifies.requeue_front(queued);
                }
                if let Some(crate::hook::HookRequestReadyAction::Cancel(reason)) = result? {
                    cancellations.push(reason);
                }
            }
            cancellations.sort();
            if let Some(reason) = cancellations.into_iter().next() {
                return Ok(PreRequestAction::Cancel(reason));
            }
            // Persist ordinary hook contributions first, matching their model order.
            self.commit_system_entries(&system_items).map_err(|error| {
                InterceptorError::new(
                    InterceptorErrorCategory::Dependency,
                    format!("session persistence failed: {error}"),
                )
            })?;
            appended_items.extend(self.append_pending_notifications(Some(&ready))?);
            if let Some(usage_tracker) = self.usage_tracker.as_ref() {
                usage_tracker.note_request(context.len() + appended_items.len());
            }
            return Ok(if appended_items.is_empty() {
                PreRequestAction::Continue
            } else {
                PreRequestAction::ContinueWith(appended_items)
            });
        }
        if let Some(usage_tracker) = self.usage_tracker.as_ref() {
            usage_tracker.note_request(context.len() + appended_items.len());
        }
        if appended_items.is_empty() {
            return Ok(PreRequestAction::Continue);
        }
        Ok(match self.commit_system_entries(&system_items) {
            Ok(()) => PreRequestAction::ContinueWith(appended_items),
            Err(error) => PreRequestAction::Cancel(format!("session persistence failed: {error}")),
        })
    }

    async fn pre_tool_call(
        &self,
        info: &mut ToolCallInfo<'_, SessionHistoryMetadata>,
    ) -> InterceptorResult<PreToolAction> {
        let summary = ToolCallSummary {
            call_id: info.call.id.clone(),
            tool_name: info.call.name.clone(),
            arguments: info.call.input.clone(),
        };
        let deadline = tokio::time::Instant::now() + INLINE_HOOK_CHAIN_TIMEOUT;
        let mut aborts = Vec::new();
        let mut should_pause = false;
        let mut denials = Vec::new();
        for hook in &self.registry.pre_tool_call {
            let Some(action) = call_hook_before_deadline(hook, &summary, deadline).await? else {
                continue;
            };

            match action {
                HookPreToolAction::Continue => {}
                HookPreToolAction::Pause => should_pause = true,
                HookPreToolAction::Deny(reason) => denials.push(reason),
                HookPreToolAction::Abort(reason) => aborts.push(reason),
            }
        }
        aborts.sort();
        if let Some(reason) = aborts.into_iter().next() {
            return Ok(HookPreToolAction::Abort(reason).into_worker_action(summary.call_id.clone()));
        }
        if should_pause {
            return Ok(PreToolAction::Pause);
        }
        denials.sort();
        if let Some(reason) = denials.into_iter().next() {
            return Ok(HookPreToolAction::Deny(reason).into_worker_action(summary.call_id.clone()));
        }
        self.tool_calls_this_turn.fetch_add(1, Ordering::Relaxed);
        Ok(PreToolAction::Continue)
    }

    async fn post_tool_call(
        &self,
        info: &ToolResultInfo<'_, SessionHistoryMetadata>,
    ) -> InterceptorResult<PostToolAction> {
        let summary = ToolResultSummary {
            call_id: info.result.tool_use_id.clone(),
            tool_name: info.call.name.clone(),
            arguments: info.call.input.clone(),
            is_error: info.result.is_error,
            output: ToolOutput {
                summary: info.result.summary.clone(),
                content: info.result.content.clone(),

                attachments: Vec::new(),
            },
        };
        let deadline = tokio::time::Instant::now() + INLINE_HOOK_CHAIN_TIMEOUT;
        let mut aborts = Vec::new();
        for hook in &self.registry.post_tool_call {
            let Some(action) = call_hook_before_deadline(hook, &summary, deadline).await? else {
                continue;
            };

            if let HookPostToolAction::Abort(reason) = action {
                aborts.push(reason);
            }
        }
        aborts.sort();
        if let Some(reason) = aborts.into_iter().next() {
            return Ok(PostToolAction::Abort(reason));
        }
        Ok(PostToolAction::Continue)
    }

    async fn on_assistant_turn_end(
        &self,
        context: AssistantTurnEndContext<'_, SessionHistoryMetadata>,
    ) -> InterceptorResult<TurnEndAction> {
        // `on_assistant_turn_end` is reached only after a normal provider
        // stream completed and its usage callback was flushed. Commit that
        // exact request before tools can extend the same logical run.
        self.persist_completed_request_usage()?;

        let history = context.history;
        let final_text_preview = history
            .iter()
            .rev()
            .find(|entry| entry.item.is_assistant_message())
            .and_then(|entry| extract_message_text(&entry.item))
            .map(|t| preview(&t, FINAL_TEXT_PREVIEW_LIMIT))
            .unwrap_or_default();
        let info = TurnEndInfo {
            turn_index: self.current_turn_index(),
            tool_calls_count: self.tool_calls_this_turn.load(Ordering::Relaxed),
            final_text_preview,
        };
        let deadline = tokio::time::Instant::now() + INLINE_HOOK_CHAIN_TIMEOUT;
        let mut should_pause = false;
        for hook in &self.registry.on_turn_end {
            let Some(action) = call_hook_before_deadline(hook, &info, deadline).await? else {
                continue;
            };
            if matches!(action, HookTurnEndAction::Pause) {
                should_pause = true;
            }
        }
        if should_pause {
            return Ok(TurnEndAction::Pause);
        }
        Ok(TurnEndAction::Finish)
    }
}

struct ContextShape {
    items_len: usize,
    items_json_bytes: Option<usize>,
    reasoning_items: usize,
    reasoning_encrypted_content_count: usize,
    reasoning_encrypted_content_bytes: usize,
}

fn context_shape(context: &[Item]) -> ContextShape {
    let mut shape = ContextShape {
        items_len: context.len(),
        items_json_bytes: serde_json::to_vec(context).ok().map(|bytes| bytes.len()),
        reasoning_items: 0,
        reasoning_encrypted_content_count: 0,
        reasoning_encrypted_content_bytes: 0,
    };
    for item in context {
        if let Item::Reasoning {
            encrypted_content, ..
        } = item
        {
            shape.reasoning_items += 1;
            if let Some(encrypted) = encrypted_content {
                shape.reasoning_encrypted_content_count += 1;
                shape.reasoning_encrypted_content_bytes += encrypted.len();
            }
        }
    }
    shape
}

fn extract_message_text(item: &Item) -> Option<String> {
    match item {
        Item::Message { content, .. } => Some(
            content
                .iter()
                .map(|p| p.as_text())
                .collect::<Vec<_>>()
                .join(""),
        ),
        _ => None,
    }
}

fn preview(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
#[path = "interceptor_retired_tool_tests.rs"]
mod retired_tool_tests;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::*;
    use crate::feature::FeatureRegistryBuilder;
    use crate::feature::builtin::TaskFeature;
    use crate::hook::{
        Hook, HookPostToolAction, HookPreRequestAction, HookPreToolAction, HookRegistryBuilder,
        HookTurnEndAction, OnTurnEnd, PostToolCall, PreLlmRequest, PreToolCall,
    };
    use crate::session_history::{WorkerHistoryProvenance, history_entry};
    use crate::worker::SystemPromptContribution;

    fn test_prompts() -> Arc<ArcSwap<PromptCatalog>> {
        Arc::new(ArcSwap::from(PromptCatalog::builtins_only().unwrap()))
    }

    struct CountingHook(Arc<AtomicUsize>);

    #[async_trait]
    impl Hook<PreLlmRequest> for CountingHook {
        async fn call(
            &self,
            _info: &PreRequestContext,
        ) -> Result<HookPreRequestAction, crate::hook::HookError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(HookPreRequestAction::Continue)
        }
    }

    fn registry_with_pre_llm_hook(count: Arc<AtomicUsize>) -> Arc<HookRegistry> {
        let mut builder = HookRegistryBuilder::new();
        builder.add_pre_llm_request(CountingHook(count));
        Arc::new(builder.build())
    }

    struct YieldingPreRequestHook;

    #[async_trait]
    impl Hook<PreLlmRequest> for YieldingPreRequestHook {
        async fn call(
            &self,
            _info: &PreRequestContext,
        ) -> Result<HookPreRequestAction, crate::hook::HookError> {
            Ok(HookPreRequestAction::Yield)
        }
    }

    struct RecordingSystemItemCommitter {
        committed: Arc<Mutex<Vec<SystemItem>>>,
    }

    impl SystemItemCommitter for RecordingSystemItemCommitter {
        fn commit_log_entry(
            &self,
            entry: session_store::LogEntry,
        ) -> Result<(), session_store::StoreError> {
            let item = match entry {
                session_store::LogEntry::AnnotatedSystemItem { entry, .. } => Some(entry.item),
                _ => None,
            };
            if let Some(item) = item {
                self.committed
                    .lock()
                    .expect("committed system-item list poisoned")
                    .push(item);
            }
            Ok(())
        }
    }

    // The notification preparation/commit path is production code; only its sink
    // is adapted to an isolated real FsStore, with one deterministic append fault.
    struct StoredSystemItems {
        store: session_store::FsStore,
        session: session_store::SessionId,
        segment: session_store::SegmentId,
        fail_once: AtomicBool,
    }

    impl SystemItemCommitter for StoredSystemItems {
        fn commit_log_entry(
            &self,
            entry: session_store::LogEntry,
        ) -> Result<(), session_store::StoreError> {
            use session_store::Store;
            if self.fail_once.swap(false, Ordering::AcqRel) {
                return Err(session_store::StoreError::Io(std::io::Error::other(
                    "injected append failure",
                )));
            }
            self.store.append(self.session, self.segment, &entry)
        }
    }

    struct ReadyNotifyHook {
        once: AtomicBool,
        concurrent: NotifyBuffer,
    }

    #[async_trait]
    impl Hook<crate::hook::RequestReady> for ReadyNotifyHook {
        async fn call(
            &self,
            input: &crate::hook::RequestReadyContext,
        ) -> Result<crate::hook::HookRequestReadyAction, crate::hook::HookError> {
            input.enforce_input_limit(100_000)?;
            if !self.once.swap(true, Ordering::AcqRel) {
                self.concurrent
                    .push_notify("queued during preparation".into());
                input.notify("ready notification".into())?;
            }
            Ok(crate::hook::HookRequestReadyAction::Continue)
        }
    }

    struct ReadyFailureHook(&'static str);

    #[async_trait]
    impl Hook<crate::hook::RequestReady> for ReadyFailureHook {
        async fn call(
            &self,
            input: &crate::hook::RequestReadyContext,
        ) -> Result<crate::hook::HookRequestReadyAction, crate::hook::HookError> {
            input.enforce_input_limit(1000)?;
            input.notify("accepted before failure".into())?;
            match self.0 {
                "error" => Err(crate::hook::HookError::new(
                    crate::hook::HookErrorCategory::Dependency,
                    "injected hook failure",
                )),
                "timeout" => std::future::pending().await,
                _ => Ok(crate::hook::HookRequestReadyAction::Continue),
            }
        }
    }

    struct LateNotificationHook(NotifyBuffer);

    #[async_trait]
    impl Hook<crate::hook::RequestReady> for LateNotificationHook {
        async fn call(
            &self,
            _: &crate::hook::RequestReadyContext,
        ) -> Result<crate::hook::HookRequestReadyAction, crate::hook::HookError> {
            self.0.push_notify("later notification ".repeat(1000));
            Ok(crate::hook::HookRequestReadyAction::Continue)
        }
    }

    #[tokio::test]
    async fn request_ready_fails_closed_and_retains_accepted_notifications_on_hook_failure_timeout_and_late_overflow()
     {
        for mode in ["missing-writer", "error", "timeout", "late-overflow"] {
            let buffer = NotifyBuffer::new();
            let committed = Arc::new(Mutex::new(Vec::new()));
            let mut builder = HookRegistryBuilder::new();
            builder
                .add_named_request_ready(
                    "test",
                    crate::hook::HookExecutionPolicy::new(
                        crate::hook::HookFailurePolicy::FailClosed,
                        10,
                    ),
                    ReadyFailureHook(mode),
                )
                .unwrap();
            if mode == "late-overflow" {
                builder.add_request_ready(LateNotificationHook(buffer.clone()));
            }
            let writer = (mode != "missing-writer").then(|| {
                Arc::new(RecordingSystemItemCommitter {
                    committed: committed.clone(),
                }) as Arc<dyn SystemItemCommitter>
            });
            let interceptor = WorkerInterceptor::new(
                Arc::new(builder.build()),
                None,
                None,
                buffer.clone(),
                Arc::new(Mutex::new(Vec::new())),
                test_prompts(),
                writer,
            )
            .with_request_shape(crate::hook::RequestShape::new(
                String::new(),
                Default::default(),
            ));
            let mut items = vec![Item::user_message("mandatory input")];
            let error = interceptor
                .pre_llm_request(PreLlmRequestContext {
                    invocation: Default::default(),
                    items: &mut items,
                    history: &[],
                })
                .await
                .unwrap_err();
            assert!(
                committed.lock().unwrap().is_empty(),
                "{mode}: no request or successful delivery on failure"
            );
            let queued = buffer.drain();
            if mode == "missing-writer" {
                assert!(queued.is_empty());
                assert!(
                    error
                        .to_string()
                        .contains("append authority is unavailable")
                );
            } else {
                assert!(
                    matches!(&queued[0], crate::ipc::notify_buffer::PendingNotify::Notify { message, .. } if message == "accepted before failure")
                );
                assert_eq!(queued.len(), if mode == "late-overflow" { 2 } else { 1 });
                if mode == "late-overflow" {
                    assert!(
                        error
                            .to_string()
                            .contains("final notifications exceed request input limit")
                    );
                    assert!(
                        matches!(&queued[1], crate::ipc::notify_buffer::PendingNotify::Notify { message, .. } if message.starts_with("later notification")),
                        "FIFO must survive a rejected final drain"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn request_ready_notifications_commit_in_same_request_with_normal_order_provenance_and_retry()
     {
        use session_store::Store;
        for fail_once in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let store = session_store::FsStore::new(tmp.path()).unwrap();
            let session = session_store::new_session_id();
            let segment = session_store::new_segment_id();
            store.create_segment(session, segment, &[]).unwrap();
            let buffer = NotifyBuffer::new();
            let mut builder = HookRegistryBuilder::new();
            if !fail_once {
                builder.add_pre_llm_request(AppendingPreRequestHook {
                    saw_handle: Arc::new(AtomicBool::new(false)),
                });
            }
            builder.add_request_ready(ReadyNotifyHook {
                once: AtomicBool::new(false),
                concurrent: buffer.clone(),
            });
            let interceptor = WorkerInterceptor::new(
                Arc::new(builder.build()),
                None,
                None,
                buffer.clone(),
                Arc::new(Mutex::new(Vec::new())),
                test_prompts(),
                Some(Arc::new(StoredSystemItems {
                    store: store.clone(),
                    session,
                    segment,
                    fail_once: AtomicBool::new(fail_once),
                })),
            )
            .with_request_shape(crate::hook::RequestShape::new(
                String::new(),
                Default::default(),
            ));
            let mut items = vec![Item::user_message("mandatory full input")];
            let result = interceptor
                .pre_llm_request(PreLlmRequestContext {
                    invocation: Default::default(),
                    items: &mut items,
                    history: &[],
                })
                .await;
            let appended = if fail_once {
                assert!(
                    result.is_err(),
                    "failed notification commit cannot authorize a provider request"
                );
                assert!(store.read_all(session, segment).unwrap().is_empty());
                assert_eq!(
                    buffer.len(),
                    2,
                    "failed notifications remain queued exactly once"
                );
                interceptor
                    .pending_history_appends(PendingHistoryAppendsContext {
                        invocation: Default::default(),
                        history: &[],
                    })
                    .await
                    .unwrap()
            } else {
                let PreRequestAction::ContinueWith(appended) = result.unwrap() else {
                    panic!("same-request append required")
                };
                appended
            };
            assert!(buffer.is_empty());
            let saved = store
                .read_all(session, segment)
                .unwrap()
                .into_iter()
                .map(|entry| {
                    let session_store::LogEntry::AnnotatedSystemItem { entry, .. } = entry else {
                        panic!("typed system item required")
                    };
                    entry
                })
                .collect::<Vec<_>>();
            assert_eq!(saved.len(), if fail_once { 2 } else { 3 });
            assert_eq!(
                appended,
                saved
                    .iter()
                    .map(|entry| entry.item.to_history_item())
                    .collect::<Vec<_>>()
            );
            let notifications = &saved[saved.len() - 2..];
            for (entry, expected) in notifications
                .iter()
                .zip(["queued during preparation", "ready notification"])
            {
                let SystemItem::Notification {
                    message,
                    body,
                    prompt_provenance: Some(provenance),
                } = &entry.item
                else {
                    panic!("normal notification with provenance required")
                };
                assert_eq!(message, expected);
                assert!(body.starts_with("[Notification]"));
                assert_eq!(provenance.logical_name, "internal.notify_wrapper");
                assert!(matches!(
                    entry.metadata.origin,
                    session_store::LoggedSessionHistoryOrigin::BackendInstruction { .. }
                ));
            }
        }
    }

    struct FailingUsageCommitter {
        attempts: Arc<AtomicUsize>,
    }

    impl SystemItemCommitter for FailingUsageCommitter {
        fn commit_log_entry(
            &self,
            entry: session_store::LogEntry,
        ) -> Result<(), session_store::StoreError> {
            if matches!(entry, session_store::LogEntry::LlmUsage { .. }) {
                self.attempts.fetch_add(1, Ordering::SeqCst);
                return Err(session_store::StoreError::Io(std::io::Error::other(
                    "synthetic usage failure",
                )));
            }
            Ok(())
        }
    }

    struct AppendingPreRequestHook {
        saw_handle: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Hook<PreLlmRequest> for AppendingPreRequestHook {
        async fn call(
            &self,
            input: &PreRequestContext,
        ) -> Result<HookPreRequestAction, crate::hook::HookError> {
            if let Some(system_items) = input.system_items() {
                self.saw_handle.store(true, Ordering::Relaxed);
                system_items.append_task_reminder("hook reminder");
            }
            Ok(HookPreRequestAction::Continue)
        }
    }

    struct AppendingSubjectBehaviorHook;

    #[async_trait]
    impl Hook<PreLlmRequest> for AppendingSubjectBehaviorHook {
        async fn call(
            &self,
            input: &PreRequestContext,
        ) -> Result<HookPreRequestAction, crate::hook::HookError> {
            input
                .system_items()
                .expect("test interceptor has durable append authority")
                .append_input(
                    crate::feature::builtin::memory::subject_behavior_input(
                        "current Subject context".into(),
                        "Ask when uncertain.".into(),
                        None,
                    )
                    .unwrap(),
                );
            Ok(HookPreRequestAction::Continue)
        }
    }

    struct ConfirmRecordingResidentSource {
        confirmed: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl SystemPromptContributionSource for ConfirmRecordingResidentSource {
        fn protected_input_kind(&self) -> Option<&'static str> {
            Some("subject-resident")
        }

        async fn load(&self) -> SystemPromptContribution {
            SystemPromptContribution::Unavailable
        }

        fn system_item_committed(
            &self,
            _item: &SystemItem,
            metadata: &crate::session_history::SessionHistoryMetadata,
        ) {
            if let Some(input) = metadata
                .input_metadata
                .as_ref()
                .and_then(|input| input.feature_payload())
                .and_then(|payload| {
                    payload
                        .decode::<crate::feature::builtin::memory::SubjectBehaviorInput>(
                            "subject:behavior",
                            1,
                        )
                        .ok()
                })
            {
                self.confirmed.lock().unwrap().push(input.behavior_md);
            }
        }
    }

    struct FailingSystemItemCommitter;

    impl SystemItemCommitter for FailingSystemItemCommitter {
        fn commit_log_entry(
            &self,
            entry: session_store::LogEntry,
        ) -> Result<(), session_store::StoreError> {
            if matches!(entry, session_store::LogEntry::AnnotatedSystemItem { .. }) {
                return Err(session_store::StoreError::Io(std::io::Error::other(
                    "synthetic system-item failure",
                )));
            }
            Ok(())
        }
    }

    fn task_tool_call_info(
        name: &str,
        input: serde_json::Value,
    ) -> ToolCallInfo<'static, SessionHistoryMetadata> {
        let def = crate::feature::builtin::task::task_tools(
            crate::feature::builtin::task::TaskStore::new(),
        )
        .into_iter()
        .find(|def| {
            let (meta, _) = def();
            meta.name == name
        })
        .expect("task tool definition");
        let (meta, tool) = def();
        ToolCallInfo {
            invocation: Default::default(),
            history: &[],
            call: agen::tool::ToolCall {
                id: "call-id".into(),
                name: name.into(),
                input,
            },
            meta,
            tool,
            context: agen::tool::ToolExecutionContext::new("call-id", "test-batch", 0),
        }
    }

    /// Build a usage_history handle with a single record pinned at the
    /// current `context_len` so that `total_tokens` returns exactly
    /// `tokens` (Measured, no interpolation or byte-based fallback).
    fn usage_handle_with(context_len: usize, tokens: u64) -> Arc<Mutex<Vec<UsageRecord>>> {
        Arc::new(Mutex::new(vec![UsageRecord {
            history_len: context_len,
            input_total_tokens: tokens,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
        }]))
    }

    #[tokio::test]
    async fn hook_yield_claims_attempt_before_returning_to_compaction() {
        let mut builder = HookRegistryBuilder::new();
        builder.add_pre_llm_request(YieldingPreRequestHook);
        let registry = Arc::new(builder.build());
        let state = Arc::new(CompactState::new(None, Some(u64::MAX), 0));
        let interceptor = WorkerInterceptor::new(
            registry,
            Some(Arc::clone(&state)),
            Some(usage_handle_with(1, 1)),
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut ctx = vec![Item::user_message("hello")];

        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::Yield));
        assert!(state.has_claimed_attempt());
    }

    #[tokio::test]
    async fn pre_llm_request_yields_and_skips_hooks_when_request_threshold_exceeded() {
        let count = Arc::new(AtomicUsize::new(0));
        let registry = registry_with_pre_llm_hook(count.clone());

        let state = Arc::new(CompactState::new(None, Some(100), 2));
        let ctx_items = vec![Item::user_message("hi")];
        let history = usage_handle_with(ctx_items.len(), 200);

        let interceptor = WorkerInterceptor::new(
            registry,
            Some(Arc::clone(&state)),
            Some(history),
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut ctx = ctx_items;
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::Yield));
        assert!(state.has_claimed_attempt());
        // Hook must not run when an internal mechanism short-circuits first.
        assert_eq!(count.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn pre_llm_request_yields_with_hook_appends_when_post_append_threshold_exceeded() {
        let saw_handle = Arc::new(AtomicBool::new(false));
        let mut builder = HookRegistryBuilder::new();
        builder.add_pre_llm_request(AppendingPreRequestHook {
            saw_handle: Arc::clone(&saw_handle),
        });
        let registry = Arc::new(builder.build());
        let state = Arc::new(CompactState::new(None, Some(50), 2));
        let ctx_items = vec![Item::user_message("hi")];
        let history = usage_handle_with(ctx_items.len(), 50);
        let committed = Arc::new(Mutex::new(Vec::new()));

        let interceptor = WorkerInterceptor::new(
            registry,
            Some(Arc::clone(&state)),
            Some(history),
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            Some(Arc::new(RecordingSystemItemCommitter {
                committed: Arc::clone(&committed),
            })),
        );
        let mut ctx = ctx_items;
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        match action {
            PreRequestAction::YieldWith(items) => assert_eq!(items.len(), 1),
            other => panic!("expected YieldWith queued system item, got {other:?}"),
        }
        assert!(state.has_claimed_attempt());
        assert!(saw_handle.load(Ordering::Relaxed));
        assert_eq!(committed.lock().expect("committed system items").len(), 1);
    }

    #[tokio::test]
    async fn successful_compaction_blocks_unsafe_request_until_usage_commit() {
        let registry = Arc::new(HookRegistryBuilder::new().build());
        let state = Arc::new(CompactState::new(None, Some(10), 0));
        assert!(matches!(
            state.evaluate_request(11),
            AutomaticCompactDecision::Start(_)
        ));
        assert!(state.complete_automatic(crate::compact::state::CompactionOutcome::Succeeded));
        let history = usage_handle_with(1, 11);
        let interceptor = WorkerInterceptor::new(
            registry,
            Some(Arc::clone(&state)),
            Some(history),
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut ctx = vec![Item::user_message("still too large")];

        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .expect("pre-request interception should succeed");

        assert!(matches!(action, PreRequestAction::Cancel(_)));
        assert_eq!(
            state.take_pending_request_block(),
            Some(crate::compact::state::AutomaticCompactBlock::Thrash)
        );
    }

    #[tokio::test]
    async fn completed_request_usage_failure_stops_before_rearm() {
        use crate::compact::state::{AutomaticCompactDecision, CompactionOutcome};

        let registry = Arc::new(HookRegistryBuilder::new().build());
        let state = Arc::new(CompactState::new(None, Some(10), 0));
        assert!(matches!(
            state.evaluate_request(11),
            AutomaticCompactDecision::Start(_)
        ));
        assert!(state.complete_automatic(CompactionOutcome::Succeeded));

        let usage_history = Arc::new(Mutex::new(Vec::new()));
        let tracker = Arc::new(UsageTracker::new());
        tracker.note_compaction_correlation_id("compact-id".into());
        tracker.note_request(1);
        tracker.record_usage(&agen::event::UsageEvent {
            input_tokens: Some(5),
            output_tokens: Some(1),
            total_tokens: Some(6),
            cache_read_input_tokens: Some(0),
            cache_creation_input_tokens: Some(0),
        });
        let attempts = Arc::new(AtomicUsize::new(0));
        let interceptor = WorkerInterceptor::new(
            registry,
            Some(Arc::clone(&state)),
            Some(Arc::clone(&usage_history)),
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            Some(Arc::new(FailingUsageCommitter {
                attempts: Arc::clone(&attempts),
            })),
        )
        .with_usage_tracker(Arc::clone(&tracker));

        let error = interceptor
            .on_assistant_turn_end(AssistantTurnEndContext {
                invocation: Default::default(),
                assistant_entries: &[],
                history: &[],
                tool_calls: &[],
            })
            .await
            .expect_err("usage storage failure must stop the request boundary");

        assert_eq!(error.category(), InterceptorErrorCategory::Dependency);
        assert!(error.diagnostic().contains("usage persistence failed"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(
            tracker.records().len(),
            1,
            "failed record must remain pending"
        );
        assert!(usage_history.lock().unwrap().is_empty());
        assert!(matches!(
            state.evaluate_request(11),
            AutomaticCompactDecision::Block(_)
        ));
    }

    #[tokio::test]
    async fn pre_llm_request_counts_in_flight_usage_records() {
        let registry = Arc::new(HookRegistryBuilder::new().build());
        let state = Arc::new(CompactState::new(None, Some(100), 2));
        let ctx_items = vec![Item::user_message("hi")];
        let history = usage_handle_with(ctx_items.len(), 50);
        let usage_tracker = Arc::new(UsageTracker::new());
        usage_tracker.note_request(ctx_items.len());
        usage_tracker.record_usage(&agen::event::UsageEvent {
            input_tokens: Some(150),
            output_tokens: Some(0),
            total_tokens: Some(150),
            cache_read_input_tokens: Some(0),
            cache_creation_input_tokens: Some(0),
        });

        let interceptor = WorkerInterceptor::new(
            registry,
            Some(Arc::clone(&state)),
            Some(history),
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        )
        .with_usage_tracker(usage_tracker);
        let mut ctx = ctx_items;
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::Yield));
    }

    #[tokio::test]
    async fn pre_llm_request_runs_hooks_when_under_threshold() {
        let count = Arc::new(AtomicUsize::new(0));
        let registry = registry_with_pre_llm_hook(count.clone());

        let state = Arc::new(CompactState::new(None, Some(100), 2));
        let ctx_items = vec![Item::user_message("hi")];
        let history = usage_handle_with(ctx_items.len(), 50);

        let interceptor = WorkerInterceptor::new(
            registry,
            Some(Arc::clone(&state)),
            Some(history),
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut ctx = ctx_items;
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::Continue));
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn pre_llm_request_does_not_yield_from_single_measurement_history_rate_projection() {
        let count = Arc::new(AtomicUsize::new(0));
        let registry = registry_with_pre_llm_hook(count.clone());
        let ctx_items = vec![
            Item::user_message("first"),
            Item::user_message("tool output ".repeat(400)),
        ];
        let record = UsageRecord {
            history_len: 1,
            input_total_tokens: 11_124,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
        };
        let prefix = agen::token_counter::prefix_bytes(&ctx_items);
        let delta_bytes = prefix[2].saturating_sub(prefix[1]);
        let old_projection =
            11_124 + (delta_bytes as u128 * 11_124_u128 / prefix[1] as u128) as u64;
        let corrected = total_tokens(&ctx_items, std::slice::from_ref(&record)).tokens;
        let threshold = corrected + 100;
        assert!(old_projection > threshold);

        let state = Arc::new(CompactState::new(None, Some(threshold), 2));
        let history = Arc::new(Mutex::new(vec![record]));
        let interceptor = WorkerInterceptor::new(
            registry,
            Some(Arc::clone(&state)),
            Some(history),
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut ctx = ctx_items;
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::Continue));
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn pre_llm_request_does_not_yield_when_only_post_run_threshold_set() {
        // request_threshold = None → safety-net check is inert inside the turn
        // even if current occupancy is huge. Post-run check runs elsewhere.
        let count = Arc::new(AtomicUsize::new(0));
        let registry = registry_with_pre_llm_hook(count.clone());

        let state = Arc::new(CompactState::new(Some(100), None, 2));
        let ctx_items = vec![Item::user_message("hi")];
        let history = usage_handle_with(ctx_items.len(), 10_000);

        let interceptor = WorkerInterceptor::new(
            registry,
            Some(Arc::clone(&state)),
            Some(history),
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut ctx = ctx_items;
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::Continue));
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn pre_llm_request_runs_hooks_when_no_compact_state() {
        let count = Arc::new(AtomicUsize::new(0));
        let registry = registry_with_pre_llm_hook(count.clone());

        let interceptor = WorkerInterceptor::new(
            registry,
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut ctx: Vec<Item> = Vec::new();
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::Continue));
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn pre_llm_request_commits_hook_system_items_before_continue_with() {
        let saw_handle = Arc::new(AtomicBool::new(false));
        let mut builder = HookRegistryBuilder::new();
        builder.add_pre_llm_request(AppendingPreRequestHook {
            saw_handle: Arc::clone(&saw_handle),
        });
        let registry = Arc::new(builder.build());
        let committed = Arc::new(Mutex::new(Vec::new()));
        let committer = Arc::new(RecordingSystemItemCommitter {
            committed: Arc::clone(&committed),
        });
        let interceptor = WorkerInterceptor::new(
            registry,
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            Some(committer),
        );

        let mut ctx: Vec<Item> = Vec::new();
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(saw_handle.load(Ordering::Relaxed));
        let PreRequestAction::ContinueWith(items) = action else {
            panic!("expected ContinueWith for committed hook system item");
        };
        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            Item::Message {
                role: agen::Role::System,
                ..
            }
        ));
        assert!(
            extract_message_text(&items[0])
                .expect("system message text")
                .contains("hook reminder")
        );
        let committed = committed
            .lock()
            .expect("committed system-item list poisoned");
        assert_eq!(committed.len(), 1);
        match &committed[0] {
            SystemItem::TaskReminder { body, .. } => assert!(body.contains("hook reminder")),
            other => panic!("unexpected committed system item: {other:?}"),
        }
    }

    #[tokio::test]
    async fn subject_behavior_is_confirmed_only_after_durable_commit() {
        let mut builder = HookRegistryBuilder::new();
        builder.add_pre_llm_request(AppendingSubjectBehaviorHook);
        let committed = Arc::new(Mutex::new(Vec::new()));
        let confirmed = Arc::new(Mutex::new(Vec::new()));
        let source: Arc<dyn SystemPromptContributionSource> =
            Arc::new(ConfirmRecordingResidentSource {
                confirmed: Arc::clone(&confirmed),
            });
        let interceptor = WorkerInterceptor::new(
            Arc::new(builder.build()),
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            Some(Arc::new(RecordingSystemItemCommitter {
                committed: Arc::clone(&committed),
            })),
        )
        .with_resident_context_source(Some(source));

        let mut ctx = Vec::new();
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::ContinueWith(_)));
        assert_eq!(*confirmed.lock().unwrap(), ["Ask when uncertain."]);
        assert!(matches!(
            committed.lock().unwrap().as_slice(),
            [SystemItem::Input { body }] if body == "current Subject context"
        ));
    }

    #[test]
    fn system_input_completion_reports_only_durable_batch_prefix() {
        struct PrefixCommitter(Arc<Mutex<Vec<session_store::LogEntry>>>);
        impl SystemItemCommitter for PrefixCommitter {
            fn commit_log_entry(
                &self,
                entry: session_store::LogEntry,
            ) -> Result<(), session_store::StoreError> {
                let mut committed = self.0.lock().unwrap();
                if !committed.is_empty() {
                    return Err(std::io::Error::other("injected second append failure").into());
                }
                committed.push(entry);
                Ok(())
            }
        }
        struct Observer {
            saved: Arc<Mutex<Vec<session_store::LogEntry>>>,
            receipts: Arc<Mutex<Vec<crate::session_history::SessionHistoryMetadata>>>,
        }
        #[async_trait]
        impl SystemPromptContributionSource for Observer {
            async fn load(&self) -> SystemPromptContribution {
                SystemPromptContribution::Unavailable
            }
            fn system_item_committed(
                &self,
                item: &SystemItem,
                metadata: &crate::session_history::SessionHistoryMetadata,
            ) {
                let saved = self.saved.lock().unwrap();
                let Some(session_store::LogEntry::AnnotatedSystemItem { entry, .. }) = saved.last()
                else {
                    panic!("completion must follow persistence");
                };
                assert_eq!(&entry.metadata, metadata);
                assert_eq!(entry.item.history_text(), item.history_text());
                self.receipts.lock().unwrap().push(metadata.clone());
            }
        }
        let saved = Arc::new(Mutex::new(Vec::new()));
        let receipts = Arc::new(Mutex::new(Vec::new()));
        let pending = Arc::new(Mutex::new(Vec::new()));
        let interceptor = WorkerInterceptor::new(
            Arc::new(HookRegistryBuilder::new().build()),
            None,
            None,
            NotifyBuffer::new(),
            pending.clone(),
            test_prompts(),
            Some(Arc::new(PrefixCommitter(saved.clone()))),
        )
        .with_resident_context_source(Some(Arc::new(Observer {
            saved: saved.clone(),
            receipts: receipts.clone(),
        })));
        let items = [
            SystemItem::Notification {
                message: "first".into(),
                body: "first saved input".into(),
                prompt_provenance: None,
            },
            SystemItem::FileAttachment {
                path: "test.rs".into(),
                body: "second unsaved input".into(),
            },
        ];
        assert!(interceptor.commit_system_items(&items).is_err());
        assert_eq!(saved.lock().unwrap().len(), 1);
        let receipts = receipts.lock().unwrap();
        assert_eq!(receipts.len(), 1);
        let pending = interceptor.pending_committed_history.lock().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].annotation, receipts[0]);
        assert_eq!(pending[0].item.as_text(), Some("first saved input"));
    }

    #[test]
    fn behavior_ack_uses_raw_content_including_clear_not_rendered_context() {
        let committed = Arc::new(Mutex::new(Vec::new()));
        let confirmed = Arc::new(Mutex::new(Vec::new()));
        let source: Arc<dyn SystemPromptContributionSource> =
            Arc::new(ConfirmRecordingResidentSource {
                confirmed: Arc::clone(&confirmed),
            });
        let interceptor = WorkerInterceptor::new(
            Arc::new(HookRegistryBuilder::new().build()),
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            Some(Arc::new(RecordingSystemItemCommitter {
                committed: Arc::clone(&committed),
            })),
        )
        .with_resident_context_source(Some(source));
        let items = ["raw behavior", ""].map(|behavior_md| {
            crate::feature::builtin::memory::subject_behavior_input(
                "same rendered context".into(),
                behavior_md.into(),
                None,
            )
            .unwrap()
        });
        interceptor.commit_system_entries(&items).unwrap();
        assert_eq!(*confirmed.lock().unwrap(), ["raw behavior", ""]);
        assert_eq!(committed.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn failed_subject_behavior_persistence_does_not_confirm_behavior() {
        let mut builder = HookRegistryBuilder::new();
        builder.add_pre_llm_request(AppendingSubjectBehaviorHook);
        let confirmed = Arc::new(Mutex::new(Vec::new()));
        let source: Arc<dyn SystemPromptContributionSource> =
            Arc::new(ConfirmRecordingResidentSource {
                confirmed: Arc::clone(&confirmed),
            });
        let interceptor = WorkerInterceptor::new(
            Arc::new(builder.build()),
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            Some(Arc::new(FailingSystemItemCommitter)),
        )
        .with_resident_context_source(Some(source));

        let mut ctx = Vec::new();
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(
            action,
            PreRequestAction::Cancel(reason) if reason.contains("session persistence failed")
        ));
        assert!(confirmed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pre_llm_request_without_log_writer_does_not_expose_system_item_handle() {
        let saw_handle = Arc::new(AtomicBool::new(false));
        let mut builder = HookRegistryBuilder::new();
        builder.add_pre_llm_request(AppendingPreRequestHook {
            saw_handle: Arc::clone(&saw_handle),
        });
        let interceptor = WorkerInterceptor::new(
            Arc::new(builder.build()),
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );

        let mut ctx: Vec<Item> = Vec::new();
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(!saw_handle.load(Ordering::Relaxed));
        assert!(matches!(action, PreRequestAction::Continue));
    }

    struct AbortingHook(Arc<AtomicBool>);

    #[async_trait]
    impl Hook<PreLlmRequest> for AbortingHook {
        async fn call(
            &self,
            _info: &PreRequestContext,
        ) -> Result<HookPreRequestAction, crate::hook::HookError> {
            self.0.store(true, Ordering::Relaxed);
            Ok(HookPreRequestAction::Cancel("nope".into()))
        }
    }

    #[tokio::test]
    async fn public_pre_tool_hook_denials_compose_without_short_circuiting() {
        struct DenyToolHook(Arc<AtomicUsize>);
        struct CountingToolHook(Arc<AtomicUsize>);

        #[async_trait]
        impl Hook<PreToolCall> for DenyToolHook {
            async fn call(
                &self,
                input: &ToolCallSummary,
            ) -> Result<HookPreToolAction, crate::hook::HookError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                assert_eq!(input.call_id, "call-id");
                assert_eq!(input.tool_name, "TaskList");
                assert_eq!(input.arguments, serde_json::json!({"scope": "all"}));
                Ok(HookPreToolAction::Deny("blocked by public hook".into()))
            }
        }

        #[async_trait]
        impl Hook<PreToolCall> for CountingToolHook {
            async fn call(
                &self,
                _input: &ToolCallSummary,
            ) -> Result<HookPreToolAction, crate::hook::HookError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(HookPreToolAction::Continue)
            }
        }

        let first_count = Arc::new(AtomicUsize::new(0));
        let second_count = Arc::new(AtomicUsize::new(0));
        let mut builder = HookRegistryBuilder::new();
        builder.add_pre_tool_call(DenyToolHook(first_count.clone()));
        builder.add_pre_tool_call(CountingToolHook(second_count.clone()));
        let registry = Arc::new(builder.build());
        let interceptor = WorkerInterceptor::new(
            registry,
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut info = task_tool_call_info("TaskList", serde_json::json!({"scope": "all"}));

        let action = interceptor.pre_tool_call(&mut info).await.unwrap();

        match action {
            PreToolAction::SyntheticResult(result) => {
                assert_eq!(result.tool_use_id, "call-id");
                assert_eq!(result.summary, "blocked by public hook");
                assert_eq!(result.content, None);
                assert!(result.is_error);
            }
            other => panic!("expected synthetic denial, got {other:?}"),
        }
        assert_eq!(first_count.load(Ordering::Relaxed), 1);
        assert_eq!(second_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn public_post_tool_hooks_observe_output_but_only_abort() {
        struct AbortAfterToolHook(Arc<AtomicUsize>);

        #[async_trait]
        impl Hook<PostToolCall> for AbortAfterToolHook {
            async fn call(
                &self,
                input: &ToolResultSummary,
            ) -> Result<HookPostToolAction, crate::hook::HookError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                assert_eq!(input.call_id, "call-id");
                assert_eq!(input.tool_name, "TaskList");
                assert!(!input.is_error);
                assert_eq!(input.output.summary, "ok");
                assert_eq!(input.output.content.as_deref(), Some("full"));
                Ok(HookPostToolAction::Abort("post tool abort".into()))
            }
        }

        let count = Arc::new(AtomicUsize::new(0));
        let mut builder = HookRegistryBuilder::new();
        builder.add_post_tool_call(AbortAfterToolHook(count.clone()));
        let registry = Arc::new(builder.build());
        let interceptor = WorkerInterceptor::new(
            registry,
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let info = task_tool_call_info("TaskList", serde_json::json!({}));
        let result_info = ToolResultInfo {
            invocation: Default::default(),
            history: &[],
            call: info.call,
            result: agen::tool::ToolResult::from_output(
                "call-id",
                ToolOutput {
                    summary: "ok".into(),
                    content: Some("full".into()),

                    attachments: Vec::new(),
                },
            ),
            meta: info.meta,
            tool: info.tool,
            context: info.context,
        };

        let action = interceptor.post_tool_call(&result_info).await.unwrap();

        assert_eq!(action, PostToolAction::Abort("post tool abort".to_string()));
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn public_turn_end_hooks_are_observational_or_pause_only() {
        struct PauseTurnEndHook(Arc<AtomicUsize>);

        #[async_trait]
        impl Hook<OnTurnEnd> for PauseTurnEndHook {
            async fn call(
                &self,
                input: &TurnEndInfo,
            ) -> Result<HookTurnEndAction, crate::hook::HookError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                assert_eq!(input.turn_index, 0);
                assert_eq!(input.tool_calls_count, 0);
                assert_eq!(input.final_text_preview, "done");
                Ok(HookTurnEndAction::Pause)
            }
        }

        let count = Arc::new(AtomicUsize::new(0));
        let mut builder = HookRegistryBuilder::new();
        builder.add_on_turn_end(PauseTurnEndHook(count.clone()));
        let registry = Arc::new(builder.build());
        let interceptor = WorkerInterceptor::new(
            registry,
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let history = vec![
            history_entry(
                Item::user_message("hi"),
                WorkerHistoryProvenance::LegacyUnknown,
            ),
            history_entry(
                Item::assistant_message("done"),
                WorkerHistoryProvenance::LegacyUnknown,
            ),
        ];
        let action = interceptor
            .on_assistant_turn_end(AssistantTurnEndContext {
                invocation: Default::default(),
                assistant_entries: &history[1..],
                history: &history,
                tool_calls: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, TurnEndAction::Pause));
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn task_reminder_hook_append_is_counted_in_usage_request_len() {
        let feature = TaskFeature::from_history(&[Item::tool_call(
            "task-create-call",
            "TaskCreate",
            r#"{"subject":"track active work","description":"exercise reminder path"}"#,
        )]);
        let mut hook_builder = HookRegistryBuilder::new();
        let mut pending_tools = Vec::new();
        FeatureRegistryBuilder::new()
            .with_module(feature)
            .install_into_pending(&mut pending_tools, &mut hook_builder);
        let registry = Arc::new(hook_builder.build());
        let usage_tracker = Arc::new(UsageTracker::new());
        let committed = Arc::new(Mutex::new(Vec::new()));
        let interceptor = WorkerInterceptor::new(
            registry,
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            Some(Arc::new(RecordingSystemItemCommitter {
                committed: Arc::clone(&committed),
            })),
        )
        .with_usage_tracker(Arc::clone(&usage_tracker));

        let ctx_items = vec![Item::user_message("hi")];
        for _ in 0..23 {
            let mut ctx = ctx_items.clone();
            let action = interceptor
                .pre_llm_request(PreLlmRequestContext {
                    invocation: Default::default(),
                    items: &mut ctx,
                    history: &[],
                })
                .await
                .unwrap();
            assert!(matches!(action, PreRequestAction::Continue));
            usage_tracker.record_usage(&agen::event::UsageEvent {
                input_tokens: Some(10),
                output_tokens: Some(0),
                total_tokens: Some(10),
                cache_read_input_tokens: Some(0),
                cache_creation_input_tokens: Some(0),
            });
        }

        let mut ctx = ctx_items.clone();
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();
        let appended_len = match action {
            PreRequestAction::ContinueWith(items) => items.len(),
            other => panic!("expected reminder append, got {other:?}"),
        };
        assert_eq!(appended_len, 1);
        usage_tracker.record_usage(&agen::event::UsageEvent {
            input_tokens: Some(11),
            output_tokens: Some(0),
            total_tokens: Some(11),
            cache_read_input_tokens: Some(0),
            cache_creation_input_tokens: Some(0),
        });

        let records = usage_tracker.records();
        assert_eq!(records.last().expect("usage record").history_len, 2);
        let committed = committed
            .lock()
            .expect("committed system-item list poisoned");
        assert_eq!(committed.len(), 1);
        let SystemItem::TaskReminder {
            body,
            prompt_provenance: Some(provenance),
            ..
        } = &committed[0]
        else {
            panic!(
                "expected task reminder with Prompt provenance, got {:?}",
                committed[0]
            );
        };
        assert!(body.contains("track active work"));
        assert_eq!(provenance.logical_name, "internal.task_reminder");
    }

    #[tokio::test]
    async fn pending_notifications_use_the_latest_prompt_projection() {
        let prompts = test_prompts();
        let buffer = NotifyBuffer::new();
        let committed = Arc::new(Mutex::new(Vec::new()));
        let interceptor = WorkerInterceptor::new(
            Arc::new(HookRegistryBuilder::new().build()),
            None,
            None,
            buffer.clone(),
            Arc::new(Mutex::new(Vec::new())),
            prompts.clone(),
            Some(Arc::new(RecordingSystemItemCommitter {
                committed: committed.clone(),
            })),
        )
        .with_prompt_workspace_id(Some("workspace-a".to_string()));

        let current = prompts.load_full();
        let projection = current.projection();
        let mut templates = projection.templates.clone();
        templates.insert(
            "internal.notify_wrapper".to_string(),
            "CURRENT-PROJECTION {{ message }}".to_string(),
        );
        let mut projection = crate::prompt::catalog::EffectivePromptCatalog::new(
            templates,
            projection.schema_fingerprint.clone(),
            projection.toolchain_fingerprint.clone(),
        )
        .unwrap();
        projection.source_digest = "source-2".to_string();
        prompts.store(Arc::new(
            PromptCatalog::from_projection(projection).unwrap(),
        ));

        buffer.push_notify("updated".to_string());
        let appends = interceptor
            .pending_history_appends(PendingHistoryAppendsContext {
                invocation: Default::default(),
                history: &[],
            })
            .await
            .unwrap();
        assert_eq!(appends.len(), 1);
        assert!(format!("{:?}", appends[0]).contains("CURRENT-PROJECTION updated"));
        let committed = committed.lock().unwrap();
        let SystemItem::Notification {
            prompt_provenance: Some(provenance),
            ..
        } = &committed[0]
        else {
            panic!("notification Prompt provenance was not committed");
        };
        assert_eq!(provenance.workspace_id.as_deref(), Some("workspace-a"));
        assert_eq!(
            provenance.projection_digest,
            prompts.load().projection().catalog_digest
        );
        assert_eq!(provenance.source_digest, "source-2");
        assert_eq!(provenance.logical_name, "internal.notify_wrapper");
    }

    #[tokio::test]
    async fn notify_render_failure_requeues_without_context_only_fallback() {
        let prompts = test_prompts();
        let buffer = NotifyBuffer::new();
        let interceptor = WorkerInterceptor::new(
            Arc::new(HookRegistryBuilder::new().build()),
            None,
            None,
            buffer.clone(),
            Arc::new(Mutex::new(Vec::new())),
            prompts.clone(),
            None,
        );
        let current = prompts.load_full();
        let projection = current.projection();
        let mut templates = projection.templates.clone();
        templates.insert(
            "internal.notify_wrapper".to_string(),
            "{{ message | missing_notify_filter }}".to_string(),
        );
        let mut projection = crate::prompt::catalog::EffectivePromptCatalog::new(
            templates,
            projection.schema_fingerprint.clone(),
            projection.toolchain_fingerprint.clone(),
        )
        .unwrap();
        projection.source_digest = "source-3".to_string();
        prompts.store(Arc::new(
            PromptCatalog::from_projection(projection).unwrap(),
        ));
        buffer.push_notify("must persist".to_string());

        let error = interceptor
            .pending_history_appends(PendingHistoryAppendsContext {
                invocation: Default::default(),
                history: &[],
            })
            .await
            .unwrap_err();

        assert!(
            error
                .diagnostic()
                .contains("failed to render notify_wrapper")
        );
        let requeued = buffer.drain();
        assert_eq!(requeued.len(), 1);
    }

    #[tokio::test]
    async fn pending_history_appends_drains_buffer_into_items() {
        let registry = Arc::new(HookRegistryBuilder::new().build());
        let buffer = NotifyBuffer::new();
        buffer.push_notify("first".into());
        buffer.push_notify("second".into());

        let interceptor = WorkerInterceptor::new(
            registry,
            None,
            None,
            buffer.clone(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );

        let items = interceptor
            .pending_history_appends(PendingHistoryAppendsContext {
                invocation: Default::default(),
                history: &[],
            })
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        let first = items[0].as_text().unwrap_or_default();
        let second = items[1].as_text().unwrap_or_default();
        assert!(first.contains("[Notification]"));
        assert!(first.contains("first"));
        assert!(second.contains("[Notification]"));
        assert!(second.contains("second"));
        assert!(
            buffer.is_empty(),
            "buffer must be drained after pending_history_appends"
        );

        // Empty buffer → empty Vec (no synthesised items).
        let again = interceptor
            .pending_history_appends(PendingHistoryAppendsContext {
                invocation: Default::default(),
                history: &[],
            })
            .await
            .unwrap();
        assert!(again.is_empty());
    }

    #[tokio::test]
    async fn pre_llm_request_does_not_touch_pending_notifies() {
        // The drain lane has moved to `pending_history_appends`;
        // `pre_llm_request` must leave the buffer alone and not inject
        // anything itself.
        let registry = Arc::new(HookRegistryBuilder::new().build());
        let buffer = NotifyBuffer::new();
        buffer.push_notify("msg".into());

        let interceptor = WorkerInterceptor::new(
            registry,
            None,
            None,
            buffer.clone(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut ctx: Vec<Item> = vec![Item::user_message("hi")];
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::Continue));
        assert_eq!(ctx.len(), 1, "pre_llm_request must not append notifies");
        assert_eq!(
            buffer.len(),
            1,
            "pre_llm_request must not drain the notify buffer"
        );
    }

    #[tokio::test]
    async fn pre_llm_request_short_circuits_on_first_non_continue() {
        let first_called = Arc::new(AtomicBool::new(false));
        let second_count = Arc::new(AtomicUsize::new(0));
        let mut builder = HookRegistryBuilder::new();
        builder.add_pre_llm_request(AbortingHook(first_called.clone()));
        builder.add_pre_llm_request(CountingHook(second_count.clone()));
        let registry = Arc::new(builder.build());

        let interceptor = WorkerInterceptor::new(
            registry,
            None,
            None,
            NotifyBuffer::new(),
            Arc::new(Mutex::new(Vec::new())),
            test_prompts(),
            None,
        );
        let mut ctx: Vec<Item> = Vec::new();
        let action = interceptor
            .pre_llm_request(PreLlmRequestContext {
                invocation: Default::default(),
                items: &mut ctx,
                history: &[],
            })
            .await
            .unwrap();

        assert!(matches!(action, PreRequestAction::Cancel(_)));
        assert!(first_called.load(Ordering::Relaxed));
        assert_eq!(second_count.load(Ordering::Relaxed), 1);
    }
}
