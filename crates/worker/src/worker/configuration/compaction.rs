//! Core compaction configuration. The wire value is a patch over the
//! effective configuration: a string changes only the compactor model, an
//! object patches fields, and null disables compaction. The checkpoint pins
//! the resolved configuration (including the compactor model manifest) even
//! if catalogs change.
use super::model::{Selection, catalog_model_snapshots, constraints};
use super::*;
use crate::compact::prune::prune_config_from_compaction;
use manifest::{CompactionConfig, ModelManifest, ReasoningControl};
use serde::Deserialize;
use serde_json::json;

const KEY: &str = "core.compaction";

/// Effective public compaction configuration. `enabled: false` means
/// compaction is not configured and the compaction feature stays inert.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CompactionValue {
    pub(super) enabled: bool,
    pub(super) prune_enabled: bool,
    pub(super) prune_protected_tokens: u64,
    pub(super) prune_min_savings: u64,
    pub(super) threshold: Option<u64>,
    pub(super) request_threshold: Option<u64>,
    pub(super) retained_tokens: u64,
    pub(super) overview_target_tokens: u64,
    pub(super) overview_warning_tokens: u64,
    pub(super) overview_deadline_tokens: u64,
    pub(super) worker_context_max_tokens: u64,
    pub(super) finish_warning_remaining_tokens: u64,
    pub(super) final_reserve_tokens: u64,
    pub(super) worker_max_turns: Option<u32>,
    pub(super) summary_target_tokens: u64,
    pub(super) summary_max_tokens: u64,
    pub(super) auto_read_budget_tokens: u64,
    pub(super) result_context_max_tokens: u64,
    pub(super) model: Option<Selection>,
}

/// Patch accepted on the wire. Absent fields keep the effective values;
/// explicit nulls clear optional fields (thresholds, worker_max_turns,
/// model).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactionPatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    prune_enabled: Option<bool>,
    #[serde(default)]
    prune_protected_tokens: Option<u64>,
    #[serde(default)]
    prune_min_savings: Option<u64>,
    #[serde(default, deserialize_with = "de_patch_option")]
    threshold: Option<Option<u64>>,
    #[serde(default, deserialize_with = "de_patch_option")]
    request_threshold: Option<Option<u64>>,
    #[serde(default)]
    retained_tokens: Option<u64>,
    #[serde(default)]
    overview_target_tokens: Option<u64>,
    #[serde(default)]
    overview_warning_tokens: Option<u64>,
    #[serde(default)]
    overview_deadline_tokens: Option<u64>,
    #[serde(default)]
    worker_context_max_tokens: Option<u64>,
    #[serde(default)]
    finish_warning_remaining_tokens: Option<u64>,
    #[serde(default)]
    final_reserve_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_patch_option")]
    worker_max_turns: Option<Option<u32>>,
    #[serde(default)]
    summary_target_tokens: Option<u64>,
    #[serde(default)]
    summary_max_tokens: Option<u64>,
    #[serde(default)]
    auto_read_budget_tokens: Option<u64>,
    #[serde(default)]
    result_context_max_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_patch_option")]
    model: Option<Option<Selection>>,
}

/// Distinguish an absent patch field (outer `None`) from an explicit null
/// (`Some(None)`, meaning clear) for nullable configuration fields.
fn de_patch_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct PatchOptionVisitor<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for PatchOptionVisitor<T> {
        type Value = Option<Option<T>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a value or null")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            T::deserialize(deserializer).map(Some).map(Some)
        }
    }
    deserializer.deserialize_option(PatchOptionVisitor(std::marker::PhantomData))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProfileBinding {
    reference: String,
    model: ModelManifest,
}

#[derive(Debug, Deserialize)]
struct Recovery {
    config: Option<CompactionConfig>,
    #[serde(default)]
    profile_model: Option<ProfileBinding>,
}

fn default_config() -> CompactionConfig {
    serde_json::from_value(json!({}))
        .expect("empty object deserializes to default compaction config")
}

