#![doc = include_str!("../README.md")]

pub mod background_failure;
pub mod client_commands;
pub use client_commands::{CLIENT_COMMANDS, ClientCommandSpec, ClientSurface, client_commands_for};
pub mod config;
pub mod control_failure;
pub use config::{
    ConfigApplyAt, ConfigChoice, ConfigDescriptor, ConfigErrorCode, ConfigResponse, ConfigState,
};
pub mod feature_initialization;
pub mod flow_observation;
pub mod identity;
pub mod invocation;
pub mod session_failure;
pub mod startup_failure;
#[cfg(feature = "stream")]
pub mod stream;
pub mod submission_outcome;
pub mod subscription;
#[cfg(feature = "typescript")]
pub mod typescript;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use flow_observation::{WorkerFlowObservation, WorkerFlowState, WorkerFlowStatus};
pub use identity::{WorkerId, WorkerIdParseError};
pub use invocation::{
    FeatureInvocation, FeatureInvocationDescriptor, FeatureInvocationIdentity,
    FeatureInvocationResult, FeatureInvocationStatus, FeatureInvocationSyntax,
    InvocationArgumentDescriptor, InvocationArgumentType, InvocationArgumentValue,
    InvocationClientAdapter, InvocationCompletion, InvocationValidationError, InvocationValue,
    ParsedFeatureInvocation, parse_feature_invocation, quote_invocation_string,
    validate_feature_invocation,
};
pub use submission_outcome::{
    SubmissionFailureReason, SubmissionOutcome, SubmissionOutcomeSummary,
};

/// Allocate an opaque idempotency key for one client Submit request.
pub fn new_submission_request_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn is_false(value: &bool) -> bool {
    !*value
}

// ---------------------------------------------------------------------------
// Method (Client → Worker via Unix Socket)
// ---------------------------------------------------------------------------

/// Trusted Server → Runtime transport header carrying the authenticated
/// browser Account identity for one Worker protocol connection.
///
/// Runtime accepts this only after its normal HTTP authentication succeeds;
/// serialized [`Method`] payloads cannot set authenticated source identity.
pub const AUTHENTICATED_ACCOUNT_ID_HEADER: &str = "x-yoi-authenticated-account-id";

/// Trusted source identity attached by an authenticated transport boundary.
///
/// Public clients cannot select this value directly. Runtime/Backend adapters
/// stamp it before forwarding an accepted Submit or Notify to a Worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuthenticatedInputSource {
    /// Assigned whenever a serialized tracked method crosses an untrusted
    /// protocol boundary. Receivers must handle it exactly like public input.
    UntrustedWire,
    /// Stamped only by the operator-owned Standalone Host after local admission.
    /// This is not a Backend Account or authority accepted from wire fields.
    LocalOperator,
    Account {
        account_id: String,
    },
    Worker {
        runtime_id: String,
        worker_id: String,
    },
    SubWorker {
        session_id: String,
    },
    Backend {
        operation_id: String,
    },
}

impl Default for AuthenticatedInputSource {
    fn default() -> Self {
        Self::UntrustedWire
    }
}

// Tracked methods may carry serialized transport provenance, but wire values
// never grant authority. Keep this field recognized under fail-closed decoding
// while replacing it with UntrustedWire, including malformed/forged values.
fn ignore_wire_input_source<'de, D>(deserializer: D) -> Result<AuthenticatedInputSource, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let _ = serde::de::IgnoredAny::deserialize(deserializer)?;
    Ok(AuthenticatedInputSource::UntrustedWire)
}

impl AuthenticatedInputSource {
    pub fn namespace(&self) -> String {
        match self {
            Self::UntrustedWire => "untrusted-wire".into(),
            Self::LocalOperator => "local-operator".into(),
            Self::Account { account_id } => format!("account:{account_id}"),
            Self::Worker {
                runtime_id,
                worker_id,
            } => format!("worker:{runtime_id}:{worker_id}"),
            Self::SubWorker { session_id } => format!("sub_worker:{session_id}"),
            Self::Backend { operation_id } => format!("backend:{operation_id}"),
        }
    }
}

/// Server-owned receipt partition, independent of client-visible ACK identity.
/// Console Notify keeps its original bounded ID without sharing HTTP/chat receipts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationReceiptScope {
    #[default]
    Source,
    BrowserConsole,
}

impl NotificationReceiptScope {
    pub fn namespace(self, source_namespace: String) -> String {
        match self {
            Self::Source => source_namespace,
            Self::BrowserConsole => format!("browser-console:{source_namespace}"),
        }
    }
}

// Like provenance, a receipt partition is rebound by the authenticated transport.
fn ignore_wire_notification_scope<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<NotificationReceiptScope, D::Error> {
    let _ = serde::de::IgnoredAny::deserialize(deserializer)?;
    Ok(NotificationReceiptScope::Source)
}

/// Caller-owned identity for one state-changing Worker command.
///
/// Commands operate on the controller state at admission time, not a caller's
/// previously observed Run. A controller accepts command ids in strictly
/// increasing order; retrying an accepted id cannot apply it to a later Run.
/// Exact retries must retain the same command kind. Removed preconditions are
/// rejected at the wire boundary rather than treated as arrival-time commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct WorkerCommandEnvelope {
    pub command_id: u64,
}

impl WorkerCommandEnvelope {
    pub fn new(command_id: u64) -> Self {
        Self { command_id }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkerCommandKind {
    Resume,
    Cancel,
    Pause,
    Compact,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkerCommandDisposition {
    Accepted,
    StaleCommandId,
    Conflict,
    InvalidState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct WorkerCommandAcknowledgement {
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
    )]
    pub command_id: u64,
    pub command: WorkerCommandKind,
    pub disposition: WorkerCommandDisposition,
    /// The complete authoritative state observed after command admission.
    pub state: WorkerStateSnapshot,
}

/// Evidence from a command attempt, not Run or maintenance completion.
/// An acknowledgement snapshot is an admission observation, not a current-state update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerCommandResult {
    Acknowledged {
        acknowledgement: WorkerCommandAcknowledgement,
    },
    Unconfirmed {
        command: WorkerCommandKind,
        #[cfg_attr(
            feature = "json-schema",
            schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
        )]
        command_id: Option<u64>,
        delivery: WorkerCommandDelivery,
        reason: WorkerCommandObservationFailure,
    },
    NotDelivered {
        command: WorkerCommandKind,
        #[cfg_attr(
            feature = "json-schema",
            schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
        )]
        command_id: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkerCommandDelivery {
    Enqueued,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkerCommandObservationFailure {
    TimedOut,
    Lagged,
    Closed,
    SendFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", content = "state", rename_all = "snake_case")]
pub enum WorkerState {
    Idle,
    Busy(WorkerBusyState),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", content = "state", rename_all = "snake_case")]
pub enum WorkerBusyState {
    Run(WorkerRunState),
    Maintenance(WorkerMaintenanceState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkerRunState {
    Running,
    Pausing,
    Paused,
    Cancelling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkerMaintenanceState {
    Compacting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct WorkerStateSnapshot {
    /// Source-authored ordering within one Worker execution. Snapshot and live
    /// delivery may overlap; receivers compare source sequences only within that execution.
    /// Advances on changes to any snapshot field, independently of command IDs.
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
    )]
    pub state_sequence: u64,
    /// Highest lifecycle command id observed by this controller instance.
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
    )]
    pub last_command_id: u64,
    /// Most recent Submit request whose controller Run has returned and whose
    /// post-Run state transition has been published. This is a teardown fence,
    /// not a successful-result claim; cancelled and failed Runs may also finish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_finished_submission_request_id: Option<String>,
    pub state: WorkerState,
    /// Read-only projection of committed pinned Flow state. An omitted field from
    /// a source without Flow observation support means unavailable, never no Flow.
    /// Current responses always emit this field; the schema describes that output
    /// even though deserialization accepts older observations without it.
    #[serde(default)]
    #[cfg_attr(feature = "json-schema", schemars(!default))]
    pub flow: WorkerFlowObservation,
}

/// Handles current controller state; input admission is not inferred from past history.
///
/// Distinguishes Run from maintenance. The Runtime catalog's `Stopped` state persists
/// after shutdown and is not part of this controller snapshot.
impl WorkerStateSnapshot {
    pub fn initial() -> Self {
        Self {
            state_sequence: 0,
            last_command_id: 0,
            last_finished_submission_request_id: None,
            flow: WorkerFlowObservation::Unavailable,
            state: WorkerState::Idle,
        }
    }

    /// Compatibility projection for Runtime catalog lifecycle. This value is
    /// never command-admission authority and cannot produce `Stopped`.
    pub fn catalog_status(&self) -> WorkerStatus {
        match self.state {
            WorkerState::Idle => WorkerStatus::Idle,
            WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Paused)) => WorkerStatus::Paused,
            WorkerState::Busy(WorkerBusyState::Run(_))
            | WorkerState::Busy(WorkerBusyState::Maintenance(_)) => WorkerStatus::Running,
        }
    }
}

impl From<WorkerStatus> for WorkerStateSnapshot {
    fn from(status: WorkerStatus) -> Self {
        let state = match status {
            WorkerStatus::Idle | WorkerStatus::Stopped => WorkerState::Idle,
            WorkerStatus::Running => {
                WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Running))
            }
            WorkerStatus::Paused => WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Paused)),
        };
        Self {
            state_sequence: 0,
            last_command_id: 0,
            last_finished_submission_request_id: None,
            flow: WorkerFlowObservation::Unavailable,
            state,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(
    tag = "method",
    content = "params",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Method {
    ConfigList {
        request_id: String,
    },
    ConfigGet {
        request_id: String,
        key: String,
    },
    ConfigSet {
        request_id: String,
        key: String,
        #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
        value: serde_json::Value,
        // Compare the last observed per-key selection/application sequence under
        // the same lock as admission. Exact replay includes this original input,
        // but precedes CAS and returns the original receipt, not current state.
        expected_state_sequence: u64,
    },
    /// Start a best-effort refresh of dynamically discovered provider model
    /// lists (currently the `core.model` catalog). The reply is the current
    /// settings snapshot (`Listed`); completion is observed by re-reading
    /// `ConfigList`, whose `core.model` descriptor metadata reports
    /// per-provider loading/ok/empty/error states. A refresh never changes
    /// the effective selection and never blocks on the network.
    ModelListRefresh {
        request_id: String,
    },
    /// Durably accept typed input for immediate activation or the session FIFO.
    /// Running or Paused Workers queue Submit for a later turn; use Notify for
    /// advisory information to incorporate into work already in progress.
    ///
    /// `submission_request_id` is generated by the authenticated caller and is
    /// used only for idempotent retry. Worker allocates the durable
    /// `submission_id` returned by [`Event::SubmissionAccepted`].
    Submit {
        submission_request_id: String,
        input: Vec<Segment>,
    },
    /// Authenticated transport form of Submit. Trusted adapters replace
    /// public Submit before forwarding it to the Worker.
    #[cfg_attr(feature = "typescript", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    SubmitTracked {
        submission_request_id: String,
        input: Vec<Segment>,
        #[serde(default, deserialize_with = "ignore_wire_input_source")]
        source: AuthenticatedInputSource,
    },
    /// Agent-controlled input: accept only at an Idle controller boundary, never
    /// enqueue behind a run. Unlike human Submit, non-Idle admission is rejected.
    #[cfg_attr(feature = "typescript", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    SubmitIfIdle {
        submission_request_id: String,
        input: Vec<Segment>,
        #[serde(default, deserialize_with = "ignore_wire_input_source")]
        source: AuthenticatedInputSource,
    },
    /// Human-readable text injected into the target Worker's LLM context as a
    /// non-blocking system message. Accepted notifications are delivered at the
    /// next between-turn boundary, or start a coalesced notification run while
    /// the Worker is idle. No side effects beyond LLM context; use
    /// `WorkerEvent` for typed lifecycle reports.
    Notify {
        notification_request_id: String,
        message: String,
    },
    /// Authenticated transport form of Notify.
    #[cfg_attr(feature = "typescript", ts(skip))]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    NotifyTracked {
        notification_request_id: String,
        message: String,
        #[serde(default, deserialize_with = "ignore_wire_notification_scope")]
        receipt_scope: NotificationReceiptScope,
        #[serde(default, deserialize_with = "ignore_wire_input_source")]
        source: AuthenticatedInputSource,
    },
    /// Typed lifecycle report from a child Worker to its direct parent.
    WorkerEvent(WorkerEvent),
    /// Return the authoritative FIFO summary without exposing queued payloads.
    ListPendingSubmissions,
    /// Remove one queued submission. Running or already activated submissions
    /// are immutable and therefore cannot be cancelled here.
    CancelPendingSubmission {
        submission_id: String,
    },
    /// Remove exactly the observed ordered set of submissions, preserving the
    /// active run. Reject if the FIFO content changed before admission.
    ClearPendingSubmissions {
        expected_submission_ids: Vec<String>,
    },
    /// Activate the next queued submission while the Worker is idle. This is an
    /// explicit recovery operation and never resumes a paused run implicitly.
    ContinuePending {
        expected_head_id: String,
    },
    Resume {
        command: WorkerCommandEnvelope,
    },
    Cancel {
        command: WorkerCommandEnvelope,
    },
    /// Stop the in-flight turn and transition to `Paused`.
    ///
    /// Unlike `Cancel` (which discards and returns to `Idle`), a paused
    /// Worker can resume the interrupted work via `Resume`, or accept a
    /// fresh `Submit` (orphan `tool_use` items are closed with a
    /// synthetic tool result before the new user message is appended).
    Pause {
        command: WorkerCommandEnvelope,
    },
    /// Request an explicit compaction while the Worker is otherwise idle.
    ///
    /// This is a typed control method: clients must not send `compact` as a
    /// `Method::Submit` user message.
    Compact {
        command: WorkerCommandEnvelope,
    },
    /// Rewind to just before a user input identified by its public Session entry ID.
    /// Validate the target against the current segment at execution time.
    /// Later appended history is discarded too; tool side effects are not undone.
    RewindTo {
        entry_id: String,
    },
    Shutdown {
        command: WorkerCommandEnvelope,
    },
    /// Request a list of completion candidates from the Worker.
    ///
    /// Reply is sent on the same socket as `Event::Completions` (not
    /// broadcast). The IPC server handles this directly and writes
    /// the response straight back to the requesting socket.
    ListCompletions {
        kind: CompletionKind,
        prefix: String,
        /// Client query identity. Echoed verbatim so identical-prefix ABA
        /// responses cannot cross edits, target switches, or permission changes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<CompletionContext>,
    },
    /// List Workers visible to this Worker from durable Worker state and the spawned-child
    /// registry. This is not a host-wide Worker universe query.
    ListWorkers,
    /// Restore a visible stopped/restorable Worker, or report that it is already
    /// live. Missing state and not-visible state are distinct errors.
    RestoreWorker {
        name: String,
    },
    /// Register another existing Worker as a reciprocal peer of this Worker.
    ///
    /// This is metadata/control state only: it does not ask the target's live
    /// controller for consent, and it must not grant delegated scope,
    /// spawned-child ownership, output cursors, or child lifecycle authority.
    RegisterPeer {
        name: String,
    },
}

