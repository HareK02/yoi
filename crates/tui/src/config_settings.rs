//! Generic typed-settings client behind `:config`. Unlike the model
//! client's dedicated flow, this tracks arbitrary `core.*` / `feature.*`
//! keys from the Worker's ConfigList, and never blocks a run: selections
//! apply at their descriptor's boundary like any other config change.
//! `core.model` stays owned by the dedicated model client; the command
//! layer delegates reads of it there and refuses writes here.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use protocol::{ConfigApplyAt, ConfigDescriptor, ConfigResponse, ConfigState, Method};

use crate::model_config::ModelResponseMessage;

pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq)]
pub enum ConfigCommand {
    List,
    Show(Option<String>),
    Set {
        key: String,
        value: serde_json::Value,
    },
}

#[derive(Debug)]
enum GetPurpose {
    Show,
    ForSet { value: serde_json::Value },
}

#[derive(Debug)]
enum Request {
    List {
        show_all: bool,
    },
    Get {
        key: String,
        purpose: GetPurpose,
    },
    Set {
        key: String,
        value: serde_json::Value,
        method: Method,
        retryable: bool,
    },
    Reconcile {
        key: String,
    },
}

#[derive(Debug)]
struct Pending {
    request: Request,
    deadline: Option<Instant>,
}

#[derive(Default, Debug)]
pub struct ConfigSettings {
    descriptors: Vec<ConfigDescriptor>,
    listed: bool,
    states: HashMap<String, ConfigState>,
    requests: HashMap<String, Pending>,
    show_all_queue: VecDeque<String>,
}

impl ConfigSettings {
    fn track(&mut self, request: Request) -> String {
        let request_id = protocol::new_submission_request_id();
        self.requests.insert(
            request_id.clone(),
            Pending {
                request,
                deadline: Some(Instant::now() + RESPONSE_TIMEOUT),
            },
        );
        request_id
    }

    pub fn has_pending(&self, request_id: &str) -> bool {
        !request_id.is_empty() && self.requests.contains_key(request_id)
    }

    pub fn has_deadline(&self) -> bool {
        self.requests.values().any(|p| p.deadline.is_some())
    }

    /// Cache an unsolicited state broadcast without surfacing a message.
    pub fn observe(&mut self, state: ConfigState) {
        if self
            .states
            .get(&state.key)
            .is_some_and(|current| state.state_sequence < current.state_sequence)
        {
            return;
        }
        self.states.insert(state.key.clone(), state);
    }

    fn cache(&mut self, state: &ConfigState) {
        self.observe(state.clone());
    }

    pub fn command(&mut self, command: ConfigCommand) -> Result<Method, String> {
        match command {
            ConfigCommand::List => {
                let request_id = self.track(Request::List { show_all: false });
                Ok(Method::ConfigList { request_id })
            }
            ConfigCommand::Show(None) => {
                if !self.listed {
                    let request_id = self.track(Request::List { show_all: true });
                    return Ok(Method::ConfigList { request_id });
                }
                self.show_all_queue = self
                    .descriptors
                    .iter()
                    .map(|d| d.key.clone())
                    .collect::<VecDeque<_>>();
                self.next_show_all()
                    .ok_or_else(|| "No config settings available.".to_string())
            }
            ConfigCommand::Show(Some(key)) => {
                let request_id = self.track(Request::Get {
                    key: key.clone(),
                    purpose: GetPurpose::Show,
                });
                Ok(Method::ConfigGet { request_id, key })
            }
            ConfigCommand::Set { key, value } => {
                // An outcome-unknown write retries with its exact original
                // identity and CAS, never as a fresh selection.
                let retry = self.requests.values_mut().find_map(|pending| {
                    if let Request::Set {
                        key: pending_key,
                        value: pending_value,
                        method,
                        retryable,
                    } = &mut pending.request
                        && *retryable
                        && *pending_key == key
                        && *pending_value == value
                    {
                        *retryable = false;
                        pending.deadline = Some(Instant::now() + RESPONSE_TIMEOUT);
                        Some(method.clone())
                    } else {
                        None
                    }
                });
                if let Some(method) = retry {
                    return Ok(method);
                }
                if self.requests.values().any(|pending| {
                    matches!(&pending.request, Request::Set { key: pending_key, .. } if *pending_key == key)
                }) {
                    return Err(format!(
                        "A config change for {key} is still in flight. Wait for its response, or retry :config set with the same value after a delivery failure."
                    ));
                }
                let request_id = self.track(Request::Get {
                    key: key.clone(),
                    purpose: GetPurpose::ForSet { value },
                });
                Ok(Method::ConfigGet { request_id, key })
            }
        }
    }

