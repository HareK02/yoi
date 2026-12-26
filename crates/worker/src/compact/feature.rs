//! Compaction policy and candidate generation, installed as a typed Feature service.
//!
//! The Host freezes/authorizes the source and owns atomic activation. This service
//! can only read that snapshot, run its bounded Internal Worker, and return a seed.
//! Cleanup authority outlives an execution future, including cancellation/drop.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agen::llm_client::{LlmClient, RequestConfig};
use agen::token_counter::TokenEstimate;
use agen::{HistoryEntry, Item, UsageRecord};
use arc_swap::ArcSwap;
use manifest::{CompactionConfig, Scope, WorkerManifest};
use protocol::{
    AlertLevel, AlertSource, CompactionLifecycle, CompactionLifecycleState, CompactionTrigger,
};
use session_metrics::Metric;
use session_store::{LogEntry, LoggedSystemHistoryEntry, SegmentId, segment_log};
use tracing::warn;
use workdir::{ReadOnlyWorkdirSession, WorkdirSessionHandle};

use super::diagnostic::{CompactDiagnostic, CompactFailureCapture};
use super::input::{
    SummaryInputOptions, build_related_file_message, build_summary_input,
    ensure_compaction_internal_turn_succeeded, estimate_text_tokens, initial_compaction_summary,
    project_compaction_attachments, project_compactor_capture_attachments, summary_shrink_prompt,
};
use super::state::CompactState;
use super::telemetry::{
    CompactAttempt, CompactFailureCategory, CompactMode, CompactSuccessStats,
    CompactThresholdPolicy, new_compact_metric_correlation_id,
};
use crate::feature::{
    FeatureDescriptor, FeatureInstallContext, FeatureInstallError, FeatureModule,
    ServiceDeclaration, ServiceId,
};
use crate::fs_view::WorkerFsView;
use crate::internal_worker::{
    InternalServiceHost, InternalWorkerAuthority, InternalWorkerIdentity,
    InternalWorkerSessionHandle, InternalWorkerSpec, InternalWorkerVisibility,
    prepare_internal_worker_from_spec,
};
use crate::ipc::alerter::Alerter;
use crate::prompt::catalog::PromptCatalog;
use crate::runtime::worker_allocation::ScopeLockError;
use crate::session_history::{
    SessionHistoryDerivation, SessionHistoryMetadata, WorkerHistoryProvenance,
    metadata as new_history_metadata,
};
use crate::spawn::registry::InternalServiceWorkerRecord;
use crate::worker::{
    ProtectedInputSupply, SegmentLocation, SessionRewriteSource, WorkerError,
    WorkerFilesystemAuthority, WorkerWorkspaceContext,
};

/// Immutable, Host-authorized input. Task/context owners supply their snapshots;
/// compaction never reads their stores or re-fetches context during seed creation.
pub(crate) struct Snapshot {
    pub source: SessionRewriteSource,
    pub history: Vec<HistoryEntry<SessionHistoryMetadata>>,
    /// Recording-level history ids at snapshot time, before scheme
    /// projection drops entries (e.g. summarized reasoning items).
    /// Derivation sources must name these to match recording replay.
    pub recording_history_ids: Vec<crate::session_history::SessionHistoryEntryId>,
    pub usage: Vec<UsageRecord>,
    pub retained_tokens: u64,
    pub frozen_context: Vec<LoggedSystemHistoryEntry>,
    pub task_snapshot_text: String,
    pub task_snapshot_overview: String,
    pub default_workdir_alias: Option<String>,
    pub workdir: Option<WorkdirSessionHandle>,
    pub default_refs: Vec<PathBuf>,
}

/// Narrow execution capabilities; no Store, Engine, history writer or raw events.
pub(crate) struct Execution {
    pub manifest: WorkerManifest,
    pub fallback_client: Box<dyn LlmClient>,
    pub prompts: Arc<ArcSwap<PromptCatalog>>,
    pub protected_supply: ProtectedInputSupply,
    pub failure_capture: CompactFailureCapture,
    pub registry: InternalServiceHost,
    pub alerter: Option<Alerter>,
}

/// Unpublished seed bound to the source identity. Only Host validation/activation
/// may adopt it; producing a candidate is not a completed compaction lifecycle.
pub(crate) struct Candidate {
    pub source: SessionRewriteSource,
    pub history: Vec<HistoryEntry<SessionHistoryMetadata>>,
    pub retained_user_msgs: usize,
    pub summary_text: String,
    pub stats: CompactSuccessStats,
}

/// Primary failure meaning, kept distinct from later cleanup failure.
pub(crate) struct FailureObservation {
    pub category: CompactFailureCategory,
    pub diagnostic: CompactDiagnostic,
    pub detail: String,
}

impl FailureObservation {
    pub(crate) fn metrics(
        &self,
        attempt: &CompactAttempt,
        observed_segment_id: SegmentId,
        elapsed: Duration,
        cleanup_failed: bool,
    ) -> [Metric; 2] {
        attempt
            .failure_metrics(observed_segment_id, elapsed, self.category)
            .map(|metric| {
                if metric.name == "compact.finish" {
                    self.diagnostic
                        .annotate(metric)
                        .with_dimension("cleanup_failed", cleanup_failed.to_string())
                } else {
                    metric
                }
            })
    }

    /// Cleanup errors remain operationally primary while this observation retains
    /// the original cause. The Host decides whether progress must remain Busy.
    pub(crate) fn finish(
        &self,
        lifecycle: &mut CompactionLifecycle,
        error: WorkerError,
        internal_worker_started: bool,
    ) -> WorkerError {
        lifecycle.state = if matches!(&error, WorkerError::CompactCancelled) {
            CompactionLifecycleState::Interrupted
        } else {
            CompactionLifecycleState::Failed
        };
        lifecycle.ended_at_ms = Some(segment_log::now_millis());
        if internal_worker_started
            && matches!(
                &error,
                WorkerError::Engine(_) | WorkerError::InvalidState(_)
            )
        {
            WorkerError::CompactFailureDiagnostic {
                source: Box::new(error),
                diagnostic: self.detail.clone(),
            }
        } else {
            error
        }
    }
}