fn selection_of(model: &ModelManifest) -> Selection {
    Selection {
        reference: model
            .ref_
            .clone()
            .or_else(|| model.model_id.clone())
            .unwrap_or_default(),
        reasoning: model.reasoning.clone(),
    }
}

fn public_value(config: &CompactionConfig, model: Option<Selection>) -> CompactionValue {
    CompactionValue {
        enabled: true,
        prune_enabled: config.prune_enabled,
        prune_protected_tokens: config.prune_protected_tokens,
        prune_min_savings: config.prune_min_savings,
        threshold: config.threshold,
        request_threshold: config.request_threshold,
        retained_tokens: config.retained_tokens,
        overview_target_tokens: config.overview_target_tokens,
        overview_warning_tokens: config.overview_warning_tokens,
        overview_deadline_tokens: config.overview_deadline_tokens,
        worker_context_max_tokens: config.worker_context_max_tokens,
        finish_warning_remaining_tokens: config.finish_warning_remaining_tokens,
        final_reserve_tokens: config.final_reserve_tokens,
        worker_max_turns: config.worker_max_turns,
        summary_target_tokens: config.summary_target_tokens,
        summary_max_tokens: config.summary_max_tokens,
        auto_read_budget_tokens: config.auto_read_budget_tokens,
        result_context_max_tokens: config.result_context_max_tokens,
        model,
    }
}

fn disabled_value() -> CompactionValue {
    let mut value = public_value(&default_config(), None);
    value.enabled = false;
    value
}

impl CompactionValue {
    fn apply_patch(&mut self, patch: CompactionPatch) {
        if let Some(enabled) = patch.enabled {
            self.enabled = enabled;
        }
        if let Some(v) = patch.prune_enabled {
            self.prune_enabled = v;
        }
        if let Some(v) = patch.prune_protected_tokens {
            self.prune_protected_tokens = v;
        }
        if let Some(v) = patch.prune_min_savings {
            self.prune_min_savings = v;
        }
        if let Some(v) = patch.threshold {
            self.threshold = v;
        }
        if let Some(v) = patch.request_threshold {
            self.request_threshold = v;
        }
        if let Some(v) = patch.retained_tokens {
            self.retained_tokens = v;
        }
        if let Some(v) = patch.overview_target_tokens {
            self.overview_target_tokens = v;
        }
        if let Some(v) = patch.overview_warning_tokens {
            self.overview_warning_tokens = v;
        }
        if let Some(v) = patch.overview_deadline_tokens {
            self.overview_deadline_tokens = v;
        }
        if let Some(v) = patch.worker_context_max_tokens {
            self.worker_context_max_tokens = v;
        }
        if let Some(v) = patch.finish_warning_remaining_tokens {
            self.finish_warning_remaining_tokens = v;
        }
        if let Some(v) = patch.final_reserve_tokens {
            self.final_reserve_tokens = v;
        }
        if let Some(v) = patch.worker_max_turns {
            self.worker_max_turns = v;
        }
        if let Some(v) = patch.summary_target_tokens {
            self.summary_target_tokens = v;
        }
        if let Some(v) = patch.summary_max_tokens {
            self.summary_max_tokens = v;
        }
        if let Some(v) = patch.auto_read_budget_tokens {
            self.auto_read_budget_tokens = v;
        }
        if let Some(v) = patch.result_context_max_tokens {
            self.result_context_max_tokens = v;
        }
        if let Some(model) = patch.model {
            self.model = model;
        }
    }
}

pub(super) struct CompactionOwner {
    profile_selection: Option<Selection>,
    profile_model: Option<ModelManifest>,
    models: BTreeMap<String, ModelManifest>,
    initial: CompactionValue,
}

