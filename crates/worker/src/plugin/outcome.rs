//! Observe the existing owner channel, not guest error text. A guest can swallow
//! an import error or report a different one. A Publish check has its own effect
//! observation; it says nothing about earlier sends or mutations. These facts
//! belong in the ordinary retained Tool summary, not a second receipt store.
use super::*;
use server_api::{
    PluginHostError, PluginHostOperation as Operation, PluginHostRequest as Request,
    PluginHostResponse as Response,
};
use yoi_plugin_runtime::ExecutionError;

pub(super) struct ObservedOwner {
    owner: Arc<dyn PluginHostOwner>,
    call_id: String,
    facts: Mutex<Facts>,
}

#[derive(Default)]
struct Facts {
    invocation: Option<String>,
    admitted: bool,
    publish_requested: bool,
    // Only fixed operation names and enum variants. Distinct observations,
    // not counts, dispatch order, receipt keys, or a claim of rollback.
    host_issues: BTreeSet<String>,
    observed_effects: BTreeSet<String>,
}

impl ObservedOwner {
    pub(super) fn new(owner: Arc<dyn PluginHostOwner>, call_id: String) -> Self {
        Self {
            owner,
            call_id,
            facts: Mutex::default(),
        }
    }

    pub(super) fn success_summary(&self, guest_summary: String) -> String {
        let facts = self.facts.lock().expect("Plugin observations");
        if facts.host_issues.is_empty() {
            return guest_summary;
        }
        // Guest success does not settle a failed or unconfirmed Host operation.
        let mut summary = String::from("Plugin guest returned success with Host issues:");
        for issue in &facts.host_issues {
            summary.push_str(&format!(" host={issue}"));
        }
        summary.push_str("; do not replay to check effects\n");
        summary.push_str(&guest_summary);
        summary
    }

    fn summary(&self, stage: &str, reason: &str) -> String {
        let facts = self.facts.lock().expect("Plugin observations");
        let mut summary = format!(
            "Plugin stage={stage} reason={reason} tool_call_id={}",
            self.call_id
        );
        if let Some(id) = &facts.invocation {
            summary.push_str(&format!(" invocation_id={id}"));
        }
        for observation in facts.host_issues.union(&facts.observed_effects) {
            summary.push_str(&format!(" host={observation}"));
        }
        summary
    }

    pub(super) fn failure(&self, stage: &str, reason: &str) -> ToolError {
        ToolError::ExecutionFailure(ToolOutput {
            summary: format!(
                "{}; do not replay to check effects",
                self.summary(stage, reason)
            ),
            content: None,
            attachments: Vec::new(),
        })
    }

    pub(super) fn owner_error(&self, stage: &str, e: PluginHostError) -> ToolError {
        self.failure(
            stage,
            &format!("{:?} operation_effect={:?}", e.code, e.effect),
        )
    }

    pub(super) fn execution_error(&self, error: ExecutionError) -> ToolError {
        let stage = {
            let facts = self.facts.lock().expect("Plugin observations");
            if facts.publish_requested {
                "executor_publish"
            } else if facts.admitted {
                "execution"
            } else {
                "admit"
            }
        };
        let (stage, reason) = match error {
            ExecutionError::Host(e) => return self.failure(stage, &host_reason(e)),
            ExecutionError::Artifact(_) => ("validation", "artifact"),
            ExecutionError::UnsupportedComponent(_) => ("validation", "unsupported_component"),
            ExecutionError::InvalidInput(_) => ("validation", "invalid_input"),
            ExecutionError::InvalidOutput(_) => ("guest_result", "invalid_output"),
            ExecutionError::Guest { .. } => ("guest_result", "guest_error"),
            ExecutionError::Cancelled => (stage, "Cancelled"),
            ExecutionError::Deadline => (stage, "DeadlineExceeded"),
            ExecutionError::Trap(_) => (stage, "trap_or_limit"),
        };
        self.failure(stage, reason)
    }
}

