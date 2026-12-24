//! Core model selection. A string changes only the reference; an explicit pair
//! replaces both fields. Null means provider default, not the effort "none" or
//! a signed token budget. The checkpoint pins execution even if catalogs change.
use super::*;
use agen::llm_client::{RequestConfig, capability::ReasoningSupport};
use manifest::{ModelManifest, ReasoningControl, SchemeKind, model_catalog};
use serde::Deserialize;
use serde_json::json;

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

pub(super) struct MainModelOwner {
    profile_reference: String,
    initial: Selection,
    models: BTreeMap<String, ModelManifest>,
}

impl MainModelOwner {
    pub(super) fn new(
        reference: String,
        model: ModelManifest,
        mut models: BTreeMap<String, ModelManifest>,
    ) -> Self {
        let initial = Selection {
            reference: reference.clone(),
            reasoning: model.reasoning.clone(),
        };
        models.insert(reference, model);
        Self {
            profile_reference: initial.reference.clone(),
            initial,
            models,
        }
    }

    // While another model is effective, its checkpoint cannot reconstruct
    // the original Profile overrides. Keep that one extra binding, not the
    // entire catalog. When returning, the effective pin suffices again.
    fn recovery(&self, reference: &str, model: &ModelManifest) -> Value {
        let mut saved = json!({"reference":reference, "model":model});
        if reference != self.profile_reference {
            saved["profile_model"] = json!(ProfileModel {
                reference: self.profile_reference.clone(),
                model: self.models[&self.profile_reference].clone(),
            });
        }
        saved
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
                .models
                .iter()
                .map(|(reference, model)| protocol::ConfigChoice {
                    label: reference.clone(),
                    value: json!(reference),
                    metadata: Some(json!(constraints(model))),
                })
                .collect(),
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
        Ok(PreparedConfig {
            recovery: recovery.clone(),
            apply: Box::new(|_| {}),
        })
    }
    fn prepare(
        &self,
        worker: &Worker<Box<dyn LlmClient>, St>,
        value: Selection,
    ) -> Result<PreparedConfig<Box<dyn LlmClient>, St>, String> {
        let mut pinned = self
            .models
            .get(&value.reference)
            .ok_or("model catalog selection unavailable")?
            .clone();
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
        let mut config = worker.engine().request_config().clone();
        config.reasoning = pinned.reasoning.clone();
        Ok(PreparedConfig {
            recovery: self.recovery(&value.reference, &pinned),
            apply: Box::new(move |worker| {
                if let Some(client) = replacement {
                    worker.engine_mut().replace_client(client);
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
/// lookup. List, validation and preparation share this one immutable view.
pub(super) fn catalog_model_snapshots() -> Result<BTreeMap<String, ModelManifest>, WorkerError> {
    let unavailable = |_| WorkerError::InvalidState("Runtime model catalog unavailable".into());
    let providers = model_catalog::load_providers().map_err(unavailable)?;
    let entries = model_catalog::load_models().map_err(unavailable)?;
    let mut models = BTreeMap::new();
    for entry in &entries {
        let reference = format!("{}/{}", entry.provider, entry.id);
        let model = ModelManifest {
            ref_: Some(reference.clone()),
            ..Default::default()
        };
        if let Ok(config) = model_catalog::resolve_with_catalogs(&model, &providers, &entries) {
            models.insert(
                reference,
                crate::model_client::resolved_model_snapshot(&config),
            );
        }
    }
    Ok(models)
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
        let models = catalog_model_snapshots()?;
        let model = &self.manifest.model;
        let initial_model = snapshot.unwrap_or(model).clone();
        let mut journal = self.configuration.journal.lock().unwrap();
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
        let mut owner = MainModelOwner::new(reference, initial_model, models);
        if let Some(profile) = profile_model {
            if profile.reference == owner.initial.reference {
                return Err(WorkerError::InvalidState(
                    "duplicate saved model binding".into(),
                ));
            }
            owner.profile_reference = profile.reference.clone();
            owner.models.insert(profile.reference, profile.model);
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
            owner.recovery(&owner.initial.reference, snapshot.unwrap_or(model)),
        );
        drop(journal);
        self.register_config_owner(owner)
    }
}
