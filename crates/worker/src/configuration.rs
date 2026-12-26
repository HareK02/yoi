//! Common setting admission is serialized with boundary application by one mutex.
//! The Session extension is the durable checkpoint, not an independent UI ledger.

mod storage;

use crate::worker::LogWriterHandle;
use protocol::{ConfigDescriptor, ConfigErrorCode, ConfigResponse, ConfigState, Method};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use session_store::{LogEntry, Store};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) const DOMAIN: &str = "worker.configuration.v1";
pub(crate) const APPLIED_DOMAIN: &str = "worker.configuration.applied.v1";
const MAX_RECEIPTS: usize = 512;

pub struct PreparedImmediateConfig {
    pub recovery: Value,
    pub apply: Box<dyn FnOnce() + Send>,
}
type Validator = Arc<dyn Fn(&Value, &ConfigState) -> Result<Value, String> + Send + Sync>;
#[derive(Clone)]
pub(crate) struct Definition {
    /// Live descriptor factory. Owners whose published choices can change
    /// after registration (the model catalog) capture themselves here so
    /// `ConfigList` always observes the current catalog instead of the
    /// registration-time snapshot.
    pub descriptor: Arc<dyn Fn() -> ConfigDescriptor + Send + Sync>,
    pub validate: Validator,
    pub prepare_immediate:
        Option<Arc<dyn Fn(Value) -> Result<PreparedImmediateConfig, String> + Send + Sync>>,
    /// Optional best-effort refresh trigger for dynamically discovered
    /// choices. Receives the references that must never be dropped by a
    /// refresh (the effective and pending selections). Only owners that
    /// override `TypedConfigOwner::spawn_model_list_refresh` act on it.
    pub refresh: Option<Arc<dyn Fn(Vec<String>) + Send + Sync>>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Journal {
    #[serde(with = "storage::states")]
    pub states: BTreeMap<String, ConfigState>,
    pub recovery: BTreeMap<String, Value>,
    receipts: BTreeMap<String, Receipt>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    key: String,
    value: Value,
    #[serde(rename = "expected_revision")]
    expected_state_sequence: u64,
    #[serde(with = "storage::ResponseV1")]
    response: ConfigResponse,
}
#[derive(Clone, Default)]
pub(crate) struct SharedConfiguration {
    pub journal: Arc<Mutex<Journal>>,
    pub definitions: Arc<Mutex<BTreeMap<String, Definition>>>,
    /// Set when a change leaves a selection pending for the next
    /// non-running boundary. The controller loop takes it at
    /// idle/paused points; run-boundary application clears it too.
    apply_requested: Arc<AtomicBool>,
}
impl SharedConfiguration {
    pub(crate) fn checkpoint(entries: &[LogEntry]) -> Option<&Value> {
        entries.iter().rev().find_map(|entry| match entry {
            LogEntry::Extension {
                domain, payload, ..
            } if domain == DOMAIN => Some(payload),
            LogEntry::Extension {
                domain, payload, ..
            } if domain == APPLIED_DOMAIN => Some(&payload["checkpoint"]),
            _ => None,
        })
    }
    pub fn restore(entries: &[LogEntry]) -> Result<Self, String> {
        let journal = Self::checkpoint(entries)
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| "invalid saved Worker configuration checkpoint".to_string())?
            .unwrap_or_default();
        Ok(Self {
            journal: Arc::new(Mutex::new(journal)),
            ..Self::default()
        })
    }
    /// Mark that a selection is pending for the next non-running boundary
    /// (idle/paused application by the controller loop).
    pub(crate) fn request_apply(&self) {
        self.apply_requested.store(true, Ordering::Release);
    }
    pub(crate) fn take_apply_request(&self) -> bool {
        self.apply_requested.swap(false, Ordering::AcqRel)
    }
    pub fn extension(&self) -> session_store::SessionExtension {
        session_store::SessionExtension::new(
            DOMAIN,
            serde_json::to_value(&*self.journal.lock().unwrap()).unwrap(),
        )
    }
}
#[derive(Clone)]
pub(crate) struct ConfigHandle<St: Clone> {
    pub shared: SharedConfiguration,
    pub writer: LogWriterHandle<St>,
}
pub(crate) fn rejected(code: ConfigErrorCode, message: impl Into<String>) -> ConfigResponse {
    ConfigResponse::Rejected {
        code,
        message: message.into(),
    }
}