impl CompactionOwner {
    pub(super) fn new(
        manifest_config: Option<&CompactionConfig>,
        mut models: BTreeMap<String, ModelManifest>,
    ) -> Self {
        let profile_model = manifest_config.and_then(|config| config.model.clone());
        let profile_selection = profile_model.as_ref().map(selection_of);
        if let (Some(selection), Some(model)) = (&profile_selection, &profile_model)
            && !selection.reference.is_empty()
        {
            models.insert(selection.reference.clone(), model.clone());
        }
        let initial = match manifest_config {
            Some(config) => public_value(config, profile_selection.clone()),
            None => disabled_value(),
        };
        Self {
            profile_selection,
            profile_model,
            models,
            initial,
        }
    }

    fn initial_recovery(&self) -> Value {
        let config = self.initial.enabled.then(|| self.pinned_config_unchecked());
        json!({"config": config, "profile_model": null})
    }

    /// The manifest-supplied configuration with its model manifest intact.
    fn pinned_config_unchecked(&self) -> CompactionConfig {
        let mut config = CompactionConfig {
            prune_enabled: self.initial.prune_enabled,
            prune_protected_tokens: self.initial.prune_protected_tokens,
            prune_min_savings: self.initial.prune_min_savings,
            threshold: self.initial.threshold,
            request_threshold: self.initial.request_threshold,
            retained_tokens: self.initial.retained_tokens,
            overview_target_tokens: self.initial.overview_target_tokens,
            overview_warning_tokens: self.initial.overview_warning_tokens,
            overview_deadline_tokens: self.initial.overview_deadline_tokens,
            worker_context_max_tokens: self.initial.worker_context_max_tokens,
            finish_warning_remaining_tokens: self.initial.finish_warning_remaining_tokens,
            final_reserve_tokens: self.initial.final_reserve_tokens,
            worker_max_turns: self.initial.worker_max_turns,
            summary_target_tokens: self.initial.summary_target_tokens,
            summary_max_tokens: self.initial.summary_max_tokens,
            auto_read_budget_tokens: self.initial.auto_read_budget_tokens,
            result_context_max_tokens: self.initial.result_context_max_tokens,
            model: self.profile_model.clone(),
        };
        if let Some(selection) = &self.initial.model {
            if let Some(model) = &mut config.model {
                model.reasoning = selection.reasoning.clone();
            }
        }
        config
    }

    fn check(&self, value: &Selection) -> Result<(), String> {
        let model = self
            .models
            .get(&value.reference)
            .ok_or("model is not in the Runtime catalog")?;
        let limits = constraints(model);
        let supported = match &value.reasoning {
            None => true,
            Some(ReasoningControl::BudgetTokens(_)) => limits.budget_tokens,
            Some(ReasoningControl::Effort(level)) => limits.efforts.contains(&level.as_str()),
        };
        supported
            .then_some(())
            .ok_or_else(|| "unsupported reasoning for selected compaction model".to_string())
    }

    fn switch(&self, reference: &str, mut current: Selection) -> Selection {
        current.reference = reference.to_string();
        if self.check(&current).is_err() {
            current.reasoning = None;
        }
        current
    }

    fn pin(&self, value: &CompactionValue) -> Result<Option<CompactionConfig>, String> {
        if !value.enabled {
            return Ok(None);
        }
        let model = match &value.model {
            Some(selection) => {
                let mut pinned = self
                    .models
                    .get(&selection.reference)
                    .ok_or("model is not in the Runtime catalog")?
                    .clone();
                pinned.reasoning = selection.reasoning.clone();
                // Fail at the boundary, not mid-compaction, when the
                // compactor credentials cannot be prepared. The client is
                // rebuilt per compaction attempt; only construction is
                // checked here.
                crate::model_client::build_client(&pinned)
                    .map_err(|_| "compaction model client/credential preparation failed")?;
                Some(pinned)
            }
            None => None,
        };
        Ok(Some(CompactionConfig {
            prune_enabled: value.prune_enabled,
            prune_protected_tokens: value.prune_protected_tokens,
            prune_min_savings: value.prune_min_savings,
            threshold: value.threshold,
            request_threshold: value.request_threshold,
            retained_tokens: value.retained_tokens,
            overview_target_tokens: value.overview_target_tokens,
            overview_warning_tokens: value.overview_warning_tokens,
            overview_deadline_tokens: value.overview_deadline_tokens,
            worker_context_max_tokens: value.worker_context_max_tokens,
            finish_warning_remaining_tokens: value.finish_warning_remaining_tokens,
            final_reserve_tokens: value.final_reserve_tokens,
            worker_max_turns: value.worker_max_turns,
            summary_target_tokens: value.summary_target_tokens,
            summary_max_tokens: value.summary_max_tokens,
            auto_read_budget_tokens: value.auto_read_budget_tokens,
            result_context_max_tokens: value.result_context_max_tokens,
            model,
        }))
    }