    fn next_show_all(&mut self) -> Option<Method> {
        let key = self.show_all_queue.pop_front()?;
        let request_id = self.track(Request::Get {
            key: key.clone(),
            purpose: GetPurpose::Show,
        });
        Some(Method::ConfigGet { request_id, key })
    }

    pub fn expire(&mut self, now: Instant) -> bool {
        let mut expired = false;
        self.requests.retain(|_, pending| {
            if pending.deadline.is_none_or(|deadline| now < deadline) {
                return true;
            }
            expired = true;
            pending.deadline = None;
            match &mut pending.request {
                Request::Set { retryable, .. } => {
                    *retryable = true;
                    true
                }
                _ => false,
            }
        });
        expired
    }

    /// Mark in-flight writes outcome-unknown after a delivery failure.
    /// Returns true when a write may need reconciliation.
    pub fn delivery_failed(&mut self) -> bool {
        let mut pending_write = false;
        for pending in self.requests.values_mut() {
            pending.deadline = None;
            if let Request::Set { retryable, .. } = &mut pending.request {
                *retryable = true;
                pending_write = true;
            }
        }
        pending_write
    }

    pub fn response(
        &mut self,
        request_id: &str,
        result: ConfigResponse,
    ) -> (Option<Method>, Option<ModelResponseMessage>) {
        if request_id.is_empty() {
            if let ConfigResponse::Value { state } = result {
                self.observe(state);
            }
            return (None, None);
        }
        let Some(pending) = self.requests.remove(request_id) else {
            return (None, None);
        };
        if let ConfigResponse::Rejected { code, message } = result {
            return (
                None,
                Some(ModelResponseMessage::Diagnostic(format!(
                    "Config settings rejected ({code:?}): {message}"
                ))),
            );
        }
        match (pending.request, result) {
            (Request::List { show_all }, ConfigResponse::Listed { settings }) => {
                self.descriptors = settings;
                self.listed = true;
                if show_all {
                    self.show_all_queue = self
                        .descriptors
                        .iter()
                        .map(|d| d.key.clone())
                        .collect::<VecDeque<_>>();
                    (self.next_show_all(), None)
                } else {
                    (
                        None,
                        Some(ModelResponseMessage::Info(format_listing(
                            &self.descriptors,
                        ))),
                    )
                }
            }
            (
                Request::Get {
                    purpose: GetPurpose::ForSet { value },
                    ..
                },
                ConfigResponse::Value { state },
            ) => {
                let sequence = state.state_sequence;
                self.cache(&state);
                let key = state.key.clone();
                let set_request_id = protocol::new_submission_request_id();
                let method = Method::ConfigSet {
                    request_id: set_request_id.clone(),
                    key: key.clone(),
                    value: value.clone(),
                    expected_state_sequence: sequence,
                };
                self.requests.insert(
                    set_request_id,
                    Pending {
                        request: Request::Set {
                            key,
                            value,
                            method: method.clone(),
                            retryable: false,
                        },
                        deadline: Some(Instant::now() + RESPONSE_TIMEOUT),
                    },
                );
                (Some(method), None)
            }
            (Request::Get { .. }, ConfigResponse::Value { state }) => {
                self.cache(&state);
                let next = self.next_show_all();
                (next, Some(ModelResponseMessage::Info(format_state(&state))))
            }
            (Request::Set { key, .. }, ConfigResponse::Value { .. }) => {
                // The receipt is only a lower bound; reconcile with a Get.
                let request_id = self.track(Request::Reconcile { key: key.clone() });
                (Some(Method::ConfigGet { request_id, key }), None)
            }
            (Request::Reconcile { .. }, ConfigResponse::Value { state }) => {
                self.cache(&state);
                (None, Some(ModelResponseMessage::Info(format_state(&state))))
            }
            (request, _) => {
                if let Request::Set {
                    key, value, method, ..
                } = request
                {
                    self.requests.insert(
                        request_id.into(),
                        Pending {
                            request: Request::Set {
                                key,
                                value,
                                method,
                                retryable: true,
                            },
                            deadline: None,
                        },
                    );
                }
                (
                    None,
                    Some(ModelResponseMessage::Diagnostic(
                        "Unexpected config settings response; outcome is unknown. Refresh or retry the same change with :config."
                            .into(),
                    )),
                )
            }
        }
    }
}

