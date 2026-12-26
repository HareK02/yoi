//! Core model selection. A string changes only the reference; an explicit pair
//! replaces both fields. Null means provider default, not the effort "none" or
//! a signed token budget. The checkpoint pins execution even if catalogs change.
use super::*;
use agen::llm_client::{RequestConfig, capability::ReasoningSupport};
use agen::providers::model_list::ModelListEntry;
use manifest::model_catalog::{ModelEntry, ProviderEntry};
use manifest::{ModelManifest, ReasoningControl, SchemeKind, model_catalog};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, RwLock};

const KEY: &str = "core.model";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    #[serde(rename = "ref")]
    pub(super) reference: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(super) reasoning: Option<ReasoningControl>,
}

impl Selection {
    pub(super) fn decode(value: &Value) -> Result<Self, String> {
        if !value.is_object() {
            return Err("expected a model selection object".into());
        }
        serde_json::from_value(value.clone()).map_err(|_| "expected {ref, reasoning}".into())
    }
}

#[derive(Serialize)]
pub(super) struct Constraints {
    pub(super) efforts: &'static [&'static str],
    pub(super) budget_tokens: bool,
}

// Intersect the resolved capability with agen's actual wire projections.
// Fixed efforts in increasing order, based on the model pages at
// https://developers.openai.com/api/docs/models/<model-id>. Use the common
// Codex levels for Spark, and the conservative ReasoningSupport::Effort
// contract for custom endpoints; never infer a level from a family prefix.
pub(super) fn constraints(model: &ModelManifest) -> Constraints {
    use ReasoningSupport::*;
    use SchemeKind::*;
    let support = model.capability.as_ref().and_then(|cap| cap.reasoning);
    let efforts: &'static [&'static str] = match (model.scheme, support) {
        (Some(OpenaiChat | OpenaiResponses), Some(Effort | Both)) => {
            match model.model_id.as_deref().unwrap_or_default() {
                "gpt-6.3-astra" | "gpt-6-astra" | "gpt-6.1-sol" => {
                    &["low", "medium", "high", "xhigh", "max"]
                }
                "gpt-6-luna" | "gpt-5.6-sol" | "gpt-5.6-luna" => {
                    &["none", "low", "medium", "high", "xhigh", "max"]
                }
                "gpt-5.4" | "gpt-5.4-mini" => &["none", "low", "medium", "high", "xhigh"],
                "gpt-5.5" | "gpt-5.3-codex-spark" => &["low", "medium", "high", "xhigh"],
                _ => &["low", "medium", "high"],
            }
        }
        _ => &[],
    };
    Constraints {
        efforts,
        budget_tokens: matches!(
            (model.scheme, support),
            (Some(Anthropic | Gemini), Some(BudgetTokens | Both))
        ),
    }
}

#[derive(Serialize, Deserialize)]
struct ProfileModel {
    reference: String,
    model: ModelManifest,
}

/// One candidate in the shared model catalog.
///
/// Static entries come from the resolved provider/model catalogs. Dynamic
/// entries were fetched from a provider's declared model-list endpoint and
/// resolved through the provider defaults only (no inferred capabilities).
#[derive(Clone)]
pub(super) struct CatalogModel {
    manifest: ModelManifest,
    display_name: Option<String>,
    dynamic: bool,
}

impl CatalogModel {
    #[cfg(test)]
    fn pinned(manifest: ModelManifest) -> Self {
        Self {
            manifest,
            display_name: None,
            dynamic: false,
        }
    }
}

/// Outcome of the latest model-list refresh for one provider.
///
/// Absence from the status map means the provider declares no list source
/// (or no refresh has run yet); such providers are never contacted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ProviderListState {
    /// Declares a list source; no refresh has completed yet.
    Idle,
    /// Declares no list source; never contacted.
    Disabled,
    Loading,
    Ok {
        count: usize,
    },
    Empty,
    Error {
        message: String,
    },
}

fn provider_list_state_json(state: &ProviderListState) -> Value {
    match state {
        ProviderListState::Idle => json!({"state": "idle"}),
        ProviderListState::Disabled => json!({"state": "disabled"}),
        ProviderListState::Loading => json!({"state": "loading"}),
        ProviderListState::Empty => json!({"state": "empty"}),
        ProviderListState::Ok { count } => json!({"state": "ok", "count": count}),
        ProviderListState::Error { message } => {
            json!({"state": "error", "message": message})
        }
    }
}

/// Shared, mutable candidate catalog behind `core.model`.
///
/// The owner, `descriptor()` factories, and any spawned refresh task share
/// this handle, so a completed refresh is visible to the next `ConfigList`
/// without rebuilding the owner or touching the live execution snapshot
/// (`worker.manifest.model`).
#[derive(Clone)]
pub(super) struct ModelCatalogHandle {
    models: Arc<RwLock<BTreeMap<String, CatalogModel>>>,
    status: Arc<RwLock<BTreeMap<String, ProviderListState>>>,
    refreshing: Arc<AtomicBool>,
}

struct RefreshPermit(Arc<AtomicBool>);

impl Drop for RefreshPermit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl ModelCatalogHandle {
    fn new(models: BTreeMap<String, CatalogModel>) -> Self {
        Self {
            models: Arc::new(RwLock::new(models)),
            status: Arc::new(RwLock::new(BTreeMap::new())),
            refreshing: Arc::new(AtomicBool::new(false)),
        }
    }