/// References a model-list refresh must never drop for `core.model`: the
/// effective selection and any pending selection. Values are either a bare
/// reference string (legacy) or a `{ref, reasoning}` pair.
fn model_selection_refs(state: &ConfigState) -> Vec<String> {
    let reference_of = |value: &Value| -> Option<String> {
        value
            .as_str()
            .map(str::to_string)
            .or_else(|| value["ref"].as_str().map(str::to_string))
    };
    let mut refs = Vec::new();
    if let Some(reference) = reference_of(&state.effective) {
        refs.push(reference);
    }
    if let Some(pending) = &state.pending
        && let Some(reference) = reference_of(pending)
        && !refs.contains(&reference)
    {
        refs.push(reference);
    }
    refs
}
impl<St: Store + Clone> ConfigHandle<St> {
    pub fn handle(&self, method: &Method) -> Option<protocol::Event> {
        let (request_id, result) = match method {
            Method::ConfigList { request_id } => (
                request_id,
                ConfigResponse::Listed {
                    settings: self
                        .shared
                        .definitions
                        .lock()
                        .unwrap()
                        .values()
                        .map(|def| (def.descriptor)())
                        .collect(),
                },
            ),
            Method::ConfigGet { request_id, key } => {
                if self.writer.state.ensure_append_allowed().is_err() {
                    return Some(protocol::Event::ConfigResult {
                        request_id: request_id.clone(),
                        result: rejected(
                            ConfigErrorCode::Unavailable,
                            "configuration outcome unknown; restore and reconcile before continuing",
                        ),
                    });
                }
                let result = self
                    .shared
                    .journal
                    .lock()
                    .unwrap()
                    .states
                    .get(key)
                    .cloned()
                    .map(|state| ConfigResponse::Value { state })
                    .unwrap_or_else(|| {
                        rejected(ConfigErrorCode::UnknownKey, "unknown setting key")
                    });
                (request_id, result)
            }
            Method::ConfigSet {
                request_id,
                key,
                value,
                expected_state_sequence,
            } => (
                request_id,
                self.set(request_id, key, value, *expected_state_sequence),
            ),
            Method::ModelListRefresh { request_id } => {
                if self.writer.state.ensure_append_allowed().is_err() {
                    return Some(protocol::Event::ConfigResult {
                        request_id: request_id.clone(),
                        result: rejected(
                            ConfigErrorCode::Unavailable,
                            "configuration outcome unknown; restore and reconcile before continuing",
                        ),
                    });
                }
                // The refresh runs in the background and only updates the
                // candidate catalog; it never changes the effective
                // selection. The reply below is the current snapshot
                // (already reporting `loading` for fetched providers).
                // Clients observe completion by re-reading `ConfigList`.
                let protected = {
                    let journal = self.shared.journal.lock().unwrap();
                    journal
                        .states
                        .get("core.model")
                        .map(model_selection_refs)
                        .unwrap_or_default()
                };
                let refresh = self
                    .shared
                    .definitions
                    .lock()
                    .unwrap()
                    .get("core.model")
                    .and_then(|definition| definition.refresh.clone());
                let Some(refresh) = refresh else {
                    return Some(protocol::Event::ConfigResult {
                        request_id: request_id.clone(),
                        result: rejected(
                            ConfigErrorCode::Unavailable,
                            "model list refresh unavailable",
                        ),
                    });
                };
                refresh(protected);
                (
                    request_id,
                    ConfigResponse::Listed {
                        settings: self
                            .shared
                            .definitions
                            .lock()
                            .unwrap()
                            .values()
                            .map(|def| (def.descriptor)())
                            .collect(),
                    },
                )
            }
            _ => return None,
        };
        Some(protocol::Event::ConfigResult {
            request_id: request_id.clone(),
            result,
        })
    }
    fn set(
        &self,
        request_id: &str,
        key: &str,
        value: &Value,
        expected_state_sequence: u64,
    ) -> ConfigResponse {
        if request_id.is_empty()
            || request_id.len() > 256
            || serde_json::to_vec(value).map_or(true, |bytes| bytes.len() > 16384)
        {
            return rejected(
                ConfigErrorCode::InvalidValue,
                "bounded request identity and setting value required",
            );
        }
        if self.writer.state.ensure_append_allowed().is_err() {
            return rejected(
                ConfigErrorCode::Unavailable,
                "configuration outcome unknown; restore and reconcile before changing settings",
            );
        }
        let _append_guard = self.writer.state.append_lock.lock().unwrap();
        let mut journal = self.shared.journal.lock().unwrap();
        if let Some(receipt) = journal.receipts.get(request_id) {
            return if receipt.key == key
                && receipt.value == *value
                && receipt.expected_state_sequence == expected_state_sequence
            {
                receipt.response.clone()
            } else {
                rejected(
                    ConfigErrorCode::RequestConflict,
                    "request identity already used with different input",
                )
            };
        }
        let definitions = self.shared.definitions.lock().unwrap();
        let Some(definition) = definitions.get(key) else {
            return rejected(ConfigErrorCode::UnknownKey, "unknown setting key");
        };
        if !(definition.descriptor)().writable {
            return rejected(ConfigErrorCode::ReadOnly, "setting is read-only");
        }
        let Some(current) = journal.states.get(key) else {
            return rejected(ConfigErrorCode::Unavailable, "setting owner unavailable");
        };
        if current.state_sequence != expected_state_sequence {
            return rejected(
                ConfigErrorCode::Conflict,
                "setting state sequence changed; reread before changing selection",
            );
        }
        // Normalize under CAS, retaining the exact caller input for replay.
        let selection = match (definition.validate)(value, current) {
            Ok(selection) => selection,
            Err(message) => return rejected(ConfigErrorCode::InvalidValue, message),
        };
        if journal.receipts.len() >= MAX_RECEIPTS {
            return rejected(
                ConfigErrorCode::Unavailable,
                "setting receipt capacity reached",
            );
        }
        let mut candidate = journal.clone();
        let state = candidate.states.get_mut(key).unwrap();
        let Some(state_sequence) = state.state_sequence.checked_add(1) else {
            return rejected(
                ConfigErrorCode::Unavailable,
                "setting state sequence exhausted",
            );
        };
        state.state_sequence = state_sequence;
        state.pending = (state.effective != selection).then(|| selection.clone());
        state.failure = None;
        let mut immediate = None;
        let mut previous = None;
        if let Some(prepare) = definition.prepare_immediate.as_ref() {
            if state.pending.is_some() {
                let prepared = match prepare(selection.clone()) {
                    Ok(prepared) => prepared,
                    Err(message) => return rejected(ConfigErrorCode::InvalidValue, message),
                };
                previous = Some(std::mem::replace(&mut state.effective, selection.clone()));
                state.pending = None;
                candidate
                    .recovery
                    .insert(key.to_string(), prepared.recovery.clone());
                immediate = Some(prepared);
            }
        }
        let response = ConfigResponse::Value {
            state: candidate.states[key].clone(),
        };
        candidate.receipts.insert(
            request_id.to_string(),
            Receipt {
                key: key.to_string(),
                value: value.clone(),
                expected_state_sequence,
                response: response.clone(),
            },
        );
        let (domain, payload) = if let Some(previous) = previous {
            (
                APPLIED_DOMAIN,
                serde_json::json!({"entry_id":session_store::LoggedSessionHistoryEntryId::new(),"key":key,"previous":previous,"value":selection,"checkpoint":candidate}),
            )
        } else {
            (DOMAIN, serde_json::to_value(&candidate).unwrap())
        };
        let entry = LogEntry::Extension {
            ts: session_store::segment_log::now_millis(),
            domain: domain.to_string(),
            payload,
        };
        if self.writer.append_entry_locked(entry).is_err() {
            self.writer.state.fail_closed_activation();
            // Store errors can follow a committed write. Do not turn an unknown
            // outcome into permission to run or replay a different mutation.
            return rejected(
                ConfigErrorCode::PersistenceFailed,
                "setting persistence outcome unknown; reconnect/restore and reconcile the same request identity",
            );
        }
        if let Some(prepared) = immediate {
            (prepared.apply)();
        }
        *journal = candidate;
        if journal.states.values().any(|state| state.pending.is_some()) {
            self.shared.request_apply();
        }
        response
    }
}
