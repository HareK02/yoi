//! Transport contract for multiple subscriptions over one connection.
//!
//! Manages subscriptions separately from a single Worker's [`crate::Method`] and
//! [`crate::Event`]. The endpoint owns authorization and selector resolution;
//! it does not accept Workspace scope from clients. Each subscription snapshot
//! anchors subsequent events; reconnecting replaces public state.
//!
//! Worker snapshots use public DTOs, not stored logs, keeping storage replay rules
//! out of clients. Committed history and uncommitted output stay separate;
//! subsequent history-commit events are matched by entry ID. Reasoning and internal
//! extension payloads are not exposed in conversation views.
//!
//! Input acceptance, stream deltas, and history commits are distinct boundaries;
//! live notifications alone do not establish durable state or completed results.
//! Turn boundaries also differ from individual generation requests. Transport
//! retries before streaming are retry notifications for the same generation request.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::Event as WorkerProtocolEvent;

pub const SUBSCRIPTION_PROTOCOL_VERSION: u16 = 2;
/// Browser/runtime wire guardrails. These bounds are generated into the Workspace
/// Browser validator so aggregate limits remain part of the Rust-owned contract.
pub const MAX_SUBSCRIPTION_STRING_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SUBSCRIPTION_COLLECTION_ITEMS: usize = 100_000;
pub const MAX_SUBSCRIPTION_VALUE_DEPTH: usize = 64;
pub const MAX_SUBSCRIPTION_VALUE_NODES: usize = 250_000;
pub const MAX_CORRELATION_ID_BYTES: usize = 128;
pub const MAX_RESOURCE_ID_BYTES: usize = 256;
pub const MAX_WORKER_IDS_PER_SELECTOR: usize = 256;
pub const MAX_REJECTION_MESSAGE_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriptionValidationError {
    UnsupportedProtocolVersion {
        actual: u16,
    },
    EmptyIdentifier {
        field: &'static str,
    },
    IdentifierTooLong {
        field: &'static str,
        max_bytes: usize,
    },
    InvalidIdentifier {
        field: &'static str,
    },
    InvalidMessaging,
    EmptyWorkerSelection,
    TooManyWorkers {
        max: usize,
    },
    DuplicateWorkerId {
        worker_id: String,
    },
    EmptyRejectionMessage,
    RejectionMessageTooLong {
        max_bytes: usize,
    },
    SelectorSnapshotMismatch,
    SelectorEventMismatch,
    UnselectedWorker {
        worker_id: String,
    },
}

impl fmt::Display for SubscriptionValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedProtocolVersion { actual } => write!(
                formatter,
                "unsupported subscription protocol version {actual}; expected {SUBSCRIPTION_PROTOCOL_VERSION}"
            ),
            Self::EmptyIdentifier { field } => write!(formatter, "{field} must not be empty"),
            Self::IdentifierTooLong { field, max_bytes } => {
                write!(formatter, "{field} exceeds {max_bytes} bytes")
            }
            Self::InvalidIdentifier { field } => write!(
                formatter,
                "{field} must be trimmed and must not contain control characters"
            ),
            Self::InvalidMessaging => formatter.write_str("invalid messaging payload"),
            Self::EmptyWorkerSelection => {
                formatter.write_str("worker_lifecycle requires at least one worker id")
            }
            Self::TooManyWorkers { max } => {
                write!(formatter, "worker selector exceeds {max} worker ids")
            }
            Self::DuplicateWorkerId { worker_id } => {
                write!(
                    formatter,
                    "worker selector contains duplicate id {worker_id:?}"
                )
            }
            Self::EmptyRejectionMessage => {
                formatter.write_str("subscription rejection message must not be empty")
            }
            Self::RejectionMessageTooLong { max_bytes } => write!(
                formatter,
                "subscription rejection message exceeds {max_bytes} bytes"
            ),
            Self::SelectorSnapshotMismatch => {
                formatter.write_str("subscription snapshot does not match its selector")
            }
            Self::SelectorEventMismatch => {
                formatter.write_str("subscription event does not match its selector")
            }
            Self::UnselectedWorker { worker_id } => {
                write!(formatter, "worker {worker_id:?} is outside the selector")
            }
        }
    }
}

impl std::error::Error for SubscriptionValidationError {}

macro_rules! bounded_identifier {
    ($name:ident, $field:literal, $max:expr) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
        #[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, SubscriptionValidationError> {
                let value = value.into();
                validate_identifier($field, &value, $max)?;
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_inner(self) -> String {
                self.0
            }

            pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
                validate_identifier($field, &self.0, $max)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }
    };
}

bounded_identifier!(
    SubscriptionRequestId,
    "request_id",
    MAX_CORRELATION_ID_BYTES
);
bounded_identifier!(SubscriptionId, "subscription_id", MAX_CORRELATION_ID_BYTES);
bounded_identifier!(SubscriptionWorkerId, "worker_id", MAX_RESOURCE_ID_BYTES);
bounded_identifier!(
    SubscriptionWorkdirId,
    "working_directory_id",
    MAX_RESOURCE_ID_BYTES
);

fn validate_identifier(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), SubscriptionValidationError> {
    if value.is_empty() {
        return Err(SubscriptionValidationError::EmptyIdentifier { field });
    }
    if value.len() > max_bytes {
        return Err(SubscriptionValidationError::IdentifierTooLong { field, max_bytes });
    }
    if value.trim() != value || value.chars().any(char::is_control) {
        return Err(SubscriptionValidationError::InvalidIdentifier { field });
    }
    Ok(())
}

fn validate_repository_key(value: &str) -> Result<(), SubscriptionValidationError> {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || bytes.first() == Some(&b'-')
        || bytes.last() == Some(&b'-')
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
    {
        return Err(SubscriptionValidationError::InvalidIdentifier {
            field: "repository_key",
        });
    }
    Ok(())
}

fn validate_rejection_message(message: &str) -> Result<(), SubscriptionValidationError> {
    if message.is_empty() {
        return Err(SubscriptionValidationError::EmptyRejectionMessage);
    }
    if message.len() > MAX_REJECTION_MESSAGE_BYTES {
        return Err(SubscriptionValidationError::RejectionMessageTooLong {
            max_bytes: MAX_REJECTION_MESSAGE_BYTES,
        });
    }
    Ok(())
}