    fn try_begin_refresh(&self) -> Option<RefreshPermit> {
        self.refreshing
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Acquire)
            .ok()
            .map(|_| RefreshPermit(self.refreshing.clone()))
    }

    fn set_status(&self, provider: &str, state: ProviderListState) {
        self.status
            .write()
            .unwrap()
            .insert(provider.to_string(), state);
    }

    /// Snapshot of per-provider refresh outcomes, keyed by provider id.
    pub(super) fn status_snapshot(&self) -> BTreeMap<String, ProviderListState> {
        self.status.read().unwrap().clone()
    }

    /// Fire-and-forget refresh on the current Tokio runtime. Best effort:
    /// outside a runtime (or while a refresh is already running) no fetch is
    /// started and the static catalog remains fully usable. Loading states
    /// are recorded synchronously before spawning, so the `Listed` reply to
    /// a refresh request already reports the providers being fetched.
    pub(super) fn spawn_refresh(&self, protected: Vec<String>) {
        let Ok(providers) = model_catalog::load_providers() else {
            return;
        };
        let Ok(static_models) = model_catalog::load_models() else {
            return;
        };
        let configured: Vec<&ProviderEntry> = providers
            .iter()
            .filter(|provider| provider.model_list.is_some())
            .collect();
        for provider in &configured {
            self.set_status(&provider.id, ProviderListState::Loading);
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            for provider in configured {
                self.set_status(&provider.id, ProviderListState::Idle);
            }
            return;
        };
        let catalog = self.clone();
        handle.spawn(async move {
            catalog
                .refresh_with_catalogs(&providers, &static_models, &protected)
                .await;
        });
    }

    /// Refresh every provider that declares a model-list source, using the
    /// on-disk catalogs. Providers without a source produce zero network
    /// activity. Failures are recorded per provider and leave previously
    /// merged dynamic entries untouched.
    pub(super) async fn refresh_from_disk(
        &self,
        protected: &[String],
    ) -> BTreeMap<String, ProviderListState> {
        let providers = match model_catalog::load_providers() {
            Ok(providers) => providers,
            Err(error) => {
                tracing::warn!("model list refresh skipped; provider catalog unavailable: {error}");
                return self.status_snapshot();
            }
        };
        let static_models = match model_catalog::load_models() {
            Ok(models) => models,
            Err(error) => {
                tracing::warn!("model list refresh skipped; model catalog unavailable: {error}");
                return self.status_snapshot();
            }
        };
        self.refresh_with_catalogs(&providers, &static_models, protected)
            .await
    }

    /// Refresh using in-memory catalogs (also the test entry point).
    pub(super) async fn refresh_with_catalogs(
        &self,
        providers: &[ProviderEntry],
        static_models: &[ModelEntry],
        protected: &[String],
    ) -> BTreeMap<String, ProviderListState> {
        let Some(_permit) = self.try_begin_refresh() else {
            return self.status_snapshot();
        };
        for provider in providers.iter().filter(|p| p.model_list.is_some()) {
            self.set_status(&provider.id, ProviderListState::Loading);
            let state = match crate::model_client::fetch_provider_model_list(provider).await {
                Ok(entries) => self.merge_provider_list(
                    provider,
                    &entries,
                    providers,
                    static_models,
                    protected,
                ),
                Err(error) => ProviderListState::Error {
                    message: crate::model_client::model_list_error_message(&error),
                },
            };
            self.set_status(&provider.id, state);
        }
        self.status_snapshot()
    }

    /// Merge one provider's fetched entries into the shared catalog.
    ///
    /// Invariants: static catalog entries always win collisions and are
    /// never replaced or removed; dynamic entries absent from the new list
    /// are removed except `protected` references (effective/pending
    /// selections), which stay resolvable. The live `worker.manifest.model`
    /// snapshot is never touched here.
    fn merge_provider_list(
        &self,
        provider: &ProviderEntry,
        entries: &[ModelListEntry],
        providers: &[ProviderEntry],
        static_models: &[ModelEntry],
        protected: &[String],
    ) -> ProviderListState {
        let prefix = format!("{}/", provider.id);
        let mut resolved: Vec<(String, CatalogModel)> = Vec::new();
        let mut fetched_refs: BTreeSet<String> = BTreeSet::new();
        for entry in entries {
            let reference = format!("{}/{}", provider.id, entry.id);
            // Static catalog wins: never add a dynamic shadow for a known id.
            if static_models
                .iter()
                .any(|model| model.provider == provider.id && model.id == entry.id)
            {
                continue;
            }
            fetched_refs.insert(reference.clone());
            let manifest = ModelManifest {
                ref_: Some(reference.clone()),
                ..Default::default()
            };
            if let Ok(config) =
                model_catalog::resolve_with_catalogs(&manifest, providers, static_models)
            {
                resolved.push((
                    reference,
                    CatalogModel {
                        manifest: crate::model_client::resolved_model_snapshot(&config),
                        display_name: entry.display_name.clone(),
                        dynamic: true,
                    },
                ));
            }
        }
        let protected: BTreeSet<&str> = protected.iter().map(String::as_str).collect();
        let mut models = self.models.write().unwrap();
        let stale: Vec<String> = models
            .iter()
            .filter(|(reference, catalog)| {
                catalog.dynamic
                    && reference.starts_with(&prefix)
                    && !fetched_refs.contains(*reference)
                    && !protected.contains(reference.as_str())
            })
            .map(|(reference, _)| reference.clone())
            .collect();
        for reference in stale {
            models.remove(&reference);
        }
        for (reference, catalog) in resolved {
            // Pinned/static bindings (initial model, saved Profile model)
            // keep their snapshot even if the same id is listed dynamically.
            if matches!(models.get(&reference), Some(existing) if !existing.dynamic) {
                continue;
            }
            models.insert(reference, catalog);
        }
        if entries.is_empty() {
            ProviderListState::Empty
        } else {
            ProviderListState::Ok {
                count: entries.len(),
            }
        }
    }
}