/// Typed lifecycle events sent from a child Worker to its parent.
///
/// Delivered in-process to the parent Controller's protocol intake. Agent-visible variants
/// are queued into the notification buffer. Reports are advisory: receivers must check the
/// actual child session before treating its work as complete.
///
/// Retained legacy control-only variants can be decoded from saved history, but do not
/// register live children, delegate scope, or establish a socket callback.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkerEvent {
    /// Child finished one turn and is back to IDLE.
    TurnEnded { worker_name: String },

    /// Engine execution error occurred inside the child's turn.
    ///
    /// Limited to worker runtime failures (provider / tool errors) —
    /// does not include transient method-rejection responses such as
    /// `AlreadyRunning`.
    Errored {
        worker_name: String,
        message: String,
    },

    /// Child has stopped (controller loop is exiting).
    ShutDown { worker_name: String },

    /// Legacy process-child scope report retained for saved Session decoding only.
    /// Live Controllers ignore it; only the Host-owned Internal registry grants child scope.
    ScopeSubDelegated {
        /// Sub-delegating Worker (= the sender itself).
        parent_worker: String,
        /// Name of the grandchild Worker.
        sub_worker: String,
        /// Unix-socket path where the grandchild is reachable.
        sub_socket: PathBuf,
        /// Scope delegated to the grandchild.
        scope: Vec<ScopeRule>,
    },
}

/// Separates child reports into control handling and model-facing notifications.
///
/// Scope registration updates are control-only and do not wake the parent's model.
/// Messages may arrive out of order; child notifications prompt state checks,
/// not proof of completed artifacts or validation.
impl WorkerEvent {
    /// Whether this event should become an agent-visible notification/history item.
    ///
    /// Control-plane-only events still travel over the same wire enum and still
    /// run receiver side effects, but they must not wake the parent LLM or enter
    /// the notification buffer.
    pub fn should_notify_agent(&self) -> bool {
        match self {
            WorkerEvent::TurnEnded { .. }
            | WorkerEvent::Errored { .. }
            | WorkerEvent::ShutDown { .. } => true,
            WorkerEvent::ScopeSubDelegated { .. } => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Segment — typed pieces of a user submission
// ---------------------------------------------------------------------------

/// One typed piece of a user submission.
///
/// `Method::Submit` and `Event::UserMessage` carry `Vec<Segment>`. Dumb
/// clients (CLI piping, scripts) only need to produce a single
/// `Segment::Text`; richer clients (TUI / GUI) construct typed atoms
/// (paste chips, file refs) and
/// send them through directly so the Worker side never has to re-parse a
/// flattened string.
///
/// Forward compat: payloads with unknown `kind` deserialize to
/// `Segment::Unknown`. Worker treats this the same as known-but-unresolved
/// variants — emits an alert and inserts a `[unknown input segment]`
/// placeholder into the LLM context so neither user nor LLM is blind to
/// the dropped intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PasteArtifactMediaType {
    TextPlainUtf8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PasteArtifactAvailability {
    Available,
    Unavailable,
    IntegrityFailed,
}

impl PasteArtifactMediaType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TextPlainUtf8 => "text/plain; charset=utf-8",
        }
    }
}

impl PasteArtifactAvailability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unavailable => "unavailable",
            Self::IntegrityFailed => "integrity_failed",
        }
    }
}

/// Session-owned reference to a large pasted-input artifact.
///
/// The reference contains only bounded integrity and provenance metadata. The
/// artifact body remains in session storage and is available to the model only
/// through the scoped paste-artifact tools installed by Worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct PasteArtifactRef {
    pub artifact_id: String,
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
    )]
    pub created_at_ms: u64,
    pub media_type: PasteArtifactMediaType,
    /// Availability observed when this immutable reference was committed.
    /// Reads revalidate storage and integrity rather than trusting this field.
    pub availability: PasteArtifactAvailability,
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
    )]
    pub byte_len: u64,
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
    )]
    pub char_count: u64,
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
    )]
    pub line_count: u64,
    pub sha256: String,
    pub source_entry_id: String,
}

/// Availability recorded for an uploaded client-local file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum UploadedFileAvailability {
    Available,
    Unavailable,
    IntegrityFailed,
}

impl UploadedFileAvailability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unavailable => "unavailable",
            Self::IntegrityFailed => "integrity_failed",
        }
    }
}

/// Session-owned immutable reference to a client-local uploaded file.
///
/// Upload transports return an unbound reference. Worker fills
/// `source_entry_id` immediately before the containing user input is committed;
/// committed Session Log and public snapshot records therefore always retain
/// the durable source-entry identity without storing the file body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct UploadedFileRef {
    pub artifact_id: String,
    pub file_name: String,
    pub media_type: String,
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
    )]
    pub created_at_ms: u64,
    pub availability: UploadedFileAvailability,
    #[cfg_attr(
        feature = "json-schema",
        schemars(range(min = 0, max = 9_007_199_254_740_991_u64))
    )]
    pub byte_len: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_entry_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Segment {
    /// Free-form text. The fallback every client can produce.
    Text { content: String },
    /// Bracketed-paste capture from a TUI-style client. `id`, `chars`
    /// and `lines` carry the metadata needed to re-render a
    /// `[Clipboard #N | X chars, Y lines]` chip in `Event::UserMessage`
    /// re-broadcast.
    Paste {
        #[cfg_attr(
            feature = "json-schema",
            schemars(range(min = 0, max = 4_294_967_295_u32))
        )]
        id: u32,
        #[cfg_attr(
            feature = "json-schema",
            schemars(range(min = 0, max = 4_294_967_295_u32))
        )]
        chars: u32,
        #[cfg_attr(
            feature = "json-schema",
            schemars(range(min = 0, max = 4_294_967_295_u32))
        )]
        lines: u32,
        content: String,
    },
    /// Internal reference produced when Worker stores a large `Paste` before
    /// committing input. Clients may receive this in history/event projections;
    /// the body is intentionally absent.
    PasteArtifact { artifact: PasteArtifactRef },
    /// Client-local file uploaded into the owning Worker session before submit.
    /// The Session Log stores only this immutable reference, never file bytes or
    /// the client's local path.
    UploadedFile { file: UploadedFileRef },
    /// `@<path>` file-system reference. Worker resolves readable files to
    /// `[File: <path>]` attachments and readable normal directories to shallow
    /// `[Dir: <path>]` listings; the flattened user text keeps the literal
    /// `@<path>` placeholder either way.
    FileRef { path: String },
    /// Explicitly selected, source-qualified Feature invocation. The host never
    /// promotes free text to this variant and validates it against the installed
    /// declaration before execution.
    FeatureInvoke { invocation: FeatureInvocation },
    /// Source-qualified request for the host to start a Flow before committing
    /// this user input. Runtime resolves it through Workspace authority and
    /// replaces it with the entered state's instructions before Worker-side
    /// input resolution.
    /// Request a new Flow instance. Continue a pinned active Flow with ordinary
    /// text and no Flow segment; even the same selector never means continuation.
    Flow { selector: String },
    /// Unknown variant from a newer client. Worker treats this as an
    /// unresolved input — surfaces an alert and inserts a placeholder.
    /// Round-trip is lossy: re-serializing yields `{"kind":"unknown"}`.
    #[serde(other)]
    Unknown,
}

impl Segment {
    /// Convenience constructor for the most common case.
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text { content: s.into() }
    }

    /// Flatten a segment slice into the single string the LLM receives
    /// as a user message. Pure — no I/O, no alerts. Callers that need
    /// to surface user-visible alerts for unresolved refs should do so
    /// alongside this call (Worker does so at submit time).
    ///
    /// Sigil-prefixed variants (`FileRef`) flatten back to their literal
    /// sigil form (`@<path>`) when converted to text.
    /// content (e.g. file body or shallow directory listing for `FileRef`) is
    /// delivered as separate `Item::system_message`s adjacent to the user
    /// message; the resolution itself is the caller's job. `Unknown` falls back to
    /// a bracketed placeholder since there is no sigil to render.
    pub fn flatten_to_text(segments: &[Segment]) -> String {
        let mut out = String::new();
        for seg in segments {
            match seg {
                Segment::Text { content } => out.push_str(content),
                Segment::Paste { content, .. } => out.push_str(content),
                Segment::PasteArtifact { artifact } => {
                    use std::fmt::Write as _;
                    let _ = write!(
                        out,
                        "[Large paste stored as artifact {}: {} bytes, {} chars, {} lines, {}, {}, created at {} ms, sha256 {}; use SearchInputArtifact and ReadInputArtifact to inspect it]",
                        artifact.artifact_id,
                        artifact.byte_len,
                        artifact.char_count,
                        artifact.line_count,
                        artifact.media_type.as_str(),
                        artifact.availability.as_str(),
                        artifact.created_at_ms,
                        artifact.sha256
                    );
                }
                Segment::UploadedFile { file } => {
                    use std::fmt::Write as _;
                    let _ = write!(
                        out,
                        "[Attached file {} stored as input artifact {}: {} bytes, {}, {}, created at {} ms, sha256 {}; use Read with source={{kind:session_attachment,artifact_id:\"{}\"}} or ReadInputArtifact/SearchInputArtifact for text and page-labelled embedded PDF text (not OCR); ViewImage with that source, when offered, presents supported image bytes (otherwise image presentation is unavailable); current Session binding/authority required; common file Interface entry /input-attachments/{}]",
                        file.file_name,
                        file.artifact_id,
                        file.byte_len,
                        file.media_type,
                        file.availability.as_str(),
                        file.created_at_ms,
                        file.sha256,
                        file.artifact_id,
                        file.artifact_id
                    );
                }
                Segment::FileRef { path } => {
                    out.push('@');
                    out.push_str(path);
                }
                Segment::FeatureInvoke { invocation } => {
                    out.push_str(&invocation.display_input());
                }
                Segment::Flow { selector } => {
                    out.push_str("[Flow: ");
                    out.push_str(selector);
                    out.push(']');
                }
                Segment::Unknown => {}
            }
        }
        out
    }
}

/// Treats input acceptance and model-history inclusion as separate boundaries.
///
/// Submit/Notify receipts do not imply execution success; the corresponding Event
/// reports committed history. Human Submit requests use a waiting FIFO, while agents
/// use SubmitIfIdle only when Idle, never implicitly scheduling the next Run.
/// Pause/Resume suspend and resume a Run independently of new Submit acceptance;
/// Resume does not create a new user message.
impl Method {
    /// Convenience: a `Submit` carrying a single `Segment::Text`.
    /// Used by dumb clients, inter-Worker tools, and tests that only have
    /// a string to forward.
    pub fn submit_text(submission_request_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self::Submit {
            submission_request_id: submission_request_id.into(),
            input: vec![Segment::text(text)],
        }
    }
}

// ---------------------------------------------------------------------------
// Event (Worker → Client via Unix Socket broadcast)
// ---------------------------------------------------------------------------

/// Presentation category for an Internal Worker exposed through its parent's
/// protocol stream. Internal Workers never become independently addressable
/// protocol subjects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum InternalWorkerKind {
    SubWorker,
    Service { kind: String },
}

/// Stable parent-owned lifecycle for one compaction run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CompactionLifecycle {
    pub schema_version: u32,
    pub compaction_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_worker: Option<InternalWorkerRef>,
    pub state: CompactionLifecycleState,
    /// Milliseconds since the Unix epoch.
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_segment_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CompactionLifecycleState {
    Running,
    Done,
    Failed,
    Interrupted,
}

/// Stable presentation identity for one parent-owned Internal Worker session.
/// `name` is display-only; `session_id` is the identity used by clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct InternalWorkerRef {
    pub session_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub kind: InternalWorkerKind,
}

/// A known Feature-owned child whose saved Session cannot be restored.
/// `child_id` is a stable registry identity, not a Session or executable target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SubWorkerRestoreDiagnostic {
    pub child_id: String,
    pub name: String,
    pub error: String,
}

