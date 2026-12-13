use std::collections::HashMap;
use std::time::{Duration, Instant};

use protocol::{ConfigDescriptor, ConfigResponse, ConfigState, Method};

pub const MODEL_KEY: &str = "core.model";
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelCommand {
    Show,
    Select(String),
}

#[derive(Debug)]
enum Request {
    List,
    Get { selection: Option<String> },
    Reconcile,
    Set { method: Method, retryable: bool },
}

#[derive(Debug)]
struct Pending {
    request: Request,
    deadline: Option<Instant>,
}

#[derive(Default, Debug)]
pub struct ModelConfig {
    pub state: Option<ConfigState>,
    pub descriptor: Option<ConfigDescriptor>,
    requests: HashMap<String, Pending>,
    reconciliation_required: bool,
}

impl ModelConfig {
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

    pub fn refresh(&mut self) -> Method {
        self.state = None;
        self.descriptor = None;
        self.requests.retain(|_, pending| {
            matches!(
                pending.request,
                Request::Set { .. } | Request::Get { selection: Some(_) }
            )
        });
        let request_id = self.track(Request::List);
        Method::ConfigList { request_id }
    }

    pub fn command(&mut self, command: ModelCommand) -> Result<Method, String> {
        if let Some(pending) = self
            .requests
            .values_mut()
            .find(|pending| matches!(pending.request, Request::Set { .. }))
        {
            if let Request::Set { method, retryable } = &mut pending.request {
                if *retryable
                    && matches!((&command, &*method), (ModelCommand::Select(reference), Method::ConfigSet { value, .. }) if value.as_str() == Some(reference))
                {
                    *retryable = false;
                    pending.deadline = Some(Instant::now() + RESPONSE_TIMEOUT);
                    return Ok(method.clone());
                }
                // A read is still useful after reconnect or unknown delivery. It
                // never settles or replaces the unconfirmed mutation identity.
                if command != ModelCommand::Show {
                    return Err("Model change is awaiting confirmation or its outcome is unknown. Retry :model with the same reference after a delivery failure; do not start another run yet.".into());
                }
            }
        }
        if matches!(command, ModelCommand::Select(_)) && self.blocks_run() {
            return Err("A model selection is still loading; wait for its response.".into());
        }
        let selection = match command {
            ModelCommand::Show => None,
            ModelCommand::Select(reference) => Some(reference),
        };
        let request_id = self.track(if selection.is_none() && self.reconciliation_required {
            Request::Reconcile
        } else {
            Request::Get { selection }
        });
        Ok(Method::ConfigGet {
            request_id,
            key: MODEL_KEY.into(),
        })
    }

    pub fn blocks_run(&self) -> bool {
        self.reconciliation_required
            || self.requests.values().any(|pending| {
                matches!(
                    pending.request,
                    Request::Set { .. } | Request::Get { selection: Some(_) }
                )
            })
    }