pub(super) fn host_reason(error: yoi_plugin_runtime::host::errors::HostError) -> String {
    use yoi_plugin_runtime::host::errors::{Code, EffectObservation};
    let reason = match error.code {
        Code::InvalidInput => "InvalidInput",
        Code::Denied => "Denied",
        Code::NotFound => "NotFound",
        Code::Conflict => "Conflict",
        Code::Unsupported => "Unsupported",
        Code::QuotaExceeded => "QuotaExceeded",
        Code::DeadlineExceeded => "DeadlineExceeded",
        Code::Cancelled => "Cancelled",
        Code::Unavailable => "Unavailable",
        Code::Indeterminate => "Indeterminate",
        Code::ReceiptExpired => "ReceiptExpired",
    };
    let effect = match error.effect {
        EffectObservation::NotDispatched => "NotDispatched",
        EffectObservation::ResponseObserved => "ResponseObserved",
        EffectObservation::Indeterminate => "Indeterminate",
    };
    format!("{reason} operation_effect={effect}")
}

// A dropped owner wait is not evidence that an effect did not happen. This
// guard also covers an import timeout handled by the guest before it returns.
struct HostWait<'a> {
    facts: &'a Mutex<Facts>,
    operation: &'static str,
    completed: bool,
}
impl Drop for HostWait<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.facts
                .lock()
                .expect("Plugin observations")
                .host_issues
                .insert(format!("{}:unconfirmed", self.operation));
        }
    }
}

#[async_trait]
impl PluginHostOwner for ObservedOwner {
    async fn call(&self, request: Request) -> Result<Response, PluginHostError> {
        let operation = match &request {
            Request::Begin { .. } => {
                let result = self.owner.call(request).await;
                if let Ok(Response::Invocation { invocation_id, .. }) = &result {
                    // The owner issues UUIDs. Never echo a malformed wire value.
                    if !invocation_id.is_empty()
                        && invocation_id.len() <= 1024
                        && invocation_id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                    {
                        self.facts.lock().expect("Plugin observations").invocation =
                            Some(invocation_id.clone());
                    }
                }
                return result;
            }
            Request::Authorize { operation, .. } => match operation {
                Operation::Admit => {
                    let result = self.owner.call(request).await;
                    self.facts.lock().expect("Plugin observations").admitted =
                        matches!(result, Ok(Response::Authorized));
                    return result;
                }
                Operation::Publish => {
                    self.facts
                        .lock()
                        .expect("Plugin observations")
                        .publish_requested = true;
                    return self.owner.call(request).await;
                }
                Operation::Send { .. } => "authorize_send",
                Operation::Open { .. } => "authorize_open",
                Operation::Log => "authorize_log",
            },
            Request::Send { .. } => "send",
            Request::DataMutate { .. } => "data_mutate",
            Request::Log { .. } => "log",
            Request::Open { .. } => "open",
            Request::ResolveTicket { .. } => "resolve_ticket",
            Request::ReadTicket { .. } => "read_ticket",
            Request::DataGet { .. } => "data_get",
            Request::DataList { .. } => "data_list",
            Request::DataLookupMutation { .. } => "data_lookup_mutation",
            Request::Cancel { .. } | Request::Prepare { .. } | Request::Service { .. } => {
                return self.owner.call(request).await;
            }
        };
        let mut wait = HostWait {
            facts: &self.facts,
            operation,
            completed: false,
        };
        let result = self.owner.call(request).await;
        wait.completed = true;
        let mut facts = self.facts.lock().expect("Plugin observations");
        match (operation, &result) {
            (_, Err(e)) => {
                facts
                    .host_issues
                    .insert(format!("{operation}:{:?}:{:?}", e.code, e.effect));
            }
            ("send", Ok(Response::Response { .. }))
            | ("data_mutate", Ok(Response::DataMutated { .. }))
            | ("log", Ok(Response::Logged)) => {
                facts
                    .observed_effects
                    .insert(format!("{operation}:ResponseObserved"));
            }
            ("send" | "data_mutate" | "log", _) => {
                facts.host_issues.insert(format!("{operation}:unconfirmed"));
            }
            _ => (),
        }
        result
    }
}
