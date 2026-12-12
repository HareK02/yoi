//! `SubWorkerSpawn` tool — start a parent-owned Internal Worker session.
//!
//! Resolves a child profile, validates filesystem delegation, constructs a normal Worker with the
//! parent's explicit Workspace authority, installs its enabled features, and hands it to the
//! in-process Internal Worker session actor. No Runtime Worker record, OS process, PID, Unix socket,
//! or machine-wide child allocation is created.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agen::tool::{Tool, ToolDefinition, ToolError, ToolMeta, ToolOutput};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use fs_operation::FsPath;
use manifest::{
    CompactionConfigPartial, EngineManifestConfig, FileUploadLimitsPartial, ProfileDiscovery,
    ProfileError, ProfileRegistry, ProfileRegistrySource, ProfileResolveOptions, ProfileResolver,
    ProfileSelector, ScopeConfig, ScopeRule, SessionConfigPartial, SymlinkPolicy,
    ToolOutputLimitsPartial, WorkerManifest, WorkerManifestConfig, WorkerMetaConfig,
};
use serde::{Deserialize, Serialize};
use session_store::WorkerMetadataStore;
use tokio::sync::mpsc;
use workdir::{
    WorkdirToolBrokerRouter, WorkdirToolScope, WorkdirToolScopePermission, WorkdirToolScopeRule,
};