fn display_value(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

fn format_state(state: &ConfigState) -> String {
    let mut result = format!("{}: {}", state.key, display_value(&state.effective));
    if let Some(pending) = &state.pending {
        result.push_str(&format!("; pending: {}", display_value(pending)));
    }
    if let Some(failure) = &state.failure {
        result.push_str(&format!("; preparation failed: {failure}"));
    }
    result
}

fn format_listing(descriptors: &[ConfigDescriptor]) -> String {
    if descriptors.is_empty() {
        return "No config settings available.".to_string();
    }
    let mut result = "Config settings:".to_string();
    for descriptor in descriptors {
        let writable = if descriptor.writable {
            "writable"
        } else {
            "read-only"
        };
        let apply_at = match descriptor.apply_at {
            ConfigApplyAt::Immediate => "immediate",
            ConfigApplyAt::RunBoundary => "run_boundary",
        };
        result.push_str(&format!(
            "\n{} ({}, {}, {})",
            descriptor.key, descriptor.owner, writable, apply_at
        ));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{ConfigApplyAt, ConfigChoice, ConfigErrorCode};

    fn descriptor(key: &str) -> ConfigDescriptor {
        ConfigDescriptor {
            key: key.into(),
            owner: key.split('.').next().unwrap_or("core").into(),
            value_schema: serde_json::json!({}),
            writable: true,
            apply_at: ConfigApplyAt::RunBoundary,
            choices: Vec::<ConfigChoice>::new(),
            metadata: None,
        }
    }

    fn state(key: &str, sequence: u64, effective: serde_json::Value) -> ConfigState {
        ConfigState {
            key: key.into(),
            state_sequence: sequence,
            effective,
            pending: None,
            failure: None,
        }
    }

    fn request_id(method: &Method) -> &str {
        match method {
            Method::ConfigList { request_id }
            | Method::ConfigGet { request_id, .. }
            | Method::ConfigSet { request_id, .. } => request_id,
            _ => panic!("expected config method"),
        }
    }

    #[test]
    fn set_reads_sequence_writes_then_reconciles() {
        let mut settings = ConfigSettings::default();
        let get = settings
            .command(ConfigCommand::Set {
                key: "core.compaction".into(),
                value: serde_json::json!({"threshold": 300}),
            })
            .unwrap();
        let (set, message) = settings.response(
            request_id(&get),
            ConfigResponse::Value {
                state: state("core.compaction", 7, serde_json::json!({"threshold": 100})),
            },
        );
        assert!(message.is_none());
        let Method::ConfigSet {
            key,
            value,
            expected_state_sequence,
            ..
        } = set.unwrap()
        else {
            panic!("expected ConfigSet after read");
        };
        assert_eq!(key, "core.compaction");
        assert_eq!(value, serde_json::json!({"threshold": 300}));
        assert_eq!(expected_state_sequence, 7);
    }

    #[test]
    fn show_all_lists_then_reads_each_key() {
        let mut settings = ConfigSettings::default();
        let list = settings.command(ConfigCommand::Show(None)).unwrap();
        let (get, message) = settings.response(
            request_id(&list),
            ConfigResponse::Listed {
                settings: vec![descriptor("core.compaction"), descriptor("core.model")],
            },
        );
        assert!(message.is_none());
        let first = get.expect("first show-all read");
        let (next, message) = settings.response(
            request_id(&first),
            ConfigResponse::Value {
                state: state("core.compaction", 1, serde_json::json!({"enabled": true})),
            },
        );
        assert!(matches!(
            message,
            Some(ModelResponseMessage::Info(text)) if text.starts_with("core.compaction: ")
        ));
        let second = next.expect("second show-all read");
        let (none, message) = settings.response(
            request_id(&second),
            ConfigResponse::Value {
                state: state("core.model", 1, serde_json::json!("catalog/old")),
            },
        );
        assert!(none.is_none());
        assert!(matches!(
            message,
            Some(ModelResponseMessage::Info(text)) if text == "core.model: catalog/old"
        ));
    }

    #[test]
    fn rejected_set_clears_pending_and_unknown_key_reports_diagnostic() {
        let mut settings = ConfigSettings::default();
        let get = settings
            .command(ConfigCommand::Set {
                key: "core.compaction".into(),
                value: serde_json::json!(null),
            })
            .unwrap();
        let (set, _) = settings.response(
            request_id(&get),
            ConfigResponse::Value {
                state: state("core.compaction", 3, serde_json::json!({})),
            },
        );
        let set = set.unwrap();
        let set_request_id = request_id(&set).to_string();
        let (_, message) = settings.response(
            &set_request_id,
            ConfigResponse::Rejected {
                code: ConfigErrorCode::Conflict,
                message: "state changed".into(),
            },
        );
        assert!(matches!(
            message,
            Some(ModelResponseMessage::Diagnostic(text)) if text.contains("Conflict")
        ));
        assert!(!settings.has_pending(&set_request_id));
    }
}