pub(super) struct MainModelOwner {
    profile_reference: String,
    initial: Selection,
    catalog: ModelCatalogHandle,
    /// Last client-switch exclusion boundary (`reasoning_exclusion` in
    /// recovery). Kept here because pending application holds the
    /// configuration journal lock while calling `prepare`.
    reasoning_boundary: Mutex<Option<Option<String>>>,
}

impl MainModelOwner {
    /// Test constructor wrapping plain manifests as static catalog entries.
    /// Production construction goes through `install_model_configuration`,
    /// which preserves catalog display names via [`Self::new_with_catalog`].
    #[cfg(test)]
    pub(super) fn new(
        reference: String,
        model: ModelManifest,
        models: BTreeMap<String, ModelManifest>,
    ) -> Self {
        let catalog_models = models
            .into_iter()
            .map(|(reference, manifest)| (reference, CatalogModel::pinned(manifest)))
            .collect();
        Self::new_with_catalog(reference, model, catalog_models)
    }

    pub(super) fn new_with_catalog(
        reference: String,
        model: ModelManifest,
        mut models: BTreeMap<String, CatalogModel>,
    ) -> Self {
        let initial = Selection {
            reference: reference.clone(),
            reasoning: model.reasoning.clone(),
        };
        // The pinned initial snapshot replaces any catalog snapshot for the
        // same reference (it may carry Profile overrides), but its catalog
        // display label is preserved when one exists.
        let display_name = models.get(&reference).and_then(|c| c.display_name.clone());
        models.insert(
            reference,
            CatalogModel {
                manifest: model,
                display_name,
                dynamic: false,
            },
        );
        Self {
            profile_reference: initial.reference.clone(),
            initial,
            catalog: ModelCatalogHandle::new(models),
            reasoning_boundary: Mutex::new(None),
        }
    }

    // While another model is effective, its checkpoint cannot reconstruct
    // the original Profile overrides. Keep that one extra binding, not the
    // entire catalog. When returning, the effective pin suffices again.
    fn recovery(
        &self,
        reference: &str,
        model: &ModelManifest,
        reasoning_boundary: &Option<Option<String>>,
    ) -> Value {
        let mut saved = json!({"reference":reference, "model":model});
        if let Some(through_entry_id) = reasoning_boundary {
            saved["reasoning_exclusion"] = json!({"through_entry_id": through_entry_id});
        }
        if reference != self.profile_reference {
            let profile_model = self
                .catalog
                .models
                .read()
                .unwrap()
                .get(&self.profile_reference)
                .expect("profile model retained in catalog")
                .manifest
                .clone();
            saved["profile_model"] = json!(ProfileModel {
                reference: self.profile_reference.clone(),
                model: profile_model,
            });
        }
        saved
    }

    fn check(&self, value: &Selection) -> Result<(), String> {
        let models = self.catalog.models.read().unwrap();
        let model = models
            .get(&value.reference)
            .map(|catalog| &catalog.manifest)
            .ok_or("model is not in the Runtime catalog")?;
        let limits = constraints(model);
        let supported = match &value.reasoning {
            None => true,
            Some(ReasoningControl::BudgetTokens(_)) => limits.budget_tokens,
            Some(ReasoningControl::Effort(level)) => limits.efforts.contains(&level.as_str()),
        };
        supported
            .then_some(())
            .ok_or_else(|| "unsupported reasoning for selected model".into())
    }

    fn switch(&self, reference: &str, mut current: Selection) -> Selection {
        current.reference = reference.into();
        if self.check(&current).is_err() {
            current.reasoning = None;
        }
        current
    }
}

/// Switch-time provider-bound reasoning exclusion recorded in recovery.
/// Outer `None`: no client switch was recorded (fresh or legacy
/// checkpoint). Inner `None`: the switch happened with an empty history,
/// so nothing is excluded.
fn reasoning_exclusion(recovery: &Value) -> Option<Option<String>> {
    recovery.get("reasoning_exclusion").map(|exclusion| {
        exclusion
            .get("through_entry_id")
            .and_then(Value::as_str)
            .map(|entry_id| entry_id.to_string())
    })
}