    pub fn has_deadline(&self) -> bool {
        self.requests
            .values()
            .any(|pending| pending.deadline.is_some())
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

    pub fn delivery_failed(&mut self) -> bool {
        self.requests.retain(|_, pending| {
            pending.deadline = None;
            match &mut pending.request {
                Request::Set { retryable, .. } => {
                    *retryable = true;
                    true
                }
                _ => false,
            }
        });
        self.blocks_run()
    }

    pub fn response(
        &mut self,
        request_id: &str,
        result: ConfigResponse,
    ) -> (Option<Method>, Option<String>) {
        if request_id.is_empty() {
            if let ConfigResponse::Value { state } = result {
                if state.key == MODEL_KEY {
                    self.observe(state);
                    return (None, Some(self.summary()));
                }
            }
            return (None, None);
        }
        let Some(pending) = self.requests.remove(request_id) else {
            return (None, None);
        };
        if let ConfigResponse::Rejected { code, message } = result {
            return (
                None,
                Some(format!("Model settings rejected ({code:?}): {message}")),
            );
        }
        match (pending.request, result) {
            (Request::List, ConfigResponse::Listed { settings }) => {
                self.descriptor = settings
                    .into_iter()
                    .find(|descriptor| descriptor.key == MODEL_KEY);
                let request_id = self.track(if self.reconciliation_required {
                    Request::Reconcile
                } else {
                    Request::Get { selection: None }
                });
                (
                    Some(Method::ConfigGet {
                        request_id,
                        key: MODEL_KEY.into(),
                    }),
                    None,
                )
            }
            (Request::Get { selection }, ConfigResponse::Value { state })
                if state.key == MODEL_KEY =>
            {
                let state_sequence = state.state_sequence;
                self.observe(state);
                if let Some(reference) = selection {
                    if self
                        .descriptor
                        .as_ref()
                        .is_some_and(|descriptor| !descriptor.writable)
                    {
                        return (None, Some("Model settings are read-only.".into()));
                    }
                    let request_id = protocol::new_submission_request_id();
                    let method = Method::ConfigSet {
                        request_id: request_id.clone(),
                        key: MODEL_KEY.into(),
                        value: reference.into(),
                        expected_state_sequence: state_sequence,
                    };
                    self.requests.insert(
                        request_id,
                        Pending {
                            request: Request::Set {
                                method: method.clone(),
                                retryable: false,
                            },
                            deadline: Some(Instant::now() + RESPONSE_TIMEOUT),
                        },
                    );
                    (Some(method), None)
                } else {
                    (None, Some(self.summary()))
                }
            }
            (Request::Reconcile, ConfigResponse::Value { state }) if state.key == MODEL_KEY => {
                self.observe(state);
                self.reconciliation_required = false;
                (None, Some(self.summary()))
            }
            (Request::Set { .. }, ConfigResponse::Value { state }) if state.key == MODEL_KEY => {
                self.reconciliation_required = true;
                // A replayed Set receipt can describe an earlier state sequence. The
                // subsequent Get, not that receipt, refreshes current pending.
                let request_id = self.track(if self.reconciliation_required {
                    Request::Reconcile
                } else {
                    Request::Get { selection: None }
                });
                (
                    Some(Method::ConfigGet {
                        request_id,
                        key: MODEL_KEY.into(),
                    }),
                    Some(self.summary()),
                )
            }
            (request, _) => {
                if let Request::Set { method, .. } = request {
                    self.requests.insert(
                        request_id.into(),
                        Pending {
                            request: Request::Set {
                                method,
                                retryable: true,
                            },
                            deadline: None,
                        },
                    );
                }
                (None, Some("Unexpected model settings response; outcome is unknown. Refresh or retry the same change.".into()))
            }
        }
    }

    fn observe(&mut self, state: ConfigState) {
        if self
            .state
            .as_ref()
            .is_none_or(|current| current.state_sequence <= state.state_sequence)
        {
            self.state = Some(state);
        }
    }

    fn summary(&self) -> String {
        let Some(state) = self.state.as_ref() else {
            return "Current model is unavailable.".into();
        };
        let mut result = format!("Model current: {}", display_value(&state.effective));
        if let Some(pending) = &state.pending {
            result.push_str(&format!(
                "; pending: {} (next new run or explicit pause/continue)",
                display_value(pending)
            ));
        }
        if let Some(failure) = &state.failure {
            result.push_str(&format!("; preparation failed: {failure}"));
        }
        if let Some(descriptor) = &self.descriptor {
            let choices = descriptor
                .choices
                .iter()
                .map(|choice| format!("{} [{}]", choice.label, display_value(&choice.value)))
                .collect::<Vec<_>>()
                .join(", ");
            result.push_str(&format!("; choices: {choices}. Select with :model <ref>"));
        }
        result
    }
}

pub fn display_value(value: &serde_json::Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{ConfigApplyAt, ConfigChoice, ConfigErrorCode};
    use serde_json::json;

    fn id(method: &Method) -> &str {
        match method {
            Method::ConfigList { request_id }
            | Method::ConfigGet { request_id, .. }
            | Method::ConfigSet { request_id, .. } => request_id,
            _ => panic!("expected config method"),
        }
    }

    fn state(state_sequence: u64, pending: Option<&str>) -> ConfigState {
        ConfigState {
            key: MODEL_KEY.into(),
            state_sequence,
            effective: json!("catalog/old"),
            pending: pending.map(|reference| json!(reference)),
            failure: None,
        }
    }

    fn begin_set(model: &mut ModelConfig) -> Method {
        let get = model
            .command(ModelCommand::Select("catalog/new".into()))
            .unwrap();
        assert!(model.blocks_run());
        let (set, _) = model.response(
            id(&get),
            ConfigResponse::Value {
                state: state(7, None),
            },
        );
        set.unwrap()
    }

    #[test]
    fn discovery_uses_worker_choices_and_reports_current_pending_and_failure() {
        let mut model = ModelConfig::default();
        let list = model.refresh();
        assert!(
            model
                .response("unrelated", ConfigResponse::Listed { settings: vec![] })
                .0
                .is_none()
        );
        let descriptor = ConfigDescriptor {
            key: MODEL_KEY.into(),
            owner: "core".into(),
            value_schema: json!({"type":"string"}),
            writable: true,
            apply_at: ConfigApplyAt::RunBoundary,
            choices: vec![ConfigChoice {
                label: "Runtime custom model".into(),
                value: json!("catalog/custom"),
            }],
        };
        let (get, _) = model.response(
            id(&list),
            ConfigResponse::Listed {
                settings: vec![descriptor],
            },
        );
        let mut current = state(2, Some("catalog/custom"));
        current.failure = Some("credential preparation failed".into());
        let (_, message) =
            model.response(id(&get.unwrap()), ConfigResponse::Value { state: current });
        let message = message.unwrap();
        assert!(message.contains("Model current: catalog/old"));
        assert!(message.contains("pending: catalog/custom"));
        assert!(message.contains("preparation failed: credential preparation failed"));
        assert!(message.contains("Runtime custom model [catalog/custom]"));
        assert!(!model.blocks_run());
    }

    #[test]
    fn set_uses_authoritative_state_sequence_without_optimistic_effective_change() {
        let mut model = ModelConfig::default();
        let set = begin_set(&mut model);
        assert!(
            matches!(&set, Method::ConfigSet { key, expected_state_sequence: 7, value, .. } if key == MODEL_KEY && value == "catalog/new")
        );
        assert_eq!(model.state.as_ref().unwrap().effective, "catalog/old");
        assert_eq!(model.state.as_ref().unwrap().pending, None);
        assert!(model.blocks_run());
        let (get, _) = model.response(
            id(&set),
            ConfigResponse::Value {
                state: state(8, Some("catalog/new")),
            },
        );
        assert!(
            matches!(get, Some(Method::ConfigGet { .. })),
            "receipt must refresh authoritative state"
        );
        assert_eq!(model.state.as_ref().unwrap().effective, "catalog/old");
        assert_eq!(
            model.state.as_ref().unwrap().pending,
            None,
            "receipt is not current state"
        );
        assert!(model.blocks_run(), "fresh read must settle before run");
        model.response(
            id(&get.unwrap()),
            ConfigResponse::Value {
                state: state(8, Some("catalog/new")),
            },
        );
        assert_eq!(
            model.state.as_ref().unwrap().pending,
            Some(json!("catalog/new"))
        );
        assert!(!model.blocks_run());
    }

    #[test]
    fn unknown_set_is_retained_across_reconnect_and_retry_reuses_exact_identity_and_cas() {
        let mut model = ModelConfig::default();
        let set = begin_set(&mut model);
        assert!(model.delivery_failed());
        let list = model.refresh();
        let (get, _) = model.response(id(&list), ConfigResponse::Listed { settings: vec![] });
        let current = state(9, Some("catalog/new"));
        model.response(id(&get.unwrap()), ConfigResponse::Value { state: current });
        assert!(
            model.blocks_run(),
            "read does not settle an unconfirmed write"
        );
        assert!(
            model
                .command(ModelCommand::Select("catalog/other".into()))
                .is_err()
        );
        let retry = model
            .command(ModelCommand::Select("catalog/new".into()))
            .unwrap();
        assert_eq!(
            serde_json::to_value(retry).unwrap(),
            serde_json::to_value(&set).unwrap()
        );
        let (get, _) = model.response(
            id(&set),
            ConfigResponse::Value {
                state: state(8, Some("catalog/new")),
            },
        );
        assert!(model.blocks_run());
        assert_eq!(
            model.state.as_ref().unwrap().state_sequence,
            9,
            "historical receipt cannot overwrite newer Get"
        );
        model.response(
            id(&get.unwrap()),
            ConfigResponse::Value {
                state: state(9, Some("catalog/new")),
            },
        );
        assert!(!model.blocks_run());
    }

    #[test]
    fn unsolicited_state_is_monotonic_and_cannot_settle_write_reconciliation() {
        let mut model = ModelConfig::default();
        let set = begin_set(&mut model);
        let old_read = model.command(ModelCommand::Show).unwrap();
        let (get, _) = model.response(
            id(&set),
            ConfigResponse::Value {
                state: state(8, Some("catalog/new")),
            },
        );
        assert!(model.blocks_run());
        let mut failed = state(9, Some("catalog/new"));
        failed.failure = Some("client preparation failed".into());
        let (_, message) = model.response("", ConfigResponse::Value { state: failed });
        assert!(message.unwrap().contains("client preparation failed"));
        model.response(
            id(&old_read),
            ConfigResponse::Value {
                state: state(7, None),
            },
        );
        assert_eq!(model.state.as_ref().unwrap().state_sequence, 9);
        assert!(
            model.blocks_run(),
            "pre-acceptance read cannot settle reconciliation"
        );
        assert!(model.expire(Instant::now() + RESPONSE_TIMEOUT));
        assert!(model.blocks_run(), "lost reconciliation stays blocked");
        let show = model.command(ModelCommand::Show).unwrap();
        model.response(
            id(&show),
            ConfigResponse::Value {
                state: state(10, None),
            },
        );
        assert!(!model.blocks_run());
        model.response(
            id(&get.unwrap()),
            ConfigResponse::Value {
                state: state(8, Some("catalog/new")),
            },
        );
        assert_eq!(model.state.as_ref().unwrap().state_sequence, 10);
    }

    #[test]
    fn timed_out_mutation_stays_unknown_and_known_rejection_does_not_change_state() {
        let mut model = ModelConfig::default();
        let set = begin_set(&mut model);
        assert!(model.expire(Instant::now() + RESPONSE_TIMEOUT));
        assert!(!model.has_deadline());
        assert!(model.blocks_run());
        let retry = model
            .command(ModelCommand::Select("catalog/new".into()))
            .unwrap();
        assert_eq!(id(&retry), id(&set));
        let (_, error) = model.response(
            id(&set),
            ConfigResponse::Rejected {
                code: ConfigErrorCode::Conflict,
                message: "state changed; reload".into(),
            },
        );
        assert!(error.unwrap().contains("Conflict"));
        assert!(!model.blocks_run());
        assert_eq!(model.state.as_ref().unwrap().effective, "catalog/old");
        assert_eq!(model.state.as_ref().unwrap().pending, None);
    }
}