/// Reconnect state for one visible Internal Worker. The parent serializes
/// snapshot publication and subsequent live events on the same ordered stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct InternalWorkerSnapshot {
    pub worker: InternalWorkerRef,
    /// Present only in a selected conversation snapshot. Discovery never embeds
    /// retained history, and unavailable sessions remain explicit metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionSnapshot>,
    /// Public execution metadata for this child. Older snapshots and service
    /// workers may omit it; clients must never substitute the parent's values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub greeting: Option<Greeting>,
    /// Exact execution-owned state and source sequence. Absent when the source is
    /// unavailable; catalog status cannot reconstruct a live snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<WorkerStateSnapshot>,
    #[serde(default)]
    pub status: WorkerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "InFlightSnapshot::is_empty")]
    pub in_flight: InFlightSnapshot,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub internal_workers: Vec<InternalWorkerSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sub_worker_restore_diagnostics: Vec<SubWorkerRestoreDiagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ToolResultDisposition {
    #[default]
    Success,
    Error,
    Interrupted,
    Cancelled,
    OutcomeUnknown,
}

/// Durable acceptance result for one idempotent Submit request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SubmissionDisposition {
    Started,
    /// Input is durably held in the session FIFO until eligible for activation.
    Queued,
}

/// Bounded public projection of one pending submission. Only a short display
/// preview is exposed; full payload segments and provenance remain in the log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct PendingSubmissionSummary {
    pub submission_id: String,
    /// Single-line display text, at most 240 Unicode scalars plus an ellipsis.
    /// Absent on older runtimes. Never used to reconstruct the submitted input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub accepted_at_ms: u64,
    pub segment_count: u32,
    pub byte_len: u64,
}

/// Session-owned FIFO content projection used by snapshots and live events.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct PendingSubmissionsSnapshot {
    /// Retained request outcomes, including failures with no user turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<SubmissionOutcomeSummary>,
    #[serde(default)]
    pub notification_count: u32,
    /// Ordered display-only previews of waiting notifications, each bounded like
    /// PendingSubmissionSummary::preview. Older runtimes omit this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notification_previews: Vec<String>,
    #[serde(default)]
    pub head_id: Option<String>,
    #[serde(default)]
    pub submissions: Vec<PendingSubmissionSummary>,
}

/// Canonical, storage-independent projection of committed session history.
///
/// Worker protocols expose this DTO instead of append-log records. New
/// storage variants can therefore be added without teaching every client how
/// to replay the durable log format.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SessionSnapshot {
    #[serde(default)]
    pub pending_submissions: PendingSubmissionsSnapshot,
    pub entries: Vec<SessionSnapshotEntry>,
}

/// One user-visible conversation turn. A turn starts at a canonical user entry
/// and contains every public committed entry until the next user entry.
/// `turn_id` is the stable `entry_id` of that first user entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SessionConversationTurn {
    pub turn_id: String,
    pub entries: Vec<SessionSnapshotEntry>,
}

/// The immediate parent lineage and the stable real-user boundary adopted from it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SessionHistoryLineageBoundary {
    pub lineage_id: String,
    /// Canonical public form of the final user-visible turn at the exact
    /// provider boundary. Entries after that boundary are excluded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted_through_turn: Option<SessionConversationTurn>,
}

/// Bounded backward page over the adopted conversation lineage.
///
/// Turns remain chronological within a page. `next_cursor` is an opaque,
/// identity-bound boundary for the page immediately preceding `turns`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SessionHistoryPage {
    pub session_id: String,
    /// Stable identity of the adopted active lineage used to fence stale pages.
    pub lineage_id: String,
    /// Older lineage identities that the active lineage fully adopted through
    /// one or more consecutive Compact rotations. Clients may retain already
    /// loaded turns when their prior lineage appears here, while replacing the
    /// cursor with this page's boundary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compact_ancestor_lineage_ids: Vec<String>,
    /// Immediate parent relationship used to retain only the adopted prefix
    /// across fork/rewind refreshes that have no newest-page overlap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_lineage: Option<SessionHistoryLineageBoundary>,
    pub turns: Vec<SessionConversationTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SessionEntryProvenance {
    HumanInput,
    WorkerInput,
    FlowInstruction,
    BackendInstruction,
    ModelOutput,
    ToolOutput,
    DerivedSummary,
    LegacyUnknown,
}