/// History length up to which provider-bound reasoning is excluded after
/// restore: one past the recorded boundary entry. A missing marker
/// (compacted away) falls back to the whole restored history — dropping
/// the current client's reasoning only loses continuity, while keeping
/// the previous client's would send it cross-model.
fn reasoning_exclusion_boundary<St: Store + Clone + Send + Sync + 'static>(
    worker: &Worker<Box<dyn LlmClient>, St>,
    through_entry_id: Option<&str>,
) -> usize {
    match through_entry_id {
        None => 0,
        Some(entry_id) => worker
            .session
            .history()
            .entries()
            .iter()
            .position(|entry| entry.annotation.entry_id.0 == entry_id)
            .map_or_else(|| worker.session.history().len(), |index| index + 1),
    }
}

/// Drop provider-bound reasoning from the first `boundary` in-memory
/// history entries. The durable append-only log is never rewritten;
/// restore re-derives the same exclusion from the recorded boundary.
fn drop_provider_bound_reasoning_through<St: Store + Clone + Send + Sync + 'static>(
    worker: &mut Worker<Box<dyn LlmClient>, St>,
    boundary: usize,
) {
    if boundary == 0 {
        return;
    }
    let history = worker.session.history_mut();
    let retained: Vec<_> = history
        .entries()
        .iter()
        .enumerate()
        .filter(|(index, entry)| *index >= boundary || !entry.item.is_opaque_or_signed_reasoning())
        .map(|(_, entry)| entry.clone())
        .collect();
    history.replace_entries(retained);
}

impl<St: Store + Clone + Send + Sync + 'static> TypedConfigOwner<Box<dyn LlmClient>, St>
    for MainModelOwner
{
    type Value = Selection;
    fn descriptor(&self) -> protocol::ConfigDescriptor {
        protocol::ConfigDescriptor {
            key: KEY.into(),
            owner: "core".into(),
            writable: true,
            value_schema: json!({"oneOf": [
                {"type": "string"},
                {"type":"object", "required":["ref","reasoning"], "additionalProperties":false,
                 "properties":{
                     "ref":{"type":"string"},
                     "reasoning":{"oneOf":[
                         {"type":"null"}, {"type":"string"},
                         {"type":"integer","minimum":i32::MIN,"maximum":i32::MAX}
                     ]}
                 }}
            ]}),
            apply_at: protocol::ConfigApplyAt::RunBoundary,
            choices: self
                .catalog
                .models
                .read()
                .unwrap()
                .iter()
                .map(|(reference, catalog)| {
                    let mut metadata = serde_json::to_value(constraints(&catalog.manifest))
                        .unwrap_or_else(|_| json!({}));
                    if catalog.dynamic {
                        metadata["dynamic"] = json!(true);
                    }
                    protocol::ConfigChoice {
                        label: catalog
                            .display_name
                            .clone()
                            .unwrap_or_else(|| reference.clone()),
                        value: json!(reference),
                        metadata: Some(metadata),
                    }
                })
                .collect(),
            metadata: {
                let status = self.catalog.status_snapshot();
                (!status.is_empty()).then(|| {
                    json!({
                        "model_lists": status
                            .iter()
                            .map(|(provider, state)| (provider.clone(), provider_list_state_json(state)))
                            .collect::<BTreeMap<_, _>>()
                    })
                })
            },
        }
    }
    fn initial_value(&self) -> Selection {
        self.initial.clone()
    }
    fn validate(&self, value: &Selection) -> Result<(), String> {
        self.check(value)
    }
    fn selection(&self, input: &Value, current: &protocol::ConfigState) -> Result<Value, String> {
        let selected = if let Some(reference) = input.as_str() {
            self.switch(
                reference,
                Selection::decode(current.pending.as_ref().unwrap_or(&current.effective))?,
            )
        } else {
            Selection::decode(input)?
        };
        self.check(&selected)?;
        Ok(json!(selected))
    }
    fn restore(
        &self,
        _worker: &Worker<Box<dyn LlmClient>, St>,
        _value: Selection,
        recovery: &Value,
    ) -> Result<PreparedConfig<Box<dyn LlmClient>, St>, String> {
        // restore_model already installed the pinned pair before client construction.
        // Re-derive the switch-time provider-bound reasoning exclusion in
        // the in-memory history; the append-only log is untouched.
        let exclusion = reasoning_exclusion(recovery);
        *self.reasoning_boundary.lock().unwrap() = exclusion.clone();
        Ok(PreparedConfig {
            recovery: recovery.clone(),
            apply: Box::new(move |worker| {
                if let Some(through_entry_id) = exclusion.as_ref() {
                    let boundary =
                        reasoning_exclusion_boundary(worker, through_entry_id.as_deref());
                    drop_provider_bound_reasoning_through(worker, boundary);
                }
            }),
        })
    }
    fn prepare(
        &self,
        worker: &Worker<Box<dyn LlmClient>, St>,
        value: Selection,
    ) -> Result<PreparedConfig<Box<dyn LlmClient>, St>, String> {
        let mut pinned = self
            .catalog
            .models
            .read()
            .unwrap()
            .get(&value.reference)
            .map(|catalog| catalog.manifest.clone())
            .ok_or("model catalog selection unavailable")?;
        pinned.reasoning = value.reasoning;
        // Opaque reasoning is bound to the existing client. An effort edit
        // transfers no history and must not rebuild or reauthenticate it.
        // Compare the entire pinned endpoint, not just the public reference.
        let mut current = worker.manifest.model.clone();
        current.reasoning = pinned.reasoning.clone();
        let replacement = if current == pinned {
            None
        } else {
            let resolved = crate::model_client::resolve_execution_model(&pinned)
                .map_err(|_| "model resolution failed")?;
            let client = crate::model_client::build_client_from_config(&resolved)
                .map_err(|_| "model client/credential preparation failed")?;
            worker
                .engine()
                .validate_client_change(&client, worker.session.history())?;
            Some(client)
        };
        // The recovery checkpoint commits before apply runs, and pending
        // application prepares and applies back-to-back, so the history
        // seen here is the history apply filters. A client switch records
        // the last pre-switch entry as the exclusion boundary; an
        // effort-only edit keeps the client and carries the earlier
        // boundary forward.
        let reasoning_boundary = if replacement.is_some() {
            let boundary = Some(
                worker
                    .session
                    .history()
                    .entries()
                    .last()
                    .map(|entry| entry.annotation.entry_id.0.clone()),
            );
            *self.reasoning_boundary.lock().unwrap() = boundary.clone();
            boundary
        } else {
            // Effort-only edits keep the client (and its reasoning);
            // carry the boundary recorded by the last client switch so
            // restore still excludes that switch's predecessors.
            self.reasoning_boundary.lock().unwrap().clone()
        };
        let switches_client = replacement.is_some();
        let mut config = worker.engine().request_config().clone();
        config.reasoning = pinned.reasoning.clone();
        Ok(PreparedConfig {
            recovery: self.recovery(&value.reference, &pinned, &reasoning_boundary),
            apply: Box::new(move |worker| {
                if let Some(client) = replacement {
                    worker.engine_mut().replace_client(client);
                }
                if switches_client {
                    // The durable switch record has committed above this
                    // boundary; drop the old client's provider-bound
                    // reasoning from in-memory history only. The
                    // append-only log keeps the original items and
                    // restore re-derives the exclusion from the recorded
                    // boundary.
                    drop_provider_bound_reasoning_through(worker, usize::MAX);
                }
                if let Some(service) = worker.following_memory_model.as_ref() {
                    service
                        .refresh_following_model(pinned.clone(), worker.engine().client().clone());
                }
                worker.engine_mut().set_request_config(config);
                worker.usage_history.lock().unwrap().clear();
                worker.manifest.model = pinned;
                worker.apply_prune_from_manifest();
            }),
        })
    }
    fn spawn_model_list_refresh(&self, protected: Vec<String>) {
        self.catalog.spawn_refresh(protected);
    }
    fn refresh_model_lists<'a>(
        &'a self,
        protected: &'a [String],
    ) -> impl std::future::Future<Output = ()> + Send + 'a {
        async move {
            self.catalog.refresh_from_disk(protected).await;
        }
    }
}