pub(crate) fn failure_category(error: &WorkerError) -> CompactFailureCategory {
    match error {
        WorkerError::CompactFailureDiagnostic { source, .. } => failure_category(source),
        WorkerError::CompactCancelled => CompactFailureCategory::Cancelled,
        WorkerError::CompactSummaryMissing => CompactFailureCategory::SummaryMissing,
        WorkerError::CompactSummaryTooLarge { .. } => CompactFailureCategory::SummaryTooLarge,
        WorkerError::WorkerStore(_)
        | WorkerError::SessionRewriteSourceChanged
        | WorkerError::CompactActiveSegmentChanged
        | WorkerError::SegmentActivationIncomplete { .. } => {
            CompactFailureCategory::ActiveSegmentCommit
        }
        WorkerError::Store(_) | WorkerError::PendingUsagePersistence { .. } => {
            CompactFailureCategory::Storage
        }
        WorkerError::InvalidState(_) | WorkerError::Engine(_) => {
            CompactFailureCategory::InternalWorker
        }
        WorkerError::Provider(_)
        | WorkerError::PromptCatalog(_)
        | WorkerError::FeatureLifecycle(_)
        | WorkerError::FeatureInstall(_) => CompactFailureCategory::Preparation,
        _ => CompactFailureCategory::Other,
    }
}

#[derive(Clone)]
struct PendingCompactionCleanup {
    session_id: String,
    compaction_id: String,
    // The handle also covers attach failure before the registry owns the service.
    handle: Option<InternalWorkerSessionHandle>,
    registered: bool,
}

#[derive(Clone)]
pub(crate) struct CompactionFeature {
    /// Live compaction configuration. The `core.compaction` configuration
    /// owner replaces it at run boundaries; executions snapshot it once.
    config: Arc<Mutex<Option<CompactionConfig>>>,
    state: Arc<CompactState>,
    pending_cleanup: Arc<Mutex<Option<PendingCompactionCleanup>>>,
    execution_lock: Arc<tokio::sync::Mutex<()>>,
}