    fn recovery_for(&self, value: &CompactionValue, pinned: &Option<CompactionConfig>) -> Value {
        let profile_model = match (&value.model, &self.profile_selection, &self.profile_model) {
            (Some(selection), Some(profile), Some(model))
                if selection.reference != profile.reference =>
            {
                Some(ProfileBinding {
                    reference: profile.reference.clone(),
                    model: model.clone(),
                })
            }
            _ => None,
        };
        json!({"config": pinned, "profile_model": profile_model})
    }
}

fn apply_pinned(
    worker: &mut Worker<Box<dyn LlmClient>, impl Store>,
    config: Option<CompactionConfig>,
) {
    worker.manifest.compaction = config.clone();
    if let Some(feature) = &worker.compaction_feature {
        feature.set_config(config.clone());
        let (proactive, request, retained) = match &config {
            Some(config) => (
                config.threshold,
                config.request_threshold,
                config.retained_tokens,
            ),
            None => (None, None, manifest::defaults::COMPACT_RETAINED_TOKENS),
        };
        feature.state().set_thresholds(proactive, request, retained);
    }
    match config.as_ref().and_then(prune_config_from_compaction) {
        Some(prune) => worker.attach_prune(prune),
        None => {
            worker.engine_mut().set_prune_config(None);
        }
    }
}