/// Public use decisions contain no Feature identity or private payload. Absence
/// denotes the older projection contract, not permission to expose System input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SessionEntryUsePolicy {
    pub observation_readable: bool,
    pub memory_evidence: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SessionSnapshotEntry {
    /// Stable identity from durable history metadata, or a deterministic
    /// identity derived from the legacy segment and log position.
    pub entry_id: String,
    /// Timestamp copied from the durable log record that commits this entry.
    pub timestamp: u64,
    pub provenance: SessionEntryProvenance,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived_from: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_policy: Option<SessionEntryUsePolicy>,
    #[serde(flatten)]
    pub data: SessionSnapshotEntryData,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RunYieldReason {
    Compaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RunResumeSource {
    Compaction,
    Pause,
    Notification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RunFailureKind {
    Engine,
    Compaction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionSnapshotEntryData {
    ConfigApplied {
        key: String,
        #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
        previous: serde_json::Value,
        #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
        value: serde_json::Value,
    },
    UserInput {
        segments: Vec<Segment>,
    },
    Message {
        role: SessionMessageRole,
        content: Vec<SessionContentPart>,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    ToolResult {
        call_id: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<SessionToolAttachment>,
    },
    SystemItem {
        item_kind: String,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
        data: Option<serde_json::Value>,
    },
    /// Durable, non-terminal control return from one logical Run. This is not a
    /// completed run and must not be used to infer the current Worker state.
    RunYielded {
        reason: RunYieldReason,
        active_run_turn_count: usize,
    },
    /// Durable boundary immediately before Engine execution resumes. The source
    /// distinguishes automatic compaction continuation from an intentional
    /// user-pause resume; it does not prove that later model output occurred.
    RunResumed {
        source: RunResumeSource,
        active_run_turn_count: usize,
    },
    /// Snapshot-only replay of persisted invocation/usage records. These are
    /// accounting metadata, never model context or conversation rows.
    Invoke {
        trigger: InvokeKind,
    },
    Usage {
        input_tokens: u64,
        cache_read_input_tokens: u64,
        output_tokens: u64,
    },
    /// Display-only accounting reconstructed from persisted run/usage records.
    RunStats {
        elapsed_ms: u64,
        requests: u64,
        upload_tokens: u64,
        output_tokens: u64,
    },
    /// Saved execution result, not evidence that the requested work was fulfilled.
    RunCompleted {
        result: RunResult,
    },
    /// Durable terminal for an intentional cancellation. Consumers must not
    /// present this lifecycle result as an execution failure.
    RunCancelled,
    RunError {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<RunFailureKind>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SessionMessageRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionContentPart {
    Text { text: String },
    Refusal { refusal: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct SessionToolAttachment {
    /// Stable, bounded identity derived from the owning Session entry, attachment
    /// position, and immutable image bytes. It is a locator, not a bearer secret.
    pub attachment_id: String,
    pub media_type: String,
    pub byte_len: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum Event {
    Greeting {
        greeting: Greeting,
    },
    ConfigResult {
        request_id: String,
        result: ConfigResponse,
    },
    /// Durable Submit acceptance. A `Queued` receipt follows the durable FIFO
    /// checkpoint. A `Started` receipt follows the pending activation checkpoint;
    /// the corresponding [`Event::UserMessage`] marks the later history commit.
    /// Repeating the same request id and exact payload returns the same receipt
    /// without appending or activating twice.
    SubmissionAccepted {
        submission_request_id: String,
        submission_id: String,
        disposition: SubmissionDisposition,
        #[serde(default)]
        outcome: SubmissionOutcome,
    },
    /// Correlated rejection before durable acceptance.
    SubmissionRejected {
        submission_request_id: String,
        message: String,
    },
    /// Durable notification acceptance. The request identity is persisted with
    /// the notification receipt before this event is emitted. Repeating the
    /// same request id and exact payload returns the same acknowledgement
    /// without appending the notification twice.
    NotificationAccepted {
        notification_request_id: String,
    },
    /// Correlated notification rejection before durable acceptance.
    NotificationRejected {
        notification_request_id: String,
        message: String,
    },
    /// Complete FIFO replacement following enqueue, activation, cancel, or clear.
    /// Clients replace their pending view in stream order; reconnect uses the snapshot.
    PendingSubmissionsChanged {
        pending: PendingSubmissionsSnapshot,
    },
    /// A user input message persisted as `LogEntry::AnnotatedUserInput` and
    /// activated for a turn. Broadcast to every subscribed client so TUI / GUI
    /// instances show the same user line that reconnect snapshots replay.
    UserMessage {
        /// Stable durable history identity. Older mixed-version producers omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
        segments: Vec<Segment>,
    },
    /// A canonical assistant/tool entry has committed to durable history.
    /// Streaming events remain the in-flight authority; this event supplies the
    /// stable identity used to reconcile that live block with paged history.
    SessionEntryCommitted {
        entry: SessionSnapshotEntry,
    },
    /// One agent-injected system item committed to history.
    ///
    /// Carries the allowlisted JSON form of `session_store::PublicSystemItem`,
    /// not the storage record. Its descriptive `kind` is independent from the
    /// typed `presentation` used for notification, reminder, or context rendering.
    /// Private Feature payloads and prompt provenance are never event data.
    ///
    /// One event per `LogEntry::AnnotatedSystemItem` commit. Disk-side and
    /// wire-side are 1:1.
    SystemItem {
        /// Stable durable history identity. Synthetic compatibility events omit it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_id: Option<String>,
        #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
        item: serde_json::Value,
    },
    /// A new self-driving cycle has begun (IDLE → active transition).
    ///
    /// Marker event for the start of an Invoke range; the range extends
    /// implicitly until the next `InvokeStart`. Fires for every accepted
    /// `Method::Submit` (kind=`UserSend`), `Method::Notify` (kind=`Notify`),
    /// `Method::WorkerEvent` re-injection (kind=`WorkerEvent`), and any other
    /// IDLE-breaking trigger. Mid-run interrupts (e.g. hook output,
    /// typed system reminder insertion that doesn't break IDLE) do not
    /// emit `InvokeStart` — they appear as `SystemItem` only.
    ///
    /// Carries `kind` only; the payload (user text / notify message /
    /// worker event body) is delivered separately via the immediately
    /// following `UserMessage` / `SystemItem` event.
    InvokeStart {
        kind: InvokeKind,
        /// Timestamp of the persisted Invoke, not the client's attach time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp_ms: Option<u64>,
    },
    /// One AgentTurn boundary opened. An AgentTurn is a maximal run of
    /// LLM generation calls whose input messages are identical (i.e.
    /// retries from network errors / 5xx / stream disconnects collapse
    /// into the same AgentTurn). When the input changes (a new tool
    /// result lands, a user interrupts, etc.), the next LLM call belongs
    /// to a new AgentTurn.
    ///
    /// `turn` is the AgentTurn index from `Engine::turn_count`.
    ///
    /// Currently retry is not yet implemented (`agen-stream-continuation`)
    /// so AgentTurn and `LlmCall` fire 1:1, but the contract here is
    /// the AgentTurn boundary; consumers that want per-LLM-call signals
    /// must subscribe to `LlmCallStart` / `LlmCallEnd` instead.
    TurnStart {
        turn: usize,
    },
    /// AgentTurn closed.
    TurnEnd {
        turn: usize,
        result: TurnResult,
    },
    /// One LLM generation call started (1 request → 1 generation, retry
    /// included). Multiple `LlmCall*` pairs may fire inside a single
    /// `TurnStart` / `TurnEnd` pair when a request is retried; today
    /// they fire 1:1 because retry is not implemented.
    ///
    /// `llm_call` is the worker-wide running counter from
    /// `Engine::llm_call_count`.
    LlmCallStart {
        llm_call: usize,
    },
    /// LLM generation call ended.
    LlmCallEnd {
        llm_call: usize,
    },
    /// A transport-level LLM request retry has been scheduled.
    ///
    /// This is operational state for clients to render while the worker is
    /// waiting in backoff. It is not part of conversation history.
    LlmRetry {
        llm_call: usize,
        /// The attempt that just failed. 1 origin.
        failed_attempt: u32,
        max_attempts: u32,
        wait_ms: u64,
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        error: String,
    },
    /// Stream generation was interrupted after events had begun and the worker
    /// is continuing with a follow-up LLM request.
    LlmContinuation {
        llm_call: usize,
        attempt: u32,
        max_attempts: u32,
        reason: String,
    },
    TextDelta {
        text: String,
    },
    TextDone {
        text: String,
    },
    /// A reasoning / thinking block has started.
    ///
    /// Always paired with a `ThinkingDone`. `ThinkingDelta` is optional:
    /// some providers (or some configurations) emit thinking metadata
    /// without plaintext, in which case Start → Done arrive with no
    /// deltas in between. Multiple thinking blocks per turn are allowed.
    ThinkingStart,
    ThinkingDelta {
        text: String,
    },
    /// Thinking block completed. `text` is the full accumulated body
    /// (empty string when the provider didn't emit plaintext).
    ThinkingDone {
        text: String,
    },
    ToolCallStart {
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        id: String,
        json: String,
    },
    ToolCallDone {
        id: String,
        name: String,
        arguments: String,
    },
    ToolResult {
        id: String,
        /// Short human-readable summary. Always present; used by clients
        /// that only want a 1-line rendering (e.g. collapsed views).
        summary: String,
        /// Full tool output. Absent when the tool chose to return
        /// summary-only, or when the result was pruned.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disposition: Option<ToolResultDisposition>,
        #[serde(default)]
        is_error: bool,
    },
    /// Token accounting for one LLM request.
    ///
    /// `input_tokens` is the prompt prefix occupancy (cache reads /
    /// cache writes included), as normalised by the worker layer.
    /// `cache_read_input_tokens` is the cache-hit subset of that
    /// occupancy; subtracting it yields the "net upload" the client
    /// actually paid full price to send on this request, which is what
    /// the TUI status line accumulates per turn.
    Usage {
        /// Present for usage delivered from the committed session-log lane.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp_ms: Option<u64>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_input_tokens: Option<u64>,
    },
    /// Authoritative current-context occupancy after a non-request boundary.
    ///
    /// Unlike [`Event::Usage`], this is not cumulative request traffic. It lets
    /// connected clients converge with reconnect snapshots after run completion,
    /// compaction, rewind, and other history rewrites. `None` explicitly means
    /// the current value is unavailable and stale occupancy must be cleared.
    ContextUsage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<ContextUsage>,
    },
    RunEnd {
        result: RunResult,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
    /// Sent exactly once at the start of every client connection.
    ///
    /// `entries` is the session-log mirror at subscribe time, serialised
    /// as the JSON form of `session_store::LogEntry`. This is the
    /// bulk-reconstruction lane: clients walk the entries to seed their
    /// derived view.
    ///
    /// `greeting` and `status` accompany the snapshot so clients render
    /// worker identity and current controller state without an extra round
    /// trip.
    ///
    /// Live updates after the snapshot arrive through the streaming
    /// events (`TextDelta` / `ToolCall*` / `ToolResult` / etc.) plus
    /// role-specific entry events (`SegmentRotated` / `SystemItem`) —
    /// there is no generic "every committed entry" broadcast.
    Snapshot {
        session: SessionSnapshot,
        greeting: Greeting,
        /// Full live execution state. `Stopped` remains Runtime
        /// catalog authority and is deliberately not represented here.
        state: WorkerStateSnapshot,
        /// Unfinished model output that has already streamed in the current
        /// run but is not yet represented by committed snapshot entries.
        #[serde(default, skip_serializing_if = "InFlightSnapshot::is_empty")]
        in_flight: InFlightSnapshot,
        /// Parent-owned Internal Worker sessions visible to this client.
        /// Service-private Internal Workers are deliberately excluded.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        internal_workers: Vec<InternalWorkerSnapshot>,
        /// Unrestorable children remain diagnostics on their accessible parent;
        /// they do not create Session identities or control targets.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sub_worker_restore_diagnostics: Vec<SubWorkerRestoreDiagnostic>,
    },
    /// A live event from a parent-owned Internal Worker. The payload reuses the
    /// normal Worker event vocabulary while the wrapper carries stable origin
    /// identity. Apply in arrival order on the parent's serialized stream; a
    /// reconnect snapshot replaces the projection before live events resume.
    InternalWorker {
        worker: InternalWorkerRef,
        event: Box<Event>,
    },
    /// Discovery has no session body; an explicitly selected subscription carries
    /// the body here while preserving unknown retained execution metadata.
    InternalWorkerSnapshot {
        snapshot: InternalWorkerSnapshot,
    },
    /// The parent-owned forwarding stream can no longer attest this session or
    /// its descendants. Retain identity/history, but reject queued live state
    /// until a fresh parent snapshot explicitly restores observation.
    InternalWorkerObservationUnavailable {
        worker: InternalWorkerRef,
    },
    /// Terminal removal fence for one parent-owned Internal Worker session.
    ///
    /// Clients discard the matching child and descendants, then ignore later
    /// nested events for this identity until an authoritative snapshot replaces
    /// the projection.
    InternalWorkerRemoved {
        worker: InternalWorkerRef,
    },
    /// Server-side segment log rotated to a fresh `SegmentStart`.
    ///
    /// Fires on compaction and on auto-fork when the store head drifts
    /// A compaction/fork has replaced the authoritative segment. Clients drop
    /// their derived view and reseed from the canonical committed snapshot.
    SegmentRotated {
        session: SessionSnapshot,
    },
    /// Current Worker controller status. Broadcast on every controller-level
    /// transition and included in `History` snapshots for late attach.
    WorkerState {
        snapshot: WorkerStateSnapshot,
    },
    CommandAcknowledged {
        acknowledgement: WorkerCommandAcknowledgement,
    },
    /// Bounded, provider-owned command telemetry for the live Console. This is
    /// intentionally not a history entry and is reconstructed from
    /// `Snapshot.in_flight.commands` after reconnect.
    Command {
        event: CommandEvent,
    },
    /// Reply to `Method::ListCompletions`. Delivered only to the
    /// requesting socket (not broadcast). `entries` is empty when no
    /// candidates match or when the requested kind has no resolver
    /// wired up.
    Completions {
        kind: CompletionKind,
        #[serde(default)]
        prefix: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<CompletionContext>,
        entries: Vec<CompletionEntry>,
    },
    /// A rewind has truncated the authoritative session. `session` is the
    /// retained canonical snapshot clients should use to reseed display state.
    RewindApplied {
        session: SessionSnapshot,
        input: Vec<Segment>,
        summary: RewindSummary,
    },
    /// Reply to `Method::ListWorkers`. Payload is a stable JSON value so the Worker
    /// crate can evolve discovery fields without introducing a protocol
    /// dependency on session-store.
    WorkersListed {
        #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
        workers: serde_json::Value,
    },
    /// Reply to `Method::RestoreWorker`.
    WorkerRestored {
        #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
        result: serde_json::Value,
    },
    /// Reply to `Method::RegisterPeer`.
    PeerRegistered {
        #[cfg_attr(feature = "typescript", ts(type = "unknown"))]
        result: serde_json::Value,
    },
    Alert(Alert),
    /// Latest memory extract/consolidation lifecycle event for UI observability.
    ///
    /// This is not part of LLM history or prompt context; clients may display it
    /// briefly as operational status.
    MemoryWorker(MemoryWorkerEvent),
    /// Runtime-only compaction progress. `None` clears the current status.
    /// This never enters Session history and carries no operation or Segment identity.
    CompactionProgress {
        compaction: Option<InFlightCompaction>,
    },
    /// Legacy compaction lifecycle event retained for wire read compatibility.
    CompactStart {
        lifecycle: CompactionLifecycle,
    },
    /// Compaction completed and the session was rotated.
    CompactDone {
        lifecycle: CompactionLifecycle,
    },
    /// Compaction failed or was cancelled. The session is unchanged.
    CompactFailed {
        lifecycle: CompactionLifecycle,
    },
    Shutdown,
}

/// User-facing alert emitted from the Worker layer.
///
/// This is a separate channel from `tracing` (developer logs): entries
/// here are assembled explicitly by the Worker when a condition should be
/// surfaced to the person driving the client. Keep messages short and
/// human-readable.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct Alert {
    /// Stable only within the emitting live Worker; not durable alert history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<AlertPosition>,
    pub level: AlertLevel,
    pub source: AlertSource,
    pub message: String,
    /// Milliseconds since the Unix epoch.
    pub timestamp_ms: i64,
}

/// Display anchor captured at emission, resolved when pending text is committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AlertPosition {
    Start,
    AfterEntry { entry_id: String },
    AfterToolCall { call_id: String },
    AfterInFlight { block_id: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct MemoryWorkerEvent {
    pub worker: String,
    pub status: String,
    pub run_id: String,
    pub trigger: String,
    pub reason: String,
    /// Human-readable compact form for actionbar rendering.
    pub message: String,
    /// Milliseconds since the Unix epoch.
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AlertLevel {
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AlertSource {
    Worker,
    Engine,
    Compactor,
    AgentsMd,
}

/// Kind of completion requested by `Method::ListCompletions`.
///
/// `File` is the existing `@` path lane. `Feature` lists installed chat
/// invocations. `FeatureArgument` resolves a declared argument using the
/// source-qualified [`CompletionContext`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CompletionKind {
    File,
    Feature,
    FeatureArgument,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CompletionContext {
    pub invocation: FeatureInvocationIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument: Option<String>,
}

/// One completion candidate for a prefix query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CompletionEntry {
    pub value: String,
    #[serde(default)]
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation: Option<FeatureInvocationDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct RewindSummary {
    pub truncated_to_entries: usize,
    pub discarded_entries: usize,
    pub tool_side_effect_warning: bool,
}

/// Live provider-owned command status. These values are operational Console
/// state only and are never appended to Worker history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Running,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CommandStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CommandStreamSlice {
    pub start_offset: u64,
    pub end_offset: u64,
    pub content: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct CommandSnapshot {
    pub command_id: String,
    pub tool_call_id: Option<String>,
    pub status: CommandStatus,
    pub started_at_ms: u64,
    pub observed_at_ms: u64,
    pub last_output_at_ms: Option<u64>,
    pub stdout: CommandStreamSlice,
    pub stderr: CommandStreamSlice,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandEvent {
    Started {
        command_id: String,
        tool_call_id: Option<String>,
        observed_at_ms: u64,
    },
    Output {
        command_id: String,
        stream: CommandStream,
        start_offset: u64,
        end_offset: u64,
        content: String,
        observed_at_ms: u64,
    },
    Terminal {
        command_id: String,
        status: CommandStatus,
        exit_code: Option<i32>,
        stdout_end_offset: u64,
        stderr_end_offset: u64,
        observed_at_ms: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CompactionPhase {
    Preparing,
    Summarizing,
    Committing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    Manual,
    PreRun,
    RequestThreshold,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct InFlightCompaction {
    pub phase: CompactionPhase,
    pub started_at_ms: u64,
    pub trigger: CompactionTrigger,
}

/// Unfinished model output and active command state included in
/// `Event::Snapshot` for clients that attach while work is still streaming.
///
/// These blocks are presentation state only: they are reconstructed from the
/// active Worker controller and must not be treated as committed assistant
/// history. Finalized assistant items continue to come from ordinary snapshot
/// entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct InFlightSnapshot {
    /// Live-Worker identities parallel to the blocks actually included below.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_ids: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<InFlightBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<CommandSnapshot>,
    /// The currently running compaction, if any.
    ///
    /// This is lifecycle progress only. Candidate history and the staged
    /// Segment remain private until the Segment is activated atomically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<InFlightCompaction>,
}

impl InFlightSnapshot {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.commands.is_empty() && self.compaction.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InFlightBlock {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "is_false")]
        finished: bool,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "is_false")]
        finished: bool,
    },
    ToolCall {
        id: String,
        name: String,
        args: String,
        #[serde(default, skip_serializing_if = "InFlightToolCallState::is_pending")]
        state: InFlightToolCallState,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum InFlightToolCallState {
    #[default]
    Pending,
    StreamingArgs,
    Done,
}

impl InFlightToolCallState {
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }
}

/// Public reasoning configuration resolved for the model client.
///
/// This deliberately exposes only the effective provider control, not the
/// Worker manifest or provider credentials. The tagged shape prevents token
/// budgets from being presented as effort labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReasoningConfig {
    Effort { effort: String },
    BudgetTokens { budget_tokens: i32 },
}

/// Provenance of the current-context token count in a [`Greeting`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ContextTokenSource {
    /// Provider-reported input occupancy from the most recent LLM request.
    Measured,
    /// Current history projected from the Worker's token accounting records.
    Estimated,
}

/// Current prompt-context occupancy, distinct from cumulative run traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ContextUsage {
    pub tokens: u64,
    pub source: ContextTokenSource,
}

/// Worker self-description rendered by clients when a session starts empty.
///
/// Snapshot metadata contains only resolved public execution information so
/// clients do not need their own copy of the manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct Greeting {
    pub worker_name: String,
    pub cwd: String,
    pub provider: String,
    pub model: String,
    /// Effective reasoning control. Absent means unspecified or unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningConfig>,
    pub scope_summary: String,
    pub tools: Vec<String>,
    /// Resolved effective model context window in tokens. Legacy producers use
    /// zero when this is unavailable; clients must treat that as unknown.
    #[serde(default)]
    pub context_window: u64,
    /// Legacy numeric mirror retained for mixed-version clients.
    #[serde(default)]
    pub context_tokens: u64,
    /// Typed current-context value. Older snapshots omit it; clients may fall
    /// back to `context_tokens` only when `context_window` is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<ContextUsage>,
}

// ---------------------------------------------------------------------------
// Supporting types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    #[default]
    Idle,
    Running,
    Paused,
    Stopped,
}

/// Runtime-owned execution lifecycle, independent of the last catalog status.
/// Only `Active` asserts that a current execution can expose controller snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WorkerLifecycleState {
    NotStarted,
    AwaitingRestore,
    Active,
    Stopped,
    Creating,
    Restoring,
    Stopping,
    RecoveryRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TurnResult {
    Finished,
    Paused,
}

/// Kind of trigger that opened a new Invoke (IDLE → active) range.
///
/// One Invoke groups all entries from this trigger up to the next
/// `Invoke` marker. The kind is the only payload — content (user text,
/// notify message, worker event body) is delivered by the immediately
/// following Turn entry, not by the marker itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum InvokeKind {
    /// `Method::Submit` — a user submission.
    UserSend,
    /// `Method::Notify` — free-text notification injected into history.
    Notify,
    /// `Method::WorkerEvent` — typed lifecycle report from a child Worker.
    WorkerEvent,
    /// A typed system reminder that crosses an IDLE boundary (mid-run
    /// reminders that don't break IDLE are SystemItem-only and do not
    /// open a new Invoke).
    SystemReminder,
    /// Cron / RemoteTrigger style scheduled wake-up. Reserved; no
    /// producer is wired today but the variant is part of the initial
    /// set so future schedulers don't have to amend the wire enum.
    Wakeup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RunResult {
    Finished,
    Paused,
    LimitReached,
    /// The logical Run ended because the user intentionally cancelled it after
    /// observable work. Unlike `RolledBack`, committed history is retained.
    Cancelled,
    /// The accepted Method::Submit produced no assistant/tool output before
    /// user interruption, so the Worker rolled the submit-time turn state back
    /// to its pre-submit snapshot. Clients should treat the Worker as Idle and
    /// restore the just-submitted input into the editable composer if desired.
    RolledBack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    AlreadyRunning,
    NotRunning,
    NotPaused,
    ProviderError,
    ToolError,
    InvalidRequest,
    Internal,
}

// ---------------------------------------------------------------------------
// Scope rule / permission (wire type)
//
// Defined here so that both `manifest` (config parsing) and `protocol`
// itself (inter-worker messaging such as `WorkerEvent::ScopeSubDelegated`) can
// reference the same type without introducing a reverse dependency.
// ---------------------------------------------------------------------------

/// A single allow or deny rule inside a scope configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ScopeRule {
    /// Target path. Must be absolute by the time a `Scope` is built from
    /// this rule — relative paths are resolved per-layer against the
    /// manifest file's directory (cwd for overlay layers) before cascade
    /// merge.
    pub target: PathBuf,
    /// Permission level this rule grants (allow) or caps strictly below
    /// (deny).
    pub permission: Permission,
    /// When `false`, the rule only matches the target itself and its
    /// direct children. Defaults to `true`.
    #[serde(default = "default_recursive")]
    pub recursive: bool,
    /// Which path identity an allow rule uses when symbolic links are
    /// encountered. Deny rules always inspect both identities.
    #[serde(default)]
    pub symlink_policy: SymlinkPolicy,
}

fn default_recursive() -> bool {
    true
}

/// Symbolic-link identity used by one filesystem allow rule.
///
/// `Resolved` is the least authority and the default: access is matched
/// against the provider-resolved target. `Logical` intentionally grants the
/// path as presented through the Workdir, even when it aliases another target.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum SymlinkPolicy {
    #[default]
    Resolved,
    Logical,
}

/// Permission lattice used by [`ScopeRule`].
///
/// The derived `Ord` instance follows declaration order, so
/// `Read < Write`. Allow rules grant the stated level (and by extension
/// everything below); deny rules cap the effective level **strictly
/// below** the stated level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    Read,
    Write,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewind_uses_public_entry_id_without_candidate_or_head_token() {
        let method = Method::RewindTo {
            entry_id: "user-entry".into(),
        };
        let wire = serde_json::json!({"method": "rewind_to", "params": {"entry_id": "user-entry"}});
        assert_eq!(serde_json::to_value(&method).unwrap(), wire);
        assert!(
            matches!(serde_json::from_value::<Method>(wire).unwrap(), Method::RewindTo { entry_id } if entry_id == "user-entry")
        );
        assert!(
            serde_json::from_value::<Method>(serde_json::json!({"method": "list_rewind_targets"}))
                .is_err()
        );
        assert!(serde_json::from_value::<Method>(serde_json::json!({"method": "rewind_to", "params": {"target": {"segment_id": uuid::Uuid::nil(), "user_input_entry_index": 1}, "expected_head_entries": 3}})).is_err());
    }

    #[test]
    fn scope_rule_defaults_to_resolved_symlink_policy() {
        let rule: ScopeRule = serde_json::from_value(serde_json::json!({
            "target": "/workspace",
            "permission": "read"
        }))
        .unwrap();
        assert!(rule.recursive);
        assert_eq!(rule.symlink_policy, SymlinkPolicy::Resolved);

        let logical: ScopeRule = serde_json::from_value(serde_json::json!({
            "target": "/workspace",
            "permission": "read",
            "symlink_policy": "logical"
        }))
        .unwrap();
        assert_eq!(logical.symlink_policy, SymlinkPolicy::Logical);
    }

    #[test]
    fn worker_state_snapshot_wire_shape_has_one_authoritative_state() {
        let snapshot = WorkerStateSnapshot {
            state_sequence: 12,
            last_command_id: 7,
            last_finished_submission_request_id: Some("request-7".to_string()),
            flow: WorkerFlowObservation::Unavailable,
            state: WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Running)),
        };
        let value = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(
            serde_json::from_value::<WorkerStateSnapshot>(value.clone()).unwrap(),
            snapshot
        );
        assert_eq!(
            value,
            serde_json::json!({
                "state_sequence": 12,
                "last_command_id": 7,
                "last_finished_submission_request_id": "request-7",
                "flow": { "kind": "unavailable" },
                "state": {
                    "kind": "busy",
                    "state": { "kind": "run", "state": "running" }
                }
            })
        );
    }

    #[test]
    fn worker_state_snapshot_requires_an_unsigned_source_sequence() {
        let mut value = serde_json::to_value(WorkerStateSnapshot::initial()).unwrap();
        assert_eq!(value["state_sequence"], 0);
        value.as_object_mut().unwrap().remove("state_sequence");
        assert!(serde_json::from_value::<WorkerStateSnapshot>(value.clone()).is_err());
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!("1"),
            serde_json::Value::Null,
        ] {
            value["state_sequence"] = invalid;
            assert!(serde_json::from_value::<WorkerStateSnapshot>(value.clone()).is_err());
        }
    }

    #[test]
    fn method_submit_json_roundtrip_and_run_is_rejected() {
        let json = r#"{"method":"submit","params":{"submission_request_id":"request-1","input":[{"kind":"text","content":"Hello"}]}}"#;
        let method: Method = serde_json::from_str(json).unwrap();
        match &method {
            Method::Submit { input, .. } => {
                assert_eq!(input.len(), 1);
                match &input[0] {
                    Segment::Text { content } => assert_eq!(content, "Hello"),
                    other => panic!("expected Text, got {other:?}"),
                }
            }
            other => panic!("expected Submit, got {other:?}"),
        }
        let serialized = serde_json::to_string(&method).unwrap();
        assert_eq!(serialized, json);
        assert!(
            serde_json::from_str::<Method>(r#"{"method":"run","params":{"input":[]}}"#).is_err()
        );
    }

    #[test]
    fn method_submit_paste_segment_roundtrip() {
        let method = Method::Submit {
            submission_request_id: "request-1".to_string(),
            input: vec![
                Segment::text("see "),
                Segment::Paste {
                    id: 7,
                    chars: 12,
                    lines: 2,
                    content: "line1\nline2".into(),
                },
            ],
        };
        let json = serde_json::to_string(&method).unwrap();
        let decoded: Method = serde_json::from_str(&json).unwrap();
        match decoded {
            Method::Submit { input, .. } => {
                assert_eq!(input.len(), 2);
                match &input[1] {
                    Segment::Paste {
                        id,
                        chars,
                        lines,
                        content,
                    } => {
                        assert_eq!(*id, 7);
                        assert_eq!(*chars, 12);
                        assert_eq!(*lines, 2);
                        assert_eq!(content, "line1\nline2");
                    }
                    other => panic!("expected Paste, got {other:?}"),
                }
            }
            other => panic!("expected Submit, got {other:?}"),
        }
    }

    #[test]
    fn paste_artifact_segment_roundtrips_without_body() {
        let artifact = PasteArtifactRef {
            artifact_id: "019ca7c8-57b6-7f05-8edf-524147aba7b2".to_string(),
            created_at_ms: 1_700_000_000_000,
            media_type: PasteArtifactMediaType::TextPlainUtf8,
            availability: PasteArtifactAvailability::Available,
            byte_len: 65_536,
            char_count: 65_530,
            line_count: 200,
            sha256: "a".repeat(64),
            source_entry_id: "entry-1".to_string(),
        };
        let segment = Segment::PasteArtifact {
            artifact: artifact.clone(),
        };
        let json = serde_json::to_string(&segment).unwrap();
        assert!(!json.contains("pasted body"));
        assert_eq!(serde_json::from_str::<Segment>(&json).unwrap(), segment);
        let projected = Segment::flatten_to_text(&[segment]);
        assert!(projected.contains(&artifact.artifact_id));
        assert!(projected.contains("SearchInputArtifact"));
        assert!(projected.contains("ReadInputArtifact"));
        assert!(!projected.contains("pasted body"));
    }

    #[test]
    fn uploaded_file_segment_roundtrips_without_path_or_body() {
        let file = UploadedFileRef {
            artifact_id: "019ca7c8-57b6-7f05-8edf-524147aba7b3".to_string(),
            file_name: "notes.md".to_string(),
            media_type: "text/markdown".to_string(),
            created_at_ms: 1_700_000_000_001,
            availability: UploadedFileAvailability::Available,
            byte_len: 128,
            sha256: "b".repeat(64),
            source_entry_id: Some("entry-2".to_string()),
        };
        let segment = Segment::UploadedFile { file: file.clone() };
        let json = serde_json::to_string(&segment).unwrap();
        assert!(!json.contains("/home/user/private"));
        assert!(!json.contains("file body"));
        assert_eq!(serde_json::from_str::<Segment>(&json).unwrap(), segment);
        let projected = Segment::flatten_to_text(&[segment]);
        assert!(projected.contains("notes.md"));
        assert!(projected.contains(&file.artifact_id));
        assert!(projected.contains("ReadInputArtifact"));
    }

    #[test]
    fn method_submit_flow_segment_roundtrip() {
        let method = Method::Submit {
            submission_request_id: "request-1".to_string(),
            input: vec![
                Segment::Flow {
                    selector: "builtin:coder-review".to_string(),
                },
                Segment::text("Ticket context"),
            ],
        };
        let json = serde_json::to_string(&method).unwrap();
        assert!(json.contains(r#""kind":"flow""#));
        assert!(json.contains(r#""selector":"builtin:coder-review""#));
        let decoded = serde_json::from_str::<Method>(&json).unwrap();
        assert!(matches!(
            decoded,
            Method::Submit { input, .. }
                if matches!(
                    input.as_slice(),
                    [
                        Segment::Flow { selector },
                        Segment::Text { content }
                    ] if selector == "builtin:coder-review" && content == "Ticket context"
                )
        ));
    }

    #[test]
    fn authenticated_submit_replaces_wire_source_with_transport_identity() {
        let method = Method::SubmitTracked {
            input: vec![Segment::text("private")],
            submission_request_id: "request-1".to_string(),
            source: AuthenticatedInputSource::Account {
                account_id: "account-1".into(),
            },
        };
        let json = serde_json::to_string(&method).unwrap();
        let decoded = serde_json::from_str::<Method>(&json).unwrap();
        assert!(matches!(
            decoded,
            Method::SubmitTracked {
                source: AuthenticatedInputSource::UntrustedWire,
                ..
            }
        ));
        assert!(
            serde_json::from_str::<Method>(
                r#"{"method":"submit_tracked","input":[],"submission_request_id":"forged"}"#,
            )
            .is_err()
        );
    }

    #[test]
    fn local_operator_source_cannot_be_granted_by_serialized_input() {
        let method = Method::SubmitTracked {
            input: vec![Segment::text("forged local operator")],
            submission_request_id: "local-forged".into(),
            source: AuthenticatedInputSource::LocalOperator,
        };
        let decoded: Method =
            serde_json::from_str(&serde_json::to_string(&method).unwrap()).unwrap();
        assert!(matches!(
            decoded,
            Method::SubmitTracked {
                source: AuthenticatedInputSource::UntrustedWire,
                ..
            }
        ));
        assert_ne!(
            AuthenticatedInputSource::LocalOperator.namespace(),
            AuthenticatedInputSource::UntrustedWire.namespace()
        );
    }

    #[test]
    fn notification_receipt_scope_is_not_selected_by_wire_input() {
        for scope in [
            serde_json::json!("browser_console"),
            serde_json::json!({"forged":true}),
            serde_json::Value::Null,
        ] {
            let method: Method = serde_json::from_value(serde_json::json!({
                "method":"notify_tracked", "params":{
                    "notification_request_id":"original", "message":"advisory",
                    "receipt_scope":scope,
                    "source":{"kind":"account","account_id":"forged"}
                }
            }))
            .unwrap();
            assert!(matches!(method, Method::NotifyTracked {
                receipt_scope: NotificationReceiptScope::Source,
                source: AuthenticatedInputSource::UntrustedWire,
                notification_request_id, ..
            } if notification_request_id == "original"));
        }
    }

    #[test]
    fn notify_rejects_typed_intent_instead_of_silently_discarding_it() {
        for method in ["notify", "notify_tracked"] {
            for key in ["input", "segments", "invocation"] {
                let mut params =
                    serde_json::json!({"notification_request_id":"request", "message":"advisory"});
                params[key] = serde_json::json!([{ "kind":"feature_invoke", "invocation": { "identity":"builtin:test/run" } }]);
                assert!(
                    serde_json::from_value::<Method>(
                        serde_json::json!({"method":method,"params":params})
                    )
                    .is_err()
                );
            }
        }
        // Text is still text: no decoding or Host scan promotes it to an invoke.
        assert!(
            matches!(serde_json::from_value::<Method>(serde_json::json!({"method":"notify", "params":{"notification_request_id":"text","message":"/run()"}})).unwrap(), Method::Notify { message, .. } if message == "/run()")
        );
    }

    #[test]
    fn segment_unknown_variant_decodes_as_unknown() {
        // A future client sends a segment kind this Worker has never heard of.
        // Forward compat requirement: deserialization must succeed and the
        // unknown payload must surface as `Segment::Unknown` so the Worker
        // fallback path (placeholder + alert) can fire.
        let json = r#"{"kind":"image_ref","url":"https://example.com/x.png"}"#;
        let seg: Segment = serde_json::from_str(json).unwrap();
        assert!(matches!(seg, Segment::Unknown));
    }

    #[test]
    fn method_submit_with_unknown_segment_decodes() {
        let json = r#"{"method":"submit","params":{"submission_request_id":"request-1","input":[{"kind":"text","content":"hi"},{"kind":"future_thing","x":1}]}}"#;
        let method: Method = serde_json::from_str(json).unwrap();
        match method {
            Method::Submit { input, .. } => {
                assert_eq!(input.len(), 2);
                assert!(matches!(input[0], Segment::Text { .. }));
                assert!(matches!(input[1], Segment::Unknown));
            }
            other => panic!("expected Submit, got {other:?}"),
        }
    }

    #[test]
    fn lifecycle_method_without_command_fails_closed() {
        let error = serde_json::from_str::<Method>(r#"{"method":"resume"}"#).unwrap_err();
        assert!(error.to_string().contains("params"));
    }

    #[test]
    fn lifecycle_commands_reject_unknown_nested_preconditions() {
        for method in ["pause", "cancel", "resume", "compact", "shutdown"] {
            let wire = serde_json::json!({
                "method": method,
                "params": { "command": { "command_id": 11 } }
            });
            // Current commands are arrival-time operations, not Run-bound CAS.
            assert!(serde_json::from_value::<Method>(wire.clone()).is_ok());
            let field = "unexpected_state_guard";
            let mut unknown_command = wire.clone();
            unknown_command["params"]["command"][field] = serde_json::json!(1);
            let error = serde_json::from_value::<Method>(unknown_command)
                .expect_err("unknown command preconditions must not be silently ignored");
            assert!(error.to_string().contains(field), "{method}: {error}");
        }
    }

    #[test]
    fn lifecycle_methods_roundtrip_with_command_identity() {
        for method in [
            Method::Pause {
                command: WorkerCommandEnvelope { command_id: 11 },
            },
            Method::Compact {
                command: WorkerCommandEnvelope { command_id: 12 },
            },
        ] {
            let json = serde_json::to_string(&method).unwrap();
            let decoded: Method = serde_json::from_str(&json).unwrap();
            match decoded {
                Method::Pause { command } | Method::Compact { command } => {
                    assert!(command.command_id >= 11);
                }
                other => panic!("unexpected lifecycle method: {other:?}"),
            }
        }
    }

    #[test]
    fn event_text_delta_format() {
        let event = Event::TextDelta {
            text: "Hello".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "text_delta");
        assert_eq!(parsed["data"]["text"], "Hello");
    }

    #[test]
    fn event_thinking_roundtrip() {
        for event in [
            Event::ThinkingStart,
            Event::ThinkingDelta {
                text: "step 1".into(),
            },
            Event::ThinkingDone {
                text: "step 1\nstep 2".into(),
            },
        ] {
            let json = serde_json::to_string(&event).unwrap();
            let decoded: Event = serde_json::from_str(&json).unwrap();
            match (&event, &decoded) {
                (Event::ThinkingStart, Event::ThinkingStart) => {}
                (Event::ThinkingDelta { text: a }, Event::ThinkingDelta { text: b })
                | (Event::ThinkingDone { text: a }, Event::ThinkingDone { text: b }) => {
                    assert_eq!(a, b);
                }
                _ => panic!("variant mismatch: {event:?} vs {decoded:?}"),
            }
        }

        let parsed: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&Event::ThinkingStart).unwrap()).unwrap();
        assert_eq!(parsed["event"], "thinking_start");
    }

    #[test]
    fn event_run_end_format() {
        let event = Event::RunEnd {
            result: RunResult::LimitReached,
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "run_end");
        assert_eq!(parsed["data"]["result"], "limit_reached");
    }

    #[test]
    fn event_invoke_start_roundtrip() {
        for kind in [
            InvokeKind::UserSend,
            InvokeKind::Notify,
            InvokeKind::WorkerEvent,
            InvokeKind::SystemReminder,
            InvokeKind::Wakeup,
        ] {
            let event = Event::InvokeStart {
                kind,
                timestamp_ms: Some(1234),
            };
            let json = serde_json::to_string(&event).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed["event"], "invoke_start");
            let decoded: Event = serde_json::from_str(&json).unwrap();
            match decoded {
                Event::InvokeStart {
                    kind: k,
                    timestamp_ms,
                } => {
                    assert_eq!(k, kind);
                    assert_eq!(timestamp_ms, Some(1234));
                }
                other => panic!("expected InvokeStart, got {other:?}"),
            }
        }
        let parsed: serde_json::Value = serde_json::from_str(
            &serde_json::to_string(&Event::InvokeStart {
                kind: InvokeKind::UserSend,
                timestamp_ms: None,
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["data"]["kind"], "user_send");
    }

    #[test]
    fn event_llm_call_start_end_roundtrip() {
        for event in [
            Event::LlmCallStart { llm_call: 0 },
            Event::LlmCallEnd { llm_call: 7 },
        ] {
            let json = serde_json::to_string(&event).unwrap();
            let decoded: Event = serde_json::from_str(&json).unwrap();
            match (&event, &decoded) {
                (Event::LlmCallStart { llm_call: a }, Event::LlmCallStart { llm_call: b })
                | (Event::LlmCallEnd { llm_call: a }, Event::LlmCallEnd { llm_call: b }) => {
                    assert_eq!(a, b);
                }
                _ => panic!("variant mismatch: {event:?} vs {decoded:?}"),
            }
        }
        let parsed: serde_json::Value = serde_json::from_str(
            &serde_json::to_string(&Event::LlmCallStart { llm_call: 3 }).unwrap(),
        )
        .unwrap();
        assert_eq!(parsed["event"], "llm_call_start");
        assert_eq!(parsed["data"]["llm_call"], 3);
    }

    #[test]
    fn event_llm_retry_roundtrip() {
        let event = Event::LlmRetry {
            llm_call: 3,
            failed_attempt: 1,
            max_attempts: 4,
            wait_ms: 800,
            elapsed_ms: 120,
            status: Some(504),
            error: "API error (status: 504): gateway timeout".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "llm_retry");
        assert_eq!(parsed["data"]["status"], 504);
        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::LlmRetry {
                llm_call,
                failed_attempt,
                max_attempts,
                wait_ms,
                status,
                ..
            } => {
                assert_eq!(llm_call, 3);
                assert_eq!(failed_attempt, 1);
                assert_eq!(max_attempts, 4);
                assert_eq!(wait_ms, 800);
                assert_eq!(status, Some(504));
            }
            other => panic!("expected LlmRetry, got {other:?}"),
        }
    }

    #[test]
    fn event_llm_continuation_roundtrip() {
        let event = Event::LlmContinuation {
            llm_call: 4,
            attempt: 1,
            max_attempts: 3,
            reason: "SSE parse error: closed".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "llm_continuation");
        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::LlmContinuation {
                llm_call,
                attempt,
                max_attempts,
                reason,
            } => {
                assert_eq!(llm_call, 4);
                assert_eq!(attempt, 1);
                assert_eq!(max_attempts, 3);
                assert_eq!(reason, "SSE parse error: closed");
            }
            other => panic!("expected LlmContinuation, got {other:?}"),
        }
    }

    #[test]
    fn method_notify_json_roundtrip_has_no_delivery_mode() {
        let json = r#"{"method":"notify","params":{"notification_request_id":"notification-1","message":"turn done"}}"#;
        let method: Method = serde_json::from_str(json).unwrap();
        assert!(matches!(
            method,
            Method::Notify { ref message, .. } if message == "turn done"
        ));
        let serialized = serde_json::to_string(&method).unwrap();
        assert_eq!(serialized, json);
        assert!(!serialized.contains("auto_run"));
    }

    #[test]
    fn method_list_completions_roundtrip() {
        let method = Method::ListCompletions {
            kind: CompletionKind::File,
            prefix: "src/".into(),
            request_id: None,
            context: None,
        };
        let json = serde_json::to_string(&method).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["method"], "list_completions");
        assert_eq!(parsed["params"]["kind"], "file");
        assert_eq!(parsed["params"]["prefix"], "src/");

        let decoded: Method = serde_json::from_str(&json).unwrap();
        match decoded {
            Method::ListCompletions { kind, prefix, .. } => {
                assert_eq!(kind, CompletionKind::File);
                assert_eq!(prefix, "src/");
            }
            other => panic!("expected ListCompletions, got {other:?}"),
        }
    }

    #[test]
    fn completion_generation_round_trips_for_identical_query_correlation() {
        let context = CompletionContext {
            invocation: FeatureInvocationIdentity("builtin:test/run".into()),
            argument: Some("mode".into()),
        };
        for request_id in ["query-1", "query-2"] {
            let method = Method::ListCompletions {
                kind: CompletionKind::FeatureArgument,
                prefix: "s".into(),
                request_id: Some(request_id.into()),
                context: Some(context.clone()),
            };
            let decoded: Method =
                serde_json::from_str(&serde_json::to_string(&method).unwrap()).unwrap();
            assert!(
                matches!(decoded, Method::ListCompletions { request_id: Some(id), context: Some(restored), .. } if id == request_id && restored == context)
            );
            let event = Event::Completions {
                kind: CompletionKind::FeatureArgument,
                prefix: "s".into(),
                request_id: Some(request_id.into()),
                context: Some(context.clone()),
                entries: Vec::new(),
            };
            let decoded: Event =
                serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
            assert!(
                matches!(decoded, Event::Completions { request_id: Some(id), context: Some(restored), .. } if id == request_id && restored == context)
            );
        }
    }

    #[test]
    fn event_completions_format_and_default_is_dir() {
        let event = Event::Completions {
            kind: CompletionKind::File,
            prefix: "src/".into(),
            request_id: None,
            context: None,
            entries: vec![CompletionEntry {
                value: "src/main.rs".into(),
                is_dir: false,
                description: None,
                usage: None,
                invocation: None,
            }],
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "completions");
        assert_eq!(parsed["data"]["kind"], "file");
        assert_eq!(parsed["data"]["entries"][0]["value"], "src/main.rs");

        // is_dir defaults to false on inbound payloads that omit it.
        let inbound =
            r#"{"event":"completions","data":{"kind":"file","entries":[{"value":"main.rs"}]}}"#;
        let decoded: Event = serde_json::from_str(inbound).unwrap();
        match decoded {
            Event::Completions { kind, entries, .. } => {
                assert_eq!(kind, CompletionKind::File);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].value, "main.rs");
                assert!(!entries[0].is_dir);
            }
            other => panic!("expected Completions, got {other:?}"),
        }
    }

    #[test]
    fn event_snapshot_format() {
        let event = Event::Snapshot {
            session: SessionSnapshot {
                pending_submissions: PendingSubmissionsSnapshot::default(),
                entries: vec![SessionSnapshotEntry {
                    use_policy: None,
                    entry_id: "entry-1".into(),
                    timestamp: 1,
                    provenance: SessionEntryProvenance::HumanInput,
                    derived_from: Vec::new(),
                    data: SessionSnapshotEntryData::UserInput {
                        segments: Vec::new(),
                    },
                }],
            },
            greeting: Greeting {
                worker_name: "test".into(),
                cwd: "/tmp".into(),
                provider: "anthropic".into(),
                model: "claude".into(),
                scope_summary: "Writable:\n  - /tmp".into(),
                tools: vec!["Read".into()],
                context_window: 200_000,
                context_tokens: 42_000,
                reasoning: Some(ReasoningConfig::BudgetTokens { budget_tokens: -1 }),
                context_usage: Some(ContextUsage {
                    tokens: 42_000,
                    source: ContextTokenSource::Measured,
                }),
            },
            state: WorkerStatus::Paused.into(),
            in_flight: InFlightSnapshot::default(),
            sub_worker_restore_diagnostics: Vec::new(),
            internal_workers: Vec::new(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "snapshot");
        assert!(parsed["data"]["session"]["entries"].is_array());
        assert_eq!(
            parsed["data"]["session"]["entries"][0]["kind"],
            "user_input"
        );
        assert_eq!(parsed["data"]["session"]["entries"][0]["timestamp"], 1);
        assert_eq!(parsed["data"]["greeting"]["worker_name"], "test");
        assert_eq!(parsed["data"]["greeting"]["tools"][0], "Read");
        assert_eq!(parsed["data"]["greeting"]["context_window"], 200_000);
        assert_eq!(parsed["data"]["greeting"]["context_tokens"], 42_000);
        assert_eq!(
            parsed["data"]["greeting"]["reasoning"]["kind"],
            "budget_tokens"
        );
        assert_eq!(parsed["data"]["greeting"]["reasoning"]["budget_tokens"], -1);
        assert_eq!(
            parsed["data"]["greeting"]["context_usage"]["tokens"],
            42_000
        );
        assert_eq!(
            parsed["data"]["greeting"]["context_usage"]["source"],
            "measured"
        );
        assert_eq!(parsed["data"]["state"]["state"]["kind"], "busy");
        assert_eq!(parsed["data"]["state"]["state"]["state"]["state"], "paused");
    }

    #[test]
    fn context_usage_event_roundtrips_typed_value_and_unknown() {
        let event = Event::ContextUsage {
            usage: Some(ContextUsage {
                tokens: 25_000,
                source: ContextTokenSource::Estimated,
            }),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            serde_json::json!({
                "event": "context_usage",
                "data": {
                    "usage": { "tokens": 25_000, "source": "estimated" }
                }
            })
        );
        assert!(matches!(
            serde_json::from_str::<Event>(r#"{"event":"context_usage","data":{}}"#).unwrap(),
            Event::ContextUsage { usage: None }
        ));
    }

    #[test]
    fn event_snapshot_in_flight_roundtrip_and_default() {
        let inbound = r#"{"event":"snapshot","data":{"session":{"entries":[]},"greeting":{"worker_name":"test","cwd":"/tmp","provider":"p","model":"m","scope_summary":"s","tools":[]},"state":{"state_sequence":0,"last_command_id":0,"state":{"kind":"busy","state":{"kind":"run","state":"running"}}}}}"#;
        let decoded: Event = serde_json::from_str(inbound).unwrap();
        match decoded {
            Event::Snapshot {
                greeting,
                in_flight,
                ..
            } => {
                assert!(in_flight.is_empty());
                assert_eq!(greeting.reasoning, None);
                assert_eq!(greeting.context_usage, None);
                assert_eq!(greeting.context_window, 0);
                assert_eq!(greeting.context_tokens, 0);
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }

        let event = Event::Snapshot {
            session: SessionSnapshot {
                pending_submissions: PendingSubmissionsSnapshot::default(),
                entries: Vec::new(),
            },
            greeting: Greeting {
                worker_name: "test".into(),
                cwd: "/tmp".into(),
                provider: "p".into(),
                model: "m".into(),
                scope_summary: "s".into(),
                tools: Vec::new(),
                context_window: 0,
                context_tokens: 0,
                reasoning: None,
                context_usage: None,
            },
            state: WorkerStatus::Running.into(),
            in_flight: InFlightSnapshot {
                block_ids: Vec::new(),
                blocks: vec![
                    InFlightBlock::Text {
                        text: "hel".into(),
                        finished: false,
                    },
                    InFlightBlock::Thinking {
                        text: "why".into(),
                        finished: true,
                    },
                    InFlightBlock::ToolCall {
                        id: "call_1".into(),
                        name: "Read".into(),
                        args: r#"{"file"#.into(),
                        state: InFlightToolCallState::StreamingArgs,
                    },
                ],
                commands: vec![CommandSnapshot {
                    command_id: "command-1".into(),
                    tool_call_id: Some("call_1".into()),
                    status: CommandStatus::Running,
                    started_at_ms: 100,
                    observed_at_ms: 120,
                    last_output_at_ms: Some(120),
                    stdout: CommandStreamSlice {
                        start_offset: 4,
                        end_offset: 8,
                        content: "tail".into(),
                        truncated: true,
                    },
                    stderr: CommandStreamSlice::default(),
                    exit_code: None,
                }],
                compaction: Some(InFlightCompaction {
                    phase: CompactionPhase::Summarizing,
                    started_at_ms: 99,
                    trigger: CompactionTrigger::Manual,
                }),
            },
            sub_worker_restore_diagnostics: Vec::new(),
            internal_workers: Vec::new(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["data"]["in_flight"]["blocks"][0]["text"], "hel");
        assert_eq!(parsed["data"]["in_flight"]["blocks"][1]["finished"], true);
        assert_eq!(
            parsed["data"]["in_flight"]["blocks"][2]["state"],
            "streaming_args"
        );
        assert_eq!(
            parsed["data"]["in_flight"]["compaction"]["phase"],
            "summarizing"
        );
        assert_eq!(
            parsed["data"]["in_flight"]["compaction"]["trigger"],
            "manual"
        );
        assert!(
            parsed["data"]["in_flight"]["compaction"]
                .as_object()
                .is_some_and(|value| {
                    !value.contains_key("state")
                        && !value.contains_key("compaction_id")
                        && !value.contains_key("internal_worker")
                        && !value.contains_key("summary")
                        && !value.contains_key("new_segment_id")
                }),
            "in-flight compaction progress must not expose terminal or staged state"
        );

        match serde_json::from_str::<Event>(&json).unwrap() {
            Event::Snapshot { in_flight, .. } => {
                assert_eq!(in_flight.blocks.len(), 3);
                assert_eq!(
                    in_flight.compaction.unwrap().phase,
                    CompactionPhase::Summarizing
                );
            }
            other => panic!("expected Snapshot, got {other:?}"),
        }
    }

    #[test]
    fn event_segment_rotated_roundtrip() {
        let event = Event::SegmentRotated {
            session: SessionSnapshot {
                pending_submissions: PendingSubmissionsSnapshot::default(),
                entries: Vec::new(),
            },
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "segment_rotated");
        assert!(parsed["data"]["session"]["entries"].is_array());
        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::SegmentRotated { session } => assert!(session.entries.is_empty()),
            other => panic!("expected SegmentRotated, got {other:?}"),
        }
    }

    #[test]
    fn event_system_item_roundtrip() {
        let event = Event::SystemItem {
            entry_id: Some("entry-1".to_string()),
            item: serde_json::json!({"kind": "notification", "message": "hello"}),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "system_item");
        assert_eq!(parsed["data"]["entry_id"], "entry-1");
        assert_eq!(parsed["data"]["item"]["kind"], "notification");
        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::SystemItem { entry_id, item } => {
                assert_eq!(entry_id.as_deref(), Some("entry-1"));
                assert_eq!(item["kind"], "notification");
            }
            other => panic!("expected SystemItem, got {other:?}"),
        }

        let legacy: Event = serde_json::from_value(serde_json::json!({
            "event": "system_item",
            "data": { "item": { "kind": "notification", "message": "legacy" } }
        }))
        .unwrap();
        assert!(matches!(legacy, Event::SystemItem { entry_id: None, .. }));
    }

    #[test]
    fn event_worker_state_format() {
        let event = Event::WorkerState {
            snapshot: WorkerStateSnapshot {
                state_sequence: 15,
                last_command_id: 9,
                last_finished_submission_request_id: None,
                flow: WorkerFlowObservation::Unavailable,
                state: WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Running)),
            },
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({
                "event": "worker_state",
                "data": {
                    "snapshot": {
                        "state_sequence": 15,
                        "last_command_id": 9,
                        "flow": { "kind": "unavailable" },
                        "state": {
                            "kind": "busy",
                            "state": { "kind": "run", "state": "running" }
                        }
                    }
                }
            })
        );

        let decoded: Event = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            decoded,
            Event::WorkerState {
                snapshot: WorkerStateSnapshot {
                    state_sequence: 15,
                    last_command_id: 9,
                    state: WorkerState::Busy(WorkerBusyState::Run(WorkerRunState::Running)),
                    ..
                }
            }
        ));
    }

    #[test]
    fn event_command_output_roundtrip_preserves_stream_and_offsets() {
        let event = Event::Command {
            event: CommandEvent::Output {
                command_id: "command-1".into(),
                stream: CommandStream::Stderr,
                start_offset: 8,
                end_offset: 12,
                content: "warn".into(),
                observed_at_ms: 42,
            },
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "command");
        assert_eq!(parsed["data"]["event"]["kind"], "output");
        assert_eq!(parsed["data"]["event"]["stream"], "stderr");
        assert_eq!(parsed["data"]["event"]["start_offset"], 8);
        assert_eq!(parsed["data"]["event"]["end_offset"], 12);
        assert_eq!(parsed["data"]["event"]["observed_at_ms"], 42);
        assert!(matches!(
            serde_json::from_str::<Event>(&json).unwrap(),
            Event::Command {
                event: CommandEvent::Output {
                    command_id,
                    stream: CommandStream::Stderr,
                    start_offset: 8,
                    end_offset: 12,
                    content,
                    observed_at_ms: 42,
                }
            } if command_id == "command-1" && content == "warn"
        ));
    }

    #[test]
    fn event_snapshot_without_worker_state_fails_closed() {
        let json = r#"{"event":"snapshot","data":{"session":{"entries":[]},"greeting":{"worker_name":"test","cwd":"/tmp","provider":"anthropic","model":"claude","scope_summary":"","tools":[]}}}"#;
        let error = serde_json::from_str::<Event>(json).unwrap_err();
        assert!(error.to_string().contains("state"));
    }

    #[test]
    fn method_worker_event_turn_ended_roundtrip() {
        let method = Method::WorkerEvent(WorkerEvent::TurnEnded {
            worker_name: "child".into(),
        });
        let json = serde_json::to_string(&method).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["method"], "worker_event");
        assert_eq!(parsed["params"]["kind"], "turn_ended");
        assert_eq!(parsed["params"]["worker_name"], "child");

        let decoded: Method = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            decoded,
            Method::WorkerEvent(WorkerEvent::TurnEnded { ref worker_name }) if worker_name == "child"
        ));
    }

    #[test]
    fn method_worker_event_errored_roundtrip() {
        let method = Method::WorkerEvent(WorkerEvent::Errored {
            worker_name: "child".into(),
            message: "provider 429".into(),
        });
        let json = serde_json::to_string(&method).unwrap();
        let decoded: Method = serde_json::from_str(&json).unwrap();
        match decoded {
            Method::WorkerEvent(WorkerEvent::Errored {
                worker_name,
                message,
            }) => {
                assert_eq!(worker_name, "child");
                assert_eq!(message, "provider 429");
            }
            other => panic!("expected Errored, got {other:?}"),
        }
    }

    #[test]
    fn method_worker_event_shutdown_roundtrip() {
        let method = Method::WorkerEvent(WorkerEvent::ShutDown {
            worker_name: "child".into(),
        });
        let json = serde_json::to_string(&method).unwrap();
        let decoded: Method = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            decoded,
            Method::WorkerEvent(WorkerEvent::ShutDown { ref worker_name }) if worker_name == "child"
        ));
    }

    #[test]
    fn worker_event_agent_notification_classification() {
        assert!(
            WorkerEvent::TurnEnded {
                worker_name: "child".into()
            }
            .should_notify_agent()
        );
        assert!(
            WorkerEvent::Errored {
                worker_name: "child".into(),
                message: "boom".into()
            }
            .should_notify_agent()
        );
        assert!(
            WorkerEvent::ShutDown {
                worker_name: "child".into()
            }
            .should_notify_agent()
        );
        assert!(
            !WorkerEvent::ScopeSubDelegated {
                parent_worker: "child".into(),
                sub_worker: "grandchild".into(),
                sub_socket: "/tmp/grandchild.sock".into(),
                scope: vec![],
            }
            .should_notify_agent()
        );
    }

    #[test]
    fn method_worker_event_scope_sub_delegated_roundtrip() {
        let method = Method::WorkerEvent(WorkerEvent::ScopeSubDelegated {
            parent_worker: "child".into(),
            sub_worker: "grandchild".into(),
            sub_socket: "/run/yoi/grandchild/sock".into(),
            scope: vec![ScopeRule {
                target: "/tmp/work".into(),
                permission: Permission::Write,
                recursive: true,
                symlink_policy: Default::default(),
            }],
        });
        let json = serde_json::to_string(&method).unwrap();
        let decoded: Method = serde_json::from_str(&json).unwrap();
        match decoded {
            Method::WorkerEvent(WorkerEvent::ScopeSubDelegated {
                parent_worker,
                sub_worker,
                sub_socket,
                scope,
            }) => {
                assert_eq!(parent_worker, "child");
                assert_eq!(sub_worker, "grandchild");
                assert_eq!(sub_socket, PathBuf::from("/run/yoi/grandchild/sock"));
                assert_eq!(scope.len(), 1);
                assert_eq!(scope[0].target, PathBuf::from("/tmp/work"));
                assert_eq!(scope[0].permission, Permission::Write);
                assert!(scope[0].recursive);
            }
            other => panic!("expected ScopeSubDelegated, got {other:?}"),
        }
    }

    #[test]
    fn alert_ordering_metadata_is_optional_and_uses_tagged_wire_anchors() {
        let legacy = serde_json::json!({ "level": "warn", "source": "worker", "message": "old", "timestamp_ms": 42 });
        let alert: Alert = serde_json::from_value(legacy.clone()).unwrap();
        assert!(alert.id.is_none());
        assert!(alert.position.is_none());
        assert_eq!(serde_json::to_value(alert).unwrap(), legacy);
        for position in [
            serde_json::json!({ "kind": "start" }),
            serde_json::json!({ "kind": "after_entry", "entry_id": "entry-1" }),
            serde_json::json!({ "kind": "after_tool_call", "call_id": "call-1" }),
            serde_json::json!({ "kind": "after_in_flight", "block_id": 7 }),
        ] {
            let mut wire = legacy.clone();
            wire["id"] = serde_json::json!("alert-1");
            wire["position"] = position;
            let alert: Alert = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(alert).unwrap(), wire);
        }
        let old_snapshot: InFlightSnapshot = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(old_snapshot.block_ids.is_empty());
        assert_eq!(
            serde_json::to_value(old_snapshot).unwrap(),
            serde_json::json!({})
        );
        let wire =
            serde_json::json!({"blocks": [{"kind": "text", "text": "pending"}], "block_ids": [7]});
        let snapshot: InFlightSnapshot = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(snapshot).unwrap(), wire);
    }

    #[test]
    fn event_alert_format() {
        let event = Event::Alert(Alert {
            id: None,
            position: None,
            level: AlertLevel::Warn,
            source: AlertSource::Compactor,
            message: "compaction failed".into(),
            timestamp_ms: 1_700_000_000_000,
        });
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "alert");
        assert_eq!(parsed["data"]["level"], "warn");
        assert_eq!(parsed["data"]["source"], "compactor");
        assert_eq!(parsed["data"]["message"], "compaction failed");
        assert_eq!(parsed["data"]["timestamp_ms"], 1_700_000_000_000i64);
    }

    fn test_compaction_lifecycle(state: CompactionLifecycleState) -> CompactionLifecycle {
        CompactionLifecycle {
            schema_version: 2,
            compaction_id: "0192f0e8-4d84-7d6e-a000-000000000000".into(),
            internal_worker: None,
            state,
            started_at_ms: 1_700_000_000_000,
            ended_at_ms: None,
            summary: None,
            error: None,
            new_segment_id: None,
        }
    }

    #[test]
    fn event_compact_start_roundtrip() {
        let event = Event::CompactStart {
            lifecycle: test_compaction_lifecycle(CompactionLifecycleState::Running),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "compact_start");
        assert_eq!(parsed["data"]["lifecycle"]["state"], "running");
        let decoded: Event = serde_json::from_str(&json).unwrap();
        assert!(
            matches!(decoded, Event::CompactStart { lifecycle } if lifecycle.state == CompactionLifecycleState::Running)
        );
    }

    #[test]
    fn event_compact_done_roundtrip() {
        let id = uuid::Uuid::parse_str("0192f0e8-4d84-7d6e-a000-000000000001").unwrap();
        let mut lifecycle = test_compaction_lifecycle(CompactionLifecycleState::Done);
        lifecycle.new_segment_id = Some(id.to_string());
        lifecycle.summary = Some("accepted summary".into());
        let event = Event::CompactDone { lifecycle };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "compact_done");
        assert_eq!(
            parsed["data"]["lifecycle"]["new_segment_id"],
            "0192f0e8-4d84-7d6e-a000-000000000001"
        );
        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::CompactDone { lifecycle } => {
                assert_eq!(
                    lifecycle.new_segment_id.as_deref(),
                    Some(id.to_string().as_str())
                )
            }
            other => panic!("expected CompactDone, got {other:?}"),
        }
    }

    #[test]
    fn event_compact_failed_roundtrip() {
        let mut lifecycle = test_compaction_lifecycle(CompactionLifecycleState::Failed);
        lifecycle.error = Some("provider 429".into());
        let event = Event::CompactFailed { lifecycle };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "compact_failed");
        assert_eq!(parsed["data"]["lifecycle"]["error"], "provider 429");
        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::CompactFailed { lifecycle } => {
                assert_eq!(lifecycle.error.as_deref(), Some("provider 429"))
            }
            other => panic!("expected CompactFailed, got {other:?}"),
        }
    }

    #[test]
    fn event_tool_result_roundtrip() {
        let event = Event::ToolResult {
            id: "call_1".into(),
            summary: "Read 128 bytes".into(),
            output: Some("hello world".into()),
            disposition: Some(ToolResultDisposition::Success),
            is_error: false,
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "tool_result");
        assert_eq!(parsed["data"]["id"], "call_1");
        assert_eq!(parsed["data"]["summary"], "Read 128 bytes");
        assert_eq!(parsed["data"]["output"], "hello world");
        assert_eq!(parsed["data"]["is_error"], false);

        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::ToolResult {
                id,
                summary,
                output,
                disposition,
                is_error,
            } => {
                assert_eq!(id, "call_1");
                assert_eq!(summary, "Read 128 bytes");
                assert_eq!(output.as_deref(), Some("hello world"));
                assert_eq!(disposition, Some(ToolResultDisposition::Success));
                assert!(!is_error);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn event_tool_result_omits_absent_output() {
        let event = Event::ToolResult {
            id: "call_2".into(),
            summary: "ok".into(),
            output: None,
            disposition: Some(ToolResultDisposition::Success),
            is_error: false,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(
            !json.contains("\"output\""),
            "absent output must not be serialized: {json}"
        );
    }

    #[test]
    fn event_tool_result_error_roundtrip() {
        let event = Event::ToolResult {
            id: "call_3".into(),
            summary: "invalid argument".into(),
            output: None,
            disposition: Some(ToolResultDisposition::Error),
            is_error: true,
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["data"]["is_error"], true);

        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::ToolResult {
                summary,
                output,
                is_error,
                ..
            } => {
                assert_eq!(summary, "invalid argument");
                assert!(output.is_none());
                assert!(is_error);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn notification_receipt_events_roundtrip_with_request_identity() {
        for event in [
            Event::NotificationAccepted {
                notification_request_id: "notification-1".into(),
            },
            Event::NotificationRejected {
                notification_request_id: "notification-1".into(),
                message: "invalid notification".into(),
            },
        ] {
            let json = serde_json::to_string(&event).unwrap();
            let decoded: Event = serde_json::from_str(&json).unwrap();
            match decoded {
                Event::NotificationAccepted {
                    notification_request_id,
                }
                | Event::NotificationRejected {
                    notification_request_id,
                    ..
                } => assert_eq!(notification_request_id, "notification-1"),
                other => panic!("expected notification receipt, got {other:?}"),
            }
        }
    }

    #[test]
    fn event_error_format() {
        let event = Event::Error {
            code: ErrorCode::AlreadyRunning,
            message: "Worker is already executing a turn".into(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "error");
        assert_eq!(parsed["data"]["code"], "already_running");
    }

    #[test]
    fn event_user_message_roundtrip() {
        let event = Event::UserMessage {
            entry_id: Some("entry-1".to_string()),
            segments: vec![Segment::text("hello 世界")],
        };
        let json = serde_json::to_string(&event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["event"], "user_message");
        assert_eq!(parsed["data"]["segments"][0]["kind"], "text");
        assert_eq!(parsed["data"]["segments"][0]["content"], "hello 世界");

        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::UserMessage { segments, .. } => {
                assert_eq!(segments.len(), 1);
                match &segments[0] {
                    Segment::Text { content } => assert_eq!(content, "hello 世界"),
                    other => panic!("expected Text, got {other:?}"),
                }
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }
    }

    #[test]
    fn worker_discovery_methods_roundtrip() {
        let methods = [
            Method::ListWorkers,
            Method::RestoreWorker {
                name: "child".into(),
            },
            Method::RegisterPeer {
                name: "peer".into(),
            },
        ];
        for method in methods {
            let json = serde_json::to_string(&method).unwrap();
            let decoded: Method = serde_json::from_str(&json).unwrap();
            match (decoded, method) {
                (Method::ListWorkers, Method::ListWorkers)
                | (Method::RestoreWorker { .. }, Method::RestoreWorker { .. })
                | (Method::RegisterPeer { .. }, Method::RegisterPeer { .. }) => {}
                (decoded, expected) => panic!("decoded {decoded:?}, expected {expected:?}"),
            }
        }
    }

    #[test]
    fn internal_worker_event_roundtrip_preserves_origin_and_payload() {
        let event = Event::InternalWorker {
            worker: InternalWorkerRef {
                session_id: "session-1".into(),
                name: "research".into(),
                parent_session_id: Some("parent-session".into()),
                kind: InternalWorkerKind::SubWorker,
            },
            event: Box::new(Event::TextDone {
                text: "result".into(),
            }),
        };
        let json = serde_json::to_string(&event).unwrap();
        let decoded: Event = serde_json::from_str(&json).unwrap();
        match decoded {
            Event::InternalWorker { worker, event } => {
                assert_eq!(worker.session_id, "session-1");
                assert_eq!(worker.parent_session_id.as_deref(), Some("parent-session"));
                assert!(matches!(*event, Event::TextDone { ref text } if text == "result"));
            }
            other => panic!("expected internal Worker event, got {other:?}"),
        }
    }

    #[test]
    fn internal_worker_snapshot_wire_preserves_source_state_or_explicit_absence() {
        let state = WorkerStateSnapshot {
            state_sequence: 19,
            last_command_id: 0,
            last_finished_submission_request_id: None,
            flow: WorkerFlowObservation::Unavailable,
            state: WorkerState::Idle,
        };
        let worker = InternalWorkerRef {
            session_id: "child-session".into(),
            name: "child".into(),
            parent_session_id: None,
            kind: InternalWorkerKind::SubWorker,
        };
        let mut value = serde_json::json!({
            "worker": worker,
            "session": { "entries": [] },
            "status": "idle",
            "state": state,
        });
        let decoded: InternalWorkerSnapshot = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(decoded.state, Some(state));
        assert_eq!(
            serde_json::to_value(decoded).unwrap()["state"],
            value["state"]
        );
        value["state"] = serde_json::Value::Null;
        let decoded: InternalWorkerSnapshot = serde_json::from_value(value.clone()).unwrap();
        assert!(
            decoded.state.is_none(),
            "Idle catalog status cannot fabricate source sequence 0"
        );
        value.as_object_mut().unwrap().remove("state");
        let decoded: InternalWorkerSnapshot = serde_json::from_value(value).unwrap();
        assert!(
            decoded.state.is_none(),
            "an absent source snapshot must stay unavailable"
        );
    }

    #[test]
    fn internal_worker_removal_roundtrip_preserves_terminal_fence() {
        let event = Event::InternalWorkerRemoved {
            worker: InternalWorkerRef {
                session_id: "session-1".into(),
                name: "research".into(),
                parent_session_id: Some("parent-session".into()),
                kind: InternalWorkerKind::SubWorker,
            },
        };
        let json = serde_json::to_string(&event).unwrap();
        let decoded: Event = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            decoded,
            Event::InternalWorkerRemoved { worker }
                if worker.session_id == "session-1"
        ));
    }

    #[test]
    fn pending_notification_previews_are_optional_and_roundtrip() {
        let legacy = serde_json::json!({
            "notification_count": 1,
            "head_id": "notification-head", "submissions": []
        });
        let mut snapshot: PendingSubmissionsSnapshot =
            serde_json::from_value(legacy.clone()).unwrap();
        assert!(snapshot.notification_previews.is_empty());
        assert_eq!(serde_json::to_value(&snapshot).unwrap(), legacy);
        snapshot.notification_previews = vec!["通知内容".into()];
        let decoded: PendingSubmissionsSnapshot =
            serde_json::from_value(serde_json::to_value(&snapshot).unwrap()).unwrap();
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn pending_submission_preview_is_optional_and_roundtrips() {
        let legacy = serde_json::json!({
            "submission_id": "queued-1", "accepted_at_ms": 1,
            "segment_count": 1, "byte_len": 12
        });
        let mut summary: PendingSubmissionSummary = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(summary.preview, None);
        assert_eq!(serde_json::to_value(&summary).unwrap(), legacy);
        summary.preview = Some("確認 <b>text</b>".into());
        let decoded: PendingSubmissionSummary =
            serde_json::from_value(serde_json::to_value(&summary).unwrap()).unwrap();
        assert_eq!(decoded, summary);
    }

    #[test]
    fn restore_diagnostic_wire_is_not_a_session_or_control_target() {
        let diagnostic = SubWorkerRestoreDiagnostic {
            child_id: "stable-registry-child".into(),
            name: "unavailable".into(),
            error: "saved metadata is unreadable".into(),
        };
        let value = serde_json::to_value(&diagnostic).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "child_id": "stable-registry-child",
                "name": "unavailable",
                "error": "saved metadata is unreadable",
            })
        );
        let decoded: SubWorkerRestoreDiagnostic = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, diagnostic);
        let mut child: InternalWorkerSnapshot = serde_json::from_value(serde_json::json!({
            "worker": {
                "session_id": "readable-parent-session", "name": "parent", "kind": "sub_worker"
            },
            "session": { "entries": [] }
        }))
        .unwrap();
        assert!(child.sub_worker_restore_diagnostics.is_empty());
        assert!(
            serde_json::to_value(&child)
                .unwrap()
                .get("sub_worker_restore_diagnostics")
                .is_none()
        );
        child
            .sub_worker_restore_diagnostics
            .push(diagnostic.clone());
        let decoded: InternalWorkerSnapshot =
            serde_json::from_value(serde_json::to_value(child).unwrap()).unwrap();
        assert_eq!(decoded.sub_worker_restore_diagnostics, vec![diagnostic]);
        assert!(decoded.internal_workers.is_empty());
        assert!(decoded.session.unwrap().entries.is_empty());
    }

    #[test]
    fn snapshot_defaults_internal_workers_to_empty() {
        let snapshot: Event = serde_json::from_value(serde_json::json!({
            "event": "snapshot",
            "data": {
                "session": { "entries": [] },
                "greeting": {
                    "worker_name": "parent",
                    "cwd": ".",
                    "provider": "provider",
                    "model": "model",
                    "scope_summary": "scope",
                    "tools": []
                },
                "state": {
                    "state_sequence": 0,
                    "last_command_id": 0,
                    "state": { "kind": "idle" }
                }
            }
        }))
        .unwrap();
        assert!(matches!(
            snapshot,
            Event::Snapshot { internal_workers, sub_worker_restore_diagnostics, .. }
                if internal_workers.is_empty() && sub_worker_restore_diagnostics.is_empty()
        ));
    }

    #[test]
    fn worker_discovery_events_roundtrip() {
        let events = [
            Event::WorkersListed {
                workers: serde_json::json!([{ "worker_name": "child" }]),
            },
            Event::WorkerRestored {
                result: serde_json::json!({ "action": "already_live" }),
            },
            Event::PeerRegistered {
                result: serde_json::json!({ "source": "self", "peer": "other" }),
            },
        ];
        for event in events {
            let json = serde_json::to_string(&event).unwrap();
            let decoded: Event = serde_json::from_str(&json).unwrap();
            match (decoded, event) {
                (Event::WorkersListed { workers }, Event::WorkersListed { workers: expected }) => {
                    assert_eq!(workers, expected)
                }
                (Event::WorkerRestored { result }, Event::WorkerRestored { result: expected }) => {
                    assert_eq!(result, expected)
                }
                (Event::PeerRegistered { result }, Event::PeerRegistered { result: expected }) => {
                    assert_eq!(result, expected)
                }
                (decoded, expected) => panic!("decoded {decoded:?}, expected {expected:?}"),
            }
        }
    }
}