use crate::PromptCatalogSource;
use crate::controller::register_worker_tools;
use crate::feature::builtin::drive::delegation::restrict_internal_child_drive;
use crate::internal_worker::WorkerStatus;
use crate::internal_worker::{
    EphemeralSessionStore, InternalSessionRecovery, InternalWorkerVisibility,
    prepare_internal_worker_session_with_recovery,
};
use crate::prompt::catalog::PromptCatalog;
use crate::spawn::registry::SpawnedWorkerRegistry;
use crate::worker::{
    ReviewerChildWorkspaceClient, ReviewerContext, Worker, WorkerFilesystemAuthority,
    WorkspaceRequest, WorkspaceRequestMethod,
};
use protocol::Method;

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
struct SubWorkerSpawnInput {
    /// Identifier for the spawned Internal SubWorker. Must be unique among this Worker's direct children.
    name: String,
    /// Profile selector for child role configuration. Omit or use `inherit`
    /// to derive reusable config from the spawner, use `default` for the
    /// effective registry default profile, or use a registry selector such as
    /// `project:coder`, `project:reviewer`, `builtin:companion`, or an
    /// unambiguous profile slug. Raw/path selectors are rejected.
    #[serde(default)]
    profile: Option<String>,
    /// Exact catalog-root dotted Prompt name (for example `default` or `role.coder`).
    #[serde(default)]
    instruction: Option<String>,
    /// Logical Workdir-relative child tool working directory. This path is not
    /// a host path and grants no authority. When omitted, the Workdir root is used.
    #[serde(default)]
    cwd: Option<String>,
    /// First message sent to the spawned SubWorker via `Method::Submit`.
    task: String,
    /// Allow rules delegated to the spawned SubWorker. Must be a subset of the
    /// spawner's explicit delegation authority; direct tool scope alone is not
    /// sufficient. Omit `recursive` for normal workspace/worktree delegation;
    /// it defaults to true. Omit `symlink_policy` for the least-authority
    /// `resolved` policy; `logical` requires matching parent authority.
    scope: Vec<ScopeRuleInput>,
    /// Explicitly grant command execution through the parent-owned Workdir tool broker.
    #[serde(default)]
    command: bool,
    /// Launches an actual builtin Reviewer child and a fresh formal request bound to
    /// the current MR source, Ticket requirements and linked MR/result snapshot.
    /// Requires explicit profile `builtin:reviewer`, writable scope and command grant.
    /// Saved approve or request_changes consumes the request's single-use grant;
    /// evidence-only resolution after saved request_changes still needs a fresh launch,
    /// not an empty commit/push. Ordinary input, restore and Flow start do not renew it.
    /// Correct input within an attempt only after confirming no saved verdict and valid
    /// authority. Reconcile uncertain outcomes with saved MR/request events first;
    /// never resubmit a saved verdict or blindly replace an unknown attempt.
    /// Review capability material is generated privately by the trusted spawn layer.
    /// Success exposes only non-secret request references; request_event_id may be
    /// unknown after legacy acceptance. Reconcile with ShowMergeRequest, not reissue.
    #[serde(default)]
    review: Option<ReviewerHandoffInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
struct ReviewerHandoffInput {
    ticket_id: String,
    merge_request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
struct ScopeRuleInput {
    /// Worker-local alias of the parent Workdir attachment. May be omitted only
    /// when the parent has exactly one attachment.
    #[serde(default)]
    target_workdir: Option<String>,
    /// Logical Workdir-relative target such as `.` or `src`. Absolute host
    /// paths and parent traversal are rejected.
    target: String,
    /// `"read"` or `"write"`.
    permission: PermissionInput,
    /// When `false`, the rule matches the target itself and its direct
    /// children only. Defaults to `true`.
    #[serde(default = "default_true")]
    recursive: bool,
    /// Symbolic-link identity used by this rule. `resolved` is the default
    /// and least authority; `logical` requires matching parent authority.
    #[serde(default)]
    symlink_policy: SymlinkPolicyInput,
}

#[derive(Debug, Default, Deserialize, Serialize, schemars::JsonSchema, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum SymlinkPolicyInput {
    #[default]
    Resolved,
    Logical,
}

impl From<SymlinkPolicyInput> for SymlinkPolicy {
    fn from(value: SymlinkPolicyInput) -> Self {
        match value {
            SymlinkPolicyInput::Resolved => Self::Resolved,
            SymlinkPolicyInput::Logical => Self::Logical,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum PermissionInput {
    Read,
    Write,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone)]
struct AvailableProfiles {
    registry: Option<ProfileRegistry>,
    diagnostic: Option<String>,
}

impl AvailableProfiles {
    fn discover(cwd: &Path) -> Self {
        match ProfileDiscovery::for_cwd(cwd).discover() {
            Ok(registry) => Self {
                registry: Some(registry),
                diagnostic: None,
            },
            Err(error) => Self {
                registry: None,
                diagnostic: Some(error.to_string()),
            },
        }
    }

    fn compact_list(&self) -> String {
        let Some(registry) = &self.registry else {
            return "- profile discovery failed; use `inherit` or retry after fixing discovery"
                .into();
        };
        if registry.entries().is_empty() {
            return "- no registry profiles discovered; `inherit` is still available".into();
        }
        registry
            .entries()
            .iter()
            .map(|entry| {
                let default = if entry.is_default { " (default)" } else { "" };
                let desc = entry
                    .description
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                format!("- `{}`{}{}", entry.qualified_name(), default, desc)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn default_label(&self) -> String {
        self.registry
            .as_ref()
            .and_then(|registry| registry.default_entry().ok())
            .map(|entry| entry.qualified_name())
            .unwrap_or_else(|| "none resolved".into())
    }

    fn diagnostic(&self) -> &str {
        self.diagnostic.as_deref().unwrap_or("")
    }

    fn error_suffix(&self) -> String {
        format!(
            "\nUse `default`, `inherit`, or one of these registry selectors:\n{}",
            self.compact_list()
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SpawnProfileSelector {
    Default,
    Inherit,
    Registry(ProfileSelector),
}

fn parse_spawn_profile_selector(raw: Option<&str>) -> Result<SpawnProfileSelector, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(SpawnProfileSelector::Inherit);
    };
    if raw == "default" {
        return Ok(SpawnProfileSelector::Default);
    }
    if raw == "inherit" {
        return Ok(SpawnProfileSelector::Inherit);
    }
    if raw.starts_with("path:")
        || raw.starts_with('/')
        || raw.starts_with("./")
        || raw.starts_with("../")
        || raw.contains('/')
        || raw.ends_with(".dcdl")
        || raw.ends_with(".json")
        || raw.ends_with(".toml")
        || raw.ends_with(".nix")
    {
        return Err(format!(
            "SubWorkerSpawn.profile accepts `default`, `inherit`, or registry selectors only; path-like selector `{raw}` is not allowed"
        ));
    }
    if let Some((prefix, name)) = raw.split_once(':') {
        let source = match prefix {
            "builtin" => ProfileRegistrySource::Builtin,
            "user" => ProfileRegistrySource::User,
            "project" => ProfileRegistrySource::Project,
            _ => {
                return Err(format!(
                    "unsupported SubWorkerSpawn.profile selector prefix `{prefix}`; use builtin:, user:, project:, default, or inherit"
                ));
            }
        };
        if name.is_empty() {
            return Err(
                "SubWorkerSpawn.profile registry selector has an empty profile name".into(),
            );
        }
        return Ok(SpawnProfileSelector::Registry(
            ProfileSelector::source_named(source, name),
        ));
    }
    Ok(SpawnProfileSelector::Registry(ProfileSelector::named(raw)))
}

#[derive(Clone)]
pub(crate) enum ParentNotificationTarget {
    Controller {
        sender: mpsc::WeakSender<crate::controller::commands::ControllerMessage>,
        fallback: Arc<dyn Fn(Method) -> std::io::Result<()> + Send + Sync>,
    },
    Durable(Arc<dyn Fn(Method) -> std::io::Result<()> + Send + Sync>),
}

impl ParentNotificationTarget {
    pub(crate) fn with_controller_fallback(
        sender: mpsc::WeakSender<crate::controller::commands::ControllerMessage>,
        fallback: ParentNotificationTarget,
    ) -> Self {
        let ParentNotificationTarget::Durable(fallback) = fallback else {
            unreachable!("controller fallback must use durable pending authority");
        };
        Self::Controller { sender, fallback }
    }

    pub(crate) fn notify(
        &self,
        child_session_id: String,
        source_id: String,
        message: String,
    ) -> std::io::Result<()> {
        self.deliver(Method::NotifyTracked {
            receipt_scope: protocol::NotificationReceiptScope::Source,
            notification_request_id: source_id,
            message,
            source: protocol::AuthenticatedInputSource::SubWorker {
                session_id: child_session_id,
            },
        })
    }

    fn deliver(&self, method: Method) -> std::io::Result<()> {
        match self {
            Self::Controller { sender, fallback } => {
                // Acceptance precedes wakeup. A failed save must not be reported
                // as acceptance; every retry reuses the original method identity.
                fallback(method.clone())?;
                if let Some(parent_method_tx) = sender.upgrade() {
                    tokio::spawn(async move {
                        if !matches!(
                            tokio::time::timeout(
                                std::time::Duration::from_secs(2),
                                parent_method_tx.send(
                                    crate::controller::commands::ControllerMessage::Protocol(
                                        method
                                    )
                                )
                            )
                            .await,
                            Ok(Ok(()))
                        ) {
                            tracing::warn!(
                                "parent notification accepted but Controller wakeup was not confirmed"
                            );
                        }
                    });
                }
                Ok(())
            }
            Self::Durable(notify) => notify(method),
        }
    }

    fn notify_lifecycle_once(
        &self,
        child_name: &str,
        event: &crate::internal_worker::InternalWorkerLifecycleEvent,
    ) -> std::io::Result<()> {
        self.notify(
            event.session_id.clone(),
            event.source_id.clone(),
            lifecycle_notification_message(child_name, event),
        )
    }

    pub(crate) fn notify_lifecycle(
        &self,
        child_name: &str,
        event: crate::internal_worker::InternalWorkerLifecycleEvent,
    ) {
        let message = lifecycle_notification_message(child_name, &event);
        if self
            .notify(
                event.session_id.clone(),
                event.source_id.clone(),
                message.clone(),
            )
            .is_ok()
        {
            return;
        }
        // Retain the exact source/body for bounded in-process recovery. This is
        // not a disk outbox and cannot survive parent/Host process loss. Pending
        // acceptance and later history commit have separate existing receipts.
        let target = self.clone();
        tokio::spawn(async move {
            for delay_ms in [100, 500, 2000] {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                if target
                    .notify(
                        event.session_id.clone(),
                        event.source_id.clone(),
                        message.clone(),
                    )
                    .is_ok()
                {
                    return;
                }
            }
            tracing::warn!(source_id = %event.source_id, child_session_id = %event.session_id,
                "Internal lifecycle notification acceptance unconfirmed after bounded retries; source recovery ends with ephemeral producer lifetime");
        });
    }
}

fn lifecycle_notification_message(
    child_name: &str,
    event: &crate::internal_worker::InternalWorkerLifecycleEvent,
) -> String {
    let child_name: String = child_name
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '`')
        .take(128)
        .collect();
    format!(
        "SubWorker `{child_name}` lifecycle {:?}; session={}, source={}, input={:?}, timestamp_ms={}, terminal_entry={:?}, source_recorded={}. This is an execution fact, not task fulfillment. Stopped refers to the actor and its Feature runtime, not registry removal or descendant/scope cleanup. Session observation and execution availability must be checked from the current child record; a retained lifecycle source is not a current execution grant.",
        event.fact,
        event.session_id,
        event.source_id,
        event.input_id,
        event.timestamp_ms,
        event.terminal_entry_id,
        event.source_recorded,
    )
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreationCheckpoint {
    OperationRecorded,
    Materialized,
    Registered,
}

#[cfg(test)]
struct CreationPause {
    checkpoint: CreationCheckpoint,
    reached: tokio::sync::oneshot::Sender<()>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

/// Runtime dependencies the `SubWorkerSpawn` tool needs in order to launch a
/// child SubWorker and record the handoff locally. Constructed by the Worker
/// controller once per Worker lifetime.
pub(crate) struct SubWorkerSpawnTool {
    /// Spawner's own Worker name, used for direct-child identity collision checks.
    spawner_name: String,
    workspace_context: crate::worker::WorkerWorkspaceContext,
    parent_notifications: ParentNotificationTarget,
    /// Runtime-owned root used for Internal Worker controller state.
    runtime_base: PathBuf,
    /// Parent Worker-owned temporary root used for bounded Bash spill output.

    /// Inherited runtime workspace root for Profile/project/Ticket/workflow/
    /// memory context. SubWorkerSpawn `cwd` must not affect this value.
    workspace_root: PathBuf,
    /// Directory the spawned SubWorker's tools should use when the LLM did not
    /// override it. Defaults to the spawner's cwd.
    /// Parent-owned broker for scoped Workdir tool execution.
    workdir_tool_broker: Option<WorkdirToolBrokerRouter>,
    /// Parent-owned in-memory registry shared by the five SubWorker tools.
    registry: Arc<SpawnedWorkerRegistry>,
    /// Spawner's resolved Manifest. `profile = "inherit"` derives the
    /// child config from reusable fields here, and selected profiles are
    /// merged into the same internal handoff shape before launch.
    spawner_manifest: WorkerManifest,
    prompt_loader: PromptCatalogSource,
    /// Compact selector list shared by tool description and diagnostics.
    available_profiles: AvailableProfiles,
    internal_client_override: Option<Box<dyn agen::llm_client::LlmClient>>,
    restore_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    creation_fault: std::sync::Mutex<Option<CreationCheckpoint>>,
    #[cfg(test)]
    creation_pause: std::sync::Mutex<Option<CreationPause>>,
    #[cfg(test)]
    installed_child_workspace_client:
        std::sync::Mutex<Option<Arc<dyn crate::worker::WorkspaceClient>>>,
}

impl SubWorkerSpawnTool {
    #[cfg(test)]
    fn fail_creation_at(&self, checkpoint: CreationCheckpoint) -> Result<(), ToolError> {
        let mut fault = self.creation_fault.lock().unwrap();
        if *fault == Some(checkpoint) {
            *fault = None;
            return Err(ToolError::ExecutionFailed(format!(
                "injected creation checkpoint {checkpoint:?}"
            )));
        }
        Ok(())
    }

    #[cfg(test)]
    async fn pause_creation_at(&self, checkpoint: CreationCheckpoint) {
        let pause = {
            let mut pause = self.creation_pause.lock().unwrap();
            if pause
                .as_ref()
                .is_some_and(|pause| pause.checkpoint == checkpoint)
            {
                pause.take()
            } else {
                None
            }
        };
        if let Some(pause) = pause {
            let _ = pause.reached.send(());
            let _ = pause.resume.await;
        }
    }

    #[cfg(test)]
    fn with_internal_client(mut self, client: Box<dyn agen::llm_client::LlmClient>) -> Self {
        self.internal_client_override = Some(client);
        self
    }

    fn new(
        spawner_name: String,
        workspace_context: crate::worker::WorkerWorkspaceContext,
        parent_notifications: ParentNotificationTarget,
        runtime_base: PathBuf,

        workspace_root: PathBuf,
        workdir_tool_broker: Option<WorkdirToolBrokerRouter>,
        registry: Arc<SpawnedWorkerRegistry>,
        spawner_manifest: WorkerManifest,
        prompt_loader: PromptCatalogSource,
        available_profiles: AvailableProfiles,
    ) -> Self {
        let internal_client_override = workspace_context.internal_model_client();
        Self {
            spawner_name,
            workspace_context,
            parent_notifications,
            runtime_base,

            workspace_root,
            workdir_tool_broker,
            registry,
            spawner_manifest,
            prompt_loader,
            available_profiles,
            internal_client_override,
            restore_lock: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            creation_fault: std::sync::Mutex::new(None),
            #[cfg(test)]
            creation_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            installed_child_workspace_client: std::sync::Mutex::new(None),
        }
    }
}

impl SubWorkerSpawnTool {
    async fn build_child_record<St>(
        &self,
        child_name: String,
        durable_id: Option<uuid::Uuid>,
        child_manifest: WorkerManifest,
        child_workspace_context: crate::worker::WorkerWorkspaceContext,
        store: St,
        workdir_scope: Arc<workdir::WorkdirScopeLeaseSet>,
        scope_allow: Vec<ScopeRule>,
        restore: bool,
    ) -> Result<crate::spawn::registry::InternalSpawnedWorkerRecord, ToolError>
    where
        St: session_store::Store
            + session_store::WorkerMetadataStore
            + Clone
            + Send
            + Sync
            + 'static,
    {
        let recovery = if restore {
            let metadata = store
                .read_by_name(&child_name)
                .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?
                .ok_or_else(|| ToolError::ExecutionFailed("known child metadata missing".into()))?;
            if metadata.resolved_manifest_snapshot.is_none() {
                return Err(ToolError::ExecutionFailed("known child saved manifest is missing; current parent configuration is not a restore fallback".into()));
            }
            let active = metadata
                .active
                .ok_or_else(|| ToolError::ExecutionFailed("known child Session missing".into()))?;
            let segment = active
                .segment_id
                .ok_or_else(|| ToolError::ExecutionFailed("known child Segment missing".into()))?;
            let entries = store
                .read_all(active.session_id, segment)
                .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
            let state = session_store::collect_state(&entries);
            use crate::internal_worker::InternalWorkerLifecycleFact as Fact;
            let sources =
                crate::internal_worker::recovered_sources(&active.session_id.to_string(), &entries)
                    .map_err(|error| {
                        ToolError::ExecutionFailed(format!(
                            "invalid saved child lifecycle source: {error}"
                        ))
                    })?;
            let last_fact = sources.iter().rev().find_map(|event| match event.fact {
                Fact::Stopped {
                    reason: "activation_preparation_failed",
                } => Some(Fact::RunFailed),
                Fact::Stopped { .. } => None,
                fact => Some(fact),
            });
            let engine_failure = entries
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    session_store::LogEntry::RunErrored { failure, .. } => {
                        Some(*failure == Some(protocol::RunFailureKind::Engine))
                    }
                    session_store::LogEntry::RunCompleted { .. }
                    | session_store::LogEntry::RunCancelled { .. }
                    | session_store::LogEntry::Invoke { .. } => Some(false),
                    _ => None,
                })
                .unwrap_or(false);
            if engine_failure && matches!(last_fact, Some(Fact::RunFailed | Fact::RunInterrupted)) {
                InternalSessionRecovery::Idle
            } else if state.last_run_interrupted {
                InternalSessionRecovery::Interrupted
            } else {
                match last_fact {
                    Some(Fact::RunFinished) | None => InternalSessionRecovery::Idle,
                    Some(Fact::RunFailed | Fact::ExecutionUnknown | Fact::StopUnconfirmed) => {
                        InternalSessionRecovery::Failed(
                            "previous child execution failed or was unconfirmed".into(),
                        )
                    }
                    Some(_) => InternalSessionRecovery::Interrupted,
                }
            }
        } else {
            InternalSessionRecovery::Idle
        };
        if let InternalSessionRecovery::Failed(error) = &recovery {
            if let Some(persistence) = self.registry.persistence() {
                let row = persistence
                    .row(durable_id.ok_or_else(|| {
                        ToolError::ExecutionFailed("missing child identity".into())
                    })?)
                    .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
                // Terminal history is observable without materializing Features
                // or recursively restoring executable descendants. Reuse the
                // same qualified readers as explicit Stop and failed admission.
                workdir_scope.close().await.map_err(|error| {
                    ToolError::ExecutionFailed(format!(
                        "close terminal restored child scope: {error}"
                    ))
                })?;
                return self.retained_child(&persistence, &row, Some(error.clone()));
            }
        }
        let child_workdir_tool_broker = workdir_scope.broker_router();
        let filesystem_authority = WorkerFilesystemAuthority::None;
        let mut child = if restore {
            Worker::<Box<dyn agen::llm_client::LlmClient>, St>::prepare_restored_from_worker_metadata_with_context_and_model_client(
                &child_name, child_manifest, store.clone(), self.prompt_loader.clone(),
                child_workspace_context, filesystem_authority,
                self.internal_client_override.as_ref().map(|client| client.clone_boxed()),
            ).await.map_err(|error| ToolError::ExecutionFailed(format!("prepare Internal restore: {error}")))?
                .activate_internal().await.map_err(|error| ToolError::ExecutionFailed(format!("activate Internal restore: {error}")))?
        } else {
            Worker::<Box<dyn agen::llm_client::LlmClient>, St>::from_internal_manifest_with_context(
                child_manifest,
                store.clone(),
                self.prompt_loader.clone(),
                child_workspace_context,
                filesystem_authority,
                self.internal_client_override
                    .as_ref()
                    .map(|client| client.clone_boxed()),
            )
            .await
            .map_err(|error| {
                ToolError::ExecutionFailed(format!("build Internal Worker: {error}"))
            })?
        };
        // Admission can be committed before Invoke/command delivery. Native
        // restore reconstructs that queue; it is not proof of an idle producer
        // or permission to wake it automatically after the Host was lost.
        let recovery = if restore
            && recovery == InternalSessionRecovery::Idle
            && child.pending_submissions().head_id.is_some()
        {
            InternalSessionRecovery::Interrupted
        } else {
            recovery
        };
        let child_scope = child.scope().clone();
        child.bind_workdir_sessions(workdir_scope.session_router());
        let child_registry = SpawnedWorkerRegistry::new_internal(child_name.clone(), child_scope);
        let durable = self
            .registry
            .persistence()
            .map(|persistence| {
                let row = persistence.row(
                    durable_id.ok_or_else(|| std::io::Error::other("missing child identity"))?,
                )?;
                child_registry.bind_persistence(persistence.child(row.id)?);
                Ok::<_, std::io::Error>((persistence, row))
            })
            .transpose()
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
        let output_lease = workdir_scope.clone();
        child_registry.inherit_bash_output(
            self.registry
                .bash_output()
                .child(Arc::new(move || output_lease.is_active())),
        );
        register_worker_tools(
            &mut child,
            self.runtime_base.clone(),
            child_registry.clone(),
            None,
            Some(child_workdir_tool_broker.clone()),
        )
        .await
        .map_err(|error| {
            ToolError::ExecutionFailed(format!("install Internal Worker features: {error}"))
        })?;
        child
            .materialize_durable_session_head()
            .await
            .map_err(|error| {
                ToolError::ExecutionFailed(format!("materialize Internal Session: {error}"))
            })?;
        let child_change_tracker = child.tracker().cloned();
        #[cfg(test)]
        let installed_tools = {
            let server = child.engine().tool_server_handle();
            server.flush_pending();
            server
                .tool_definitions_sorted()
                .into_iter()
                .map(|definition| definition.name)
                .collect()
        };
        let lifecycle_child_name = child_name.clone();
        let registry = Arc::downgrade(&self.registry);
        let parent_notifications = self.parent_notifications.clone();
        let notification_persistence = durable
            .as_ref()
            .map(|(persistence, row)| (persistence.clone(), row.id));
        let session_result = prepare_internal_worker_session_with_recovery(
            child,
            store,
            InternalWorkerVisibility::ParentClient,
            Some(child_registry.clone()),
            Some(Arc::new(move |event| {
                if matches!(event.fact,
                    crate::internal_worker::InternalWorkerLifecycleFact::Stopped { reason: "run_terminal" }
                        | crate::internal_worker::InternalWorkerLifecycleFact::ExecutionUnknown
                        | crate::internal_worker::InternalWorkerLifecycleFact::StopUnconfirmed
                ) {
                    if let Some(registry) = registry.upgrade() {
                        let lifecycle_child_name = lifecycle_child_name.clone();
                        let lifecycle_session_id = event.session_id.clone();
                        tokio::spawn(async move {
                            if let Err(error) = registry.close_internal_scope(&lifecycle_child_name, &lifecycle_session_id).await {
                                tracing::warn!(
                                    lifecycle_child_name,
                                    %error,
                                    "failed to close parent-owned Workdir tools after Internal SubWorker failure"
                                );
                            }
                        });
                    }
                }
                if let Some((persistence, id)) = &notification_persistence {
                    if event.source_recorded {
                        if let Err(error) = flush_child_notifications(persistence, *id, &parent_notifications) {
                            tracing::warn!(child_id = %id, %error, "SubWorker lifecycle notification remains unconfirmed in its durable source");
                        }
                    } else {
                        parent_notifications.notify_lifecycle(&lifecycle_child_name, event);
                    }
                } else { parent_notifications.notify_lifecycle(&lifecycle_child_name, event); }
            })),
            Some(child_workdir_tool_broker.clone()),
            recovery,
        )
        .await;
        let session = session_result.map_err(|error| {
            ToolError::ExecutionFailed(format!("prepare Internal Worker session: {error}"))
        })?;
        let workdir_scope = if restore && matches!(session.status(), WorkerStatus::Stopped) {
            workdir_scope.close().await.map_err(|error| {
                ToolError::ExecutionFailed(format!(
                    "close non-runnable restored child scope: {error}"
                ))
            })?;
            Arc::new(workdir::WorkdirScopeLeaseSet::empty())
        } else {
            workdir_scope
        };
        child_registry
            .attach_parent_protocol(session.protocol_sender(), session.session_id_string());

        let record = crate::spawn::registry::InternalSpawnedWorkerRecord::new(
            child_name.clone(),
            scope_allow,
            workdir_scope,
            #[cfg(test)]
            installed_tools,
            session.clone(),
            child_registry,
            child_change_tracker,
        );
        let mut record = record;
        record.durable_id = durable.as_ref().map(|(_, row)| row.id);
        Ok(record)
    }
}

fn flush_child_notifications(
    persistence: &crate::feature::builtin::sub_worker::persistence::SubWorkerPersistence,
    id: uuid::Uuid,
    target: &ParentNotificationTarget,
) -> std::io::Result<()> {
    use session_store::{Store, WorkerMetadataStore};
    let _guard = persistence.notification_guard()?;
    let row = persistence
        .rows()?
        .into_iter()
        .find(|row| row.id == id)
        .ok_or_else(|| std::io::Error::other("notification child identity missing"))?;
    let store = persistence.child_store(id, false)?;
    let metadata = store
        .read_by_name(&row.name)
        .map_err(std::io::Error::other)?
        .ok_or_else(|| std::io::Error::other("notification child metadata missing"))?;
    let active = metadata
        .active
        .ok_or_else(|| std::io::Error::other("notification child Session missing"))?;
    let mut segments = store
        .list_segments(active.session_id)
        .map_err(std::io::Error::other)?;
    segments.reverse();
    let mut entries = Vec::new();
    for segment in segments {
        entries.extend(
            store
                .read_all(active.session_id, segment)
                .map_err(std::io::Error::other)?,
        );
    }
    let events =
        crate::internal_worker::recovered_sources(&active.session_id.to_string(), &entries)?;
    let start = match row.last_notified_source {
        Some(source) => events
            .iter()
            .position(|event| event.source_id == source)
            .map(|index| index + 1)
            .ok_or_else(|| std::io::Error::other("saved notification cursor source is missing"))?,
        None => 0,
    };
    for event in &events[start..] {
        target.notify_lifecycle_once(&row.name, event)?;
        persistence.mark_notified(id, &event.source_id)?;
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedSpawnConfig {
    input: SubWorkerSpawnInput,
    attachments: BTreeMap<String, String>,
}

fn spawn_output(summary: String) -> ToolOutput {
    ToolOutput {
        summary,
        content: None,
        attachments: Vec::new(),
    }
}

impl SubWorkerSpawnTool {
    fn attachment_identities(
        &self,
        input: &SubWorkerSpawnInput,
    ) -> Result<BTreeMap<String, String>, ToolError> {
        let broker = require_workdir_tool_broker(self.workdir_tool_broker.as_ref())?;
        let mut identities = BTreeMap::new();
        for rule in &input.scope {
            let selected = broker
                .sessions()
                .resolve(rule.target_workdir.as_deref())
                .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
            identities.insert(
                selected.alias.as_str().to_owned(),
                selected.session.workdir().id().to_string(),
            );
        }
        Ok(identities)
    }

    pub(crate) async fn restore_children(&self) -> Result<(), ToolError> {
        let _guard = self.restore_lock.lock().await;
        let Some(persistence) = self.registry.persistence() else {
            return Ok(());
        };
        let rows = persistence
            .rows()
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
        for row in rows {
            if row.stop_requested {
                // Historical identity is independent of the reusable active name.
                // Never reconstruct a Worker or delegated Workdir lease here.
                let known = self
                    .registry
                    .list_observable_internal()
                    .iter()
                    .any(|record| record.durable_id == Some(row.id));
                if !known {
                    match self.retained_child(&persistence, &row, row.last_error.clone()) {
                        Ok(record) => {
                            self.registry.retain_internal_observation(record);
                            self.registry.clear_sub_worker_restore_diagnostic(row.id);
                        }
                        Err(error) => {
                            persistence
                                .record_error(row.id, Some(error.to_string()))
                                .map_err(|save| ToolError::ExecutionFailed(save.to_string()))?;
                            self.publish_unavailable_child(&persistence, &row);
                        }
                    }
                }
                if row.registered {
                    let _ =
                        flush_child_notifications(&persistence, row.id, &self.parent_notifications);
                }
                continue;
            }
            if !row.registered {
                // An unfinished operation is evidence, not control membership or
                // a name lease. Only exact operation replay may adopt its child.
                if row.creation_started
                    && !self
                        .registry
                        .list_observable_internal()
                        .iter()
                        .any(|record| record.durable_id == Some(row.id))
                {
                    match self.retained_child(&persistence, &row, Some("SubWorker creation was not published; exact operation replay is required to recover it".into())) {
                        Ok(record) => self.registry.retain_internal_observation(record),
                        Err(_) => self.publish_unavailable_child(&persistence, &row),
                    }
                }
                continue;
            }
            if let Some(existing) = self.registry.get_internal(&row.name) {
                if existing.durable_id != Some(row.id) {
                    self.registry.record_sub_worker_restore_diagnostic(
                        row.id,
                        &row.name,
                        "Saved child name is owned by another child identity",
                    );
                    continue;
                }
                if row.registered {
                    let _ =
                        flush_child_notifications(&persistence, row.id, &self.parent_notifications);
                }
                continue;
            }
            let result = self.restore_child(&persistence, &row).await;
            if row.registered {
                let _ = flush_child_notifications(&persistence, row.id, &self.parent_notifications);
            }
            if let Err(error) = result {
                persistence
                    .record_error(row.id, Some(error.to_string()))
                    .map_err(|save| {
                        ToolError::ExecutionFailed(format!("save child restore diagnostic: {save}"))
                    })?;
                // Retained history remains observable without an execution or filesystem grant.
                if row.registered {
                    match self.retained_child(&persistence, &row, Some(error.to_string())) {
                        Ok(record) => {
                            if let Ok(reservation) =
                                self.registry.reserve_internal_name(row.name.clone())
                            {
                                reservation.commit(record).await.map_err(|error| {
                                    ToolError::ExecutionFailed(error.to_string())
                                })?;
                                self.registry.clear_sub_worker_restore_diagnostic(row.id);
                            }
                        }
                        Err(_) => self.publish_unavailable_child(&persistence, &row),
                    }
                } else if row.creation_started {
                    self.publish_unavailable_child(&persistence, &row);
                }
            } else {
                self.registry.clear_sub_worker_restore_diagnostic(row.id);
            }
        }
        Ok(())
    }

    fn publish_unavailable_child(
        &self,
        persistence: &crate::feature::builtin::sub_worker::persistence::SubWorkerPersistence,
        row: &crate::feature::builtin::sub_worker::persistence::ChildRecord,
    ) {
        // Inspect metadata without opening a Session or granting scope. Do not
        // copy private paths, saved prompts or damaged bytes into public errors.
        let error = if persistence.read_child_metadata(row.id).is_err() {
            "Saved child metadata is missing or unreadable; execution and history are unavailable."
        } else {
            "Saved child Session or history is missing or unreadable; execution and history are unavailable."
        };
        self.registry
            .record_sub_worker_restore_diagnostic(row.id, &row.name, error);
    }

    async fn restore_child(
        &self,
        persistence: &crate::feature::builtin::sub_worker::persistence::SubWorkerPersistence,
        row: &crate::feature::builtin::sub_worker::persistence::ChildRecord,
    ) -> Result<(), ToolError> {
        if row.stop_requested {
            // Name reuse belongs to a later identity; never register old stopped rows over it.
            return Ok(());
        }
        if !row.registered && !row.creation_started {
            // An unused operation has no canonical manifest/Session to restore.
            // Only exact spawn replay can resolve its original profile and create it.
            return Ok(());
        }
        let saved: SavedSpawnConfig =
            serde_json::from_value(row.config.clone()).map_err(|error| {
                ToolError::ExecutionFailed(format!("invalid saved spawn configuration: {error}"))
            })?;
        if saved.input.name != row.name
            || self.attachment_identities(&saved.input)? != saved.attachments
        {
            return Err(ToolError::ExecutionFailed(
                "saved SubWorker attachment identity no longer matches the parent".into(),
            ));
        }
        let store = persistence
            .child_store(row.id, false)
            .map_err(|error| ToolError::ExecutionFailed(format!("open retained child: {error}")))?;
        let reviewer = if let Some(review) = &saved.input.review {
            let binding = row.review_binding.clone().ok_or_else(|| ToolError::ExecutionFailed("saved Reviewer original request binding is unavailable; no capability is reissued".into()))?;
            let metadata = store
                .read_by_name(&row.name)
                .map_err(|_| {
                    ToolError::ExecutionFailed("saved Reviewer metadata is unavailable".into())
                })?
                .and_then(|metadata| metadata.active)
                .ok_or_else(|| {
                    ToolError::ExecutionFailed("saved Reviewer Session is unavailable".into())
                })?;
            let context = ReviewerContext {
                ticket_id: review.ticket_id.clone(),
                merge_request_id: review.merge_request_id.clone(),
            };
            let session_id = metadata.session_id.to_string();
            binding
                .check_continuation(self.workspace_context.client(), &context, &session_id)
                .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
            let client = ReviewerChildWorkspaceClient::restore(
                self.workspace_context.client_handle(),
                binding.clone(),
                &context,
                &session_id,
            )
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
            Some((binding, context, Arc::new(client)))
        } else {
            None
        };
        let mut reservation = self
            .registry
            .reserve_internal_name(row.name.clone())
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
        let broker = require_workdir_tool_broker(self.workdir_tool_broker.as_ref())?;
        let scopes = routed_workdir_tool_scopes(
            broker,
            saved.input.cwd.as_deref(),
            parse_workdir_scope(&saved.input.scope)?,
            saved.input.command,
        )?;
        let lease = Arc::new(broker.scope(scopes).await.map_err(|error| {
            ToolError::ExecutionFailed(format!("restore delegated Workdir tools: {error}"))
        })?);
        reservation.own_scope(lease.clone());
        let mut fallback = self.spawner_manifest.clone();
        fallback.worker.name = row.name.clone();
        let context = if let Some((_, _, client)) = &reviewer {
            crate::worker::WorkerWorkspaceContext::with_client(
                self.workspace_context.workspace_id().cloned(),
                client.clone(),
            )
        } else {
            self.workspace_context.clone()
        };
        let context = restrict_internal_child_drive(context);
        let record = match self
            .build_child_record(
                row.name.clone(),
                Some(row.id),
                fallback,
                context,
                store,
                lease.clone(),
                Vec::new(),
                true,
            )
            .await
        {
            Ok(record) => record,
            Err(error) => {
                lease.close().await.map_err(|close| {
                    ToolError::ExecutionFailed(format!(
                        "{error}; restore scope cleanup failed: {close}"
                    ))
                })?;
                return Err(error);
            }
        };
        reservation.own_child(record.clone());
        if let Some((binding, context, _)) = reviewer {
            record.session.bind_reviewer_continuation(
                binding,
                self.workspace_context.client_handle(),
                context,
            );
        }
        let diagnostic = record.session.protocol_snapshot().error;
        reservation
            .commit(record)
            .await
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
        persistence.mark_registered(row.id).map_err(|error| {
            ToolError::ExecutionFailed(format!("record restored child publication: {error}"))
        })?;
        persistence
            .record_error(row.id, diagnostic)
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
        Ok(())
    }

    fn retained_child(
        &self,
        persistence: &crate::feature::builtin::sub_worker::persistence::SubWorkerPersistence,
        row: &crate::feature::builtin::sub_worker::persistence::ChildRecord,
        error: Option<String>,
    ) -> Result<crate::spawn::registry::InternalSpawnedWorkerRecord, ToolError> {
        super::retained::child(&persistence.retained_view(), row.id, error)
            .map_err(|error| ToolError::ExecutionFailed(error.to_string()))
    }
}

fn validate_reviewer_handoff(input: &SubWorkerSpawnInput) -> Result<(), ToolError> {
    let Some(review) = &input.review else {
        return Ok(());
    };
    if review.ticket_id.trim().is_empty() || review.merge_request_id.trim().is_empty() {
        return Err(ToolError::InvalidArgument(
            "reviewer handoff requires non-empty ticket_id and merge_request_id".to_string(),
        ));
    }
    if input.profile.as_deref() != Some("builtin:reviewer") {
        return Err(ToolError::InvalidArgument(
            "reviewer handoff requires the explicit effective profile builtin:reviewer".to_string(),
        ));
    }
    if !input
        .scope
        .iter()
        .any(|rule| matches!(rule.permission, PermissionInput::Write))
    {
        return Err(ToolError::InvalidArgument(
            "Merge Request Reviewer SubWorkers must include writable delegated scope".to_string(),
        ));
    }
    if !input.command {
        return Err(ToolError::InvalidArgument(
            "Merge Request Reviewer SubWorkers require an explicit command grant".to_string(),
        ));
    }
    Ok(())
}

#[async_trait]
impl Tool for SubWorkerSpawnTool {
    async fn execute(
        &self,
        input_json: &str,
        ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let input: SubWorkerSpawnInput = serde_json::from_str(input_json).map_err(|e| {
            ToolError::InvalidArgument(format!("invalid SubWorkerSpawn input: {e}"))
        })?;

        // `delegate_scope` catches this too (as `DuplicateWorkerName`), but
        // the dedicated message is kinder to the LLM — which gets the
        // error back verbatim — than the generic duplicate-name error.
        if input.name == self.spawner_name {
            return Err(ToolError::InvalidArgument(format!(
                "spawned worker name `{}` collides with spawner's own name",
                input.name
            )));
        }
        validate_reviewer_handoff(&input)?;
        let persistence = self.registry.persistence();
        let saved_spawn = if persistence.is_some() {
            let operation = ctx.logical_call_id.as_deref().ok_or_else(|| {
                ToolError::InvalidArgument(
                    "durable SubWorkerSpawn requires the committed logical tool-call identity"
                        .into(),
                )
            })?;
            let config = SavedSpawnConfig {
                input: input.clone(),
                attachments: self.attachment_identities(&input)?,
            };
            Some((
                operation,
                serde_json::to_value(config).expect("saved spawn configuration"),
            ))
        } else {
            None
        };
        if let Some(persistence) = &persistence {
            let (operation, config) = saved_spawn.as_ref().expect("durable spawn configuration");
            let row = persistence
                .find_operation(operation, &input.name, config)
                .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
            if let Some(row) = row.as_ref().filter(|row| row.stop_requested) {
                return Ok(spawn_output(format!(
                    "SubWorker {} was explicitly stopped (child={})",
                    row.name, row.id
                )));
            }
            if let Some(owner) = persistence
                .rows()
                .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?
                .into_iter()
                .find(|child| child.registered && !child.stop_requested && child.name == input.name)
            {
                if row.as_ref().map(|row| row.id) != Some(owner.id) {
                    return Err(ToolError::ExecutionFailed(format!(
                        "SubWorker name belongs to published child {}; an unreadable child is not an unused creation attempt",
                        owner.id,
                    )));
                }
            }
            self.restore_children().await?;
            if let Some(row) = row {
                if !row.registered
                    && row.creation_started
                    && self.registry.get_internal(&input.name).is_none()
                {
                    self.restore_child(persistence, &row).await?;
                    self.registry.clear_sub_worker_restore_diagnostic(row.id);
                }
                if let Some(existing) = self.registry.get_internal(&input.name) {
                    if existing.durable_id != Some(row.id) {
                        return Err(ToolError::ExecutionFailed(
                            "SubWorker name belongs to another saved identity".into(),
                        ));
                    }
                    if !row.registered {
                        persistence.mark_registered(row.id).map_err(|error| {
                            ToolError::ExecutionFailed(format!(
                                "record existing child publication: {error}"
                            ))
                        })?;
                    }
                    if let Some(review) = input.review.as_ref() {
                        // Do not reconstruct receipt-bearing input with a different body or
                        // reissue authority from a retained spawn. Reconcile the MR instead.
                        return Ok(reviewer_spawn_output(
                            format!(
                                "retained Internal SubWorker {} (child={}); review input not resent",
                                input.name, row.id
                            ),
                            Some(review),
                            None,
                        ));
                    }
                    existing
                        .session
                        .send_with_id(row.initial_input_id, input.task)
                        .await
                        .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
                    return Ok(spawn_output(format!(
                        "retained Internal SubWorker {} (child={})",
                        input.name, row.id
                    )));
                }
                if row.registered || row.creation_started {
                    return Err(ToolError::ExecutionFailed(format!(
                        "saved child {} is unavailable; inspect restore diagnostic rather than respawn it",
                        row.id
                    )));
                }
            }
        }
        let mut name_reservation = self
            .registry
            .reserve_internal_name(input.name.clone())
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;

        let prepared = async {
            let workdir_rules = parse_workdir_scope(&input.scope)?;
            let workdir_tool_broker =
                require_workdir_tool_broker(self.workdir_tool_broker.as_ref())?;
            let tool_scopes = routed_workdir_tool_scopes(
                workdir_tool_broker,
                input.cwd.as_deref(),
                workdir_rules,
                input.command,
            )?;
            let spawn_selector =
                parse_spawn_profile_selector(input.profile.as_deref()).map_err(|msg| {
                    ToolError::InvalidArgument(format!(
                        "{msg}{}",
                        self.available_profiles.error_suffix()
                    ))
                })?;
            let scope_allow = Vec::new();
            let spawn_config_json = self
                .build_spawn_config_json(
                    &input.name,
                    input.instruction.as_deref(),
                    &scope_allow,
                    spawn_selector,
                )
                .map_err(|e| ToolError::InvalidArgument(format!("{e}")))?;

            let mut child_config: WorkerManifestConfig = serde_json::from_str(&spawn_config_json)
                .map_err(|error| {
                ToolError::ExecutionFailed(format!("resolve child manifest: {error}"))
            })?;
            child_config.delegation_scope = ScopeConfig {
                allow: scope_allow.clone(),
                deny: Vec::new(),
            };
            let mut child_manifest = WorkerManifest::try_from(
                WorkerManifestConfig::resolution_defaults().merge(child_config),
            )
            .map_err(|error| {
                ToolError::ExecutionFailed(format!("resolve child manifest: {error}"))
            })?;
            prepare_child_subjektiv_policy(&mut child_manifest)
                .map_err(ToolError::ExecutionFailed)?;
            crate::prompt::system::SystemPromptTemplate::parse(
                &child_manifest.engine.instruction,
                self.prompt_loader.clone(),
            )
            .map_err(|error| {
                ToolError::InvalidArgument(format!("resolve child instruction: {error}"))
            })?;
            // Delegated children stay bound to their scoped session and cannot use
            // Workspace attachment tools to replace it with parent-level authority.
            child_manifest.feature.manage_workdir.enabled = false;
            // Internal children (including Reviewers) have no Backend Drive identity or approved
            // child scope. Profiles and the parent's current Drive grant cannot delegate it.
            child_manifest.feature.drive.enabled = false;
            let reviewer_capability = input.review.as_ref().map(|review| {
                (
                    review.ticket_id.clone(),
                    review.merge_request_id.clone(),
                    format!(
                        "{}{}",
                        uuid::Uuid::now_v7().simple(),
                        uuid::Uuid::now_v7().simple()
                    ),
                )
            });
            let mut reviewer_client = None;
            let child_workspace_context =
                if let Some((ticket_id, merge_request_id, capability_token)) = &reviewer_capability
                {
                    let workspace_id =
                        self.workspace_context
                            .workspace_id()
                            .cloned()
                            .ok_or_else(|| {
                                ToolError::InvalidArgument(
                                    "reviewer handoff requires Workspace identity".to_string(),
                                )
                            })?;
                    let parent_client = self.workspace_context.client_handle();
                    if !parent_client.is_available() {
                        return Err(ToolError::InvalidArgument(
                            "reviewer handoff requires Workspace API authority".to_string(),
                        ));
                    }
                    let child_client = Arc::new(ReviewerChildWorkspaceClient::new(
                        parent_client.clone(),
                        ReviewerContext {
                            ticket_id: ticket_id.clone(),
                            merge_request_id: merge_request_id.clone(),
                        },
                        capability_token.clone(),
                    ));
                    reviewer_client = Some(child_client.clone());
                    crate::worker::WorkerWorkspaceContext::with_client(
                        Some(workspace_id),
                        child_client,
                    )
                } else {
                    self.workspace_context.clone()
                };
            let child_workspace_context = restrict_internal_child_drive(child_workspace_context);
            // Reviewer and Drive wrappers replace Workspace authority independently.
            // Reattach only an explicit model supply for this child's descendants;
            // never inherit the parent's actual engine client or Workspace grants.
            let child_workspace_context = match &self.internal_client_override {
                Some(client) => {
                    child_workspace_context.with_internal_model_client(client.clone_boxed())
                }
                None => child_workspace_context,
            };
            #[cfg(test)]
            {
                *self.installed_child_workspace_client.lock().unwrap() =
                    Some(child_workspace_context.client_handle());
            }
            // The call-owned guard holds admission and provisional resources.
            // The ledger records operation identity, never an independent name lease.
            let workdir_scope = Arc::new(workdir_tool_broker.scope(tool_scopes).await.map_err(
                |error| {
                    ToolError::InvalidArgument(format!("scope parent-owned Workdir tools: {error}"))
                },
            )?);
            name_reservation.own_scope(workdir_scope.clone());
            let durable = if let (Some(persistence), Some((operation, config))) =
                (&persistence, saved_spawn)
            {
                Some(
                    persistence
                        .ensure_operation(operation, &input.name, config)
                        .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?,
                )
            } else {
                None
            };
            #[cfg(test)]
            self.pause_creation_at(CreationCheckpoint::OperationRecorded)
                .await;
            #[cfg(test)]
            self.fail_creation_at(CreationCheckpoint::OperationRecorded)?;
            let record = if let (Some(persistence), Some(row)) = (&persistence, &durable) {
                let store = persistence.child_store(row.id, true).map_err(|error| {
                    ToolError::ExecutionFailed(format!("open reserved child: {error}"))
                })?;
                // Fence publication before the Worker can write metadata or a Session.
                // Allocation alone only makes an empty store. Once this is saved,
                // exact replay must validate its canonical data, never recreate it.
                persistence
                    .mark_creation_started(row.id)
                    .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?;
                self.build_child_record(
                    input.name.clone(),
                    Some(row.id),
                    child_manifest,
                    child_workspace_context,
                    store,
                    workdir_scope.clone(),
                    scope_allow,
                    row.registered,
                )
                .await?
            } else {
                self.build_child_record(
                    input.name.clone(),
                    None,
                    child_manifest,
                    child_workspace_context,
                    EphemeralSessionStore::default(),
                    workdir_scope.clone(),
                    scope_allow,
                    false,
                )
                .await?
            };
            name_reservation.own_child(record.clone());
            let session = record.session.clone();
            #[cfg(test)]
            self.pause_creation_at(CreationCheckpoint::Materialized)
                .await;
            #[cfg(test)]
            self.fail_creation_at(CreationCheckpoint::Materialized)?;

            let mut review_receipt = None;
            if let Some((ticket_id, merge_request_id, capability_token)) = &reviewer_capability {
                let workspace_id = self.workspace_context.workspace_id().ok_or_else(|| {
                    ToolError::ExecutionFailed(
                        "review capability lost Workspace identity".to_string(),
                    )
                })?;
                let child_session_id = session.session_id_string();
                let child_registration = WorkspaceRequest::json(
                    WorkspaceRequestMethod::Post,
                    format!(
                        "/api/w/{}/internal/reviewer-child-sessions",
                        workspace_id.as_str()
                    ),
                    serde_json::json!({"child_session_id": child_session_id}).to_string(),
                );
                let child_response =
                    match self.workspace_context.client().execute(child_registration) {
                        Ok(response) => response,
                        Err(_) => {
                            return Err(reviewer_launch_failure(
                                "child session registration",
                                None,
                                false,
                            ));
                        }
                    };
                if !child_response.is_success() {
                    return Err(reviewer_launch_failure(
                        "child session registration",
                        Some(&child_response),
                        false,
                    ));
                }
                let body = serde_json::json!({
                    "ticket_id": ticket_id,
                    "child_session_id": child_session_id,
                    "capability_token": capability_token,
                });
                let request = WorkspaceRequest::json(
                    WorkspaceRequestMethod::Post,
                    format!(
                        "/api/w/{}/merge-requests/{}/review-capabilities",
                        workspace_id.as_str(),
                        merge_request_id
                    ),
                    body.to_string(),
                );
                let response = match self.workspace_context.client().execute(request) {
                    Ok(response) => response,
                    Err(_) => {
                        return Err(reviewer_launch_failure(
                            "request registration transport",
                            None,
                            true,
                        ));
                    }
                };
                review_receipt = match decode_review_request_receipt(&response) {
                    Ok(receipt) => receipt,
                    Err(error) => {
                        return Err(error);
                    }
                };
            }

            if let Some(client) = reviewer_client {
                let receipt = review_receipt.as_ref().ok_or_else(|| {
                    reviewer_launch_unknown("missing exact request receipt", None)
                })?;
                let binding = client
                    .bind_registered_request(
                        &session.session_id_string(),
                        &receipt.request_event_id,
                    )
                    .map_err(|_| reviewer_launch_unknown("original request binding", None))?;
                if let (Some(persistence), Some(row)) = (&persistence, &durable) {
                    persistence
                        .bind_review(row.id, binding.clone())
                        .map_err(|_| {
                            reviewer_launch_unknown("private binding persistence", None)
                        })?;
                }
                let review = input
                    .review
                    .as_ref()
                    .expect("reviewer capability requires review");
                session.bind_reviewer_continuation(
                    binding,
                    self.workspace_context.client_handle(),
                    ReviewerContext {
                        ticket_id: review.ticket_id.clone(),
                        merge_request_id: review.merge_request_id.clone(),
                    },
                );
            }

            Ok::<_, ToolError>((record, review_receipt, durable))
        }
        .await;
        let (record, review_receipt, durable) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                name_reservation
                    .rollback()
                    .await
                    .map_err(|cleanup| ToolError::ExecutionFailed(format!("{error}; {cleanup}")))?;
                return Err(error);
            }
        };
        let session = record.session.clone();
        if let Err(error) = name_reservation.commit(record).await {
            return Err(ToolError::ExecutionFailed(format!(
                "register Internal Worker session: {error}"
            )));
        }
        if let (Some(persistence), Some(row)) = (&persistence, &durable) {
            persistence.mark_registered(row.id).map_err(|error| {
                ToolError::ExecutionFailed(format!(
                    "Internal SubWorker {} was created, but recording its publication is unconfirmed: {error}; inspect the existing child rather than launch a replacement",
                    row.id,
                ))
            })?;
        }
        #[cfg(test)]
        self.pause_creation_at(CreationCheckpoint::Registered).await;
        #[cfg(test)]
        self.fail_creation_at(CreationCheckpoint::Registered)?;
        let request_event_id = review_receipt
            .as_ref()
            .map(|receipt| receipt.request_event_id.as_str());
        let task = reviewer_initial_task(input.task, input.review.as_ref(), request_event_id);
        let input_id = durable
            .map(|row| row.initial_input_id)
            .unwrap_or_else(protocol::new_submission_request_id);
        if let Err(error) = session.send_with_id(input_id, task).await {
            let _ = session.stop().await;
            let _ = self
                .registry
                .remove_internal_exact(&input.name, &session.session_id_string())
                .await;
            return Err(ToolError::ExecutionFailed(format!(
                "start Internal Worker session: {error}"
            )));
        }

        Ok(reviewer_spawn_output(
            format!("spawned internal worker `{}`", input.name),
            input.review.as_ref(),
            request_event_id,
        ))
    }
}

// Local binding can fail after accepted registration, including legacy 204
// without an exact request reference. Do not claim that request/grant is absent.
fn reviewer_launch_unknown(stage: &'static str, status: Option<u16>) -> ToolError {
    let status = status
        .map(|status| format!(" (HTTP {status})"))
        .unwrap_or_default();
    ToolError::ExecutionFailed(format!(
        "Reviewer launch outcome is unknown during {stage}{status}. Child session identity registration was accepted; review request registration was accepted, but its exact reference or private binding is unconfirmed. Reviewer task was not started. Stop and reconcile saved request/review events with ShowMergeRequest before any further launch or submission. Do not automatically retry or reissue the request. Raw response and transport details are withheld."
    ))
}

// Only the public API envelope crosses this boundary, as in Ticket tool errors.
// Backend owns message redaction; raw bodies, diagnostic messages, attachments,
// unknown fields and transport/parser causes must not reach the model.
fn reviewer_launch_failure(
    stage: &'static str,
    response: Option<&crate::worker::WorkspaceResponse>,
    child_registered: bool,
) -> ToolError {
    let public_error = response
        .filter(|response| !(200..300).contains(&response.status))
        .filter(|response| response.body.len() <= 64 * 1024)
        .and_then(|response| {
            serde_json::from_str::<server_api::RepositoryApiError>(&response.body).ok()
        });
    // These closed source diagnostics are emitted before request_review (and
    // its atomic request/grant commit) in the registration endpoint. Neither a
    // 4xx/5xx status nor message text proves absence of that commit. Do not apply
    // this contract to child identity registration or unrecognized store errors.
    let rejected = child_registered
        && public_error.as_ref().is_some_and(|error| {
            matches!(error.diagnostics.as_slice(), [diagnostic] if matches!(
                diagnostic.code.as_str(),
                "source_workdir_ref_mismatch"
                    | "source_workdir_repository_mismatch"
                    | "source_workdir_dirty"
            ))
        });
    let status = response
        .map(|response| format!(" (HTTP {})", response.status))
        .unwrap_or_default();
    let outcome = if rejected {
        "Reviewer request/grant was not registered: registration rejected"
    } else {
        "Reviewer launch outcome is unknown"
    };
    let mut message = format!("{outcome} during {stage}{status}.");
    if let Some(error) = public_error {
        let detail = if error.message.trim().is_empty() {
            &error.error
        } else {
            &error.message
        };
        let mut chars = detail.trim().chars();
        let bounded: String = chars
            .by_ref()
            .take(1024)
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        if !bounded.is_empty() {
            message.push(' ');
            message.push_str(&bounded);
            if chars.next().is_some() {
                message.push('…');
            }
        }
        let codes: Vec<_> = error
            .diagnostics
            .iter()
            .take(4)
            .map(|diagnostic| diagnostic.code.as_str())
            .filter(|code| {
                !code.is_empty()
                    && code.len() <= 64
                    && code
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-' | b'.'))
            })
            .collect();
        if !codes.is_empty() {
            message.push_str(&format!(" [{}]", codes.join(", ")));
        }
    }
    if child_registered {
        message.push_str(
            " Child session identity registration was accepted; Reviewer task was not started.",
        );
    } else {
        message.push_str(" Review request registration was not attempted; child session identity registration is unconfirmed. Reviewer task was not started.");
    }
    message.push_str(" Stop and reconcile saved request/review events with ShowMergeRequest before any further launch or submission. Do not automatically retry or reissue the request. Raw response and transport details are withheld.");
    ToolError::ExecutionFailed(message)
}

// Decode only the public receipt. A malformed success may follow a committed
// request/grant; legacy 204 acceptance is not a reason to issue again.
fn decode_review_request_receipt(
    response: &crate::worker::WorkspaceResponse,
) -> Result<Option<server_api::ReviewRequestReceipt>, ToolError> {
    match response.status {
        204 => Ok(None),
        200 => serde_json::from_str::<server_api::ReviewRequestReceipt>(&response.body)
            .ok()
            .filter(|receipt| {
                !receipt.request_event_id.trim().is_empty()
                    && receipt.request_event_id.len() <= 256
                    && !receipt.request_event_id.chars().any(char::is_control)
            })
            .map(Some)
            .ok_or_else(|| {
                reviewer_launch_failure("request receipt validation", Some(response), true)
            }),
        _ => Err(reviewer_launch_failure(
            "request registration",
            Some(response),
            true,
        )),
    }
}

fn reviewer_request_references(
    review: &ReviewerHandoffInput,
    request_event_id: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "ticket_id": review.ticket_id,
        "merge_request_id": review.merge_request_id,
        "request_event_id": request_event_id,
    })
}

fn reviewer_request_note(request_event_id: Option<&str>) -> &'static str {
    match request_event_id {
        Some(_) => {
            "Request references are not a grant or verdict. Reconcile this request with ShowMergeRequest before retrying an uncertain submission."
        }
        None => {
            "Review request registration was accepted, but request_event_id is unknown. Do not launch again to obtain the reference; reconcile saved request/review events with ShowMergeRequest."
        }
    }
}

fn reviewer_spawn_output(
    summary: String,
    review: Option<&ReviewerHandoffInput>,
    request_event_id: Option<&str>,
) -> ToolOutput {
    let mut output = spawn_output(summary);
    output.content = review.map(|review| {
        serde_json::json!({
            "review_request": reviewer_request_references(review, request_event_id),
            "note": reviewer_request_note(request_event_id),
        })
        .to_string()
    });
    output
}

// The capability is held only by the trusted client. Public request references
// must also reach the model: the caller's prose is not guaranteed to repeat them.
fn reviewer_initial_task(
    task: String,
    review: Option<&ReviewerHandoffInput>,
    request_event_id: Option<&str>,
) -> String {
    match review {
        None => task,
        Some(review) => format!(
            "Review request references (identifiers only, not a grant or verdict): {}\n{}\nRead this exact Ticket and MR before judging. Do not guess display IDs or infer requirements from Git alone.\n\n{}",
            reviewer_request_references(review, request_event_id),
            reviewer_request_note(request_event_id),
            task
        ),
    }
}

fn logical_workdir_path(value: &str, field: &str) -> Result<FsPath, ToolError> {
    let path = Path::new(value);
    if path.is_absolute() {
        return Err(ToolError::InvalidArgument(format!(
            "{field} must be Workdir-relative, got `{value}`"
        )));
    }
    let normalized = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::CurDir => None,
            other => Some(other.as_os_str()),
        })
        .collect::<PathBuf>();
    let normalized = normalized.to_str().ok_or_else(|| {
        ToolError::InvalidArgument(format!("{field} `{value}` is not valid UTF-8"))
    })?;
    FsPath::new(normalized).map_err(|error| {
        ToolError::InvalidArgument(format!(
            "{field} `{value}` is not a valid logical Workdir path: {error}"
        ))
    })
}

fn parse_workdir_scope(
    rules: &[ScopeRuleInput],
) -> Result<Vec<(Option<String>, WorkdirToolScopeRule)>, ToolError> {
    if rules.is_empty() {
        return Err(ToolError::InvalidArgument("scope must not be empty".into()));
    }
    rules
        .iter()
        .map(|rule| {
            Ok((
                rule.target_workdir.clone(),
                WorkdirToolScopeRule {
                    target: logical_workdir_path(&rule.target, "scope.target")?,
                    permission: match rule.permission {
                        PermissionInput::Read => WorkdirToolScopePermission::Read,
                        PermissionInput::Write => WorkdirToolScopePermission::Write,
                    },
                    recursive: rule.recursive,
                    symlink_policy: rule.symlink_policy.into(),
                },
            ))
        })
        .collect()
}

fn workdir_tool_scope(
    cwd: Option<&str>,
    rules: Vec<WorkdirToolScopeRule>,
    command: bool,
) -> Result<WorkdirToolScope, ToolError> {
    Ok(WorkdirToolScope {
        rules,
        cwd: logical_workdir_path(cwd.unwrap_or("."), "cwd")?,
        command,
    })
}

fn routed_workdir_tool_scopes(
    broker: &WorkdirToolBrokerRouter,
    cwd: Option<&str>,
    rules: Vec<(Option<String>, WorkdirToolScopeRule)>,
    command: bool,
) -> Result<Vec<(workdir::WorkdirAttachmentAlias, WorkdirToolScope)>, ToolError> {
    let mut grouped = BTreeMap::<workdir::WorkdirAttachmentAlias, Vec<WorkdirToolScopeRule>>::new();
    for (target_workdir, rule) in rules {
        let alias = broker
            .resolve_alias(target_workdir.as_deref())
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
        grouped.entry(alias).or_default().push(rule);
    }
    grouped
        .into_iter()
        .map(|(alias, rules)| workdir_tool_scope(cwd, rules, command).map(|scope| (alias, scope)))
        .collect()
}

fn require_workdir_tool_broker(
    broker: Option<&WorkdirToolBrokerRouter>,
) -> Result<&WorkdirToolBrokerRouter, ToolError> {
    broker.ok_or_else(|| {
        ToolError::InvalidArgument(
            "SubWorkerSpawn requires parent-owned Workdir tools; attach a Workdir before granting filesystem access"
                .to_string(),
        )
    })
}

/// Serialise the internal manifest config that gets handed to the child
/// Worker runtime process via the hidden `--spawn-config-json` flag.
/// `WorkerManifestConfig`'s `Serialize` impl is the single source of truth for the
/// internal handoff shape.
///
/// The child's tool working directory is carried separately through
/// the child runtime entrypoint; it is not part of the manifest.
impl SubWorkerSpawnTool {
    fn build_spawn_config_json(
        &self,
        name: &str,
        instruction_override: Option<&str>,
        scope_allow: &[ScopeRule],
        selector: SpawnProfileSelector,
    ) -> Result<String, String> {
        build_spawn_config_json_for_profile(
            &self.spawner_manifest,
            &self.available_profiles,
            &self.workspace_root,
            name,
            instruction_override,
            scope_allow,
            selector,
        )
    }
}

fn build_spawn_config_json_for_profile(
    spawner_manifest: &WorkerManifest,
    available_profiles: &AvailableProfiles,
    workspace_root: &Path,
    name: &str,
    instruction_override: Option<&str>,
    scope_allow: &[ScopeRule],
    selector: SpawnProfileSelector,
) -> Result<String, String> {
    let mut config = match selector {
        SpawnProfileSelector::Inherit => manifest_to_reusable_config(spawner_manifest),
        SpawnProfileSelector::Default | SpawnProfileSelector::Registry(_) => {
            let registry = available_profiles.registry.as_ref().ok_or_else(|| {
                format!(
                    "profile discovery failed for SubWorkerSpawn: {}{}",
                    available_profiles.diagnostic().if_empty("unknown error"),
                    available_profiles.error_suffix()
                )
            })?;
            let profile_selector = match selector {
                SpawnProfileSelector::Default => ProfileSelector::Default,
                SpawnProfileSelector::Registry(selector) => selector,
                SpawnProfileSelector::Inherit => unreachable!(),
            };
            let resolved = ProfileResolver::new()
                .with_workspace_base(workspace_root)
                .resolve_from_registry(
                    &profile_selector,
                    registry,
                    ProfileResolveOptions::with_worker_name(name),
                )
                .map_err(|e| profile_error_with_available(e, available_profiles))?;
            manifest_to_reusable_config(&resolved.manifest)
        }
    };
    config.worker.name = Some(name.to_string());
    config.scope = ScopeConfig {
        allow: scope_allow.to_vec(),
        deny: Vec::new(),
    };
    if let Some(instruction) = instruction_override {
        config.engine.instruction = Some(instruction.to_string());
    }
    serde_json::to_string(&config).map_err(|e| format!("spawn config serialisation: {e}"))
}

#[cfg(test)]
fn build_spawn_config_json(
    name: &str,
    instruction: &str,
    scope_allow: &[ScopeRule],
    model: &manifest::ModelManifest,
    record_event_trace: bool,
) -> Result<String, serde_json::Error> {
    let config = WorkerManifestConfig {
        worker: WorkerMetaConfig {
            name: Some(name.to_string()),
            mode: None,
        },
        model: model.clone(),
        engine: EngineManifestConfig {
            instruction: Some(instruction.to_string()),
            ..Default::default()
        },
        scope: ScopeConfig {
            allow: scope_allow.to_vec(),
            deny: Vec::new(),
        },
        session: record_event_trace.then_some(SessionConfigPartial {
            record_event_trace: Some(true),
        }),
        ..Default::default()
    };
    serde_json::to_string(&config)
}

trait IfEmpty {
    fn if_empty(&self, fallback: &str) -> String;
}
impl IfEmpty for str {
    fn if_empty(&self, fallback: &str) -> String {
        if self.is_empty() {
            fallback.into()
        } else {
            self.into()
        }
    }
}

fn profile_error_with_available(error: ProfileError, available: &AvailableProfiles) -> String {
    format!(
        "invalid SubWorkerSpawn.profile: {error}{}",
        available.error_suffix()
    )
}

fn prepare_child_subjektiv_policy(child: &mut manifest::WorkerManifest) -> Result<(), String> {
    // An Internal SubWorker has no Backend keyed-singleton lease of its own.
    // Preserve reusable subjektiv profile policy but never copy the parent's
    // trusted activation snapshot into the child.
    child.feature.subjektiv.workspace_settings = None;
    child
        .feature
        .subjektiv
        .validate_execution()
        .map_err(str::to_string)
}

fn manifest_to_reusable_config(manifest: &WorkerManifest) -> WorkerManifestConfig {
    WorkerManifestConfig {
        worker: WorkerMetaConfig {
            name: Some(manifest.worker.name.clone()),
            mode: Some(manifest.worker.mode),
        },
        model: manifest.model.clone(),
        engine: EngineManifestConfig {
            instruction: Some(manifest.engine.instruction.clone()),
            language: Some(manifest.engine.language.clone()),
            max_tokens: manifest.engine.max_tokens,
            max_turns: manifest.engine.max_turns,
            temperature: manifest.engine.temperature,
            top_p: manifest.engine.top_p,
            top_k: manifest.engine.top_k,
            stop_sequences: (!manifest.engine.stop_sequences.is_empty())
                .then_some(manifest.engine.stop_sequences.clone()),
            reasoning: manifest.engine.reasoning.clone(),
            tool_call_dispatch: Some(manifest.engine.tool_call_dispatch),
            tool_output: ToolOutputLimitsPartial {
                default_max_bytes: Some(manifest.engine.tool_output.default_max_bytes),
                per_tool: manifest.engine.tool_output.per_tool.clone(),
            },
            file_upload: FileUploadLimitsPartial {
                max_bytes: Some(manifest.engine.file_upload.max_bytes),
            },
        },
        scope: ScopeConfig {
            allow: manifest.scope.allow.clone(),
            deny: manifest.scope.deny.clone(),
        },
        // `inherit` reuses behavioral configuration, not subdelegation authority.
        delegation_scope: ScopeConfig::default(),
        session: Some(SessionConfigPartial {
            record_event_trace: Some(manifest.session.record_event_trace),
        }),
        feature: manifest.feature.clone().into(),
        mcp: manifest.mcp.clone(),
        // Reusable selection is not a plan or delegation authority. Backend launch
        // must resolve it again within the child's own Workspace/delegation bound.
        plugins: Some(manifest.plugins.clone()),
        compaction: manifest
            .compaction
            .as_ref()
            .map(|c| CompactionConfigPartial {
                prune_enabled: Some(c.prune_enabled),
                prune_protected_tokens: Some(c.prune_protected_tokens),
                prune_min_savings: Some(c.prune_min_savings),
                threshold: c.threshold,
                request_threshold: c.request_threshold,
                retained_tokens: Some(c.retained_tokens),
                overview_target_tokens: Some(c.overview_target_tokens),
                overview_warning_tokens: Some(c.overview_warning_tokens),
                overview_deadline_tokens: Some(c.overview_deadline_tokens),
                worker_context_max_tokens: Some(c.worker_context_max_tokens),
                finish_warning_remaining_tokens: Some(c.finish_warning_remaining_tokens),
                final_reserve_tokens: Some(c.final_reserve_tokens),
                worker_max_turns: c.worker_max_turns,
                summary_target_tokens: Some(c.summary_target_tokens),
                summary_max_tokens: Some(c.summary_max_tokens),
                auto_read_budget_tokens: Some(c.auto_read_budget_tokens),
                result_context_max_tokens: Some(c.result_context_max_tokens),
                model: c.model.clone(),
            }),
        web: manifest.web.clone(),
        skills: manifest.skills.clone(),
    }
}

/// Tail of the spawned child's `stderr.log` to splice into a startup
/// failure message. Capped so a chatty child can't blow up the LLM's
/// tool-result budget — debugging beyond this should read the file
/// directly.
/// Factory for the `SubWorkerSpawn` tool.
pub(crate) fn sub_worker_spawn_tool(
    spawner_name: String,
    workspace_context: crate::worker::WorkerWorkspaceContext,
    parent_notifications: ParentNotificationTarget,
    runtime_base: PathBuf,

    workspace_root: PathBuf,
    workdir_tool_broker: Option<WorkdirToolBrokerRouter>,
    registry: Arc<SpawnedWorkerRegistry>,
    spawner_manifest: WorkerManifest,
    prompts: Arc<ArcSwap<PromptCatalog>>,
) -> (ToolDefinition, Arc<SubWorkerSpawnTool>) {
    let available_profiles = AvailableProfiles::discover(&workspace_root);
    let manager = Arc::new(SubWorkerSpawnTool::new(
        spawner_name,
        workspace_context,
        parent_notifications,
        runtime_base,
        workspace_root.clone(),
        workdir_tool_broker,
        registry,
        spawner_manifest,
        prompts.load_full().source(),
        available_profiles,
    ));
    let tool = manager.clone();
    let definition: ToolDefinition = Arc::new(move || {
        let schema =
            serde_json::to_value(schemars::schema_for!(SubWorkerSpawnInput)).expect("spawn schema");
        let description = prompts
            .load_full()
            .sub_worker_spawn_tool_description(
                &tool.available_profiles.compact_list(),
                &tool.available_profiles.default_label(),
                tool.available_profiles.diagnostic(),
            )
            .unwrap_or_else(|error| format!("SubWorkerSpawn description unavailable: {error}"));
        let implementation: Arc<dyn Tool> = tool.clone();
        (
            ToolMeta::new("SubWorkerSpawn")
                .description(description)
                .input_schema(schema),
            implementation,
        )
    });
    (definition, manager)
}

fn sub_worker_spawn_tool_impl(
    spawner_name: String,
    workspace_context: crate::worker::WorkerWorkspaceContext,
    parent_notifications: ParentNotificationTarget,
    runtime_base: PathBuf,

    workspace_root: PathBuf,
    workdir_tool_broker: Option<WorkdirToolBrokerRouter>,
    registry: Arc<SpawnedWorkerRegistry>,
    spawner_manifest: WorkerManifest,
    prompts: Arc<ArcSwap<PromptCatalog>>,
) -> ToolDefinition {
    Arc::new(move || {
        let schema = schemars::schema_for!(SubWorkerSpawnInput);
        let schema_value = serde_json::to_value(schema).unwrap_or(serde_json::json!({}));
        let available_profiles = AvailableProfiles::discover(&workspace_root);
        let description = prompts
            .load_full()
            .sub_worker_spawn_tool_description(
                &available_profiles.compact_list(),
                &available_profiles.default_label(),
                available_profiles.diagnostic(),
            )
            .unwrap_or_else(|e| {
                format!(
                    "Spawn an in-process Internal SubWorker session to split context for a delegated task. Profile description rendering failed: {e}. Available profiles:\n{}",
                    available_profiles.compact_list()
                )
            });
        let meta = ToolMeta::new("SubWorkerSpawn")
            .description(description)
            .input_schema(schema_value);
        let tool: Arc<dyn Tool> = Arc::new(SubWorkerSpawnTool::new(
            spawner_name.clone(),
            workspace_context.clone(),
            parent_notifications.clone(),
            runtime_base.clone(),
            workspace_root.clone(),
            workdir_tool_broker.clone(),
            registry.clone(),
            spawner_manifest.clone(),
            prompts.load_full().source(),
            available_profiles,
        ));
        (meta, tool)
    })
}

#[cfg(test)]
mod tests {
    mod environment;
    mod persistence;