impl configuration::SharedConfiguration {
    // Legacy checkpoints pinned the endpoint but left reasoning on the engine.
    // Never replay that old RequestConfig over an applied pair, even for null.
    // Do not rewrite history or idempotency receipts during read conversion.
    pub(crate) fn restore_model(
        &self,
        model: &mut ModelManifest,
        config: &mut RequestConfig,
    ) -> Result<(), String> {
        let journal = self.journal.lock().unwrap();
        let legacy = config.reasoning.clone().or_else(|| model.reasoning.clone());
        match (journal.states.get(KEY), journal.recovery.get(KEY)) {
            (None, None) => model.reasoning = legacy,
            (Some(state), Some(recovery)) => {
                if state.effective.is_string() {
                    *model = serde_json::from_value(recovery.clone())
                        .map_err(|_| "invalid legacy effective model")?;
                    model.reasoning = legacy;
                } else {
                    let effective = Selection::decode(&state.effective)?;
                    let pinned: ModelManifest = serde_json::from_value(recovery["model"].clone())
                        .map_err(|_| "invalid saved effective model")?;
                    if effective.reasoning != pinned.reasoning
                        || recovery["reference"] != effective.reference
                    {
                        return Err("saved model selection disagrees with recovery".into());
                    }
                    *model = pinned;
                }
            }
            // Older sessions restored before the first switch could checkpoint
            // their initial string without pinning an endpoint.
            (Some(state), None)
                if state.effective.is_string()
                    && state.effective.as_str()
                        == model.ref_.as_deref().or(model.model_id.as_deref()) =>
            {
                model.reasoning = legacy
            }
            _ => return Err("incomplete saved model checkpoint".into()),
        }
        config.reasoning = model.reasoning.clone();
        Ok(())
    }
}

/// Resolve every catalog entry to a pinned snapshot without credential
/// lookup. List, validation and preparation resolve from this one view,
/// including explicit inline overrides. The model owner wraps the same
/// snapshots with catalog display names; dynamic entries fetched later
/// join that catalog behind its write lock, with static entries keeping
/// priority in every merge.
fn static_catalog_models()
-> Result<(BTreeMap<String, CatalogModel>, Vec<ProviderEntry>), WorkerError> {
    let unavailable = |_| WorkerError::InvalidState("Runtime model catalog unavailable".into());
    let providers = model_catalog::load_providers().map_err(unavailable)?;
    let entries = model_catalog::load_models().map_err(unavailable)?;
    let mut models: BTreeMap<String, CatalogModel> = BTreeMap::new();
    for entry in &entries {
        let reference = format!("{}/{}", entry.provider, entry.id);
        let model = ModelManifest {
            ref_: Some(reference.clone()),
            ..Default::default()
        };
        if let Ok(config) = model_catalog::resolve_with_catalogs(&model, &providers, &entries) {
            models.insert(
                reference,
                CatalogModel {
                    manifest: crate::model_client::resolved_model_snapshot(&config),
                    display_name: entry.display_name.clone(),
                    dynamic: false,
                },
            );
        }
    }
    Ok((models, providers))
}