/// A bounded, canonical worker-id set. Ordering on the wire and in equality/hash
/// semantics is lexical, so equivalent selectors aggregate to one upstream key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SubscriptionWorkerIds(Vec<SubscriptionWorkerId>);

impl SubscriptionWorkerIds {
    pub fn new(
        worker_ids: impl IntoIterator<Item = SubscriptionWorkerId>,
    ) -> Result<Self, SubscriptionValidationError> {
        let mut worker_ids = worker_ids.into_iter().collect::<Vec<_>>();
        if worker_ids.is_empty() {
            return Err(SubscriptionValidationError::EmptyWorkerSelection);
        }
        if worker_ids.len() > MAX_WORKER_IDS_PER_SELECTOR {
            return Err(SubscriptionValidationError::TooManyWorkers {
                max: MAX_WORKER_IDS_PER_SELECTOR,
            });
        }
        for worker_id in &worker_ids {
            worker_id.validate()?;
        }
        worker_ids.sort_unstable();
        for pair in worker_ids.windows(2) {
            if pair[0] == pair[1] {
                return Err(SubscriptionValidationError::DuplicateWorkerId {
                    worker_id: pair[0].to_string(),
                });
            }
        }
        Ok(Self(worker_ids))
    }

    pub fn as_slice(&self) -> &[SubscriptionWorkerId] {
        &self.0
    }

    pub fn contains(&self, worker_id: &SubscriptionWorkerId) -> bool {
        self.0.binary_search(worker_id).is_ok()
    }

    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        Self::new(self.0.clone()).map(|_| ())
    }
}

impl<'de> Deserialize<'de> for SubscriptionWorkerIds {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let worker_ids = Vec::<SubscriptionWorkerId>::deserialize(deserializer)?;
        Self::new(worker_ids).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "topic", rename_all = "snake_case")]
pub enum EventSubscriptionSelector {
    RuntimeWorkers,
    WorkerLifecycle {
        worker_ids: SubscriptionWorkerIds,
    },
    WorkerProtocol {
        worker_id: SubscriptionWorkerId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime_id: Option<String>,
        /// Saved internal Session identity, resolved within the selected parent.
        /// This selects a read-only conversation, not another Runtime Worker.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        internal_session_id: Option<String>,
    },
    /// Server-derived Workspace projection. Workspace identity comes from the
    /// authenticated connection and is deliberately absent from this selector.
    WorkspaceWorkers,
    /// Typed extension point for the later Workdir subscription slice.
    WorkspaceWorkdirs,
    /// Authenticated personal feed invalidations, never a client-selected account.
    UserNotifications,
}