impl<St: Store + Clone + Send + Sync + 'static> TypedConfigOwner<Box<dyn LlmClient>, St>
    for CompactionOwner
{
    type Value = CompactionValue;

    fn descriptor(&self) -> protocol::ConfigDescriptor {
        protocol::ConfigDescriptor {
            key: KEY.into(),
            owner: "core".into(),
            writable: true,
            value_schema: json!({"oneOf": [
                {"type": "string"},
                {"type": "object", "additionalProperties": false,
                 "properties": {
                     "enabled": {"type": "boolean"},
                     "prune_enabled": {"type": "boolean"},
                     "prune_protected_tokens": {"type": "integer"},
                     "prune_min_savings": {"type": "integer"},
                     "threshold": {"type": ["integer", "null"]},
                     "request_threshold": {"type": ["integer", "null"]},
                     "retained_tokens": {"type": "integer"},
                     "overview_target_tokens": {"type": "integer"},
                     "overview_warning_tokens": {"type": "integer"},
                     "overview_deadline_tokens": {"type": "integer"},
                     "worker_context_max_tokens": {"type": "integer"},
                     "finish_warning_remaining_tokens": {"type": "integer"},
                     "final_reserve_tokens": {"type": "integer"},
                     "worker_max_turns": {"type": ["integer", "null"]},
                     "summary_target_tokens": {"type": "integer"},
                     "summary_max_tokens": {"type": "integer"},
                     "auto_read_budget_tokens": {"type": "integer"},
                     "result_context_max_tokens": {"type": "integer"},
                     "model": {"type": ["object", "null"],
                         "required": ["ref", "reasoning"],
                         "additionalProperties": false,
                         "properties": {
                             "ref": {"type": "string"},
                             "reasoning": {"oneOf": [
                                 {"type": "null"}, {"type": "string"},
                                 {"type": "integer", "minimum": i32::MIN, "maximum": i32::MAX}
                             ]}
                         }}
                 }},
                {"type": "null"}
            ]}),
            apply_at: protocol::ConfigApplyAt::RunBoundary,
            choices: Vec::new(),
            metadata: None,
        }
    }

    fn initial_value(&self) -> Self::Value {
        self.initial.clone()
    }

    fn validate(&self, value: &Self::Value) -> Result<(), String> {
        if value.enabled
            && let Some(selection) = &value.model
        {
            self.check(selection)?;
        }
        Ok(())
    }

    fn selection(&self, input: &Value, current: &protocol::ConfigState) -> Result<Value, String> {
        let current_value: CompactionValue = serde_json::from_value(
            current
                .pending
                .as_ref()
                .unwrap_or(&current.effective)
                .clone(),
        )
        .map_err(|_| "unsupported compaction state".to_string())?;

        if input.is_null() {
            let mut value = current_value;
            value.enabled = false;
            return serde_json::to_value(value).map_err(|_| "compaction encoding failed".into());
        }

        if let Some(reference) = input.as_str() {
            if !self.models.contains_key(reference) {
                return Err("model is not in the Runtime catalog".into());
            }
            let mut value = current_value;
            value.enabled = true;
            let base = value
                .model
                .clone()
                .or_else(|| self.profile_selection.clone())
                .unwrap_or(Selection {
                    reference: String::new(),
                    reasoning: None,
                });
            value.model = Some(self.switch(reference, base));
            return serde_json::to_value(value).map_err(|_| "compaction encoding failed".into());
        }

        let patch: CompactionPatch = serde_json::from_value(input.clone())
            .map_err(|_| "expected a compaction object".to_string())?;
        let explicit_model = patch.model.clone();
        let mut value = current_value;
        value.apply_patch(patch);
        if let Some(Some(selection)) = &explicit_model {
            self.check(selection)?;
        }
        serde_json::to_value(value).map_err(|_| "compaction encoding failed".into())
    }

    fn prepare(
        &self,
        _worker: &Worker<Box<dyn LlmClient>, St>,
        value: Self::Value,
    ) -> Result<PreparedConfig<Box<dyn LlmClient>, St>, String> {
        let pinned = self.pin(&value)?;
        let recovery = self.recovery_for(&value, &pinned);
        Ok(PreparedConfig {
            recovery,
            apply: Box::new(move |worker| apply_pinned(worker, pinned)),
        })
    }

    fn restore(
        &self,
        _worker: &Worker<Box<dyn LlmClient>, St>,
        _value: Self::Value,
        recovery: &Value,
    ) -> Result<PreparedConfig<Box<dyn LlmClient>, St>, String> {
        let saved: Recovery = serde_json::from_value(recovery.clone())
            .map_err(|_| "invalid saved compaction checkpoint".to_string())?;
        let pinned = saved.config;
        Ok(PreparedConfig {
            recovery: recovery.clone(),
            apply: Box::new(move |worker| apply_pinned(worker, pinned)),
        })
    }
}

impl<St: Store + Clone + Send + Sync + 'static> Worker<Box<dyn LlmClient>, St> {
    /// Register the compaction configuration owner once. Called from the
    /// standard constructors after the model owner, and again (guarded)
    /// after manual compaction-feature installation.
    pub(crate) fn install_compaction_configuration(&mut self) -> Result<(), WorkerError> {
        if self
            .configuration
            .definitions
            .lock()
            .unwrap()
            .contains_key(KEY)
        {
            return Ok(());
        }
        let models = catalog_model_snapshots()?;
        let initial_config = self.manifest.compaction.clone();
        let mut owner = CompactionOwner::new(initial_config.as_ref(), models);
        {
            let mut journal = self.configuration.journal.lock().unwrap();
            match journal.recovery.get(KEY).cloned() {
                Some(recovery) => {
                    if let Ok(saved) = serde_json::from_value::<Recovery>(recovery)
                        && let Some(binding) = saved.profile_model
                    {
                        owner.models.insert(binding.reference, binding.model);
                    }
                }
                None => {
                    journal
                        .recovery
                        .insert(KEY.into(), owner.initial_recovery());
                }
            }
        }
        self.register_config_owner(owner)
    }
}