/// Plain pinned snapshots for owners that only need resolvable manifests
/// (for example compaction model validation).
pub(super) fn catalog_model_snapshots() -> Result<BTreeMap<String, ModelManifest>, WorkerError> {
    let (models, _) = static_catalog_models()?;
    Ok(models
        .into_iter()
        .map(|(reference, model)| (reference, model.manifest))
        .collect())
}

impl<St: Store + Clone + Send + Sync + 'static> Worker<Box<dyn LlmClient>, St> {
    pub(crate) fn needs_model_checkpoint(&self, entries: &[LogEntry]) -> bool {
        if let Some(saved) = configuration::SharedConfiguration::checkpoint(entries)
            .and_then(|checkpoint| checkpoint["states"].get(KEY))
        {
            return saved["effective"].is_string();
        }
        // Older inline-only sessions have no selection to migrate. Avoid
        // changing their history on activation unless pinning would discard
        // a distinct public reference from the source manifest.
        let journal = self.configuration.journal.lock().unwrap();
        let Some(state) = journal.states.get(KEY) else {
            return false;
        };
        state.effective["ref"].as_str()
            != self
                .manifest
                .model
                .ref_
                .as_deref()
                .or(self.manifest.model.model_id.as_deref())
    }

    pub(crate) fn install_model_configuration(
        &mut self,
        snapshot: Option<&ModelManifest>,
    ) -> Result<(), WorkerError> {
        // Resolve without credential lookup. List, validation and preparation
        // use one shared catalog view, including explicit inline overrides.
        // Dynamic entries fetched later join this same catalog behind the
        // write lock; static entries keep priority in every merge.
        let (models, providers) = static_catalog_models()?;
        let model = &self.manifest.model;
        let initial_model = snapshot.unwrap_or(model).clone();
        let mut journal = self.configuration.journal.lock().unwrap();
        let reasoning_exclusion = journal.recovery.get(KEY).and_then(reasoning_exclusion);
        let profile_model = journal
            .recovery
            .get(KEY)
            .and_then(|saved| saved.get("profile_model"))
            .map(|value| serde_json::from_value::<ProfileModel>(value.clone()))
            .transpose()
            .map_err(|_| WorkerError::InvalidState("invalid saved Profile model".into()))?;
        let state = journal.states.get_mut(KEY);
        let reference = match &state {
            Some(state) => match state.effective.as_str() {
                Some(reference) => reference.into(),
                None => {
                    Selection::decode(&state.effective)
                        .map_err(WorkerError::InvalidState)?
                        .reference
                }
            },
            None => model
                .ref_
                .clone()
                .or_else(|| model.model_id.clone())
                .unwrap_or_default(),
        };
        let mut owner = MainModelOwner::new_with_catalog(reference, initial_model, models);
        *owner.reasoning_boundary.lock().unwrap() = reasoning_exclusion.clone();
        // Seed per-provider list states for the published descriptor.
        // Construction itself performs no network activity: configured
        // providers start Idle until an explicit refresh fetches them.
        for provider in &providers {
            owner.catalog.set_status(
                &provider.id,
                if provider.model_list.is_some() {
                    ProviderListState::Idle
                } else {
                    ProviderListState::Disabled
                },
            );
        }
        if let Some(profile) = profile_model {
            if profile.reference == owner.initial.reference {
                return Err(WorkerError::InvalidState(
                    "duplicate saved model binding".into(),
                ));
            }
            owner.profile_reference = profile.reference.clone();
            let mut catalog = owner.catalog.models.write().unwrap();
            let display_name = catalog
                .get(&profile.reference)
                .and_then(|existing| existing.display_name.clone());
            catalog.insert(
                profile.reference.clone(),
                CatalogModel {
                    manifest: profile.model,
                    display_name,
                    dynamic: false,
                },
            );
        }
        if let Some(state) = state {
            state.effective = json!(owner.initial);
            if let Some(pending) = &state.pending {
                if let Some(reference) = pending.as_str() {
                    state.pending = Some(json!(owner.switch(reference, owner.initial.clone())));
                } else {
                    Selection::decode(pending).map_err(WorkerError::InvalidState)?;
                }
            }
        }
        journal.recovery.insert(
            KEY.into(),
            owner.recovery(
                &owner.initial.reference,
                snapshot.unwrap_or(model),
                &reasoning_exclusion,
            ),
        );
        drop(journal);
        self.register_config_owner(owner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifest::model_catalog::{AuthHint, ModelListFormat, ModelListSource};

    fn providers() -> Vec<ProviderEntry> {
        vec![ProviderEntry {
            id: "fixture".into(),
            display_name: "Fixture".into(),
            scheme: SchemeKind::OpenaiChat,
            base_url: Some("https://fixture.example.invalid/v1".into()),
            auth_hint: AuthHint::None,
            default_capability: None,
            default_context_window: Some(128_000),
            model_list: Some(ModelListSource {
                url: "https://fixture.example.invalid/v1/models".into(),
                format: ModelListFormat::OpenAiModels,
            }),
        }]
    }

    fn static_models() -> Vec<ModelEntry> {
        vec![ModelEntry {
            id: "known".into(),
            provider: "fixture".into(),
            display_name: Some("Known Static".into()),
            capability: None,
            context_window: Some(64_000),
            max_context_window: None,
        }]
    }

    fn snapshot(providers: &[ProviderEntry], models: &[ModelEntry], id: &str) -> ModelManifest {
        let manifest = ModelManifest {
            ref_: Some(format!("fixture/{id}")),
            ..Default::default()
        };
        let config = model_catalog::resolve_with_catalogs(&manifest, providers, models).unwrap();
        crate::model_client::resolved_model_snapshot(&config)
    }

    fn owner() -> MainModelOwner {
        let providers = providers();
        let models = static_models();
        let known = snapshot(&providers, &models, "known");
        MainModelOwner::new_with_catalog(
            "fixture/known".into(),
            known.clone(),
            BTreeMap::from([(
                "fixture/known".into(),
                CatalogModel {
                    manifest: known,
                    display_name: Some("Known Static".into()),
                    dynamic: false,
                },
            )]),
        )
    }

    fn entry(id: &str, display_name: Option<&str>) -> ModelListEntry {
        ModelListEntry {
            id: id.into(),
            display_name: display_name.map(str::to_string),
        }
    }

    fn choice<'a>(
        descriptor: &'a protocol::ConfigDescriptor,
        value: &str,
    ) -> &'a protocol::ConfigChoice {
        descriptor
            .choices
            .iter()
            .find(|choice| choice.value == json!(value))
            .unwrap_or_else(|| panic!("missing choice {value}"))
    }

    #[test]
    fn merge_adds_dynamic_entries_and_static_catalog_wins() {
        let providers = providers();
        let models = static_models();
        let owner = owner();

        let state = owner.catalog.merge_provider_list(
            &providers[0],
            &[
                entry("known", Some("Dynamic Shadow")),
                entry("vendor/model-a", None),
                entry("new-model", Some("New Model")),
            ],
            &providers,
            &models,
            &[],
        );
        assert_eq!(state, ProviderListState::Ok { count: 3 });

        // The owner impl is generic over the concrete client/store pair the
        // Worker uses; inherent descriptor access is exercised through the
        // trait object shape used by registration instead.
        let descriptor = <MainModelOwner as TypedConfigOwner<
            Box<dyn LlmClient>,
            session_store::FsStore,
        >>::descriptor(&owner);

        let known = choice(&descriptor, "fixture/known");
        assert_eq!(known.label, "Known Static");
        assert_eq!(known.metadata.as_ref().unwrap().get("dynamic"), None);

        let slashed = choice(&descriptor, "fixture/vendor/model-a");
        assert_eq!(slashed.label, "fixture/vendor/model-a");
        assert_eq!(slashed.metadata.as_ref().unwrap()["dynamic"], json!(true));

        let dynamic = choice(&descriptor, "fixture/new-model");
        assert_eq!(dynamic.label, "New Model");
        assert_eq!(dynamic.metadata.as_ref().unwrap()["dynamic"], json!(true));

        // Dynamic resolution falls back to provider defaults only.
        let catalog = owner.catalog.models.read().unwrap();
        let merged = &catalog["fixture/new-model"];
        assert!(merged.dynamic);
        assert_eq!(merged.manifest.model_id.as_deref(), Some("new-model"));
        assert_eq!(merged.manifest.context_window, Some(128_000));
        // The snapshot carries the provider's exact route and auth so that
        // preparing this selection builds requests for the right endpoint.
        assert_eq!(merged.manifest.scheme, Some(SchemeKind::OpenaiChat));
        assert_eq!(
            merged.manifest.base_url.as_deref(),
            Some("https://fixture.example.invalid/v1")
        );
        assert_eq!(merged.manifest.auth, Some(manifest::AuthRef::None));
        assert_eq!(
            catalog["fixture/known"].manifest.context_window,
            Some(64_000)
        );

        // A merged dynamic reference is selectable like a static one.
        assert!(
            owner
                .check(&Selection {
                    reference: "fixture/new-model".into(),
                    reasoning: None,
                })
                .is_ok()
        );
    }

    #[test]
    fn merge_removes_stale_dynamic_but_never_protected_selection() {
        let providers = providers();
        let models = static_models();
        let owner = owner();

        owner.catalog.merge_provider_list(
            &providers[0],
            &[entry("a", None), entry("b", None)],
            &providers,
            &models,
            &[],
        );
        // `b` disappears from the list but is the protected selection.
        let state = owner.catalog.merge_provider_list(
            &providers[0],
            &[entry("a", None)],
            &providers,
            &models,
            &["fixture/b".to_string()],
        );
        assert_eq!(state, ProviderListState::Ok { count: 1 });
        assert!(
            owner
                .catalog
                .models
                .read()
                .unwrap()
                .contains_key("fixture/b")
        );

        // Unprotected, the same stale entry is removed by the next merge.
        owner.catalog.merge_provider_list(
            &providers[0],
            &[entry("a", None)],
            &providers,
            &models,
            &[],
        );
        assert!(
            !owner
                .catalog
                .models
                .read()
                .unwrap()
                .contains_key("fixture/b")
        );

        // A valid-but-empty list is Empty, not an error, and still honours
        // protection for the selected reference.
        let state = owner.catalog.merge_provider_list(
            &providers[0],
            &[],
            &providers,
            &models,
            &["fixture/a".to_string()],
        );
        assert_eq!(state, ProviderListState::Empty);
        let catalog = owner.catalog.models.read().unwrap();
        assert!(catalog.contains_key("fixture/a"));
        assert!(catalog.contains_key("fixture/known"));
    }

    #[tokio::test]
    async fn fetch_failure_is_error_state_and_retains_dynamic_entries() {
        let mut providers = providers();
        // Nothing listens on the discard port: connection-refused, fast.
        providers[0].model_list.as_mut().unwrap().url = "http://127.0.0.1:9/v1/models".into();
        let models = static_models();
        let owner = owner();
        owner.catalog.merge_provider_list(
            &providers[0],
            &[entry("a", None)],
            &providers,
            &models,
            &[],
        );

        let status = owner
            .catalog
            .refresh_with_catalogs(&providers, &models, &[])
            .await;
        match &status["fixture"] {
            ProviderListState::Error { message } => {
                assert!(!message.is_empty());
                assert!(!message.contains("fixture.example"), "{message}");
            }
            other => panic!("expected Error state, got {other:?}"),
        }
        assert!(
            owner
                .catalog
                .models
                .read()
                .unwrap()
                .contains_key("fixture/a")
        );
    }

    #[tokio::test]
    async fn providers_without_model_list_are_never_contacted() {
        let mut providers = providers();
        providers[0].model_list = None;
        // A second, unconfigured provider would fail resolution if fetched;
        // refresh must simply skip it (no status row, no error).
        let owner = owner();
        let status = owner
            .catalog
            .refresh_with_catalogs(&providers, &static_models(), &[])
            .await;
        assert!(status.is_empty());
        assert!(owner.catalog.status_snapshot().is_empty());
    }

    #[tokio::test]
    async fn refresh_merges_two_mock_providers_in_declared_formats() {
        use axum::Json;
        use axum::Router;
        use axum::routing::get;

        let app = Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data": [{"id": "vendor/model-a"}]})) }),
            )
            .route(
                "/models",
                get(|| async {
                    Json(json!({"models": [
                        {"slug": "gpt-x", "display_name": "GPT X", "visibility": "list"},
                        {"slug": "gpt-hidden", "display_name": "Hidden", "visibility": "hidden"}
                    ]}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut providers = providers();
        providers[0].model_list.as_mut().unwrap().url = format!("http://{address}/v1/models");
        providers.push(ProviderEntry {
            id: "codex-fixture".into(),
            display_name: "Codex Fixture".into(),
            scheme: SchemeKind::OpenaiResponses,
            base_url: None,
            auth_hint: manifest::model_catalog::AuthHint::None,
            default_capability: None,
            default_context_window: Some(400_000),
            model_list: Some(manifest::model_catalog::ModelListSource {
                url: format!("http://{address}/models"),
                format: manifest::model_catalog::ModelListFormat::SignInWithChatGpt,
            }),
        });
        let models = static_models();
        let owner = owner();

        let status = owner
            .catalog
            .refresh_with_catalogs(&providers, &models, &[])
            .await;
        server.abort();

        assert_eq!(status["fixture"], ProviderListState::Ok { count: 1 });
        assert_eq!(status["codex-fixture"], ProviderListState::Ok { count: 1 });

        let descriptor = <MainModelOwner as TypedConfigOwner<
            Box<dyn LlmClient>,
            session_store::FsStore,
        >>::descriptor(&owner);
        let fetched = choice(&descriptor, "fixture/vendor/model-a");
        assert_eq!(fetched.metadata.as_ref().unwrap()["dynamic"], json!(true));

        // Sign-in-with-ChatGPT: display name shown, slug inferred, hidden excluded.
        let codex = choice(&descriptor, "codex-fixture/gpt-x");
        assert_eq!(codex.label, "GPT X");
        assert_eq!(codex.metadata.as_ref().unwrap()["dynamic"], json!(true));
        assert!(
            !descriptor
                .choices
                .iter()
                .any(|c| c.value == json!("codex-fixture/gpt-hidden"))
        );

        let catalog = owner.catalog.models.read().unwrap();
        let codex_model = &catalog["codex-fixture/gpt-x"];
        assert_eq!(codex_model.manifest.model_id.as_deref(), Some("gpt-x"));
        assert_eq!(
            codex_model.manifest.scheme,
            Some(SchemeKind::OpenaiResponses)
        );
        assert_eq!(codex_model.manifest.context_window, Some(400_000));

        // Descriptor metadata reports both providers.
        let metadata = descriptor.metadata.as_ref().unwrap();
        assert_eq!(metadata["model_lists"]["fixture"]["state"], "ok");
        assert_eq!(metadata["model_lists"]["codex-fixture"]["count"], 1);
    }
}
