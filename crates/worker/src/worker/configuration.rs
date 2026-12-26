//! Owners retain typed validation and preparation; the wire never patches a Manifest.

use super::{Worker, WorkerError};
pub use crate::configuration::PreparedImmediateConfig;
use crate::configuration::{self, ConfigHandle, Definition};
use agen::llm_client::client::LlmClient;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use session_store::{LogEntry, Store};
use std::{collections::BTreeMap, sync::Arc};

pub struct PreparedConfig<C: LlmClient, St: Store> {
    pub recovery: Value,
    pub apply: Box<dyn FnOnce(&mut Worker<C, St>) + Send>,
}

/// A trusted Core/Feature adapter. Preparation must not change live state;
/// apply runs only after the complete recovery checkpoint has committed.
/// Values and schema are public: credentials belong to dedicated secret APIs.
pub trait TypedConfigOwner<C: LlmClient, St: Store>: Send + Sync + 'static {
    type Value: Serialize + DeserializeOwned + Send + Sync + 'static;
    fn descriptor(&self) -> protocol::ConfigDescriptor;
    fn initial_value(&self) -> Self::Value;
    fn validate(&self, value: &Self::Value) -> Result<(), String>;
    fn selection(&self, input: &Value, _current: &protocol::ConfigState) -> Result<Value, String> {
        let typed = serde_json::from_value(input.clone())
            .map_err(|_| "setting value has the wrong type".to_string())?;
        self.validate(&typed)?;
        Ok(input.clone())
    }
    fn prepare(
        &self,
        worker: &Worker<C, St>,
        value: Self::Value,
    ) -> Result<PreparedConfig<C, St>, String>;
    fn restore(
        &self,
        worker: &Worker<C, St>,
        value: Self::Value,
        _recovery: &Value,
    ) -> Result<PreparedConfig<C, St>, String> {
        self.prepare(worker, value)
    }
    fn prepare_immediate(&self, _value: Self::Value) -> Result<PreparedImmediateConfig, String> {
        Err("setting owner does not support immediate application".into())
    }
    /// Best-effort refresh of dynamically discovered choices (for example a
    /// provider model list). Default: no-op. Implementations must only update
    /// the candidate catalog published by `descriptor()`; they must never
    /// change the effective selection or any live execution snapshot.
    /// `protected` lists references (effective/pending selections) that a
    /// refresh must retain even when a fetched list no longer contains them.
    fn spawn_model_list_refresh(&self, _protected: Vec<String>) {}
    /// Awaitable form of [`Self::spawn_model_list_refresh`] for owners that
    /// support refresh. Default: resolves immediately without doing work.
    fn refresh_model_lists<'a>(
        &'a self,
        _protected: &'a [String],
    ) -> impl std::future::Future<Output = ()> + Send + 'a {
        async {}
    }
}
pub(crate) type Prepare<C, St> =
    Arc<dyn Fn(&Worker<C, St>, Value) -> Result<PreparedConfig<C, St>, String> + Send + Sync>;