impl CompactionFeature {
    pub(crate) fn new(manifest: &WorkerManifest) -> Self {
        let config = manifest.compaction.clone();
        let (proactive, request, retained) = config
            .as_ref()
            .map(|c| (c.threshold, c.request_threshold, c.retained_tokens))
            .unwrap_or((None, None, manifest::defaults::COMPACT_RETAINED_TOKENS));
        if let (Some(post), Some(req)) = (proactive, request)
            && post > req
        {
            warn!(
                post_run_threshold = post,
                request_threshold = req,
                "threshold > request_threshold; proactive check will never fire before the safety net"
            );
        }
        Self {
            config: Arc::new(Mutex::new(config)),
            state: Arc::new(CompactState::new(proactive, request, retained)),
            pending_cleanup: Arc::new(Mutex::new(None)),
            execution_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub(crate) fn service_id() -> ServiceId {
        ServiceId::builtin("compaction")
    }

    fn service_declaration() -> ServiceDeclaration {
        ServiceDeclaration::new(Self::service_id(), "1", "Compaction candidate service")
    }

    pub(crate) fn state(&self) -> Arc<CompactState> {
        self.state.clone()
    }

    /// Snapshot of the live configuration for one execution.
    pub(crate) fn config_snapshot(&self) -> Option<CompactionConfig> {
        self.config
            .lock()
            .expect("compaction config poisoned")
            .clone()
    }

    /// Replace the live configuration at a configuration run boundary.
    /// An in-flight compaction keeps the snapshot it started with.
    pub(crate) fn set_config(&self, config: Option<CompactionConfig>) {
        *self.config.lock().expect("compaction config poisoned") = config;
    }

    /// Manual requests share the same retained-tail policy as automatic execution.
    /// A skip is a public explanation, not a failed candidate or a new attempt.
    pub(crate) fn manual_request(
        &self,
        history: &[Item],
        usage: &[UsageRecord],
    ) -> Result<u64, String> {
        if self.config_snapshot().is_none() {
            return Err(
                "manual compact is unavailable because [compaction] is not configured".into(),
            );
        }
        if history.is_empty() {
            return Err("manual compact skipped: no conversation history to compact".into());
        }
        let retained = self.state.retained_tokens();
        let current_tokens = agen::token_counter::total_tokens(history, usage).tokens;
        let cut = super::token_counter::split_for_retained_impl(history, usage, retained);
        if cut.index == 0 {
            return Err(format!(
                "manual compact skipped: current context is within the retained tail ({current_tokens} <= {retained} tokens)"
            ));
        }
        Ok(retained)
    }

    pub(crate) fn start_attempt(
        source: SegmentLocation,
        pre_context: TokenEstimate,
        retained_tokens: u64,
        trigger: CompactionTrigger,
    ) -> (CompactionLifecycle, CompactAttempt) {
        let lifecycle = CompactionLifecycle {
            schema_version: 3,
            compaction_id: uuid::Uuid::now_v7().to_string(),
            internal_worker: None,
            state: CompactionLifecycleState::Running,
            started_at_ms: segment_log::now_millis(),
            ended_at_ms: None,
            summary: None,
            error: None,
            new_segment_id: None,
        };
        let attempt = CompactAttempt::new(
            new_compact_metric_correlation_id(&lifecycle.compaction_id),
            source.session_id,
            source.segment_id,
            match trigger {
                CompactionTrigger::Manual => CompactMode::Manual,
                CompactionTrigger::PreRun | CompactionTrigger::RequestThreshold => {
                    CompactMode::Automatic
                }
            },
            match trigger {
                CompactionTrigger::Manual => CompactThresholdPolicy::Manual,
                CompactionTrigger::PreRun => CompactThresholdPolicy::PreRun,
                CompactionTrigger::RequestThreshold => CompactThresholdPolicy::RequestThreshold,
            },
            pre_context.tokens,
            pre_context.source,
            retained_tokens,
        );
        (lifecycle, attempt)
    }

    /// Observe the primary failure before cleanup can replace its operational error.
    /// Only bounded diagnostic labels cross into the parent Session and metrics.
    pub(crate) fn observe_failure(
        &self,
        error: &WorkerError,
        capture: &CompactFailureCapture,
        attempt: &CompactAttempt,
        trigger: CompactionTrigger,
    ) -> FailureObservation {
        let category = failure_category(error);
        let diagnostic = if matches!(error, WorkerError::CompactCancelled) {
            CompactDiagnostic::new("cancelled")
        } else {
            capture
                .get()
                .unwrap_or_else(|| CompactDiagnostic::new(category.as_str()))
        };
        let detail = format!(
            "category={} {diagnostic} correlation_id={}",
            category.as_str(),
            attempt.correlation_id()
        );
        if trigger != CompactionTrigger::Manual {
            self.state.record_failure_diagnostic(detail.clone());
        }
        FailureObservation {
            category,
            diagnostic,
            detail,
        }
    }

    pub(crate) fn has_pending_cleanup(&self) -> bool {
        self.pending_cleanup
            .lock()
            .expect("pending compaction cleanup mutex poisoned")
            .is_some()
    }

    /// A failed stop retains both registry identity and direct stop capability.
    /// The Host keeps Busy/progress active and invokes this again on cancellation
    /// or shutdown; dropping the candidate future does not release authority.
    pub(crate) async fn release_pending_service(
        &self,
        registry: &InternalServiceHost,
    ) -> Result<(), WorkerError> {
        let cleanup = self
            .pending_cleanup
            .lock()
            .expect("pending compaction cleanup mutex poisoned")
            .clone();
        let Some(cleanup) = cleanup else {
            return Ok(());
        };
        let result = async {
            if cleanup.registered {
                return registry.stop_service(&cleanup.session_id).await;
            }
            // Before registration only the retained direct handle can witness stop.
            let handle = cleanup
                .handle
                .as_ref()
                .ok_or_else(|| std::io::Error::other("compaction cleanup handle unavailable"))?;
            handle
                .stop()
                .await
                .map_err(|error| std::io::Error::other(error.to_string()))
        }
        .await;
        match result {
            Ok(()) => {
                let mut pending = self
                    .pending_cleanup
                    .lock()
                    .expect("pending compaction cleanup mutex poisoned");
                if pending
                    .as_ref()
                    .is_some_and(|pending| pending.session_id == cleanup.session_id)
                {
                    *pending = None;
                }
                Ok(())
            }
            Err(source) => {
                warn!(compaction_id = %cleanup.compaction_id, error = %source,
                    "compaction service cleanup failed; retaining cleanup authority");
                Err(WorkerError::CompactionCleanupPending {
                    source: ScopeLockError::Io(source),
                })
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn retain_pending_service_for_test(
        &self,
        session_id: String,
        compaction_id: String,
    ) {
        *self.pending_cleanup.lock().unwrap() = Some(PendingCompactionCleanup {
            session_id,
            compaction_id,
            handle: None,
            registered: true,
        });
    }

    fn alert(alerter: &Option<Alerter>, level: AlertLevel, source: AlertSource, message: String) {
        if let Some(alerter) = alerter {
            alerter.alert(level, source, message);
        }
    }

    pub(crate) async fn execute(
        &self,
        snapshot: Snapshot,
        env: Execution,
        lifecycle: &mut CompactionLifecycle,
    ) -> Result<Candidate, WorkerError> {
        use super::worker::{CompactWorkerContext, CompactionBudget, CompactionOutputFeature};

        let _execution = self.execution_lock.try_lock().map_err(|_| {
            WorkerError::InvalidState("compaction candidate generation is already active".into())
        })?;
        if self.has_pending_cleanup() {
            return Err(WorkerError::CompactionCleanupPending {
                source: ScopeLockError::Io(std::io::Error::other(
                    "compaction service cleanup is pending",
                )),
            });
        }
        let Execution {
            mut manifest,
            fallback_client,
            prompts,
            protected_supply,
            failure_capture,
            registry,
            alerter,
        } = env;
        let Snapshot {
            source,
            history,
            recording_history_ids,
            usage,
            retained_tokens,
            frozen_context,
            task_snapshot_text,
            task_snapshot_overview,
            default_workdir_alias,
            workdir,
            default_refs,
        } = snapshot;
        let location = source.location();
        let source_session_id = location.session_id;
        let source_segment_id = location.segment_id;
        let history_items = history
            .iter()
            .map(|entry| entry.item.clone())
            .collect::<Vec<_>>();
        let cut =
            super::token_counter::split_for_retained_impl(&history_items, &usage, retained_tokens);
        let history_entries = &history;
        let retain_from = cut.index.min(history_entries.len());
        let initial_summary = initial_compaction_summary(history_entries)?;
        // The old summary is consumed in full by the compaction service even when
        // the cut falls before it. The replacement summary supersedes it: retaining
        // it as well would duplicate inherited context on every compact.
        let mut retained_history_entries = history_entries[retain_from..]
            .iter()
            .filter(|entry| {
                crate::session_history::compaction_use(&entry.annotation)
                    == session_store::InputCompactionUse::Retain
            })
            .cloned()
            .collect::<Vec<_>>();
        let retained_image_references = project_compaction_attachments(
            retained_history_entries
                .iter_mut()
                .map(|entry| &mut entry.item),
            default_workdir_alias.as_deref(),
        );
        // The compactor explores summaries, text details, and ViewImage call arguments. It
        // never needs durable image bodies; relevant images are nominated with add_reference.
        let mut entries_to_summarise = history_entries[..retain_from]
            .iter()
            .filter(|entry| {
                crate::session_history::compaction_use(&entry.annotation)
                    == session_store::InputCompactionUse::Retain
            })
            .cloned()
            .collect::<Vec<_>>();
        project_compactor_capture_attachments(&mut entries_to_summarise);
        // Project before Host selection so omitted summary/reference inputs never
        // rebase the original source positions of the retained prefix entries.
        let mut exploration_entries = history_entries[..retain_from].to_vec();
        project_compactor_capture_attachments(&mut exploration_entries);
        let summarised_ids = entries_to_summarise
            .iter()
            .map(|entry| entry.annotation.entry_id.0.as_str())
            .collect::<std::collections::HashSet<_>>();
        let exploration_view = crate::session_capture::SessionCapture::from_complete_history(
            source_session_id.to_string(),
            source_segment_id.to_string(),
            exploration_entries,
        )
        .map_err(|error| {
            WorkerError::InvalidState(format!("capture compaction exploration: {error}"))
        })?
        .retain_entries(|entry_id| summarised_ids.contains(entry_id));
        let items_to_summarise = entries_to_summarise
            .iter()
            .map(|entry| entry.item.clone())
            .collect::<Vec<_>>();
        // Compaction-related knobs. Fall through to manifest defaults when
        // `[compaction]` is omitted entirely. Snapshot once so a boundary
        // replacement cannot mix halves of two configurations.
        let config_snapshot = self.config_snapshot();
        let (
            auto_read_budget,
            worker_context_max_tokens,
            finish_warning_remaining_tokens,
            final_reserve_tokens,
            worker_max_turns,
            overview_target_tokens,
            overview_warning_tokens,
            overview_deadline_tokens,
            summary_target_tokens,
            summary_max_tokens,
            result_context_max_tokens,
        ) = config_snapshot
            .as_ref()
            .map(|c| {
                (
                    c.auto_read_budget_tokens,
                    c.worker_context_max_tokens,
                    c.finish_warning_remaining_tokens,
                    c.final_reserve_tokens,
                    c.worker_max_turns,
                    c.overview_target_tokens,
                    c.overview_warning_tokens,
                    c.overview_deadline_tokens,
                    c.summary_target_tokens,
                    c.summary_max_tokens,
                    c.result_context_max_tokens,
                )
            })
            .unwrap_or((
                manifest::defaults::COMPACT_AUTO_READ_BUDGET,
                manifest::defaults::COMPACT_WORKER_MAX_INPUT_TOKENS,
                manifest::defaults::COMPACT_FINISH_WARNING_REMAINING_TOKENS,
                manifest::defaults::COMPACT_FINAL_RESERVE_TOKENS,
                manifest::defaults::COMPACT_WORKER_MAX_TURNS,
                manifest::defaults::COMPACT_OVERVIEW_TARGET_TOKENS,
                manifest::defaults::COMPACT_OVERVIEW_WARNING_TOKENS,
                manifest::defaults::COMPACT_OVERVIEW_DEADLINE_TOKENS,
                manifest::defaults::COMPACT_SUMMARY_TARGET_TOKENS,
                manifest::defaults::COMPACT_SUMMARY_MAX_TOKENS,
                manifest::defaults::COMPACT_RESULT_CONTEXT_MAX_TOKENS,
            ));

        // The full Host summary is mandatory input, separate from the bounded
        // prefix overview and current TaskStore snapshot.
        let mut summary_input = build_summary_input(
            &items_to_summarise,
            initial_summary.as_deref(),
            &default_refs,
            Some(task_snapshot_text.as_str()),
            SummaryInputOptions {
                overview_target_tokens,
                overview_warning_tokens,
                overview_deadline_tokens,
                summary_target_tokens,
            },
        );
        // Previous references are historical source material, not additional latest
        // Journals. In particular, a failed/empty read must not silently lose context
        // that the previous summary intentionally delegated to its injected Journal.
        // Carry them only into the compactor, never alongside the new reference seed.
        for entry in history_entries.iter().filter(|entry| {
            crate::session_history::compaction_use(&entry.annotation)
                == session_store::InputCompactionUse::ReferenceInput
        }) {
            if let Some(body) = entry.item.as_text() {
                summary_input.text.push_str(
                    "\n\n## Previous reference input (historical, not automatically retained)\n",
                );
                summary_input.text.push_str(body);
                summary_input
                    .text
                    .push_str("\n## End previous reference input\n");
            }
        }
        // Mandatory context, outside overview truncation. The internal Worker's normal
        // request budget checks include this exact body and the full previous summary.
        summary_input.text.push_str("\n\n");
        for (index, entry) in frozen_context.iter().enumerate() {
            if index != 0 {
                summary_input.text.push_str("\n\n");
            }
            summary_input.text.push_str(&entry.item.history_text());
        }
        if summary_input.warning_exceeded {
            Self::alert(
                &alerter,
                AlertLevel::Warn,
                AlertSource::Compactor,
                format!(
                    "compact overview is larger than expected (≈{} tokens; warning threshold {})",
                    summary_input.overview_tokens, overview_warning_tokens
                ),
            );
        }
        if summary_input.deadline_fallback_used {
            Self::alert(
                &alerter,
                AlertLevel::Warn,
                AlertSource::Compactor,
                format!(
                    "compact overview exceeded deadline ({} tokens); using coarse fallback",
                    overview_deadline_tokens
                ),
            );
        }

        // Engine-side state collected by the compact worker's tool calls.
        let ctx = Arc::new(std::sync::Mutex::new(CompactWorkerContext::with_budget(
            auto_read_budget,
        )));

        // Build a normal parent-owned Internal Worker over a pinned immutable
        // capture. Only SessionExplore and compaction output tools are installed.
        let read_only_workdir = workdir.clone().map(|session| {
            Arc::new(ReadOnlyWorkdirSession::new(session)) as workdir::WorkdirSessionHandle
        });
        let summary_tracker = tools::Tracker::new();
        let selected_client = match config_snapshot
            .as_ref()
            .and_then(|config| config.model.as_ref())
        {
            Some(model_config) => {
                manifest.model = model_config.clone();
                crate::model_client::build_client(&manifest.model)?
            }
            None => fallback_client,
        };
        let summary_client: Box<dyn LlmClient> = Box::new(ProtectedCompactorClient {
            inner: selected_client,
            supply: protected_supply,
            failure_capture: failure_capture.clone(),
        });
        let summary_system_prompt = prompts
            .load_full()
            .compact_system()
            .map_err(WorkerError::PromptCatalog)?;
        let budget = CompactionBudget::new(
            worker_context_max_tokens,
            finish_warning_remaining_tokens,
            final_reserve_tokens,
        )
        .with_failure_capture(failure_capture.clone());
        let features = crate::feature::FeatureRegistryBuilder::new()
            .with_module(
                crate::feature::builtin::session_explore::SessionExploreFeature::new(
                    crate::feature::builtin::session_explore::SessionExploreState::new(
                        exploration_view,
                    ),
                ),
            )
            .with_module(
                CompactionOutputFeature::new(
                    read_only_workdir.clone(),
                    summary_tracker,
                    ctx.clone(),
                )
                .with_budget(budget),
            );
        let required_tools: &'static [&'static str] = if read_only_workdir.is_some() {
            &[
                "ShowOverview",
                "SearchEntries",
                "ReadEntry",
                "Read",
                "mark_read_required",
                "add_reference",
                "write_summary",
            ]
        } else {
            &[
                "ShowOverview",
                "SearchEntries",
                "ReadEntry",
                "add_reference",
                "write_summary",
            ]
        };
        let handle = prepare_internal_worker_from_spec(
            InternalWorkerSpec {
                identity: InternalWorkerIdentity {
                    kind: "compaction",
                    run_id: uuid::Uuid::parse_str(&lifecycle.compaction_id).map_err(|error| {
                        WorkerError::InvalidState(format!("invalid compaction id: {error}"))
                    })?,
                },
                manifest,
                client: summary_client,
                system_prompt: summary_system_prompt,
                input: summary_input.text.clone(),
                cache_key: Some(source_segment_id.to_string()),
                max_turns: worker_max_turns,
                engine_configurator: None,
                features,
                required_tools,
                authority: InternalWorkerAuthority {
                    workspace: WorkerWorkspaceContext::no_workspace(),
                    filesystem: WorkerFilesystemAuthority::None,
                    scope: Scope::empty(),
                    workdir_session: read_only_workdir,
                },
            },
            InternalWorkerVisibility::ParentClient,
        )
        .await
        .map_err(|error| WorkerError::InvalidState(error.to_string()))?;
        // Retain direct cleanup authority before registration and any send.
        *self
            .pending_cleanup
            .lock()
            .expect("pending compaction cleanup mutex poisoned") = Some(PendingCompactionCleanup {
            session_id: handle.session_id_string(),
            compaction_id: lifecycle.compaction_id.clone(),
            handle: Some(handle.clone()),
            registered: false,
        });
        let internal_ref = registry
            .attach_service(InternalServiceWorkerRecord::new(
                "compaction",
                "Compaction",
                handle.clone(),
            ))
            .map_err(|error| WorkerError::InvalidState(error.to_string()))?;
        self.pending_cleanup
            .lock()
            .expect("pending compaction cleanup mutex poisoned")
            .as_mut()
            .expect("registered compaction cleanup")
            .registered = true;
        lifecycle.internal_worker = Some(internal_ref);

        if let Err(error) = handle.send(summary_input.text).await {
            // Keep the registry record and Feature-owned cleanup authority. The
            // outer compaction boundary performs the single stop attempt.
            return Err(WorkerError::InvalidState(error.to_string()));
        }
        ensure_compaction_internal_turn_succeeded(
            handle.wait_for_turn_outcome().await,
            &failure_capture,
        )?;

        // Guard: nudge the worker once more if the expected outputs
        // (summary, and any auto-read nominations when default refs
        // existed) were not produced on the first pass. `write_summary`
        // is idempotent-by-overwrite so a second call is safe.
        let nudge = {
            let snapshot = ctx.lock().expect("compact ctx poisoned").clone();
            if snapshot.summary.is_none() {
                Some(
                    "You have not called `write_summary` yet. Deliver the structured \
                     summary now (Completed Tasks / Active Task / Key Decisions / \
                     User Directives / Current Work), preserving ongoing goals and user \
                     directives from the initial summary and segment. Nominate any files the next \
                     session needs with `mark_read_required` for UTF-8 text or \
                     `add_reference` for images, binary files, and on-demand reads."
                        .to_string(),
                )
            } else if snapshot.read_required.is_empty() && !default_refs.is_empty() {
                Some(
                    "Summary received. If any of the referenced UTF-8 text files must \
                     be present in the next session, call `mark_read_required` on them. \
                     Use `add_reference` for images, binary files, or files that can be \
                     fetched on demand. Otherwise reply briefly to close out."
                        .to_string(),
                )
            } else {
                None
            }
        };
        if let Some(prompt) = nudge {
            handle
                .send(prompt)
                .await
                .map_err(|error| WorkerError::InvalidState(error.to_string()))?;
            ensure_compaction_internal_turn_succeeded(
                handle.wait_for_turn_outcome().await,
                &failure_capture,
            )?;
        }

        let mut final_ctx = ctx.lock().expect("compact ctx poisoned").clone();
        let mut summary_text = final_ctx
            .summary
            .clone()
            .ok_or(WorkerError::CompactSummaryMissing)?;
        let mut summary_tokens = estimate_text_tokens(summary_text.len());
        if summary_max_tokens > 0 && summary_tokens > summary_max_tokens {
            let prompt =
                summary_shrink_prompt(summary_tokens, summary_max_tokens, summary_target_tokens);
            handle
                .send(prompt)
                .await
                .map_err(|error| WorkerError::InvalidState(error.to_string()))?;
            ensure_compaction_internal_turn_succeeded(
                handle.wait_for_turn_outcome().await,
                &failure_capture,
            )?;
            final_ctx = ctx.lock().expect("compact ctx poisoned").clone();
            summary_text = final_ctx
                .summary
                .clone()
                .ok_or(WorkerError::CompactSummaryMissing)?;
            summary_tokens = estimate_text_tokens(summary_text.len());
            if summary_tokens > summary_max_tokens {
                return Err(WorkerError::CompactSummaryTooLarge {
                    tokens: summary_tokens,
                    max: summary_max_tokens,
                });
            }
        }

        // Re-read each auto-read target via the Worker FS view. Errors are
        // logged and skipped inside `render_auto_read` rather than
        // aborting compaction — a missing / moved file should not fail
        // the whole compact.
        let auto_read_messages = if let Some(workdir) = workdir {
            WorkerFsView::new(workdir)
                .render_auto_read(&final_ctx.read_required)
                .await
        } else {
            Vec::new()
        };
        let auto_read_tokens = agen::token_counter::total_tokens(&auto_read_messages, &[]).tokens;
        let retained_estimate = agen::token_counter::total_tokens(
            &retained_history_entries
                .iter()
                .map(|entry| entry.item.clone())
                .collect::<Vec<_>>(),
            &[],
        );
        let retained_item_count = u64::try_from(retained_history_entries.len()).unwrap_or(u64::MAX);
        let summarized_item_count = u64::try_from(items_to_summarise.len()).unwrap_or(u64::MAX);
        let compactor_entries = handle.entries();
        let compactor_turns = compactor_entries
            .iter()
            .filter_map(|entry| match entry {
                LogEntry::TurnEnd { turn_count, .. } => u64::try_from(*turn_count).ok(),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let compactor_tool_calls = u64::try_from(
            compactor_entries
                .iter()
                .filter(|entry| {
                    matches!(
                        entry,
                        LogEntry::AnnotatedAssistantItem { entry, .. }
                            if matches!(&entry.item, session_store::LoggedItem::ToolCall { .. })
                    )
                })
                .count(),
        )
        .unwrap_or(u64::MAX);
        let mut compactor_usage = crate::compact::usage_tracker::UsageSnapshot::default();
        let mut compactor_requests = 0_u64;
        for entry in &compactor_entries {
            if let LogEntry::LlmUsage {
                input_total_tokens,
                cache_read_tokens,
                cache_write_tokens,
                output_tokens,
                ..
            } = entry
            {
                compactor_requests = compactor_requests.saturating_add(1);
                compactor_usage.input_total_tokens = compactor_usage
                    .input_total_tokens
                    .saturating_add(*input_total_tokens);
                compactor_usage.cache_read_tokens = compactor_usage
                    .cache_read_tokens
                    .saturating_add(*cache_read_tokens);
                compactor_usage.cache_write_tokens = compactor_usage
                    .cache_write_tokens
                    .saturating_add(*cache_write_tokens);
                compactor_usage.output_tokens =
                    compactor_usage.output_tokens.saturating_add(*output_tokens);
            }
        }

        // Related files are carried by name only. Retained ViewImage payloads are
        // projected out above and become explicit on-demand image references here.
        let reference_message =
            build_related_file_message(&final_ctx.references, &retained_image_references);

        // The Host uses this count to align user segments when activating the seed.
        let retained_user_msgs = retained_history_entries
            .iter()
            .filter(|entry| entry.item.is_user_message())
            .count();

        // Build new history: [summary, ...auto-read, references, ...retained, task snapshot, TaskList synthetic call/result].
        // This bounded view is for the model only. Recovery uses the Host checkpoint.
        let summary_message = Item::system_message(format!(
            "{}{summary_text}",
            crate::session_history::COMPACTION_SUMMARY_HEADER
        ));
        let task_snapshot_message = Item::system_message(format!(
            "[Session TaskStore snapshot]\n\n{task_snapshot_text}\n\n\
             This is a bounded view of retained session tasks. \
             The following TaskList tool result presents the same state through the tool lane."
        ));

        // Derivation sources name the session recording, not the projected
        // session view: recording replay compares them against recording
        // entries, including entries the active scheme's projection
        // drops from session history (e.g. summarized reasoning items).
        let derived_sources = recording_history_ids;
        let generic_summary_input = session_store::SystemInputEnvelope::new(
            summary_message
                .as_text()
                .expect("compaction summary is text"),
            session_store::HistoryInputMetadata::new(
                session_store::HistoryInputUsePolicy {
                    recording_material: session_store::InputEvidenceUse::Exclude,
                    memory_evidence: session_store::InputEvidenceUse::Exclude,
                    observation: session_store::InputObservationUse::Hidden,
                    compaction: session_store::InputCompactionUse::OpeningSummary,
                },
                None,
                None,
            )
            .map_err(|e| WorkerError::InvalidState(e.to_string()))?,
        )
        .map_err(|e| WorkerError::InvalidState(e.to_string()))?;
        let summary_entry = session_store::LoggedSystemHistoryEntry::from_input(
            WorkerHistoryProvenance::Provided {
                producer: "worker.compaction".into(),
            },
            Some(SessionHistoryDerivation {
                sources: derived_sources.clone(),
            }),
            generic_summary_input,
        );
        let derived_entry = |item| {
            let mut metadata = new_history_metadata(
                WorkerHistoryProvenance::DerivedSummary,
                Some(SessionHistoryDerivation {
                    sources: derived_sources.clone(),
                }),
            );
            metadata.input_metadata = Some(
                session_store::HistoryInputMetadata::new(
                    session_store::HistoryInputUsePolicy {
                        recording_material: session_store::InputEvidenceUse::Exclude,
                        memory_evidence: session_store::InputEvidenceUse::Exclude,
                        observation: session_store::InputObservationUse::Hidden,
                        compaction: session_store::InputCompactionUse::Retain,
                    },
                    None,
                    None,
                )
                .expect("bounded private derived context policy"),
            );
            HistoryEntry::new(item, metadata)
        };
        // Retained items and annotations travel together, including when attachment
        // projection changes an item. Equal model text never selects an identity.
        let mut compacted_history_entries =
            vec![HistoryEntry::new(summary_message, summary_entry.metadata)];
        compacted_history_entries.extend(
            frozen_context.iter().map(|entry| {
                HistoryEntry::new(entry.item.to_history_item(), entry.metadata.clone())
            }),
        );
        compacted_history_entries.extend(auto_read_messages.into_iter().map(&derived_entry));
        if let Some(item) = reference_message {
            compacted_history_entries.push(derived_entry(item));
        }
        compacted_history_entries.extend(retained_history_entries);
        compacted_history_entries.push(derived_entry(task_snapshot_message));
        compacted_history_entries.push(derived_entry(Item::tool_call(
            "compact-tasklist",
            "TaskList",
            "{}",
        )));
        compacted_history_entries.push(derived_entry(Item::tool_result_with_content(
            "compact-tasklist",
            task_snapshot_overview,
            task_snapshot_text.clone(),
        )));
        let new_history = compacted_history_entries
            .iter()
            .map(|entry| entry.item.clone())
            .collect::<Vec<_>>();
        let result_estimate = agen::token_counter::total_tokens(&new_history, &[]);
        if result_context_max_tokens > 0 && result_estimate.tokens > result_context_max_tokens {
            // This history estimate includes retained items and auto-read files, not
            // just the summary. Treat the configured result target as advisory;
            // request-time context safety checks still apply after activation.
            warn!(
                result_tokens = result_estimate.tokens,
                warning_threshold = result_context_max_tokens,
                retained_tokens = retained_estimate.tokens,
                summary_tokens,
                auto_read_tokens,
                "compacted result context exceeds warning threshold; continuing"
            );
            Self::alert(
                &alerter,
                AlertLevel::Warn,
                AlertSource::Compactor,
                format!(
                    "compacted result context is larger than expected (≈{} tokens; warning threshold {}); continuing compaction",
                    result_estimate.tokens, result_context_max_tokens
                ),
            );
        }

        // Retire the service before returning a candidate. A failed stop leaves
        // the Feature cleanup state intact for the Host cancellation/shutdown path.
        self.release_pending_service(&registry).await?;
        lifecycle.internal_worker = None;
        Ok(Candidate {
            source,
            history: compacted_history_entries,
            retained_user_msgs,
            summary_text,
            stats: CompactSuccessStats {
                retained_items: retained_item_count,
                summarized_items: summarized_item_count,
                retained_tokens: retained_estimate.tokens,
                retained_tokens_source: retained_estimate.source,
                overview_tokens: summary_input.overview_tokens,
                summary_tokens,
                auto_read_tokens,
                result_context_tokens: result_estimate.tokens,
                result_context_source: result_estimate.source,
                usage: compactor_usage,
                requests: compactor_requests,
                turns: compactor_turns,
                tool_calls: compactor_tool_calls,
            },
        })
    }
}

#[derive(Clone)]
struct ProtectedCompactorClient {
    inner: Box<dyn LlmClient>,
    supply: ProtectedInputSupply,
    failure_capture: CompactFailureCapture,
}

#[async_trait::async_trait]
impl LlmClient for ProtectedCompactorClient {
    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> Result<agen::llm_client::ResponseStream, agen::llm_client::ClientError> {
        use futures_util::StreamExt;
        self.failure_capture.clear();
        self.supply
            .authorize(std::iter::empty())
            .await
            .map_err(|error| {
                self.failure_capture
                    .record(CompactDiagnostic::new("protected_input_authorization"));
                agen::llm_client::ClientError::Config(error)
            })?;
        let stream = self.inner.stream(request).await.inspect_err(|error| {
            self.failure_capture
                .record(CompactDiagnostic::client(error));
        })?;
        let capture = self.failure_capture.clone();
        Ok(Box::pin(stream.map(move |event| {
            match &event {
                Err(error) => capture.record(CompactDiagnostic::client(error)),
                Ok(agen::llm_client::event::Event::Error(_)) => {
                    capture.record(CompactDiagnostic::new("provider_error_event"))
                }
                _ => {}
            }
            event
        })))
    }
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
    fn tool_call_completion_support(&self) -> agen::llm_client::ToolCallCompletionSupport {
        self.inner.tool_call_completion_support()
    }
    fn validate_config(&self, config: &RequestConfig) -> Vec<agen::llm_client::ConfigWarning> {
        self.inner.validate_config(config)
    }
}

impl FeatureModule for CompactionFeature {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::builtin("compaction", "Compaction")
            .with_description(
                "Owns compaction policy, service execution and validated history seeds",
            )
            .with_provided_service(Self::service_declaration())
    }

    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        context
            .services()
            .provide(Self::service_declaration(), Arc::new(self.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compact::state::{
        AutomaticCompactBlock, AutomaticCompactDecision, AutomaticCompactTrigger,
    };
    use crate::feature::FeatureRegistryBuilder;
    use crate::hook::HookRegistryBuilder;

    fn manifest(compaction: &str) -> WorkerManifest {
        WorkerManifest::from_toml(&format!(
            r#"
[worker]
name = "compaction-feature-test"
[model]
scheme = "anthropic"
model_id = "claude-sonnet-4-20250514"
[engine]
[scope]
allow = []
{compaction}
"#
        ))
        .unwrap()
    }

    // Registry installation must expose the same live policy/cleanup owner, not
    // an independently initialized service which could claim a second attempt.
    #[test]
    fn installed_service_shares_attempt_guard_with_feature_owner() {
        let feature = CompactionFeature::new(&manifest(
            "[compaction]\nthreshold = 10\nrequest_threshold = 20\nretained_tokens = 3",
        ));
        let report = FeatureRegistryBuilder::new()
            .with_module(feature.clone())
            .install_into_pending(&mut Vec::new(), &mut HookRegistryBuilder::default());
        assert!(!report.has_errors(), "{}", report.error_message());
        let installed = report
            .services
            .service::<CompactionFeature>(&CompactionFeature::service_id())
            .unwrap();
        assert_eq!(installed.state().retained_tokens(), 3);
        assert_eq!(
            installed.state().evaluate_pre_run(11),
            AutomaticCompactDecision::Start(AutomaticCompactTrigger::PreRun)
        );
        assert_eq!(
            feature.state().evaluate_request(21),
            AutomaticCompactDecision::Block(AutomaticCompactBlock::Attempted)
        );
    }

    #[test]
    fn omitted_configuration_keeps_manual_only_policy() {
        let feature = CompactionFeature::new(&manifest(""));
        assert_eq!(
            feature.state().retained_tokens(),
            manifest::defaults::COMPACT_RETAINED_TOKENS
        );
        assert_eq!(
            feature.state().evaluate_pre_run(u64::MAX),
            AutomaticCompactDecision::Continue
        );
        assert_eq!(
            feature.state().evaluate_request(u64::MAX),
            AutomaticCompactDecision::Continue
        );
    }

    #[test]
    fn manual_requests_apply_configuration_empty_and_retained_tail_policy() {
        let history = vec![
            Item::user_message("a".repeat(1000)),
            Item::user_message("b".repeat(1000)),
        ];
        let missing = CompactionFeature::new(&manifest(""));
        assert!(
            missing
                .manual_request(&history, &[])
                .unwrap_err()
                .contains("not configured")
        );
        let feature = CompactionFeature::new(&manifest("[compaction]\nretained_tokens = 16"));
        assert!(
            feature
                .manual_request(&[], &[])
                .unwrap_err()
                .contains("no conversation history")
        );
        assert_eq!(feature.manual_request(&history, &[]), Ok(16));
        let retaining = CompactionFeature::new(&manifest("[compaction]\nretained_tokens = 100000"));
        assert!(
            retaining
                .manual_request(&history, &[])
                .unwrap_err()
                .contains("within the retained tail")
        );
    }

    #[test]
    fn attempt_trigger_and_primary_diagnostic_survive_cleanup_failure() {
        for trigger in [
            CompactionTrigger::Manual,
            CompactionTrigger::PreRun,
            CompactionTrigger::RequestThreshold,
        ] {
            let feature = CompactionFeature::new(&manifest("[compaction]"));
            let location = SegmentLocation {
                session_id: session_store::new_session_id(),
                segment_id: session_store::new_segment_id(),
            };
            let (mut lifecycle, attempt) = CompactionFeature::start_attempt(
                location,
                agen::token_counter::total_tokens(&[], &[]),
                64,
                trigger,
            );
            let metric = attempt.start_metric();
            let (mode, threshold) = match trigger {
                CompactionTrigger::Manual => ("manual", "manual"),
                CompactionTrigger::PreRun => ("automatic", "pre_run"),
                CompactionTrigger::RequestThreshold => ("automatic", "request_threshold"),
            };
            assert_eq!(metric.dimensions["mode"], mode);
            assert_eq!(metric.dimensions["threshold_policy"], threshold);
            let capture = CompactFailureCapture::default();
            capture.record(CompactDiagnostic::client(
                &agen::llm_client::ClientError::Api {
                    status: Some(403),
                    code: None,
                    message: "private provider payload".into(),
                    retry_after: None,
                },
            ));
            let observed = feature.observe_failure(
                &WorkerError::InvalidState("private provider payload".into()),
                &capture,
                &attempt,
                trigger,
            );
            assert!(!observed.detail.contains("private provider payload"));
            assert_eq!(
                feature.state().failure_diagnostic().is_some(),
                trigger != CompactionTrigger::Manual
            );
            let metrics = observed.metrics(&attempt, location.segment_id, Duration::ZERO, true);
            assert_eq!(metrics[0].dimensions["failure_category"], "internal_worker");
            assert_eq!(metrics[0].dimensions["failure_cause"], "provider_api");
            assert_eq!(metrics[0].dimensions["http_status"], "403");
            assert_eq!(metrics[0].dimensions["cleanup_failed"], "true");
            let operational_error = observed.finish(
                &mut lifecycle,
                WorkerError::CompactionCleanupPending {
                    source: ScopeLockError::Io(std::io::Error::other("stop failed")),
                },
                true,
            );
            assert!(matches!(
                operational_error,
                WorkerError::CompactionCleanupPending { .. }
            ));
            assert_eq!(lifecycle.state, CompactionLifecycleState::Failed);
            assert!(lifecycle.ended_at_ms.is_some());
        }
    }

    // The test actor substitutes model execution only. Feature cleanup and the
    // Internal Worker stop path remain real, including absence of registration.
    #[tokio::test]
    async fn dropped_owner_preserves_cleanup_until_service_stop_is_confirmed() {
        for registered in [false, true] {
            let owner = CompactionFeature::new(&manifest(""));
            let (handle, events) = crate::internal_worker::test_internal_worker_session(
                InternalWorkerVisibility::ParentClient,
            );
            let mut events = events.subscribe();
            *owner.pending_cleanup.lock().unwrap() = Some(PendingCompactionCleanup {
                session_id: handle.session_id_string(),
                compaction_id: "compaction-test".into(),
                handle: Some(handle.clone()),
                registered,
            });
            let installed = owner.clone();
            drop(owner);
            assert!(installed.has_pending_cleanup());
            let registry = InternalServiceHost::new(
                crate::spawn::registry::SpawnedWorkerRegistry::new_for_internal_services(),
            );
            if registered {
                assert!(matches!(
                    installed.release_pending_service(&registry).await,
                    Err(WorkerError::CompactionCleanupPending { .. })
                ));
                assert!(installed.has_pending_cleanup());
                // Restore the test actor's missing membership before retrying;
                // absence itself must never be accepted as a stop witness.
                registry
                    .attach_service(InternalServiceWorkerRecord::new(
                        "compaction",
                        "Compaction",
                        handle,
                    ))
                    .unwrap();
            }
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                installed.release_pending_service(&registry),
            )
            .await
            .expect("direct cleanup must complete")
            .unwrap();
            assert!(!installed.has_pending_cleanup());
            assert!(
                std::iter::from_fn(|| events.try_recv().ok())
                    .any(|event| matches!(event, protocol::Event::Shutdown)),
                "stop completion must follow the actor shutdown witness, after any status events"
            );
        }
    }

    #[tokio::test]
    async fn absent_registry_membership_without_stop_witness_retains_cleanup() {
        let feature = CompactionFeature::new(&manifest(""));
        feature.retain_pending_service_for_test("unregistered".into(), "compaction-test".into());
        let registry = InternalServiceHost::new(
            crate::spawn::registry::SpawnedWorkerRegistry::new_for_internal_services(),
        );
        assert!(matches!(
            feature.release_pending_service(&registry).await,
            Err(WorkerError::CompactionCleanupPending { .. })
        ));
        assert!(feature.has_pending_cleanup());
    }
}