impl EventSubscriptionSelector {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        match self {
            Self::WorkerLifecycle { worker_ids } => worker_ids.validate(),
            Self::WorkerProtocol {
                worker_id,
                runtime_id,
                internal_session_id,
            } => {
                worker_id.validate()?;
                if let Some(runtime_id) = runtime_id {
                    validate_identifier("runtime_id", runtime_id, MAX_RESOURCE_ID_BYTES)?;
                }
                if let Some(session_id) = internal_session_id {
                    validate_identifier("internal_session_id", session_id, MAX_RESOURCE_ID_BYTES)?;
                }
                Ok(())
            }
            Self::RuntimeWorkers
            | Self::WorkspaceWorkers
            | Self::WorkspaceWorkdirs
            | Self::UserNotifications => Ok(()),
        }
    }

    pub fn selects_worker(&self, worker_id: &SubscriptionWorkerId) -> bool {
        match self {
            Self::RuntimeWorkers | Self::WorkspaceWorkers => true,
            Self::WorkerLifecycle { worker_ids } => worker_ids.contains(worker_id),
            Self::WorkerProtocol {
                worker_id: selected,
                ..
            } => selected == worker_id,
            Self::WorkspaceWorkdirs | Self::UserNotifications => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SubscriptionFrame {
    pub protocol_version: u16,
    #[serde(flatten)]
    pub payload: SubscriptionFramePayload,
}

impl SubscriptionFrame {
    pub fn new(payload: SubscriptionFramePayload) -> Self {
        Self {
            protocol_version: SUBSCRIPTION_PROTOCOL_VERSION,
            payload,
        }
    }

    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        if self.protocol_version != SUBSCRIPTION_PROTOCOL_VERSION {
            return Err(SubscriptionValidationError::UnsupportedProtocolVersion {
                actual: self.protocol_version,
            });
        }
        self.payload.validate()
    }
}

/// Direction is explicit at the outer envelope, while concrete message kinds
/// remain typed within each lane.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "frame", content = "message", rename_all = "snake_case")]
pub enum SubscriptionFramePayload {
    Request(SubscriptionRequest),
    Response(SubscriptionResponse),
    Event(SubscriptionEvent),
    WorkerProtocol(SubscriptionWorkerProtocolMethod),
    MessagingRequest(subjektiv_api::MessagingRequest),
    MessagingResponse(subjektiv_api::MessagingResponse),
    MessagingEvent(subjektiv_api::MessagingEvent),
}

impl SubscriptionFramePayload {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        match self {
            Self::Request(request) => request.validate(),
            Self::Response(response) => response.validate(),
            Self::Event(event) => event.validate(),
            Self::WorkerProtocol(message) => message.validate(),
            Self::MessagingRequest(message) => {
                if message.validate() {
                    Ok(())
                } else {
                    Err(SubscriptionValidationError::InvalidMessaging)
                }
            }
            Self::MessagingResponse(message) => {
                if message.validate() {
                    Ok(())
                } else {
                    Err(SubscriptionValidationError::InvalidMessaging)
                }
            }
            Self::MessagingEvent(message) => {
                if message.validate() {
                    Ok(())
                } else {
                    Err(SubscriptionValidationError::InvalidMessaging)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SubscriptionWorkerProtocolMethod {
    pub subscription_id: SubscriptionId,
    pub method: crate::Method,
}

impl SubscriptionWorkerProtocolMethod {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        self.subscription_id.validate()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum SubscriptionRequest {
    SubscribeEvents {
        request_id: SubscriptionRequestId,
        selector: EventSubscriptionSelector,
    },
    UnsubscribeEvents {
        request_id: SubscriptionRequestId,
        subscription_id: SubscriptionId,
    },
    /// Trusted Server-to-Runtime control lane. Browser WorkerProtocol frames
    /// remain separate; the Server owns request correlation and attribution.
    #[cfg_attr(feature = "typescript", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    WorkerProtocolMethod {
        request_id: SubscriptionRequestId,
        subscription_id: SubscriptionId,
        method: crate::Method,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_source: Option<crate::AuthenticatedInputSource>,
    },
    /// Refresh the paired snapshot/live stream without replacing the upstream
    /// subscription identity or its captured execution lease.
    RefreshEvents {
        request_id: SubscriptionRequestId,
        subscription_id: SubscriptionId,
    },
}

impl SubscriptionRequest {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        match self {
            Self::SubscribeEvents {
                request_id,
                selector,
            } => {
                request_id.validate()?;
                selector.validate()
            }
            Self::UnsubscribeEvents {
                request_id,
                subscription_id,
            }
            | Self::RefreshEvents {
                request_id,
                subscription_id,
            }
            | Self::WorkerProtocolMethod {
                request_id,
                subscription_id,
                ..
            } => {
                request_id.validate()?;
                subscription_id.validate()
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "result", content = "payload", rename_all = "snake_case")]
pub enum SubscriptionResponse {
    Subscribed {
        request_id: SubscriptionRequestId,
        subscription_id: SubscriptionId,
        selector: EventSubscriptionSelector,
        snapshot: SubscriptionSnapshot,
    },
    Unsubscribed {
        request_id: SubscriptionRequestId,
        subscription_id: SubscriptionId,
    },
    /// Direct replies belong only to the requesting downstream, never the
    /// shared live event stream or replay cache.
    WorkerProtocolMethodResult {
        request_id: SubscriptionRequestId,
        subscription_id: SubscriptionId,
        events: Vec<WorkerProtocolEvent>,
    },
    SnapshotRefreshed {
        request_id: SubscriptionRequestId,
        subscription_id: SubscriptionId,
        snapshot: SubscriptionSnapshot,
    },
    SubscriptionRejected {
        request_id: SubscriptionRequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subscription_id: Option<SubscriptionId>,
        code: SubscriptionRejectionCode,
        message: String,
    },
}

impl SubscriptionResponse {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        match self {
            Self::Subscribed {
                request_id,
                subscription_id,
                selector,
                snapshot,
                ..
            } => {
                request_id.validate()?;
                subscription_id.validate()?;
                selector.validate()?;
                snapshot.validate_for_selector(selector)
            }
            Self::SnapshotRefreshed {
                request_id,
                subscription_id,
                snapshot,
            } => {
                request_id.validate()?;
                subscription_id.validate()?;
                snapshot.validate()
            }
            Self::Unsubscribed {
                request_id,
                subscription_id,
            }
            | Self::WorkerProtocolMethodResult {
                request_id,
                subscription_id,
                ..
            } => {
                request_id.validate()?;
                subscription_id.validate()
            }
            Self::SubscriptionRejected {
                request_id,
                subscription_id,
                message,
                ..
            } => {
                request_id.validate()?;
                if let Some(subscription_id) = subscription_id {
                    subscription_id.validate()?;
                }
                validate_rejection_message(message)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionRejectionCode {
    InvalidRequest,
    UnsupportedProtocolVersion,
    UnsupportedSelector,
    Unauthorized,
    ResourceNotFound,
    CapacityExceeded,
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionTerminationCode {
    Lagged,
    ResourceGone,
    Unauthorized,
    ServerShutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum SubscriptionEvent {
    Event {
        subscription_id: SubscriptionId,
        payload: SubscriptionEventPayload,
    },
    SubscriptionClosed {
        subscription_id: SubscriptionId,
        code: SubscriptionTerminationCode,
        message: String,
    },
}

impl SubscriptionEvent {
    pub fn subscription_id(&self) -> &SubscriptionId {
        match self {
            Self::Event {
                subscription_id, ..
            }
            | Self::SubscriptionClosed {
                subscription_id, ..
            } => subscription_id,
        }
    }

    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        match self {
            Self::Event {
                subscription_id,
                payload,
                ..
            } => {
                subscription_id.validate()?;
                payload.validate()
            }
            Self::SubscriptionClosed {
                subscription_id,
                message,
                ..
            } => {
                subscription_id.validate()?;
                validate_rejection_message(message)
            }
        }
    }

    pub fn validate_for_selector(
        &self,
        selector: &EventSubscriptionSelector,
    ) -> Result<(), SubscriptionValidationError> {
        self.validate()?;
        match self {
            Self::Event { payload, .. } => payload.validate_for_selector(selector),
            Self::SubscriptionClosed { .. } => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionWorkerState {
    Idle,
    Running,
    Paused,
    Stopped,
}

/// Whether the Workspace Server has a current Runtime observation for a Worker.
///
/// `Unavailable` deliberately does not imply `Stopped`: it means the last observed
/// lifecycle state is retained while the Runtime observation source is unavailable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionWorkerAvailability {
    #[default]
    Observed,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SubscriptionWorkerWorkdirAttachment {
    /// Stable Worker-local routing alias.
    pub alias: String,
    /// Runtime-internal Repository id. Workspace-facing TypeScript contracts
    /// omit this field and use `repository_key` for Repository Workdirs. Both
    /// Repository fields are absent for non-Repository Workdirs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub repository_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_key: Option<String>,
    pub working_directory_id: SubscriptionWorkdirId,
}

impl SubscriptionWorkerWorkdirAttachment {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        validate_identifier(
            "workdir_attachment_alias",
            &self.alias,
            MAX_RESOURCE_ID_BYTES,
        )?;
        self.working_directory_id.validate()?;
        match (&self.repository_id, &self.repository_key) {
            (Some(repository_id), None) => {
                validate_identifier("repository_id", repository_id, MAX_RESOURCE_ID_BYTES)
            }
            (None, Some(repository_key)) => validate_repository_key(repository_key),
            (None, None) => Ok(()),
            (Some(_), Some(_)) => Err(SubscriptionValidationError::InvalidIdentifier {
                field: "repository_authority",
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SubscriptionWorkerJob {
    pub job_id: String,
    pub attempt_id: String,
    pub purpose: String,
}

impl SubscriptionWorkerJob {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        validate_identifier("job_id", &self.job_id, MAX_RESOURCE_ID_BYTES)?;
        validate_identifier("attempt_id", &self.attempt_id, MAX_RESOURCE_ID_BYTES)?;
        validate_identifier("job_purpose", &self.purpose, MAX_RESOURCE_ID_BYTES)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SubscriptionWorker {
    /// Opaque Runtime-owned Restore observation identity, never a display-state hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(optional = nullable))]
    pub restore_observation_token: Option<String>,
    pub worker_id: SubscriptionWorkerId,
    /// Set by the Workspace Server when projecting a Runtime-owned Worker to clients.
    /// Runtime producers leave this unset because the connection identifies the Runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_id: Option<String>,
    /// Workspace-scoped canonical resource key. Runtime producers leave this unset;
    /// Workspace-facing projections must populate it before publishing the Worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_key: Option<String>,
    /// Freshness of the Runtime-backed observation carried by this projection.
    /// `Unavailable` preserves catalog membership without claiming that execution stopped.
    #[serde(default)]
    pub availability: SubscriptionWorkerAvailability,
    /// Latest foreground state observed from the Worker. This remains
    /// absent until an authoritative Worker snapshot/event has been applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_state: Option<crate::WorkerStateSnapshot>,
    /// Runtime-owned lifecycle when observed; absent for registry-only membership.
    /// Never inferred from the last catalog status or transport availability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<crate::WorkerLifecycleState>,
    /// Last Runtime catalog status; not current execution-lifecycle authority.
    pub state: SubscriptionWorkerState,
    #[serde(default)]
    pub has_running_internal_workers: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Backend-owned Job binding. Runtime producers leave this unset; the
    /// Workspace projection enriches both snapshots and live updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<SubscriptionWorkerJob>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workdir_attachments: Vec<SubscriptionWorkerWorkdirAttachment>,
}

impl SubscriptionWorker {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        self.worker_id.validate()?;
        if let Some(token) = &self.restore_observation_token {
            validate_identifier("restore_observation_token", token, MAX_RESOURCE_ID_BYTES)?;
        }
        if let Some(runtime_id) = &self.runtime_id {
            validate_identifier("runtime_id", runtime_id, MAX_RESOURCE_ID_BYTES)?;
        }
        if let Some(resource_key) = &self.resource_key {
            validate_identifier("resource_key", resource_key, MAX_RESOURCE_ID_BYTES)?;
        }
        if let Some(job) = &self.job {
            job.validate()?;
        }
        let mut aliases = HashSet::new();
        let mut workdir_ids = HashSet::new();
        for attachment in &self.workdir_attachments {
            attachment.validate()?;
            if !aliases.insert(attachment.alias.as_str()) {
                return Err(SubscriptionValidationError::InvalidIdentifier {
                    field: "workdir_attachment_alias",
                });
            }
            if !workdir_ids.insert(attachment.working_directory_id.as_str()) {
                return Err(SubscriptionValidationError::InvalidIdentifier {
                    field: "working_directory_id",
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SubscriptionWorkdir {
    pub working_directory_id: SubscriptionWorkdirId,
    /// Runtime-internal Repository id. Workspace-facing TypeScript contracts
    /// omit this field and require `repository_key` from the Server projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "typescript", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    pub repository_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_key: Option<String>,
    pub state: String,
}

impl SubscriptionWorkdir {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        self.working_directory_id.validate()?;
        match (&self.repository_id, &self.repository_key) {
            (Some(repository_id), None) => {
                validate_identifier("repository_id", repository_id, MAX_RESOURCE_ID_BYTES)?;
            }
            (None, Some(repository_key)) => validate_repository_key(repository_key)?,
            _ => {
                return Err(SubscriptionValidationError::InvalidIdentifier {
                    field: "repository_authority",
                });
            }
        }
        validate_identifier("workdir_state", &self.state, MAX_RESOURCE_ID_BYTES)?;
        Ok(())
    }
}

/// Workspace-facing Workdir summary. Backend-generated Repository UUIDs never
/// enter this DTO; Workspace Server must resolve the required Repository key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct WorkspaceSubscriptionWorkdir {
    pub working_directory_id: SubscriptionWorkdirId,
    pub repository_key: String,
    pub state: String,
}

impl WorkspaceSubscriptionWorkdir {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        self.working_directory_id.validate()?;
        validate_repository_key(&self.repository_key)?;
        validate_identifier("workdir_state", &self.state, MAX_RESOURCE_ID_BYTES)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "topic", content = "data", rename_all = "snake_case")]
pub enum SubscriptionSnapshot {
    UserNotifications,
    Workers {
        workers: Vec<SubscriptionWorker>,
    },
    WorkerProtocol {
        worker_id: SubscriptionWorkerId,
        events: Vec<WorkerProtocolEvent>,
    },
    WorkspaceWorkdirs {
        workdirs: Vec<WorkspaceSubscriptionWorkdir>,
    },
}

impl SubscriptionSnapshot {
    /// Structural validation when the selector is retained by the receiver.
    /// Consumers must also validate_for_selector against that retained selector.
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        match self {
            Self::UserNotifications => Ok(()),
            Self::Workers { workers } => validate_workers(workers),
            Self::WorkerProtocol { worker_id, .. } => worker_id.validate(),
            Self::WorkspaceWorkdirs { workdirs } => {
                for workdir in workdirs {
                    workdir.validate()?;
                }
                Ok(())
            }
        }
    }

    pub fn validate_for_selector(
        &self,
        selector: &EventSubscriptionSelector,
    ) -> Result<(), SubscriptionValidationError> {
        selector.validate()?;
        match (selector, self) {
            (EventSubscriptionSelector::UserNotifications, Self::UserNotifications) => Ok(()),
            (
                EventSubscriptionSelector::RuntimeWorkers
                | EventSubscriptionSelector::WorkspaceWorkers,
                Self::Workers { workers },
            ) => validate_workers(workers),
            (
                EventSubscriptionSelector::WorkerLifecycle { worker_ids },
                Self::Workers { workers },
            ) => {
                validate_workers(workers)?;
                for worker in workers {
                    if !worker_ids.contains(&worker.worker_id) {
                        return Err(SubscriptionValidationError::UnselectedWorker {
                            worker_id: worker.worker_id.to_string(),
                        });
                    }
                }
                Ok(())
            }
            (
                EventSubscriptionSelector::WorkerProtocol {
                    worker_id: selected,
                    internal_session_id,
                    ..
                },
                Self::WorkerProtocol { worker_id, events },
            ) if selected == worker_id => {
                worker_id.validate()?;
                if let Some(session_id) = internal_session_id
                    && !matches!(events.first(), Some(WorkerProtocolEvent::InternalWorkerSnapshot { snapshot })
                        if &snapshot.worker.session_id == session_id && snapshot.session.is_some())
                {
                    return Err(SubscriptionValidationError::SelectorSnapshotMismatch);
                }
                Ok(())
            }
            (
                EventSubscriptionSelector::WorkspaceWorkdirs,
                Self::WorkspaceWorkdirs { workdirs },
            ) => {
                for workdir in workdirs {
                    workdir.validate()?;
                }
                Ok(())
            }
            _ => Err(SubscriptionValidationError::SelectorSnapshotMismatch),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum SubscriptionEventPayload {
    /// A hint to catch up over HTTP, not notification content or a read receipt.
    UserNotificationsChanged,
    WorkerUpserted {
        worker: SubscriptionWorker,
    },
    WorkerRemoved {
        worker_id: SubscriptionWorkerId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime_id: Option<String>,
    },
    WorkerProtocol {
        worker_id: SubscriptionWorkerId,
        event: WorkerProtocolEvent,
    },
    WorkdirUpserted {
        workdir: WorkspaceSubscriptionWorkdir,
    },
    WorkdirRemoved {
        working_directory_id: SubscriptionWorkdirId,
    },
}

impl SubscriptionEventPayload {
    pub fn validate(&self) -> Result<(), SubscriptionValidationError> {
        match self {
            Self::UserNotificationsChanged => Ok(()),
            Self::WorkerUpserted { worker } => worker.validate(),
            Self::WorkerRemoved {
                worker_id,
                runtime_id,
            } => {
                worker_id.validate()?;
                if let Some(runtime_id) = runtime_id {
                    validate_identifier("runtime_id", runtime_id, MAX_RESOURCE_ID_BYTES)?;
                }
                Ok(())
            }
            Self::WorkerProtocol { worker_id, .. } => worker_id.validate(),
            Self::WorkdirUpserted { workdir } => workdir.validate(),
            Self::WorkdirRemoved {
                working_directory_id,
            } => working_directory_id.validate(),
        }
    }

    pub fn validate_for_selector(
        &self,
        selector: &EventSubscriptionSelector,
    ) -> Result<(), SubscriptionValidationError> {
        selector.validate()?;
        self.validate()?;
        match (selector, self) {
            (EventSubscriptionSelector::UserNotifications, Self::UserNotificationsChanged) => {
                Ok(())
            }
            (
                EventSubscriptionSelector::RuntimeWorkers
                | EventSubscriptionSelector::WorkspaceWorkers,
                Self::WorkerUpserted { .. } | Self::WorkerRemoved { .. },
            ) => Ok(()),
            (
                EventSubscriptionSelector::WorkerLifecycle { worker_ids },
                Self::WorkerUpserted { worker },
            ) if worker_ids.contains(&worker.worker_id) => Ok(()),
            (
                EventSubscriptionSelector::WorkerLifecycle { worker_ids },
                Self::WorkerRemoved { worker_id, .. },
            ) if worker_ids.contains(worker_id) => Ok(()),
            (
                EventSubscriptionSelector::WorkerProtocol {
                    worker_id: selected,
                    ..
                },
                Self::WorkerProtocol { worker_id, .. },
            ) if selected == worker_id => Ok(()),
            (
                EventSubscriptionSelector::WorkspaceWorkdirs,
                Self::WorkdirUpserted { .. } | Self::WorkdirRemoved { .. },
            ) => Ok(()),
            (
                EventSubscriptionSelector::WorkerLifecycle { .. },
                Self::WorkerUpserted { worker },
            ) => Err(SubscriptionValidationError::UnselectedWorker {
                worker_id: worker.worker_id.to_string(),
            }),
            (
                EventSubscriptionSelector::WorkerLifecycle { .. },
                Self::WorkerRemoved { worker_id, .. },
            ) => Err(SubscriptionValidationError::UnselectedWorker {
                worker_id: worker_id.to_string(),
            }),
            _ => Err(SubscriptionValidationError::SelectorEventMismatch),
        }
    }
}

fn validate_workers(workers: &[SubscriptionWorker]) -> Result<(), SubscriptionValidationError> {
    let mut seen = HashSet::with_capacity(workers.len());
    for worker in workers {
        worker.validate()?;
        if !seen.insert((worker.runtime_id.as_deref(), &worker.worker_id)) {
            return Err(SubscriptionValidationError::DuplicateWorkerId {
                worker_id: worker.worker_id.to_string(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker_id(value: &str) -> SubscriptionWorkerId {
        SubscriptionWorkerId::new(value).unwrap()
    }

    fn request_id() -> SubscriptionRequestId {
        SubscriptionRequestId::new("request-1").unwrap()
    }

    fn subscription_id() -> SubscriptionId {
        SubscriptionId::new("subscription-1").unwrap()
    }

    #[test]
    fn worker_projection_preserves_lifecycle_separately_from_catalog_status() {
        let mut worker = worker("worker-1");
        worker.state = SubscriptionWorkerState::Running;
        worker.lifecycle = Some(crate::WorkerLifecycleState::AwaitingRestore);
        let value = serde_json::to_value(&worker).unwrap();
        assert_eq!(value["state"], "running");
        assert_eq!(value["lifecycle"], "awaiting_restore");
        let decoded: SubscriptionWorker = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(decoded, worker);

        let mut unknown = value.clone();
        unknown.as_object_mut().unwrap().remove("lifecycle");
        let decoded: SubscriptionWorker = serde_json::from_value(unknown).unwrap();
        assert_eq!(decoded.lifecycle, None);
        let mut invalid = value;
        invalid["lifecycle"] = "running".into();
        assert!(serde_json::from_value::<SubscriptionWorker>(invalid).is_err());
    }

    #[test]
    fn registry_only_worker_does_not_infer_lifecycle_from_catalog_status() {
        for state in [
            SubscriptionWorkerState::Running,
            SubscriptionWorkerState::Stopped,
        ] {
            for availability in [
                SubscriptionWorkerAvailability::Observed,
                SubscriptionWorkerAvailability::Unavailable,
            ] {
                let mut worker = worker("worker-1");
                worker.state = state;
                worker.availability = availability;
                worker.lifecycle = None;
                let value = serde_json::to_value(&worker).unwrap();
                assert!(value.get("lifecycle").is_none());
                let decoded: SubscriptionWorker = serde_json::from_value(value.clone()).unwrap();
                assert_eq!(decoded.lifecycle, None);
                assert_eq!(decoded.state, state);
                let mut explicit_null = value;
                explicit_null["lifecycle"] = serde_json::Value::Null;
                let decoded: SubscriptionWorker = serde_json::from_value(explicit_null).unwrap();
                assert_eq!(decoded.lifecycle, None);
                assert!(
                    serde_json::to_value(decoded)
                        .unwrap()
                        .get("lifecycle")
                        .is_none()
                );
            }
        }
    }

    fn worker(value: &str) -> SubscriptionWorker {
        SubscriptionWorker {
            lifecycle: Some(crate::WorkerLifecycleState::Active),
            restore_observation_token: None,
            worker_id: worker_id(value),
            runtime_id: None,
            resource_key: None,
            availability: SubscriptionWorkerAvailability::Observed,
            worker_state: None,
            state: SubscriptionWorkerState::Idle,
            has_running_internal_workers: false,
            workspace_id: Some("workspace-1".to_string()),
            display_name: Some(format!("Worker {value}")),
            profile: Some("builtin:coder".to_string()),
            job: None,
            workdir_attachments: Vec::new(),
        }
    }

    #[test]
    fn runtime_and_workspace_repository_identity_projections_do_not_alias() {
        let mut runtime_worker = worker("worker-1");
        runtime_worker
            .workdir_attachments
            .push(SubscriptionWorkerWorkdirAttachment {
                alias: "checkout".to_string(),
                repository_id: Some("01890f47-3c22-7cc0-98c4-dc0c0c07398f".to_string()),
                repository_key: None,
                working_directory_id: SubscriptionWorkdirId::new("workdir-1").unwrap(),
            });
        runtime_worker.validate().unwrap();
        let runtime_json = serde_json::to_value(&runtime_worker).unwrap();
        assert_eq!(
            runtime_json["workdir_attachments"][0]["repository_id"],
            "01890f47-3c22-7cc0-98c4-dc0c0c07398f"
        );
        assert!(
            runtime_json["workdir_attachments"][0]
                .get("repository_key")
                .is_none()
        );

        let mut workspace_worker = worker("worker-1");
        workspace_worker
            .workdir_attachments
            .push(SubscriptionWorkerWorkdirAttachment {
                alias: "checkout".to_string(),
                repository_id: None,
                repository_key: Some("main".to_string()),
                working_directory_id: SubscriptionWorkdirId::new("workdir-1").unwrap(),
            });
        workspace_worker.validate().unwrap();
        let workspace_json = serde_json::to_value(&workspace_worker).unwrap();
        assert_eq!(
            workspace_json["workdir_attachments"][0]["repository_key"],
            "main"
        );
        assert!(
            workspace_json["workdir_attachments"][0]
                .get("repository_id")
                .is_none()
        );

        let workspace_workdir = WorkspaceSubscriptionWorkdir {
            working_directory_id: SubscriptionWorkdirId::new("workdir-1").unwrap(),
            repository_key: "main".to_string(),
            state: "active".to_string(),
        };
        workspace_workdir.validate().unwrap();
        let workdir_json = serde_json::to_value(&workspace_workdir).unwrap();
        assert_eq!(workdir_json["repository_key"], "main");
        assert!(workdir_json.get("repository_id").is_none());
    }

    #[test]
    fn external_worker_attachment_has_no_repository_authority() {
        let mut external_worker = worker("worker-1");
        external_worker
            .workdir_attachments
            .push(SubscriptionWorkerWorkdirAttachment {
                alias: "external".to_string(),
                repository_id: None,
                repository_key: None,
                working_directory_id: SubscriptionWorkdirId::new("external-workdir-1").unwrap(),
            });

        external_worker.validate().unwrap();
        let json = serde_json::to_value(&external_worker).unwrap();
        let attachment = &json["workdir_attachments"][0];
        assert!(attachment.get("repository_id").is_none());
        assert!(attachment.get("repository_key").is_none());
        assert_eq!(attachment["working_directory_id"], "external-workdir-1");
    }

    #[test]
    fn worker_attachment_rejects_ambiguous_repository_authority() {
        let attachment = SubscriptionWorkerWorkdirAttachment {
            alias: "checkout".to_string(),
            repository_id: Some("repository-id".to_string()),
            repository_key: Some("repository-key".to_string()),
            working_directory_id: SubscriptionWorkdirId::new("workdir-1").unwrap(),
        };

        assert!(matches!(
            attachment.validate(),
            Err(SubscriptionValidationError::InvalidIdentifier {
                field: "repository_authority"
            })
        ));
    }

    #[test]
    fn internal_session_selector_preserves_parent_and_saved_identity() {
        let json = serde_json::json!({
            "topic": "worker_protocol", "worker_id": "parent-worker",
            "runtime_id": "runtime", "internal_session_id": "saved-child-session"
        });
        let selector: EventSubscriptionSelector = serde_json::from_value(json.clone()).unwrap();
        selector.validate().unwrap();
        assert_eq!(serde_json::to_value(&selector).unwrap(), json);
        for invalid in ["", " child", "child\n"] {
            let mut invalid_json = json.clone();
            invalid_json["internal_session_id"] = invalid.into();
            let invalid_selector: EventSubscriptionSelector =
                serde_json::from_value(invalid_json).unwrap();
            assert!(invalid_selector.validate().is_err());
        }
        let other: EventSubscriptionSelector = serde_json::from_value(serde_json::json!({
            "topic": "worker_protocol", "worker_id": "another-parent",
            "runtime_id": "runtime", "internal_session_id": "saved-child-session"
        }))
        .unwrap();
        assert_ne!(selector, other);
        let root: EventSubscriptionSelector = serde_json::from_value(serde_json::json!({
            "topic": "worker_protocol", "worker_id": "parent-worker", "runtime_id": "runtime"
        }))
        .unwrap();
        assert_ne!(selector, root);
    }

    #[test]
    fn selected_snapshot_rejects_another_session_or_discovery_only_body() {
        let selector = EventSubscriptionSelector::WorkerProtocol {
            worker_id: worker_id("parent"),
            runtime_id: Some("runtime".into()),
            internal_session_id: Some("child-session".into()),
        };
        let mut snapshot: SubscriptionSnapshot = serde_json::from_value(serde_json::json!({
            "topic": "worker_protocol", "data": {
                "worker_id": "parent", "events": [{
                    "event": "internal_worker_snapshot", "data": {"snapshot": {
                        "worker": {"session_id": "child-session", "name": "child", "kind": "sub_worker"},
                        "session": {"entries": []}, "status": "stopped"
                    }}
                }]
            }
        })).unwrap();
        snapshot.validate_for_selector(&selector).unwrap();
        let SubscriptionSnapshot::WorkerProtocol { events, .. } = &mut snapshot else {
            unreachable!()
        };
        let WorkerProtocolEvent::InternalWorkerSnapshot { snapshot: child } = &mut events[0] else {
            unreachable!()
        };
        child.worker.session_id = "another-session".into();
        assert!(snapshot.validate_for_selector(&selector).is_err());
        let SubscriptionSnapshot::WorkerProtocol { events, .. } = &mut snapshot else {
            unreachable!()
        };
        let WorkerProtocolEvent::InternalWorkerSnapshot { snapshot: child } = &mut events[0] else {
            unreachable!()
        };
        child.worker.session_id = "child-session".into();
        child.session = None;
        assert!(snapshot.validate_for_selector(&selector).is_err());
    }

    #[test]
    fn subscribe_frame_has_stable_versioned_json_shape() {
        let frame = SubscriptionFrame::new(SubscriptionFramePayload::Request(
            SubscriptionRequest::SubscribeEvents {
                request_id: request_id(),
                selector: EventSubscriptionSelector::WorkerLifecycle {
                    worker_ids: SubscriptionWorkerIds::new([
                        worker_id("worker-2"),
                        worker_id("worker-1"),
                    ])
                    .unwrap(),
                },
            },
        ));

        let json = serde_json::to_value(&frame).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "protocol_version": 2,
                "frame": "request",
                "message": {
                    "method": "subscribe_events",
                    "params": {
                        "request_id": "request-1",
                        "selector": {
                            "topic": "worker_lifecycle",
                            "worker_ids": ["worker-1", "worker-2"]
                        }
                    }
                }
            })
        );
        frame.validate().unwrap();
        let decoded: SubscriptionFrame = serde_json::from_value(json).unwrap();
        decoded.validate().unwrap();
    }

    #[test]
    fn subscribed_snapshot_round_trips_and_matches_selector() {
        let frame = SubscriptionFrame::new(SubscriptionFramePayload::Response(
            SubscriptionResponse::Subscribed {
                request_id: request_id(),
                subscription_id: subscription_id(),
                selector: EventSubscriptionSelector::RuntimeWorkers,
                snapshot: SubscriptionSnapshot::Workers {
                    workers: vec![worker("worker-1")],
                },
            },
        ));

        frame.validate().unwrap();
        let json = serde_json::to_string(&frame).unwrap();
        let decoded: SubscriptionFrame = serde_json::from_str(&json).unwrap();
        decoded.validate().unwrap();
    }

    #[test]
    fn worker_selector_is_canonical_and_rejects_duplicates() {
        let first = SubscriptionWorkerIds::new([worker_id("b"), worker_id("a")]).unwrap();
        let second = SubscriptionWorkerIds::new([worker_id("a"), worker_id("b")]).unwrap();
        assert_eq!(first, second);

        let error = SubscriptionWorkerIds::new([worker_id("a"), worker_id("a")]).unwrap_err();
        assert!(matches!(
            error,
            SubscriptionValidationError::DuplicateWorkerId { .. }
        ));
        assert!(serde_json::from_str::<SubscriptionWorkerIds>("[]").is_err());
    }

    #[test]
    fn validation_rejects_invalid_identifiers_and_versions() {
        assert!(matches!(
            SubscriptionRequestId::new(" "),
            Err(SubscriptionValidationError::InvalidIdentifier { .. })
        ));
        let mut frame = SubscriptionFrame::new(SubscriptionFramePayload::Request(
            SubscriptionRequest::UnsubscribeEvents {
                request_id: request_id(),
                subscription_id: subscription_id(),
            },
        ));
        frame.protocol_version = 1;
        assert!(matches!(
            frame.validate(),
            Err(SubscriptionValidationError::UnsupportedProtocolVersion { actual: 1 })
        ));
    }

    #[test]
    fn snapshot_and_events_must_match_selector() {
        let selected = EventSubscriptionSelector::WorkerLifecycle {
            worker_ids: SubscriptionWorkerIds::new([worker_id("worker-1")]).unwrap(),
        };
        let snapshot = SubscriptionSnapshot::Workers {
            workers: vec![worker("worker-2")],
        };
        assert!(matches!(
            snapshot.validate_for_selector(&selected),
            Err(SubscriptionValidationError::UnselectedWorker { .. })
        ));

        let event = SubscriptionEvent::Event {
            subscription_id: subscription_id(),
            payload: SubscriptionEventPayload::WorkerRemoved {
                worker_id: worker_id("worker-2"),
                runtime_id: None,
            },
        };
        assert!(matches!(
            event.validate_for_selector(&selected),
            Err(SubscriptionValidationError::UnselectedWorker { .. })
        ));
        assert!(matches!(
            event.validate_for_selector(&EventSubscriptionSelector::WorkspaceWorkdirs),
            Err(SubscriptionValidationError::SelectorEventMismatch)
        ));
    }

    #[test]
    fn worker_protocol_method_uses_subscription_lane() {
        let frame = SubscriptionFrame::new(SubscriptionFramePayload::WorkerProtocol(
            SubscriptionWorkerProtocolMethod {
                subscription_id: subscription_id(),
                method: crate::Method::ListCompletions {
                    kind: crate::CompletionKind::File,
                    prefix: "src/".to_string(),
                    request_id: None,
                    context: None,
                },
            },
        ));
        frame.validate().unwrap();
        assert_eq!(
            serde_json::to_value(frame).unwrap(),
            serde_json::json!({
                "protocol_version": 2,
                "frame": "worker_protocol",
                "message": {
                    "subscription_id": "subscription-1",
                    "method": {
                        "method": "list_completions",
                        "params": {
                            "kind": "file",
                            "prefix": "src/"
                        }
                    }
                }
            })
        );
    }

    #[test]
    fn runtime_control_frames_are_correlated_and_validate_ids() {
        let frames = [
            SubscriptionFramePayload::Request(SubscriptionRequest::WorkerProtocolMethod {
                request_id: request_id(),
                subscription_id: subscription_id(),
                method: crate::Method::ListCompletions {
                    kind: crate::CompletionKind::File,
                    prefix: "src/".to_string(),
                    request_id: None,
                    context: None,
                },
                input_source: None,
            }),
            SubscriptionFramePayload::Request(SubscriptionRequest::RefreshEvents {
                request_id: request_id(),
                subscription_id: subscription_id(),
            }),
            SubscriptionFramePayload::Response(SubscriptionResponse::WorkerProtocolMethodResult {
                request_id: request_id(),
                subscription_id: subscription_id(),
                events: vec![],
            }),
            SubscriptionFramePayload::Response(SubscriptionResponse::SnapshotRefreshed {
                request_id: request_id(),
                subscription_id: subscription_id(),
                snapshot: SubscriptionSnapshot::WorkerProtocol {
                    worker_id: worker_id("worker-1"),
                    events: vec![],
                },
            }),
        ];
        for payload in frames {
            let frame = SubscriptionFrame::new(payload);
            frame.validate().unwrap();
            let value = serde_json::to_value(&frame).unwrap();
            let decoded: SubscriptionFrame = serde_json::from_value(value.clone()).unwrap();
            decoded.validate().unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), value);
            let params = if value["frame"] == "request" {
                "params"
            } else {
                "payload"
            };
            for field in ["request_id", "subscription_id"] {
                let mut invalid = value.clone();
                invalid["message"][params][field] = " ".into();
                let decoded: SubscriptionFrame = serde_json::from_value(invalid).unwrap();
                assert!(decoded.validate().is_err(), "invalid {field} accepted");
            }
        }
    }

    #[test]
    fn refreshed_snapshot_is_structurally_validated() {
        let response = SubscriptionResponse::SnapshotRefreshed {
            request_id: request_id(),
            subscription_id: subscription_id(),
            snapshot: SubscriptionSnapshot::WorkerProtocol {
                worker_id: SubscriptionWorkerId(" ".to_string()),
                events: vec![],
            },
        };
        assert!(response.validate().is_err());
    }

    #[test]
    fn workspace_snapshot_allows_equal_local_worker_ids_from_distinct_runtimes() {
        let mut first = worker("1");
        first.runtime_id = Some("runtime-a".to_string());
        let mut second = worker("1");
        second.runtime_id = Some("runtime-b".to_string());
        SubscriptionSnapshot::Workers {
            workers: vec![first, second],
        }
        .validate_for_selector(&EventSubscriptionSelector::WorkspaceWorkers)
        .unwrap();
    }

    #[test]
    fn subscription_closed_is_a_typed_server_event() {
        let frame = SubscriptionFrame::new(SubscriptionFramePayload::Event(
            SubscriptionEvent::SubscriptionClosed {
                subscription_id: subscription_id(),
                code: SubscriptionTerminationCode::Lagged,
                message: "resubscribe".to_string(),
            },
        ));
        frame.validate().unwrap();
        assert_eq!(
            serde_json::to_value(frame).unwrap(),
            serde_json::json!({
                "protocol_version": 2,
                "frame": "event",
                "message": {
                    "event": "subscription_closed",
                    "data": {
                        "subscription_id": "subscription-1",
                        "code": "lagged",
                        "message": "resubscribe"
                    }
                }
            })
        );
    }

    #[test]
    fn worker_subscription_state_has_exactly_four_lifecycle_values() {
        for (state, wire) in [
            (SubscriptionWorkerState::Idle, "idle"),
            (SubscriptionWorkerState::Running, "running"),
            (SubscriptionWorkerState::Paused, "paused"),
            (SubscriptionWorkerState::Stopped, "stopped"),
        ] {
            assert_eq!(
                serde_json::to_value(state).unwrap(),
                serde_json::json!(wire)
            );
        }
        assert!(
            serde_json::from_value::<SubscriptionWorkerState>(serde_json::json!("cancelled"))
                .is_err()
        );
    }

    #[test]
    fn personal_notifications_wire_is_invalidation_only_and_rejects_worker_routing() {
        let selector: EventSubscriptionSelector =
            serde_json::from_value(serde_json::json!({"topic":"user_notifications"})).unwrap();
        let snapshot: SubscriptionSnapshot =
            serde_json::from_value(serde_json::json!({"topic":"user_notifications"})).unwrap();
        let payload: SubscriptionEventPayload =
            serde_json::from_value(serde_json::json!({"event":"user_notifications_changed"}))
                .unwrap();
        snapshot.validate_for_selector(&selector).unwrap();
        payload.validate_for_selector(&selector).unwrap();
        assert_eq!(
            serde_json::to_value(&selector).unwrap(),
            serde_json::json!({"topic":"user_notifications"})
        );
        assert_eq!(
            serde_json::to_value(&snapshot).unwrap(),
            serde_json::json!({"topic":"user_notifications"})
        );
        assert_eq!(
            serde_json::to_value(&payload).unwrap(),
            serde_json::json!({"event":"user_notifications_changed"})
        );
        for worker_selector in [
            EventSubscriptionSelector::WorkspaceWorkers,
            EventSubscriptionSelector::WorkspaceWorkdirs,
        ] {
            assert!(snapshot.validate_for_selector(&worker_selector).is_err());
            assert!(payload.validate_for_selector(&worker_selector).is_err());
        }
        assert!(
            SubscriptionSnapshot::Workers { workers: vec![] }
                .validate_for_selector(&selector)
                .is_err()
        );
    }

    #[test]
    fn client_selector_has_no_workspace_scope_field() {
        let json = serde_json::to_value(EventSubscriptionSelector::WorkspaceWorkers).unwrap();
        assert_eq!(json, serde_json::json!({ "topic": "workspace_workers" }));
        assert!(json.get("workspace_id").is_none());
    }
}