impl<C: LlmClient + 'static, St: Store + Clone + 'static> Worker<C, St> {
    pub fn register_config_owner<O: TypedConfigOwner<C, St>>(
        &mut self,
        owner: O,
    ) -> Result<(), WorkerError> {
        let owner = Arc::new(owner);
        let descriptor = owner.descriptor();
        let key = descriptor.key.clone();
        let prefix = if descriptor.owner == "core" {
            "core.".to_string()
        } else {
            format!("feature.{}.", descriptor.owner)
        };
        let canonical_segment = |segment: &str| {
            segment
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_lowercase)
                && segment.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'_'
                        || byte == b'-'
                })
        };
        if !canonical_segment(&descriptor.owner)
            || !key.starts_with(&prefix)
            || !key[prefix.len()..].split('.').all(canonical_segment)
            || self.config_owners.contains_key(&key)
        {
            return Err(WorkerError::InvalidState(
                "invalid or duplicate setting owner key".into(),
            ));
        }
        let validator_owner = owner.clone();
        let immediate_owner = owner.clone();
        // Published choices must stay live after registration: the model
        // owner merges dynamically fetched models into its shared catalog and
        // this factory re-reads that catalog on every `ConfigList`.
        let descriptor_owner = owner.clone();
        let refresh_owner = owner.clone();
        let prepare_immediate = if descriptor.apply_at == protocol::ConfigApplyAt::Immediate {
            Some(Arc::new(move |value: Value| {
                let typed = serde_json::from_value(value)
                    .map_err(|_| "setting value has the wrong type".to_string())?;
                immediate_owner.prepare_immediate(typed)
            })
                as Arc<
                    dyn Fn(Value) -> Result<PreparedImmediateConfig, String> + Send + Sync,
                >)
        } else {
            None
        };
        let restored = {
            let journal = self.configuration.journal.lock().unwrap();
            journal.states.get(&key).and_then(|state| {
                journal
                    .recovery
                    .get(&key)
                    .map(|recovery| (state.effective.clone(), recovery.clone()))
            })
        };
        if let Some((value, recovery)) = restored {
            let value = serde_json::from_value(value)
                .map_err(|_| WorkerError::InvalidState("invalid saved typed setting".into()))?;
            let prepared = owner
                .restore(self, value, &recovery)
                .map_err(WorkerError::InvalidState)?;
            (prepared.apply)(self);
        }
        self.configuration.definitions.lock().unwrap().insert(
            key.clone(),
            Definition {
                descriptor: Arc::new(move || descriptor_owner.descriptor()),
                refresh: Some(Arc::new(move |protected: Vec<String>| {
                    refresh_owner.spawn_model_list_refresh(protected)
                })),
                prepare_immediate,
                validate: Arc::new(move |value, current| validator_owner.selection(value, current)),
            },
        );
        self.configuration
            .journal
            .lock()
            .unwrap()
            .states
            .entry(key.clone())
            .or_insert_with(|| protocol::ConfigState {
                key: key.clone(),
                state_sequence: 0,
                effective: serde_json::to_value(owner.initial_value()).unwrap(),
                pending: None,
                failure: None,
            });
        self.config_owners.insert(
            key,
            Arc::new(move |worker, value| {
                let value = serde_json::from_value(value)
                    .map_err(|_| "setting value has the wrong type".to_string())?;
                owner.validate(&value)?;
                owner.prepare(worker, value)
            }),
        );
        Ok(())
    }
    pub(crate) fn set_configuration_publisher(
        &mut self,
        publisher: impl Fn(protocol::Greeting) + Send + Sync + 'static,
    ) {
        self.configuration_publisher = Some(Arc::new(publisher));
    }
    pub(crate) fn config_handle(&self) -> ConfigHandle<St> {
        ConfigHandle {
            shared: self.configuration.clone(),
            writer: self.log_writer_handle(),
        }
    }

    pub(crate) fn take_configuration_apply_request(&self) -> bool {
        self.configuration.take_apply_request()
    }

    pub(crate) fn apply_pending_configuration(&mut self) -> Result<(), WorkerError> {
        // Any application path (run boundary or idle/paused) satisfies
        // the controller loop's deferred-apply request.
        self.configuration.take_apply_request();
        self.engine().tool_server_handle().flush_pending();
        self.segment_state.ensure_append_allowed()?;
        let writer = self.log_writer_handle();
        let _append_guard = writer.state.append_lock.lock().unwrap();
        let shared = self.configuration.clone();
        let mut journal = shared.journal.lock().unwrap();
        let pending: BTreeMap<_, _> = journal
            .states
            .iter()
            .filter_map(|(key, state)| state.pending.clone().map(|value| (key.clone(), value)))
            .collect();
        for (key, value) in pending {
            let prepare = self
                .config_owners
                .get(&key)
                .ok_or_else(|| {
                    WorkerError::InvalidState(format!("setting owner unavailable: {key}"))
                })?
                .clone();
            let prepared = match prepare(self, value.clone()) {
                Ok(prepared) => prepared,
                Err(message) => {
                    let mut candidate = journal.clone();
                    candidate.states.get_mut(&key).unwrap().failure = Some(message.clone());
                    writer
                        .append_entry_locked(LogEntry::Extension {
                            ts: session_store::segment_log::now_millis(),
                            domain: configuration::DOMAIN.into(),
                            payload: serde_json::to_value(&candidate).unwrap(),
                        })
                        .map_err(|error| {
                            self.segment_state.fail_closed_activation();
                            WorkerError::Store(error)
                        })?;
                    *journal = candidate;
                    if let Some(publisher) = self.configuration_publisher.as_ref() {
                        publisher(crate::controller::build_greeting(self));
                    }
                    if let Some(events) = self.working_event_tx.as_ref() {
                        let _ = events.send(protocol::Event::ConfigResult {
                            request_id: String::new(),
                            result: protocol::ConfigResponse::Value {
                                state: journal.states[&key].clone(),
                            },
                        });
                    }
                    return Err(WorkerError::InvalidState(format!(
                        "setting {key} not applied: {message}"
                    )));
                }
            };
            let mut candidate = journal.clone();
            let state = candidate.states.get_mut(&key).unwrap();
            let previous = std::mem::replace(&mut state.effective, value.clone());
            state.pending = None;
            state.failure = None;
            state.state_sequence = state.state_sequence.checked_add(1).ok_or_else(|| {
                WorkerError::InvalidState("setting state sequence exhausted".into())
            })?;
            candidate.recovery.insert(key.clone(), prepared.recovery);
            writer.append_entry_locked(LogEntry::Extension {
                ts: session_store::segment_log::now_millis(), domain: configuration::APPLIED_DOMAIN.into(),
                payload: serde_json::json!({"entry_id": session_store::LoggedSessionHistoryEntryId::new(), "key":key,"previous":previous,"value":value,"checkpoint":candidate}),
            }).map_err(|error| { self.segment_state.fail_closed_activation(); WorkerError::Store(error) })?;
            (prepared.apply)(self);
            *journal = candidate;
            if let Some(publisher) = self.configuration_publisher.as_ref() {
                publisher(crate::controller::build_greeting(self));
            }
            if let Some(events) = self.working_event_tx.as_ref() {
                let _ = events.send(protocol::Event::ConfigResult {
                    request_id: String::new(),
                    result: protocol::ConfigResponse::Value {
                        state: journal.states[&key].clone(),
                    },
                });
            }
        }
        Ok(())
    }
}

mod compaction;
mod model;
#[cfg(test)]
use compaction::CompactionOwner;
#[cfg(test)]
use model::MainModelOwner;

impl<C: LlmClient, St: Store> Worker<C, St> {
    pub(crate) fn configuration_checkpoint(&self) -> Option<LogEntry> {
        if self.configuration.journal.lock().unwrap().states.is_empty() {
            return None;
        }
        let extension = self.configuration.extension();
        Some(LogEntry::Extension {
            ts: session_store::segment_log::now_millis(),
            domain: extension.domain,
            payload: extension.payload,
        })
    }
}

#[cfg(test)]
#[path = "configuration_tests.rs"]
mod tests;