    use super::*;

    #[test]
    fn reviewer_initial_input_includes_exact_public_targets_without_capability_material() {
        let review = ReviewerHandoffInput {
            ticket_id: "canonical-ticket".into(),
            merge_request_id: "canonical-mr".into(),
        };
        let input = reviewer_initial_task(
            "Review the changes independently".into(),
            Some(&review),
            Some("request-event"),
        );
        assert!(input.contains("\"ticket_id\":\"canonical-ticket\""));
        assert!(input.contains("\"merge_request_id\":\"canonical-mr\""));
        assert!(input.contains("\"request_event_id\":\"request-event\""));
        assert!(input.ends_with("Review the changes independently"));
        assert!(!input.contains("capability_token"));
        assert!(!input.contains("subject_ref"));
        assert_eq!(
            reviewer_initial_task("ordinary task".into(), None, None),
            "ordinary task"
        );
    }
    #[test]
    fn review_request_receipt_rejects_invalid_references_without_response_details() {
        for (status, body) in [
            (200, r#"{"request_event_id":""}"#),
            (200, r#"{"request_event_id":"\n"}"#),
            (200, r#"{"request_event_id":42}"#),
            (200, r#"{"private_prompt":"private-response-sentinel"}"#),
            (202, "private-response-sentinel"),
            (500, "private-response-sentinel"),
        ] {
            let error = decode_review_request_receipt(&WorkspaceResponse {
                status,
                body: body.into(),
                content_type: None,
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains("unknown"));
            assert!(error.contains("ShowMergeRequest"));
            assert!(!error.contains("private-response-sentinel"));
            assert!(!error.contains("private_prompt"));
        }
    }

    use manifest::{DelegationScope, Permission, Scope, SharedScope};
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use crate::WorkspaceId;
    use agen::llm_client::event::{Event as LlmEvent, ResponseStatus, StatusEvent};
    use agen::llm_client::{ClientError, LlmClient, Request};
    use async_trait::async_trait;
    use futures::Stream;
    use manifest::{AuthRef, ModelManifest, SchemeKind, WorkerManifest};
    use tempfile::TempDir;

    use crate::worker::{
        WorkspaceClient, WorkspaceClientError, WorkspaceRequest, WorkspaceResponse,
    };

    #[test]
    fn missing_parent_workdir_tool_broker_fails_deterministically() {
        let error = require_workdir_tool_broker(None).unwrap_err();
        assert!(matches!(
            error,
            ToolError::InvalidArgument(message)
                if message.contains("requires parent-owned Workdir tools")
        ));
    }

    #[test]
    fn workdir_scope_uses_logical_relative_paths() {
        let rules = parse_workdir_scope(&[
            ScopeRuleInput {
                target_workdir: None,
                target: ".".to_string(),
                permission: PermissionInput::Read,
                recursive: true,
                symlink_policy: Default::default(),
            },
            ScopeRuleInput {
                target_workdir: Some("checkout".to_string()),
                target: "src".to_string(),
                permission: PermissionInput::Write,
                recursive: false,
                symlink_policy: SymlinkPolicyInput::Logical,
            },
        ])
        .unwrap();
        assert_eq!(rules[0].1.target.as_str(), "");
        assert_eq!(rules[1].0.as_deref(), Some("checkout"));
        assert_eq!(rules[1].1.target.as_str(), "src");
        assert_eq!(rules[0].1.symlink_policy, SymlinkPolicy::Resolved);
        assert_eq!(rules[1].1.symlink_policy, SymlinkPolicy::Logical);
        for target in ["/host/path", "../escape"] {
            let error = parse_workdir_scope(&[ScopeRuleInput {
                target_workdir: None,
                target: target.to_string(),
                permission: PermissionInput::Read,
                recursive: true,
                symlink_policy: Default::default(),
            }])
            .unwrap_err();
            assert!(matches!(error, ToolError::InvalidArgument(_)));
        }
    }

    #[test]
    fn reviewer_handoff_requires_explicit_builtin_profile_and_writable_scope() {
        let valid: SubWorkerSpawnInput = serde_json::from_value(serde_json::json!({
            "name":"reviewer","task":"review","profile":"builtin:reviewer",
            "scope":[{"target":"work","permission":"write"}],
            "command":true,
            "review":{"ticket_id":"T1","merge_request_id":"MR1"}
        }))
        .unwrap();
        assert!(validate_reviewer_handoff(&valid).is_ok());
        let wrong_profile: SubWorkerSpawnInput = serde_json::from_value(serde_json::json!({
            "name":"reviewer","task":"review","profile":"builtin:coder",
            "scope":[{"target":"work","permission":"write"}],
            "review":{"ticket_id":"T1","merge_request_id":"MR1"}
        }))
        .unwrap();
        assert!(validate_reviewer_handoff(&wrong_profile).is_err());
        let read_only: SubWorkerSpawnInput = serde_json::from_value(serde_json::json!({
            "name":"reviewer","task":"review","profile":"builtin:reviewer",
            "scope":[{"target":"work","permission":"read"}],
            "review":{"ticket_id":"T1","merge_request_id":"MR1"}
        }))
        .unwrap();
        assert!(validate_reviewer_handoff(&read_only).is_err());
    }

    fn abs_rule(path: &Path, permission: Permission) -> ScopeRule {
        ScopeRule {
            target: path.to_path_buf(),
            permission,
            recursive: true,
            symlink_policy: Default::default(),
        }
    }

    const INTERNAL_REVIEWER_PROFILE: &str = r#"
slug = "reviewer"
scope = "workspace_read"

[model]
scheme = "anthropic"
model_id = "reviewer-model"

[model.auth]
kind = "none"

[engine]
instruction = "role.reviewer"
language = "Reviewerish"
max_tokens = 3333

[feature.ticket]
enabled = true
thread = true

"#;

    #[tokio::test]
    async fn parent_controller_notification_target_does_not_keep_channel_open() {
        let (parent_method_tx, mut parent_method_rx) = mpsc::channel(1);
        let captured = Arc::new(std::sync::Mutex::new(false));
        let captured_for_fallback = captured.clone();
        let target = ParentNotificationTarget::with_controller_fallback(
            parent_method_tx.downgrade(),
            ParentNotificationTarget::Durable(Arc::new(move |_| {
                *captured_for_fallback.lock().unwrap() = true;
                Ok(())
            })),
        );

        drop(parent_method_tx);

        assert!(parent_method_rx.recv().await.is_none());
        target
            .notify(
                "child-session".into(),
                "source-id".into(),
                "late completion".to_string(),
            )
            .unwrap();
        assert!(*captured.lock().unwrap());
    }

    #[tokio::test]
    async fn parent_controller_notification_is_durable_before_wakeup_delivery() {
        let (parent_method_tx, mut parent_method_rx) = mpsc::channel(1);
        let durable = Arc::new(AtomicBool::new(false));
        let durable_for_fallback = Arc::clone(&durable);
        let target = ParentNotificationTarget::with_controller_fallback(
            parent_method_tx.downgrade(),
            ParentNotificationTarget::Durable(Arc::new(move |_| {
                durable_for_fallback.store(true, Ordering::Release);
                Ok(())
            })),
        );

        target
            .notify(
                "child-session".into(),
                "source-id".into(),
                "completed".into(),
            )
            .unwrap();
        let wakeup = parent_method_rx.recv().await.unwrap();
        assert!(durable.load(Ordering::Acquire));
        assert!(matches!(
            wakeup,
            crate::controller::commands::ControllerMessage::Protocol(Method::NotifyTracked {
                source: protocol::AuthenticatedInputSource::SubWorker { session_id },
                ..
            }) if session_id == "child-session"
        ));
    }

    #[test]
    fn durable_parent_notification_target_preserves_child_source() {
        let captured = Arc::new(std::sync::Mutex::new(None));
        let captured_for_target = captured.clone();
        let target = ParentNotificationTarget::Durable(Arc::new(move |method| {
            *captured_for_target.lock().unwrap() = Some(method);
            Ok(())
        }));

        target
            .notify(
                "child-session".into(),
                "source-id".into(),
                "completed".into(),
            )
            .unwrap();

        assert!(matches!(
            captured.lock().unwrap().take(),
            Some(Method::NotifyTracked {
                message,
                source: protocol::AuthenticatedInputSource::SubWorker { session_id },
                ..
            }) if session_id == "child-session" && message == "completed"
        ));
    }

    #[tokio::test]
    async fn explicit_context_model_supply_drives_internal_child_without_default_override() {
        let runtime = TempDir::new().unwrap();
        let workspace_root = runtime.path().join("project");
        let available_profiles = write_project_profile_registry(
            &workspace_root,
            Some("reviewer"),
            &[("reviewer", "reviewer.toml", INTERNAL_REVIEWER_PROFILE)],
        );
        let mut manifest = parent_manifest(&workspace_root, None);
        manifest.delegation_scope = ScopeConfig {
            allow: vec![abs_rule(&workspace_root, Permission::Write)],
            deny: Vec::new(),
        };
        let scope = SharedScope::new(Scope::from_config(&manifest.scope).unwrap());
        let registry = SpawnedWorkerRegistry::new_internal("parent".into(), scope.clone());
        let broker = workdir::WorkdirToolBrokerRouter::from_single(
            workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
            Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                workdir::Workdir::new("test-workdir"),
                workspace_root.clone(),
                workspace_root.clone(),
                scope.clone(),
                workdir::WorkdirSessionCapabilities::ALL,
            )),
        )
        .unwrap();
        let workspace_context = crate::worker::WorkerWorkspaceContext::with_client(
            Some(WorkspaceId::new("workspace-test").unwrap()),
            Arc::new(AvailableWorkspaceClient),
        );
        let make_tool = |context| {
            SubWorkerSpawnTool::new(
                "parent".into(),
                context,
                ParentNotificationTarget::Durable(Arc::new(|_| Ok(()))),
                runtime.path().to_path_buf(),
                workspace_root.clone(),
                Some(broker.clone()),
                registry.clone(),
                manifest.clone(),
                PromptCatalogSource::builtins_only(),
                available_profiles.clone(),
            )
        };
        let default_tool = make_tool(workspace_context.clone());
        assert!(default_tool.internal_client_override.is_none());
        let child_config: WorkerManifestConfig = serde_json::from_str(
            &default_tool
                .build_spawn_config_json(
                    "profile-model-child",
                    None,
                    &[],
                    parse_spawn_profile_selector(Some("builtin:reviewer")).unwrap(),
                )
                .unwrap(),
        )
        .unwrap();
        let expected = manifest::ProfileResolver::new()
            .with_workspace_base(&workspace_root)
            .resolve(
                &manifest::ProfileSelector::source_named(
                    manifest::ProfileRegistrySource::Builtin,
                    "reviewer",
                ),
                manifest::ProfileResolveOptions::with_worker_name("expected-reviewer"),
            )
            .unwrap()
            .manifest
            .model;
        assert_eq!(child_config.model, expected);

        let calls = Arc::new(AtomicUsize::new(0));
        let supplied_context =
            workspace_context.with_internal_model_client(Box::new(ScriptedInternalClient {
                calls: calls.clone(),
                parent_scope: scope,
                delegated_path: workspace_root.clone(),
                observed_parent_write_revoked: Arc::new(AtomicBool::new(false)),
                observed_instruction_override: Arc::new(AtomicBool::new(false)),
                fail_requests: Arc::new(AtomicBool::new(false)),
            }));
        let tool = make_tool(supplied_context.clone());
        assert!(tool.internal_client_override.is_some());
        let output = tool
            .execute(
                &serde_json::json!({
                    "name": "supplied-model-child",
                    "profile": "builtin:reviewer",
                    "task": "review using the explicitly supplied model",
                    "scope": [{"target": ".", "permission": "read"}]
                })
                .to_string(),
                agen::tool::ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
        assert!(output.summary.contains("supplied-model-child"));
        let record = registry.get_internal("supplied-model-child").unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), record.session.wait_until_idle())
                .await
                .expect("supplied model child must finish without a live provider"),
            crate::internal_worker::WorkerStatus::Idle
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        record.session.stop().await.unwrap();
    }

    #[tokio::test]
    async fn builtin_reviewer_spawn_from_subject_parent_is_inert_and_notifies_parent() {
        let runtime = TempDir::new().unwrap();
        let workspace_root = runtime.path().join("project");
        let bash_output_dir = runtime.path().join("bash-output");
        let available_profiles = write_project_profile_registry(
            &workspace_root,
            Some("reviewer"),
            &[("reviewer", "reviewer.toml", INTERNAL_REVIEWER_PROFILE)],
        );
        let mut manifest = parent_manifest(&workspace_root, None);
        manifest
            .scope
            .allow
            .push(abs_rule(&bash_output_dir, Permission::Read));
        manifest.delegation_scope = ScopeConfig {
            allow: vec![abs_rule(&workspace_root, Permission::Write)],
            deny: Vec::new(),
        };
        manifest.feature.subjektiv.profile.enabled = true;
        manifest.feature.subjektiv.profile.extraction.enabled = true;
        manifest
            .feature
            .subjektiv
            .bind_workspace_settings(manifest::SubjektivMemorySettingsSnapshot {
                workspace_id: "workspace-test".to_string(),

                language: "English".to_string(),
            })
            .unwrap();
        let spawner_scope = SharedScope::new(Scope::from_config(&manifest.scope).unwrap());
        let registry = SpawnedWorkerRegistry::new_internal("parent".into(), spawner_scope.clone());
        let workspace_context = crate::worker::WorkerWorkspaceContext::with_client(
            Some(WorkspaceId::new("workspace-test").unwrap()),
            Arc::new(AvailableWorkspaceClient),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let observed_parent_write_revoked = Arc::new(AtomicBool::new(false));
        let observed_instruction_override = Arc::new(AtomicBool::new(false));
        let fail_requests = Arc::new(AtomicBool::new(false));
        let prompt_loader = PromptCatalogSource::builtins_only();
        let (parent_method_tx, mut parent_method_rx) = mpsc::channel(8);
        let workdir_tool_broker = workdir::WorkdirToolBrokerRouter::from_single(
            workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
            Arc::new(
                workdir::LocalWorkdirSession::materialized_bound(
                    workdir::Workdir::new("test-workdir"),
                    workspace_root.clone(),
                    workspace_root.clone(),
                    spawner_scope.clone(),
                    workdir::WorkdirSessionCapabilities::ALL,
                )
                .with_command_host(workdir::CommandHost::unconfined())
                .unwrap(),
            ),
        )
        .unwrap();
        let tool = SubWorkerSpawnTool::new(
            "parent".into(),
            workspace_context,
            ParentNotificationTarget::with_controller_fallback(
                parent_method_tx.downgrade(),
                ParentNotificationTarget::Durable(Arc::new(|_| Ok(()))),
            ),
            runtime.path().to_path_buf(),
            workspace_root.clone(),
            Some(workdir_tool_broker),
            registry.clone(),
            manifest.clone(),
            prompt_loader,
            available_profiles,
        )
        .with_internal_client(Box::new(ScriptedInternalClient {
            calls: calls.clone(),
            parent_scope: spawner_scope.clone(),
            delegated_path: workspace_root.clone(),
            observed_parent_write_revoked: observed_parent_write_revoked.clone(),
            observed_instruction_override: observed_instruction_override.clone(),
            fail_requests: fail_requests.clone(),
        }));
        let input = serde_json::json!({
            "name": "reviewer-child",
            "profile": "builtin:reviewer",
            "instruction": "role.reviewer",
            "task": "review immutable commit",
            "scope": [{
                "target": ".",
                "permission": "write",
                "recursive": true
            }],
            "command": true
        });

        assert!(spawner_scope.snapshot().is_writable(&workspace_root));

        let mut invalid_input = input.clone();
        invalid_input["scope"][0]["target"] =
            serde_json::json!(runtime.path().join("outside-parent-scope"));
        tool.execute(
            &serde_json::to_string(&invalid_input).unwrap(),
            agen::tool::ToolExecutionContext::direct(),
        )
        .await
        .expect_err("invalid delegation must fail before child preparation");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(spawner_scope.snapshot().is_writable(&workspace_root));

        let output = tool
            .execute(
                &serde_json::to_string(&input).unwrap(),
                agen::tool::ToolExecutionContext::direct(),
            )
            .await
            .expect("spawn project reviewer as Internal Worker");
        assert!(output.summary.contains("internal worker `reviewer-child`"));
        assert!(!bash_output_dir.join("sub-workers").exists());
        assert!(spawner_scope.snapshot().is_writable(&workspace_root));
        let record = registry
            .get_internal("reviewer-child")
            .expect("Internal reviewer registry record");
        for required in ["Read", "Glob", "Grep", "Bash"] {
            assert!(
                record.installed_tools.iter().any(|name| name == required),
                "Reviewer child is missing {required}: {:?}",
                record.installed_tools
            );
        }
        for excluded in ["Write", "Edit"] {
            assert!(
                !record.installed_tools.iter().any(|name| name == excluded),
                "writable provider scope must not enable Reviewer filesystem_write tools"
            );
        }
        assert!(
            record
                .installed_tools
                .iter()
                .all(|name| !name.starts_with("Subjektiv")),
            "Reviewer child must not install independently scoped subjektiv tools: {:?}",
            record.installed_tools
        );
        assert!(
            !record
                .installed_tools
                .iter()
                .any(|name| matches!(name.as_str(), "WorkdirAttachSelf" | "WorkdirDetachSelf"))
        );
        assert_eq!(
            record.session.wait_until_idle().await,
            crate::internal_worker::WorkerStatus::Idle
        );
        let child_output_view = record.child_registry.bash_output();
        let child_bash = tools::BashTool::new(
            record.workdir_tool_scope.session_router(),
            child_output_view.clone(),
        );
        let child_output = child_bash
            .execute_result(
                r#"{"command":"printf retained-child-evidence","cwd":"."}"#,
                Default::default(),
            )
            .await
            .unwrap();
        let output_id = child_output.metadata.id.clone();
        assert!(child_output_view.metadata(&output_id).is_some());
        assert_eq!(
            registry
                .bash_output()
                .read(&output_id, workdir::CommandStream::Stdout, 0, 65536)
                .unwrap(),
            b"retained-child-evidence"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!observed_parent_write_revoked.load(Ordering::SeqCst));
        assert!(observed_instruction_override.load(Ordering::SeqCst));
        let completion = tokio::time::timeout(Duration::from_secs(1), parent_method_rx.recv())
            .await
            .expect("SubWorker completion must wake the parent method channel")
            .expect("parent method channel remains open");
        assert!(matches!(
            completion,
            crate::controller::commands::ControllerMessage::Protocol(Method::NotifyTracked {
                message,
                source: protocol::AuthenticatedInputSource::SubWorker { session_id },
                ..
            }) if session_id == record.session.session_id_string()
                && message.contains("SubWorker `reviewer-child` lifecycle RunFinished")
        ));
        assert!(!runtime.path().join("reviewer-child/sock").exists());

        let duplicate_error = tool
            .execute(
                &serde_json::to_string(&input).unwrap(),
                agen::tool::ToolExecutionContext::direct(),
            )
            .await
            .expect_err("duplicate child name must be rejected before a first turn starts");
        assert!(
            format!("{duplicate_error:?}").contains("already registered"),
            "unexpected duplicate error: {duplicate_error:?}"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "duplicate rejection must not invoke the child provider"
        );
        assert!(matches!(
            parent_method_rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));

        assert!(
            registry
                .list_internal()
                .iter()
                .any(|record| record.worker_name == "reviewer-child")
        );

        let observation =
            crate::feature::builtin::worker_observation::SpawnedSubWorkerObservationProvider::new(
                registry.clone(),
            );
        let observed_child = crate::feature::contracts::WorkerObservationSubjectRef::SubWorker {
            name: "reviewer-child".to_string(),
            session_id: record.session.session_id_string(),
        };
        let first_capture =
            crate::feature::contracts::WorkerObservationProvider::capture_worker_session(
                &observation,
                &observed_child,
            )
            .await
            .unwrap();
        assert!(
            serde_json::to_string(&first_capture.session)
                .unwrap()
                .contains("reviewed")
        );

        record
            .session
            .send("review follow-up".to_string())
            .await
            .unwrap();
        assert_eq!(
            record.session.wait_until_idle().await,
            crate::internal_worker::WorkerStatus::Idle
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let latest_capture =
            crate::feature::contracts::WorkerObservationProvider::capture_worker_session(
                &observation,
                &observed_child,
            )
            .await
            .unwrap();
        assert!(latest_capture.session.entries.len() > first_capture.session.entries.len());

        let parent_scope_before_failure = spawner_scope.snapshot().is_writable(&workspace_root);
        fail_requests.store(true, Ordering::SeqCst);
        record
            .session
            .send("trigger model failure".to_string())
            .await
            .unwrap();
        assert_eq!(record.session.wait_until_idle().await, WorkerStatus::Idle);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(
            record
                .session
                .entries()
                .iter()
                .any(|entry| matches!(entry, session_store::LogEntry::RunErrored { .. }))
        );
        assert!(
            spawner_scope.snapshot().is_writable(&workspace_root) == parent_scope_before_failure,
            "model failure alone does not change the parent scope"
        );
        assert!(record.workdir_tool_scope.is_active());
        assert!(child_output_view.metadata(&output_id).is_some());
        assert!(registry.bash_output().metadata(&output_id).is_some());
        assert!(registry.get_internal("reviewer-child").is_some());

        assert!(
            registry
                .remove_internal("reviewer-child")
                .await
                .unwrap()
                .is_some()
        );
        assert!(registry.get_internal("reviewer-child").is_none());
        assert!(registry.bash_output().metadata(&output_id).is_some());
        assert!(spawner_scope.snapshot().is_writable(&workspace_root));

        fail_requests.store(false, Ordering::SeqCst);
        let mut teardown_input = input;
        teardown_input["name"] = serde_json::json!("reviewer-child-parent-drop");
        tool.execute(
            &serde_json::to_string(&teardown_input).unwrap(),
            agen::tool::ToolExecutionContext::direct(),
        )
        .await
        .unwrap();
        assert!(spawner_scope.snapshot().is_writable(&workspace_root));
        drop(observation);
        drop(tool);
        drop(registry);
        assert!(spawner_scope.snapshot().is_writable(&workspace_root));
    }

    #[derive(Debug, Default)]
    struct DriveAllowingParentClient {
        requests: Mutex<Vec<WorkspaceRequest>>,
        review_registration_response: Option<Result<(u16, &'static str), &'static str>>,
        child_registration_response: Option<Result<(u16, &'static str), &'static str>>,
    }

    impl WorkspaceClient for DriveAllowingParentClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace-test")
        }
        fn kind(&self) -> &str {
            "drive-allowing-parent"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            let registration = request.path.ends_with("/review-capabilities");
            let child_registration = request.path.ends_with("/reviewer-child-sessions");
            let observation = request.method == crate::worker::WorkspaceRequestMethod::Get
                && request.path.ends_with("/merge-requests/MR1?view=summary");
            self.requests.lock().unwrap().push(request);
            if observation {
                let request = self
                    .review_registration_response
                    .and_then(Result::ok)
                    .and_then(|(_, body)| serde_json::from_str::<serde_json::Value>(body).ok())
                    .and_then(|value| value["request_event_id"].as_str().map(str::to_owned));
                return Ok(WorkspaceResponse { content_type: None, status: 200, body: serde_json::json!({"workspace_id":"workspace-test", "merge_request_id":"MR1", "source":server_api::MergeRequestRefResponse {
                        status: "known".into(), resolved_ref: Some("fixture-source".into()),
                        observed_at: "2026-12-11T00:00:00Z".into(), diagnostic: None
                    }, "review_attempt":{"request_event_id":request, "subject_ref":"fixture-source", "verdict":{"state":"not_saved"}, "grant":"issued", "snapshot":"current", "next_action":"correct_input_or_continue_review"}}).to_string() });
            }
            let (status, body) = if registration {
                self.review_registration_response
                    .unwrap_or(Ok((204, "")))
                    .map_err(|error| WorkspaceClientError::Request(error.into()))?
            } else if child_registration {
                self.child_registration_response
                    .unwrap_or(Ok((204, "")))
                    .map_err(|error| WorkspaceClientError::Request(error.into()))?
            } else {
                (200, "{}")
            };
            Ok(WorkspaceResponse {
                content_type: None,
                status,
                body: body.into(),
            })
        }
    }

    #[test]
    fn reviewer_registration_diagnostics_are_bounded_and_do_not_infer_commit_from_prose() {
        let render = |status, body| {
            reviewer_launch_failure(
                "request registration",
                Some(&WorkspaceResponse {
                    status,
                    content_type: None,
                    body,
                }),
                true,
            )
            .to_string()
        };
        for code in [
            "source_workdir_ref_mismatch",
            "source_workdir_dirty",
            "source_workdir_repository_mismatch",
        ] {
            let body = serde_json::json!({
                "error": "Bad Gateway", "message": "Public source rejection",
                "diagnostics": [{"code": code, "severity": "error", "message": "private-diagnostic-sentinel"}],
            }).to_string();
            let diagnostic = render(502, body);
            assert!(diagnostic.contains(code), "{diagnostic}");
            assert!(diagnostic.contains("not registered"), "{diagnostic}");
            assert!(!diagnostic.contains("private-diagnostic-sentinel"));
        }
        for body in [
            // Prose is not a persistence guarantee, even with a matching code string.
            serde_json::json!({"error":"Bad Gateway", "message":"source_workdir_ref_mismatch: not saved", "diagnostics":[]}),
            serde_json::json!({"error":"Bad Gateway", "message":"Public storage outcome unknown", "diagnostics":[{"code":"db_operation_outcome_unknown", "severity":"error", "message":"private-diagnostic-sentinel"}]}),
            // Conflicting/partial structured evidence must not become a clean rejection.
            serde_json::json!({"error":"Bad Gateway", "message":"Public partial failure", "diagnostics":[{"code":"source_workdir_ref_mismatch", "severity":"error", "message":"private-diagnostic-sentinel"}, {"code":"db_operation_outcome_unknown", "severity":"error", "message":"private-diagnostic-sentinel"}]}),
        ] {
            let diagnostic = render(502, body.to_string());
            assert!(diagnostic.contains("outcome is unknown"), "{diagnostic}");
            assert!(!diagnostic.contains("request/grant was not registered"));
            assert!(!diagnostic.contains("private-diagnostic-sentinel"));
        }
        let long_message = format!("{}private-tail-sentinel", "あ\n".repeat(2048));
        let diagnostic = render(500, serde_json::json!({"error":"Error", "message":long_message, "diagnostics":[{"code":"/private/path-sentinel", "severity":"error", "message":"private-diagnostic-sentinel"}]}).to_string());
        assert!(diagnostic.len() < 5 * 1024);
        assert!(!diagnostic.contains('\n'));
        assert!(!diagnostic.contains("private-"));
        assert!(diagnostic.contains('…'));
        for body in [
            "<html>private-body-sentinel</html>".into(),
            "private-body-sentinel".repeat(5000),
            serde_json::json!({"error":"Error", "message":"private-body-sentinel", "capability_token":"private-binding-sentinel"}).to_string(),
        ] {
            let diagnostic = render(502, body);
            assert!(diagnostic.contains("unknown"));
            assert!(!diagnostic.contains("private-"));
            assert!(!diagnostic.contains("capability_token"));
        }
        for request_event_id in ["x".repeat(257), "id\nprivate-binding-sentinel".into()] {
            let response = WorkspaceResponse {
                status: 200,
                content_type: None,
                body: serde_json::json!({"request_event_id":request_event_id}).to_string(),
            };
            let diagnostic = decode_review_request_receipt(&response)
                .unwrap_err()
                .to_string();
            assert!(diagnostic.contains("unknown"));
            assert!(!diagnostic.contains("private-binding-sentinel"));
        }
    }

    #[derive(Clone)]
    struct ReviewInputCaptureClient(Arc<Mutex<Vec<Request>>>);

    #[async_trait]
    impl LlmClient for ReviewInputCaptureClient {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }

        async fn stream(
            &self,
            request: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            self.0.lock().unwrap().push(request);
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(LlmEvent::text_block_start(0)),
                Ok(LlmEvent::text_delta(0, "review input observed")),
                Ok(LlmEvent::text_block_stop(0, None)),
                Ok(LlmEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                })),
            ])))
        }
    }

    // Production spawn and child input composition; only Workspace transport
    // and the model are fixtures. Store-backed request issuance is tested separately.
    #[tokio::test]
    async fn reviewer_spawn_projects_receipts_and_stops_unknown_registration_without_secrets() {
        for (child_registration, response, expected) in [
            (
                Ok((200, r#"{"request_event_id":"public-request"}"#)),
                Ok(Some("public-request")),
            ),
            (Ok((204, "private-response-sentinel")), Err(())),
            (Ok((200, "private-response-sentinel")), Err(())),
            (
                Ok((
                    200,
                    r#"{"request_event_id":"public-request","capability_token":"private-response-sentinel"}"#,
                )),
                Err(()),
            ),
            (Err("private-response-sentinel"), Err(())),
            (Err("timeout: private-response-sentinel"), Err(())),
            (Ok((502, "")), Err(())),
            (Ok((502, "<html>private-response-sentinel</html>")), Err(())),
            (Ok((502, "{")), Err(())),
            (Ok((200, "")), Err(())),
            (Ok((200, r#"{"request_event_id":""}"#)), Err(())),
            (
                Ok((502, r#"{"error":"Bad Gateway","message":"source_workdir_ref_mismatch: Current Coder Workdir selector and HEAD do not match the provider-published source ref","diagnostics":[{"code":"source_workdir_ref_mismatch","severity":"error","message":"private-response-sentinel"}]}"#)),
                Err(()),
            ),
            (
                Ok((409, r#"{"error":"Conflict","message":"Public conflict detail","diagnostics":[{"code":"review_conflict","severity":"error","message":"private-response-sentinel"}]}"#)),
                Err(()),
            ),
        ]
        .into_iter()
        .map(|(response, expected)| (false, response, expected))
        .chain([
            (true, Err("timeout: private-response-sentinel"), Err(())),
            (true, Ok((502, "")), Err(())),
            (true, Ok((403, r#"{"error":"Forbidden","message":"Public denial","diagnostics":[]}"#)), Err(())),
            // A source code from another registration stage cannot prove absence
            // of a review request/grant commit.
            (true, Ok((502, r#"{"error":"Bad Gateway","message":"Public source denial","diagnostics":[{"code":"source_workdir_ref_mismatch","severity":"error","message":"private-response-sentinel"}]}"#)), Err(())),
        ]) {
            let runtime = TempDir::new().unwrap();
            let workspace_root = runtime.path().join("project");
            let available_profiles = write_project_profile_registry(
                &workspace_root,
                Some("reviewer"),
                &[("reviewer", "reviewer.toml", INTERNAL_REVIEWER_PROFILE)],
            );
            let manifest = parent_manifest(&workspace_root, None);
            let scope = SharedScope::new(Scope::from_config(&manifest.scope).unwrap());
            let registry = SpawnedWorkerRegistry::new_internal("parent".into(), scope.clone());
            let parent_client = Arc::new(DriveAllowingParentClient {
                review_registration_response: (!child_registration).then_some(response),
                child_registration_response: child_registration.then_some(response),
                ..Default::default()
            });
            let broker = workdir::WorkdirToolBrokerRouter::from_single(
                workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
                Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                    workdir::Workdir::new("test-workdir"),
                    workspace_root.clone(),
                    workspace_root.clone(),
                    scope,
                    workdir::WorkdirSessionCapabilities::ALL,
                )),
            )
            .unwrap();
            let captured = Arc::new(Mutex::new(Vec::new()));
            let tool = SubWorkerSpawnTool::new(
                "parent".into(),
                crate::worker::WorkerWorkspaceContext::with_client(
                    Some(WorkspaceId::new("workspace-test").unwrap()),
                    parent_client.clone(),
                ),
                ParentNotificationTarget::Durable(Arc::new(|_| Ok(()))),
                runtime.path().to_path_buf(),
                workspace_root,
                Some(broker),
                registry.clone(),
                manifest,
                PromptCatalogSource::builtins_only(),
                available_profiles,
            )
            .with_internal_client(Box::new(ReviewInputCaptureClient(captured.clone())));
            let input = serde_json::json!({
                "name": "receipt-reviewer", "profile": "builtin:reviewer",
                "task": "Inspect independently", "scope": [{"target": ".", "permission": "write"}],
                "command": true, "review": {"ticket_id": "T1", "merge_request_id": "MR1"},
            });
            let result = tool
                .execute(
                    &input.to_string(),
                    agen::tool::ToolExecutionContext::direct(),
                )
                .await;
            let registration_requests = parent_client.requests.lock().unwrap();
            assert_eq!(
                registration_requests
                    .iter()
                    .filter(|request| request.path.ends_with("/review-capabilities"))
                    .count(),
                usize::from(!child_registration)
            );
            assert_eq!(registration_requests.iter().filter(|request| request.path.ends_with("/reviewer-child-sessions")).count(), 1);
            let registration_body: Option<serde_json::Value> = registration_requests
                    .iter()
                    .find(|request| request.path.ends_with("/review-capabilities"))
                    .map(|request| serde_json::from_str(request.body.as_ref().unwrap()).unwrap());
            let capability = registration_body.as_ref().and_then(|body| body["capability_token"].as_str());
            let capability = capability.unwrap_or("unissued-capability-sentinel").to_owned();
            drop(registration_requests);
            match expected {
                Ok(expected_id) => {
                    let output = result.unwrap();
                    assert!(!format!("{output:?}").contains(&capability));
                    let content = output.content.unwrap();
                    assert!(!content.contains("private-response-sentinel"));
                    assert!(!content.contains("capability_token"));
                    let value: serde_json::Value = serde_json::from_str(&content).unwrap();
                    assert_eq!(
                        value["review_request"]["request_event_id"],
                        serde_json::json!(expected_id)
                    );
                    assert_eq!(value["review_request"]["merge_request_id"], "MR1");
                    assert_eq!(value["review_request"]["ticket_id"], "T1");
                    if expected_id.is_none() {
                        assert!(content.contains("unknown"));
                        assert!(content.contains("ShowMergeRequest"));
                        assert!(content.contains("Do not launch again"));
                    }
                    let record = registry.get_internal("receipt-reviewer").unwrap();
                    assert_eq!(
                        tokio::time::timeout(
                            Duration::from_secs(10),
                            record.session.wait_until_idle(),
                        )
                        .await
                        .unwrap(),
                        WorkerStatus::Idle
                    );
                    let requests = captured.lock().unwrap();
                    assert_eq!(requests.len(), 1);
                    let items = serde_json::to_string(&requests[0].items).unwrap();
                    assert!(!items.contains("private-response-sentinel"));
                    assert!(!items.contains("capability_token"));
                    assert!(!items.contains(&capability));
                    let encoded_reference = match expected_id {
                        Some(id) => format!("\\\"request_event_id\\\":\\\"{id}\\\""),
                        None => "\\\"request_event_id\\\":null".to_owned(),
                    };
                    assert!(items.contains(&encoded_reference));
                    drop(requests);
                    record.session.stop().await.unwrap();
                    registry.remove_internal("receipt-reviewer").await.unwrap();
                }
                Err(()) => {
                    let diagnostic = result.unwrap_err().to_string();
                    let known_rejection = !child_registration && matches!(response, Ok((502, body)) if body.contains("source_workdir_ref_mismatch"));
                    if known_rejection {
                        assert!(diagnostic.contains("source_workdir_ref_mismatch"), "{diagnostic}");
                        assert!(diagnostic.contains("selector and HEAD"), "{diagnostic}");
                        assert!(diagnostic.contains("HTTP 502"), "{diagnostic}");
                        assert!(diagnostic.contains("not registered"), "{diagnostic}");
                        assert!(!diagnostic.contains("outcome is unknown"), "{diagnostic}");
                    } else {
                        assert!(diagnostic.contains("unknown"), "{diagnostic}");
                    }
                    assert!(diagnostic.contains("Reviewer task was not started"), "{diagnostic}");
                    if child_registration {
                        assert!(diagnostic.contains("Review request registration was not attempted"), "{diagnostic}");
                        assert!(diagnostic.contains("child session identity registration is unconfirmed"), "{diagnostic}");
                    } else {
                        assert!(diagnostic.contains("Child session identity registration was accepted"), "{diagnostic}");
                    }
                    if matches!(response, Ok((409, _))) {
                        assert!(diagnostic.contains("review_conflict"), "{diagnostic}");
                        assert!(diagnostic.contains("Public conflict detail"), "{diagnostic}");
                    }
                    assert!(diagnostic.contains("ShowMergeRequest"));
                    assert!(diagnostic.contains("Do not automatically retry"));
                    assert!(!diagnostic.contains("private-response-sentinel"));
                    assert!(!diagnostic.contains("capability_token"));
                    assert!(!diagnostic.contains(&capability));
                    assert!(registry.get_internal("receipt-reviewer").is_none());
                    assert!(captured.lock().unwrap().is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn internal_spawn_profiles_never_inherit_parent_drive_tools_or_client_authority() {
        for (profile, review) in [
            ("inherit", false),
            ("default", false),
            ("builtin:reviewer", true),
        ] {
            let runtime = TempDir::new().unwrap();
            let workspace_root = runtime.path().join("project");
            let bash_output_dir = runtime.path().join("bash-output");
            let drive_profile =
                format!("{INTERNAL_REVIEWER_PROFILE}\n[feature.drive]\nenabled = true\n");
            let available_profiles = write_project_profile_registry(
                &workspace_root,
                Some("reviewer"),
                &[("reviewer", "reviewer.toml", &drive_profile)],
            );
            let mut manifest = parent_manifest(&workspace_root, None);
            manifest.feature.drive.enabled = true;
            manifest
                .scope
                .allow
                .push(abs_rule(&bash_output_dir, Permission::Read));
            let spawner_scope = SharedScope::new(Scope::from_config(&manifest.scope).unwrap());
            let registry =
                SpawnedWorkerRegistry::new_internal("parent".into(), spawner_scope.clone());
            let parent_client = Arc::new(DriveAllowingParentClient {
                review_registration_response: Some(Ok((
                    200,
                    r#"{"request_event_id":"drive-review"}"#,
                ))),
                ..Default::default()
            });
            let drive_request = WorkspaceRequest::get("/api/w/workspace-test/drive/root");
            assert!(
                parent_client
                    .execute(drive_request.clone())
                    .unwrap()
                    .is_success()
            );
            let workdir_tool_broker = workdir::WorkdirToolBrokerRouter::from_single(
                workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
                Arc::new(workdir::LocalWorkdirSession::materialized_bound(
                    workdir::Workdir::new("test-workdir"),
                    workspace_root.clone(),
                    workspace_root.clone(),
                    spawner_scope.clone(),
                    workdir::WorkdirSessionCapabilities::ALL,
                )),
            )
            .unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let tool = SubWorkerSpawnTool::new(
                "parent".into(),
                crate::worker::WorkerWorkspaceContext::with_client(
                    Some(WorkspaceId::new("workspace-test").unwrap()),
                    parent_client.clone(),
                ),
                ParentNotificationTarget::Durable(Arc::new(|_| Ok(()))),
                runtime.path().to_path_buf(),
                workspace_root.clone(),
                Some(workdir_tool_broker),
                registry.clone(),
                manifest.clone(),
                PromptCatalogSource::builtins_only(),
                available_profiles,
            )
            .with_internal_client(Box::new(ScriptedInternalClient {
                calls: calls.clone(),
                parent_scope: spawner_scope,
                delegated_path: workspace_root,
                observed_parent_write_revoked: Arc::new(AtomicBool::new(false)),
                observed_instruction_override: Arc::new(AtomicBool::new(false)),
                fail_requests: Arc::new(AtomicBool::new(false)),
            }));
            let mut input = serde_json::json!({
                "name": "child", "profile": profile, "instruction": "role.reviewer",
                "task": "review", "scope": [{"target": ".", "permission": "write"}],
                "command": true,
            });
            if review {
                input["review"] = serde_json::json!({"ticket_id": "T1", "merge_request_id": "MR1"});
            }
            tool.execute(
                &input.to_string(),
                agen::tool::ToolExecutionContext::direct(),
            )
            .await
            .unwrap_or_else(|error| panic!("profile={profile}: {error:?}"));
            let record = registry.get_internal("child").unwrap();
            assert_eq!(record.session.wait_until_idle().await, WorkerStatus::Idle);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(
                manifest.feature.drive.enabled,
                "parent must keep Drive enabled"
            );
            assert!(
                !record
                    .installed_tools
                    .iter()
                    .any(|name| name.starts_with("Drive")),
                "profile={profile}, installed tools={:?}",
                record.installed_tools
            );
            let child_client = tool
                .installed_child_workspace_client
                .lock()
                .unwrap()
                .clone()
                .unwrap();
            let before = parent_client.requests.lock().unwrap().len();
            assert!(
                matches!(child_client.execute(drive_request), Err(WorkspaceClientError::Unavailable(message)) if message.contains("Drive access denied")),
                "profile={profile}"
            );
            assert_eq!(parent_client.requests.lock().unwrap().len(), before);
            if review {
                assert_eq!(
                    child_client.reviewer_context(),
                    Some(&ReviewerContext {
                        ticket_id: "T1".into(),
                        merge_request_id: "MR1".into(),
                    })
                );
                child_client
                    .execute(WorkspaceRequest::json(
                        WorkspaceRequestMethod::Post,
                        "/api/w/workspace-test/merge-requests/MR1/reviews",
                        "{\"verdict\":\"approve\"}",
                    ))
                    .unwrap();
                let requests = parent_client.requests.lock().unwrap();
                let review_body: serde_json::Value =
                    serde_json::from_str(requests.last().unwrap().body.as_ref().unwrap()).unwrap();
                assert!(
                    review_body["capability_token"]
                        .as_str()
                        .is_some_and(|token| !token.is_empty())
                );
                assert!(
                    requests
                        .iter()
                        .any(|request| request.path.ends_with("/review-capabilities"))
                );
            }
            record.session.stop().await.unwrap();
            registry.remove_internal("child").await.unwrap();
        }
    }

    #[tokio::test]
    async fn remote_subworker_spawn_keeps_worker_host_output_path_out_of_workdir_scope() {
        let runtime = TempDir::new().unwrap();
        let workspace_root = runtime.path().join("worker-host/project");
        let bash_output_dir = runtime.path().join("worker-host/bash-output");
        std::fs::create_dir_all(&workspace_root).unwrap();
        std::fs::create_dir_all(&bash_output_dir).unwrap();

        let mut manifest = parent_manifest(&workspace_root, None);
        manifest
            .scope
            .allow
            .push(abs_rule(&bash_output_dir, Permission::Read));
        manifest.delegation_scope = ScopeConfig {
            allow: vec![abs_rule(&workspace_root, Permission::Write)],
            deny: Vec::new(),
        };
        let spawner_scope = SharedScope::new(Scope::from_config(&manifest.scope).unwrap());
        let registry = SpawnedWorkerRegistry::new_internal("parent".into(), spawner_scope.clone());
        let workspace_context = crate::worker::WorkerWorkspaceContext::with_client(
            Some(WorkspaceId::new("workspace-test").unwrap()),
            Arc::new(AvailableWorkspaceClient),
        );
        // The provider root is deliberately disjoint from Worker-host output/project paths.
        // Production local scope resolution must reject any leaked Worker-host absolute path.
        let provider_root = runtime.path().join("isolated-provider");
        std::fs::create_dir_all(&provider_root).unwrap();
        let provider = Arc::new(workdir::LocalWorkdirSession::materialized_bound(
            workdir::Workdir::new("remote-workdir"),
            provider_root.clone(),
            provider_root.clone(),
            SharedScope::new(Scope::writable(&provider_root).unwrap()),
            workdir::WorkdirSessionCapabilities::ALL,
        ));
        let workdir_tool_broker = workdir::WorkdirToolBrokerRouter::from_single(
            workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
            crate::authorized_workdir::authorized_workdir_session(
                provider,
                Arc::new(AvailableWorkspaceClient),
                "remote-workdir".into(),
            ),
        )
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let (parent_method_tx, _parent_method_rx) = mpsc::channel(8);
        let tool = SubWorkerSpawnTool::new(
            "parent".into(),
            workspace_context,
            ParentNotificationTarget::with_controller_fallback(
                parent_method_tx.downgrade(),
                ParentNotificationTarget::Durable(Arc::new(|_| Ok(()))),
            ),
            runtime.path().to_path_buf(),
            workspace_root.clone(),
            Some(workdir_tool_broker),
            registry.clone(),
            manifest,
            PromptCatalogSource::builtins_only(),
            AvailableProfiles::discover(&workspace_root),
        )
        .with_internal_client(Box::new(ScriptedInternalClient {
            calls: calls.clone(),
            parent_scope: spawner_scope,
            delegated_path: workspace_root.clone(),
            observed_parent_write_revoked: Arc::new(AtomicBool::new(false)),
            observed_instruction_override: Arc::new(AtomicBool::new(false)),
            fail_requests: Arc::new(AtomicBool::new(false)),
        }));

        tool.execute(
            &serde_json::json!({
                "name": "remote-child",
                "profile": "inherit",
                "instruction": "role.reviewer",
                "task": "inspect the remote Workdir",
                "scope": [{
                    "target": ".",
                    "permission": "write",
                    "recursive": true
                }]
            })
            .to_string(),
            agen::tool::ToolExecutionContext::direct(),
        )
        .await
        .expect("remote Workdir delegation must not receive Worker-host paths");

        let record = registry
            .get_internal("remote-child")
            .expect("remote Internal Worker registry record");
        assert_eq!(
            record.session.wait_until_idle().await,
            crate::internal_worker::WorkerStatus::Idle
        );
        assert!(record.installed_tools.iter().any(|tool| tool == "Write"));
        assert!(!record.installed_tools.iter().any(|tool| tool == "Bash"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Success above exercises provider-side resolution against the disjoint root, not
        // a fixture that accepts serialized scope requests without resolving their paths.
        record.session.stop().await.unwrap();
        registry.remove_internal("remote-child").await.unwrap();
    }

    #[test]
    fn spawn_worker_input_schema_includes_optional_cwd() {
        let schema = serde_json::to_value(schemars::schema_for!(SubWorkerSpawnInput)).unwrap();
        let properties = schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .expect("schema properties");
        assert!(properties.contains_key("cwd"), "schema: {schema}");
        assert!(properties.contains_key("command"), "schema: {schema}");
        let review_description = properties["review"]["description"]
            .as_str()
            .expect("review field guidance");
        for contract in ["single-use", "request_event_id", "ShowMergeRequest"] {
            assert!(review_description.contains(contract), "schema: {schema}");
        }
        let schema_text = serde_json::to_string(&schema).unwrap();
        assert!(schema_text.contains("symlink_policy"), "schema: {schema}");
        assert!(schema_text.contains("target_workdir"), "schema: {schema}");
        assert!(schema_text.contains("logical"), "schema: {schema}");
        let required = schema
            .get("required")
            .and_then(serde_json::Value::as_array)
            .expect("schema required list");
        assert!(
            !required.iter().any(|value| value.as_str() == Some("cwd")),
            "cwd must remain optional: {schema}"
        );
    }

    #[test]
    fn orchestration_delegation_allows_root_read_and_worktree_writes_not_root_writes() {
        let tmp = TempDir::new().unwrap();
        let workspace_root = tmp.path().join("original");
        let implementation_worktree = workspace_root.join(".worktree/ticket-1");
        std::fs::create_dir_all(&implementation_worktree).unwrap();
        let delegation = DelegationScope::from_config(&ScopeConfig {
            allow: vec![
                abs_rule(&workspace_root, Permission::Read),
                abs_rule(&workspace_root.join(".worktree"), Permission::Write),
            ],
            deny: Vec::new(),
        })
        .unwrap();

        let coder_scope = vec![
            abs_rule(&workspace_root, Permission::Read),
            abs_rule(&implementation_worktree, Permission::Write),
        ];
        assert!(
            coder_scope
                .iter()
                .all(|rule| delegation.allows_rule(rule).unwrap())
        );

        let reviewer_scope = vec![abs_rule(&workspace_root, Permission::Read)];
        assert!(
            reviewer_scope
                .iter()
                .all(|rule| delegation.allows_rule(rule).unwrap())
        );

        let root_writer_scope = vec![abs_rule(&workspace_root, Permission::Write)];
        assert!(
            root_writer_scope
                .iter()
                .any(|rule| !delegation.allows_rule(rule).unwrap())
        );
    }

    #[derive(Clone)]
    struct ScriptedInternalClient {
        calls: Arc<AtomicUsize>,
        parent_scope: SharedScope,
        delegated_path: PathBuf,
        observed_parent_write_revoked: Arc<std::sync::atomic::AtomicBool>,
        observed_instruction_override: Arc<std::sync::atomic::AtomicBool>,
        fail_requests: Arc<AtomicBool>,
    }

    #[async_trait]
    impl LlmClient for ScriptedInternalClient {
        fn clone_boxed(&self) -> Box<dyn LlmClient> {
            Box::new(self.clone())
        }

        async fn stream(
            &self,
            request: Request,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.observed_parent_write_revoked.store(
                !self
                    .parent_scope
                    .snapshot()
                    .is_writable(&self.delegated_path),
                Ordering::SeqCst,
            );
            self.observed_instruction_override.store(
                request
                    .system_prompt
                    .as_deref()
                    .is_some_and(|prompt| prompt.contains("review")),
                Ordering::SeqCst,
            );
            if self.fail_requests.load(Ordering::SeqCst) {
                return Err(ClientError::Config(
                    "scripted Internal Worker failure".into(),
                ));
            }
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(LlmEvent::text_block_start(0)),
                Ok(LlmEvent::text_delta(0, "reviewed")),
                Ok(LlmEvent::text_block_stop(0, None)),
                Ok(LlmEvent::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                })),
            ])))
        }
    }

    #[derive(Debug)]
    struct AvailableWorkspaceClient;

    impl WorkspaceClient for AvailableWorkspaceClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace-test")
        }

        fn kind(&self) -> &str {
            "test"
        }

        fn is_available(&self) -> bool {
            true
        }

        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            panic!("internal spawn must not request Server authorization: {request:?}")
        }
    }

    fn parent_manifest(root: &Path, deny: Option<&Path>) -> WorkerManifest {
        WorkerManifestConfig {
            worker: WorkerMetaConfig {
                name: Some("parent".into()),
                mode: None,
            },
            model: ModelManifest {
                scheme: Some(SchemeKind::Anthropic),
                model_id: Some("parent-model".into()),
                auth: Some(AuthRef::None),
                ..Default::default()
            },
            engine: EngineManifestConfig {
                instruction: Some("default".into()),
                language: Some("Parentish".into()),
                max_tokens: Some(1234),
                stop_sequences: Some(vec!["STOP".into()]),
                ..Default::default()
            },
            scope: ScopeConfig {
                allow: vec![abs_rule(root, Permission::Write)],
                deny: deny
                    .map(|path| vec![abs_rule(path, Permission::Read)])
                    .unwrap_or_default(),
            },
            session: Some(SessionConfigPartial {
                record_event_trace: Some(true),
            }),
            ..Default::default()
        }
        .try_into()
        .unwrap()
    }

    #[test]
    fn internal_child_does_not_inherit_subject_activation() {
        let temp = tempfile::tempdir().unwrap();
        let mut parent = parent_manifest(temp.path(), None);
        parent.feature.subjektiv.profile.enabled = true;
        parent.feature.subjektiv.profile.extraction.enabled = true;
        parent
            .feature
            .subjektiv
            .bind_workspace_settings(manifest::SubjektivMemorySettingsSnapshot {
                workspace_id: "workspace-1".into(),
                language: "日本語".into(),
            })
            .unwrap();
        let mut child = parent.clone();
        prepare_child_subjektiv_policy(&mut child).unwrap();
        assert!(child.feature.subjektiv.profile.enabled);
        assert!(!child.feature.subjektiv.execution_enabled());
        assert!(parent.feature.subjektiv.execution_enabled());
    }

    fn write_project_profile_registry(
        project: &Path,
        default: Option<&str>,
        profiles: &[(&str, &str, &str)],
    ) -> AvailableProfiles {
        let profile_dir = project.join("explicit-project-profiles");
        std::fs::create_dir_all(&profile_dir).unwrap();
        let mut registry_toml = String::new();
        if let Some(default) = default {
            registry_toml.push_str(&format!("default = \"{default}\"\n"));
        }
        registry_toml.push_str("[profile]\n");
        for (name, file, body) in profiles {
            std::fs::write(profile_dir.join(file), body).unwrap();
            registry_toml.push_str(&format!("{name} = \"explicit-project-profiles/{file}\"\n"));
        }
        let registry_path = project.join("explicit-project-profiles.toml");
        std::fs::write(&registry_path, registry_toml).unwrap();
        AvailableProfiles {
            registry: Some(
                ProfileDiscovery::with_sources(None, Some(registry_path))
                    .discover()
                    .unwrap(),
            ),
            diagnostic: None,
        }
    }

    fn child_config_from_profile(
        spawner_manifest: &WorkerManifest,
        available: &AvailableProfiles,
        cwd: &Path,
        name: &str,
        instruction_override: Option<&str>,
        scope: &[ScopeRule],
        selector: SpawnProfileSelector,
    ) -> WorkerManifestConfig {
        let json = build_spawn_config_json_for_profile(
            spawner_manifest,
            available,
            cwd,
            name,
            instruction_override,
            scope,
            selector,
        )
        .unwrap();
        serde_json::from_str(&json).unwrap()
    }

    const CODER_PROFILE: &str = r#"
slug = "coder"
scope = "workspace_write"

[model]
scheme = "anthropic"
model_id = "coder-model"
auth = { kind = "none" }

[engine]
instruction = "role.coder"
language = "Coderish"
max_tokens = 2222
"#;

    const REVIEWER_PROFILE: &str = r#"
slug = "reviewer"
scope = "workspace_write"

[model]
scheme = "anthropic"
model_id = "reviewer-model"

[engine]
instruction = "role.reviewer"
language = "Reviewerish"
max_tokens = 3333
"#;

    #[test]
    fn spawn_config_inherits_inline_spawner_model() {
        let model = ModelManifest {
            scheme: Some(SchemeKind::Anthropic),
            base_url: Some("https://example.test".into()),
            model_id: Some("claude-sonnet-4".into()),
            auth: Some(AuthRef::ApiKey {
                file: Some(PathBuf::from("/etc/keys/anthropic")),
            }),
            ..Default::default()
        };

        let config_json = build_spawn_config_json("child", "default", &[], &model, false).unwrap();
        let parsed: WorkerManifestConfig = serde_json::from_str(&config_json).unwrap();

        assert_eq!(parsed.model.scheme, Some(SchemeKind::Anthropic));
        assert_eq!(parsed.model.model_id.as_deref(), Some("claude-sonnet-4"));
        assert_eq!(
            parsed.model.base_url.as_deref(),
            Some("https://example.test")
        );
        let file = match parsed.model.auth {
            Some(AuthRef::ApiKey { file, .. }) => file,
            _ => panic!("expected ApiKey"),
        };
        assert_eq!(file.as_deref(), Some(Path::new("/etc/keys/anthropic")));
    }

    #[test]
    fn spawn_config_inherits_ref_spawner_model() {
        let model = ModelManifest {
            ref_: Some("anthropic/claude-sonnet-4-6".into()),
            ..Default::default()
        };
        let config_json = build_spawn_config_json("child", "default", &[], &model, false).unwrap();
        let parsed: WorkerManifestConfig = serde_json::from_str(&config_json).unwrap();
        assert_eq!(
            parsed.model.ref_.as_deref(),
            Some("anthropic/claude-sonnet-4-6")
        );
    }

    #[test]
    fn spawn_config_preserves_record_event_trace_when_enabled() {
        let model = ModelManifest {
            ref_: Some("anthropic/claude-sonnet-4-6".into()),
            ..Default::default()
        };
        let scope = vec![ScopeRule {
            target: PathBuf::from("/tmp/child"),
            permission: Permission::Read,
            recursive: true,
            symlink_policy: Default::default(),
        }];

        let config_json =
            build_spawn_config_json("child", "default", &scope, &model, true).unwrap();
        let parsed: WorkerManifestConfig = serde_json::from_str(&config_json).unwrap();
        assert_eq!(
            parsed.session.as_ref().and_then(|s| s.record_event_trace),
            Some(true)
        );

        let manifest: WorkerManifest = WorkerManifestConfig::resolution_defaults()
            .merge(parsed)
            .try_into()
            .unwrap();
        assert!(manifest.session.record_event_trace);
    }

    #[test]
    fn spawn_config_omits_record_event_trace_when_disabled() {
        let model = ModelManifest {
            ref_: Some("anthropic/claude-sonnet-4-6".into()),
            ..Default::default()
        };
        let config_json = build_spawn_config_json("child", "default", &[], &model, false).unwrap();
        let parsed: WorkerManifestConfig = serde_json::from_str(&config_json).unwrap();

        assert!(parsed.session.is_none());
    }

    #[test]
    fn explicit_default_profile_resolves_effective_registry_default() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("project");
        let delegated = tmp.path().join("delegated");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&delegated).unwrap();
        let available = write_project_profile_registry(
            &project,
            Some("reviewer"),
            &[
                ("coder", "coder.toml", CODER_PROFILE),
                ("reviewer", "reviewer.toml", REVIEWER_PROFILE),
            ],
        );
        let parent = parent_manifest(&project, None);
        let scope = vec![abs_rule(&delegated, Permission::Read)];

        let config = child_config_from_profile(
            &parent,
            &available,
            &project,
            "child-default",
            None,
            &scope,
            parse_spawn_profile_selector(Some("default")).unwrap(),
        );

        assert_eq!(config.worker.name.as_deref(), Some("child-default"));
        assert_eq!(config.model.model_id.as_deref(), Some("reviewer-model"));
        assert_eq!(config.engine.instruction.as_deref(), Some("role.reviewer"));
        assert_eq!(config.engine.language.as_deref(), Some("Reviewerish"));
        assert_eq!(config.scope.allow, scope);
        assert!(config.scope.deny.is_empty());
    }

    #[test]
    fn source_qualified_profile_role_config_reaches_spawn_config() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("project");
        let delegated = tmp.path().join("delegated");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&delegated).unwrap();
        let available = write_project_profile_registry(
            &project,
            Some("coder"),
            &[
                ("coder", "coder.toml", CODER_PROFILE),
                ("reviewer", "reviewer.toml", REVIEWER_PROFILE),
            ],
        );
        let parent = parent_manifest(&project, None);
        let scope = vec![abs_rule(&delegated, Permission::Write)];

        let config = child_config_from_profile(
            &parent,
            &available,
            &project,
            "review-child",
            None,
            &scope,
            SpawnProfileSelector::Registry(ProfileSelector::source_named(
                ProfileRegistrySource::Project,
                "reviewer",
            )),
        );

        assert_eq!(config.worker.name.as_deref(), Some("review-child"));
        assert_eq!(config.model.model_id.as_deref(), Some("reviewer-model"));
        assert_eq!(config.engine.instruction.as_deref(), Some("role.reviewer"));
        assert_eq!(config.engine.language.as_deref(), Some("Reviewerish"));
        assert_eq!(config.engine.max_tokens, Some(3333));
        assert_eq!(config.scope.allow, scope);
        assert!(config.scope.deny.is_empty());
    }

    #[test]
    fn omitted_profile_inherits_parent_ticket_features_instead_of_registry_default() {
        let tmp = TempDir::new().unwrap();
        let mut parent = parent_manifest(tmp.path(), None);
        let scope = vec![abs_rule(tmp.path(), Permission::Read)];
        let available = AvailableProfiles {
            registry: Some(
                ProfileDiscovery::with_sources(None, None)
                    .discover()
                    .unwrap(),
            ),
            diagnostic: None,
        };
        let input: SubWorkerSpawnInput = serde_json::from_value(serde_json::json!({
            "name": "child", "task": "inspect", "scope": []
        }))
        .unwrap();
        for enabled in [false, true] {
            parent.feature.ticket.enabled = enabled;
            parent.feature.ticket.thread = enabled;
            let config = child_config_from_profile(
                &parent,
                &available,
                tmp.path(),
                "child",
                None,
                &scope,
                parse_spawn_profile_selector(input.profile.as_deref()).unwrap(),
            );
            assert_eq!(config.model.model_id.as_deref(), Some("parent-model"));
            assert_eq!(config.engine.language.as_deref(), Some("Parentish"));
            let ticket = config.feature.ticket.unwrap();
            assert_eq!(ticket.enabled, Some(enabled));
            assert_eq!(ticket.thread, Some(enabled));
            assert_eq!(config.scope.allow, scope);
        }
    }

    #[test]
    fn inherit_copies_reusable_parent_fields_and_replaces_runtime_authority() {
        let tmp = TempDir::new().unwrap();
        let parent_root = tmp.path().join("parent-root");
        let parent_deny = parent_root.join("secret");
        let delegated = tmp.path().join("delegated");
        std::fs::create_dir_all(&parent_deny).unwrap();
        std::fs::create_dir_all(&delegated).unwrap();
        let mut parent = parent_manifest(&parent_root, Some(&parent_deny));
        parent.worker.mode = manifest::WorkerMode::Wip;
        let scope = vec![abs_rule(&delegated, Permission::Read)];
        let available = AvailableProfiles {
            registry: None,
            diagnostic: None,
        };

        let config = child_config_from_profile(
            &parent,
            &available,
            tmp.path(),
            "inherited-child",
            None,
            &scope,
            SpawnProfileSelector::Inherit,
        );

        assert_eq!(config.worker.name.as_deref(), Some("inherited-child"));
        assert_eq!(config.worker.mode, Some(manifest::WorkerMode::Wip));
        assert_eq!(config.model.model_id.as_deref(), Some("parent-model"));
        assert_eq!(config.engine.instruction.as_deref(), Some("default"));
        assert_eq!(config.engine.language.as_deref(), Some("Parentish"));
        assert_eq!(config.engine.max_tokens, Some(1234));
        assert_eq!(
            config.engine.stop_sequences.as_deref(),
            Some(&["STOP".to_string()][..])
        );
        assert_eq!(
            config.session.as_ref().and_then(|s| s.record_event_trace),
            Some(true)
        );
        assert_eq!(config.scope.allow, scope);
        assert!(config.scope.deny.is_empty());
    }

    #[test]
    fn instruction_override_changes_only_worker_instruction() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("project");
        let delegated = tmp.path().join("delegated");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&delegated).unwrap();
        let available = write_project_profile_registry(
            &project,
            Some("reviewer"),
            &[("reviewer", "reviewer.toml", REVIEWER_PROFILE)],
        );
        let parent = parent_manifest(&project, None);
        let scope = vec![abs_rule(&delegated, Permission::Write)];

        let config = child_config_from_profile(
            &parent,
            &available,
            &project,
            "override-child",
            Some("role.reviewer"),
            &scope,
            SpawnProfileSelector::Default,
        );

        assert_eq!(config.engine.instruction.as_deref(), Some("role.reviewer"));
        assert_eq!(config.model.model_id.as_deref(), Some("reviewer-model"));
        assert_eq!(config.engine.language.as_deref(), Some("Reviewerish"));
        assert_eq!(config.engine.max_tokens, Some(3333));
        assert_eq!(config.scope.allow, scope);
    }

    #[test]
    fn profile_and_inherited_scope_are_replaced_by_delegated_scope() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("project");
        let delegated = tmp.path().join("delegated");
        let parent_root = tmp.path().join("parent-root");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&delegated).unwrap();
        std::fs::create_dir_all(&parent_root).unwrap();
        let available = write_project_profile_registry(
            &project,
            Some("reviewer"),
            &[("reviewer", "reviewer.toml", REVIEWER_PROFILE)],
        );
        let mut parent = parent_manifest(&parent_root, Some(&parent_root.join("deny")));
        parent.engine.tool_call_dispatch = manifest::ToolCallDispatchMode::AfterResponse;
        let scope = vec![abs_rule(&delegated, Permission::Read)];

        let profile_config = child_config_from_profile(
            &parent,
            &available,
            &project,
            "profile-child",
            None,
            &scope,
            SpawnProfileSelector::Default,
        );
        let inherit_config = child_config_from_profile(
            &parent,
            &available,
            &project,
            "inherit-child",
            None,
            &scope,
            SpawnProfileSelector::Inherit,
        );

        assert_eq!(
            inherit_config.engine.tool_call_dispatch,
            Some(manifest::ToolCallDispatchMode::AfterResponse)
        );
        for config in [profile_config, inherit_config] {
            assert_eq!(config.scope.allow, scope);
            assert!(config.scope.deny.is_empty());
            assert!(!config.scope.allow.iter().any(|rule| rule.target == project));
            assert!(
                !config
                    .scope
                    .allow
                    .iter()
                    .any(|rule| rule.target == parent_root)
            );
        }
    }

    #[test]
    fn invalid_and_ambiguous_diagnostics_include_available_selectors() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let available = write_project_profile_registry(
            &project,
            None,
            &[("coder", "coder.toml", CODER_PROFILE)],
        );
        let parent = parent_manifest(&project, None);
        let scope = vec![abs_rule(&project, Permission::Read)];

        let invalid = parse_spawn_profile_selector(Some("./reviewer.toml"))
            .map_err(|msg| format!("{msg}{}", available.error_suffix()))
            .unwrap_err();
        assert!(invalid.contains("Use `default`, `inherit`"));
        assert!(invalid.contains("`project:coder`"));

        let default_config: serde_json::Value = serde_json::from_str(
            &build_spawn_config_json_for_profile(
                &parent,
                &available,
                &project,
                "child",
                None,
                &scope,
                SpawnProfileSelector::Default,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(default_config["feature"]["sub_worker"]["enabled"], true);
        assert_eq!(default_config["feature"]["ticket"]["enabled"], false);

        let user_config = tmp.path().join("user-profiles.toml");
        std::fs::write(&user_config, "[profile]\ncoder = \"user-coder.toml\"\n").unwrap();
        let project_config = project.join("explicit-project-profiles.toml");
        let ambiguous = AvailableProfiles {
            registry: Some(
                ProfileDiscovery::with_sources(Some(user_config), Some(project_config))
                    .discover()
                    .unwrap(),
            ),
            diagnostic: None,
        };
        let ambiguous_error = build_spawn_config_json_for_profile(
            &parent,
            &ambiguous,
            &project,
            "child",
            None,
            &scope,
            SpawnProfileSelector::Registry(ProfileSelector::named("coder")),
        )
        .unwrap_err();
        assert!(ambiguous_error.contains("ambiguous"), "{ambiguous_error}");
        assert!(ambiguous_error.contains("user:coder"));
        assert!(ambiguous_error.contains("project:coder"));
        assert!(ambiguous_error.contains("Use `default`, `inherit`"));
    }

    #[test]
    fn spawn_profile_selector_rejects_path_like_values() {
        for raw in [
            "./reviewer.toml",
            "path:./reviewer.toml",
            "/tmp/reviewer.toml",
            "legacy.nix",
        ] {
            let err = parse_spawn_profile_selector(Some(raw)).unwrap_err();
            assert!(err.contains("registry selectors only"), "{raw}: {err}");
        }
    }

    #[test]
    fn spawn_profile_selector_accepts_default_inherit_and_registry() {
        for raw in [None, Some(""), Some("  "), Some("inherit")] {
            assert_eq!(
                parse_spawn_profile_selector(raw).unwrap(),
                SpawnProfileSelector::Inherit
            );
        }
        assert_eq!(
            parse_spawn_profile_selector(Some("default")).unwrap(),
            SpawnProfileSelector::Default
        );
        assert_eq!(
            parse_spawn_profile_selector(Some("project:reviewer")).unwrap(),
            SpawnProfileSelector::Registry(ProfileSelector::source_named(
                ProfileRegistrySource::Project,
                "reviewer"
            ))
        );
        assert_eq!(
            parse_spawn_profile_selector(Some("coder")).unwrap(),
            SpawnProfileSelector::Registry(ProfileSelector::named("coder"))
        );
    }
}
