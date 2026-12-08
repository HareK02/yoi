//! Bounded WebSocket DTOs for client-hosted External providers.
//!
//! Upgrade/Backend owns authentication and grant issuance. Frames contain only opaque identities,
//! logical operations, and generations, not host paths, credentials, or tunnel tokens. Reconnection
//! creates a new generation; old handles/results do not enter the new connection's command namespace.
//! Provider free-text errors are not forwarded; only closed codes/reasons are used.
//!
//! External grants follow COMMAND ⇒ WRITE ⇒ READ. WRITE includes READ for previously read hashes;
//! COMMAND remains separate explicit authority. General session capability intersections may form
//! subsets independently of this grant hierarchy; the codec never implicitly expands nonhierarchical
//! grants. Commands run with the shared host's OS permissions, not a sandbox confining processes
//! to a directory. Output uses bounded byte pages with cursor acknowledgements;
//! providers never receive caller-selected output paths.

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::http::{WorkdirSessionOperation, WorkdirSessionOperationResult, WorkdirTransportError};
use crate::{BoundedReadLimits, WorkdirId, WorkdirPath, WorkdirSessionCapabilities};

/// Capacity and provider-side checked-scope capacity requests require v5.
/// Reject v4 at version admission rather than dispatching an unknown operation.
pub const EXTERNAL_WORKDIR_PROVIDER_PROTOCOL_VERSION: u16 = 5;
/// A disconnected sharing process cannot extend this window by retrying.
/// Two minutes permits recovery beyond the provider's lost-heartbeat detection
/// and repeated short reconnect backoffs, without retaining unavailable shares
/// indefinitely. The Backend persists the first outage deadline; TTL may end it
/// earlier, and only authenticated activation starts a new connection lifetime.
pub const EXTERNAL_WORKDIR_RECONNECT_GRACE_SECS: u64 = 120;
/// Process-local continuity credential, carried only by authenticated HTTP
/// grant creation and provider upgrade requests, never in DTOs or frames.
pub const EXTERNAL_WORKDIR_SESSION_KEY_HEADER: &str = "x-yoi-external-session-key";
/// Maximum serialized Backend-to-provider command frame size.
pub const MAX_EXTERNAL_SERVER_FRAME_BYTES: usize = 1024 * 1024;
/// Maximum serialized provider-to-Backend result frame size. Read bytes are
/// represented as a JSON byte array, so this must exceed the semantic payload
/// bound while remaining an explicit transport allocation ceiling.
pub const MAX_EXTERNAL_PROVIDER_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_PROTOCOL_ID_BYTES: usize = 128;
const MAX_EXTERNAL_PATH_BYTES: usize = 4 * 1024;
const MAX_EXTERNAL_PATTERN_BYTES: usize = 4 * 1024;
pub const MAX_EXTERNAL_RESULT_ITEMS: usize = 10_000;
const MAX_EXTERNAL_GREP_CONTEXT: usize = 100;
const MAX_EXTERNAL_SCOPE_RULES: usize = 64;
pub const MAX_EXTERNAL_WRITE_BYTES: usize = 512 * 1024;
pub const MAX_EXTERNAL_COMMAND_BYTES: usize = 64 * 1024;
pub const MAX_EXTERNAL_COMMAND_OUTPUT_BYTES: usize = crate::MAX_COMMAND_READ_BYTES;
pub const MAX_EXTERNAL_COMMAND_TIMEOUT_SECS: u64 = crate::MAX_COMMAND_TIMEOUT_SECS;
const MAX_EXTERNAL_COMMAND_CURSOR: u64 = crate::MAX_COMMAND_TRANSPORT_BYTES;

fn valid_command_handle(handle: &crate::CommandHandle) -> bool {
    !handle.0.is_empty()
        && handle.0.len() <= MAX_PROTOCOL_ID_BYTES
        && handle.0.trim() == handle.0
        && !handle.0.chars().any(char::is_control)
}

/// Fail-closed wire version for the External Workdir provider protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ExternalWorkdirProtocolVersion(u16);

impl ExternalWorkdirProtocolVersion {
    pub const CURRENT: Self = Self(EXTERNAL_WORKDIR_PROVIDER_PROTOCOL_VERSION);

    pub const fn as_u16(self) -> u16 {
        self.0
    }
}

impl<'de> Deserialize<'de> for ExternalWorkdirProtocolVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let version = u16::deserialize(deserializer)?;
        if version == EXTERNAL_WORKDIR_PROVIDER_PROTOCOL_VERSION {
            Ok(Self::CURRENT)
        } else {
            Err(serde::de::Error::custom(format!(
                "unsupported External Workdir provider protocol version {version}"
            )))
        }
    }
}

macro_rules! protocol_id {
    ($name:ident, $label:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, String> {
                let value = value.into();
                if value.is_empty()
                    || value.len() > MAX_PROTOCOL_ID_BYTES
                    || value.trim() != value
                    || value.chars().any(char::is_control)
                {
                    return Err(concat!($label, " is invalid").to_string());
                }
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::new(value).map_err(serde::de::Error::custom)
            }
        }
    };
}

protocol_id!(ExternalProviderInstanceId, "provider instance id");
protocol_id!(ExternalWorkdirGrantId, "External Workdir grant id");
protocol_id!(ExternalWorkdirOperationId, "External Workdir operation id");

/// First provider frame on a newly authenticated outbound websocket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalWorkdirProviderRegistration {
    pub provider_instance_id: ExternalProviderInstanceId,
    pub grant_id: ExternalWorkdirGrantId,
    pub workdir_id: WorkdirId,
    /// Monotonic grant connection generation. Reconnect advances it and fences
    /// every frame from an older connection.
    pub generation: u64,
    pub capabilities: WorkdirSessionCapabilities,
    pub read_limits: BoundedReadLimits,
}

fn is_root_relative(path: &WorkdirPath) -> bool {
    let path_value = path.as_str();
    let path = Path::new(path_value);
    path_value.len() <= MAX_EXTERNAL_PATH_BYTES
        && !path.is_absolute()
        && !path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

/// Validate the bounded operation subset available to External Workdirs.
/// Capability enforcement remains a separate grant/session boundary.
fn validate_external_operation(operation: &WorkdirSessionOperation) -> Result<(), String> {
    let path_is_valid = match operation {
        WorkdirSessionOperation::AuthorizeScope(request) => {
            is_root_relative(&request.path)
                && request.rules.len() <= MAX_EXTERNAL_SCOPE_RULES
                && request
                    .rules
                    .iter()
                    .all(|rule| is_root_relative(&rule.target))
        }
        WorkdirSessionOperation::ScopeRulesOverlap(request) => {
            is_root_relative(&request.left.target) && is_root_relative(&request.right.target)
        }
        WorkdirSessionOperation::CheckoutSearch(request) => {
            request.validate().is_ok()
                && request.scope_layers.iter().map(Vec::len).sum::<usize>()
                    <= MAX_EXTERNAL_SCOPE_RULES
                && validate_external_operation(&match &request.operation {
                    crate::CheckoutSearchOperation::List(r) => {
                        // request.validate() checks the output_root-relative
                        // cursor; validate the provider-coordinate path here.
                        let mut list = r.clone();
                        list.after = None;
                        WorkdirSessionOperation::List(list)
                    }
                    crate::CheckoutSearchOperation::Glob(r) => {
                        WorkdirSessionOperation::Glob(r.clone())
                    }
                    crate::CheckoutSearchOperation::Grep(r) => {
                        WorkdirSessionOperation::Grep(r.clone())
                    }
                })
                .is_ok()
        }
        WorkdirSessionOperation::CheckoutObserve(path) => {
            is_root_relative(path) && crate::checkout::validate_path(path).is_ok()
        }
        WorkdirSessionOperation::CheckoutExecute(request) => {
            is_root_relative(&request.target)
                && crate::checkout::validate_path(&request.target).is_ok()
                && !request.validator.is_empty()
                && request.validator.len() <= 256
                && match &request.operation {
                    crate::CheckoutOperation::ReadBytes { offset, max_bytes } => {
                        *offset <= 9_007_199_254_740_991
                            && *max_bytes > 0
                            && *max_bytes <= BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes
                    }
                    crate::CheckoutOperation::Read {
                        limit, max_bytes, ..
                    } => {
                        *limit <= 1_000_000
                            && *max_bytes <= BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes
                    }
                    crate::CheckoutOperation::Write { content, .. } => {
                        content.len() <= MAX_EXTERNAL_WRITE_BYTES
                    }
                    crate::CheckoutOperation::Edit {
                        old_string,
                        new_string,
                        ..
                    } => old_string
                        .len()
                        .checked_add(new_string.len())
                        .is_some_and(|size| size <= MAX_EXTERNAL_WRITE_BYTES),
                    crate::CheckoutOperation::Create { path, content } => {
                        is_root_relative(path)
                            && crate::checkout::create_relative_path(&request.target, path).is_ok()
                            && content.len() <= MAX_EXTERNAL_WRITE_BYTES
                    }
                }
        }
        WorkdirSessionOperation::FilesystemCapacity(request) => is_root_relative(&request.path),
        WorkdirSessionOperation::CheckedFilesystemCapacity(request) => {
            request.validate().is_ok()
                && is_root_relative(&request.request.path)
                && request.scope_layers.len() <= MAX_EXTERNAL_SCOPE_RULES
                && request
                    .scope_layers
                    .iter()
                    .flatten()
                    .take(MAX_EXTERNAL_SCOPE_RULES + 1)
                    .count()
                    <= MAX_EXTERNAL_SCOPE_RULES
                && request
                    .scope_layers
                    .iter()
                    .flatten()
                    .all(|rule| is_root_relative(&rule.target))
        }
        WorkdirSessionOperation::Stat(request) => is_root_relative(&request.path),
        WorkdirSessionOperation::Read(request) => {
            is_root_relative(&request.path)
                && request.limit <= 1_000_000
                && request.max_bytes <= BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes
        }
        WorkdirSessionOperation::ReadBytes(request) => {
            is_root_relative(&request.path)
                && request.offset <= BoundedReadLimits::EXTERNAL_DEFAULT.max_source_bytes
                && (1..=BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes)
                    .contains(&request.max_bytes)
        }
        WorkdirSessionOperation::List(request) => {
            is_root_relative(&request.path)
                && request.limit <= MAX_EXTERNAL_RESULT_ITEMS
                && request.after.as_ref().is_none_or(|after| {
                    is_root_relative(&after.path)
                        && !after.path.is_root()
                        && Path::new(after.path.as_str()).parent()
                            == Some(Path::new(request.path.as_str()))
                })
        }
        WorkdirSessionOperation::Glob(request) => {
            is_root_relative(&request.path)
                && request.pattern.len() <= MAX_EXTERNAL_PATTERN_BYTES
                && request.limit <= MAX_EXTERNAL_RESULT_ITEMS
        }
        WorkdirSessionOperation::Grep(request) => {
            is_root_relative(&request.path)
                && request.pattern.len() <= MAX_EXTERNAL_PATTERN_BYTES
                && request
                    .glob
                    .as_ref()
                    .is_none_or(|glob| glob.len() <= MAX_EXTERNAL_PATTERN_BYTES)
                && request
                    .file_type
                    .as_ref()
                    .is_none_or(|file_type| file_type.len() <= 128)
                && request.before_context <= MAX_EXTERNAL_GREP_CONTEXT
                && request.after_context <= MAX_EXTERNAL_GREP_CONTEXT
                && request.limit <= MAX_EXTERNAL_RESULT_ITEMS
                && request.offset <= 1_000_000
        }
        WorkdirSessionOperation::Write(request) => {
            is_root_relative(&request.path) && request.content.len() <= MAX_EXTERNAL_WRITE_BYTES
        }
        WorkdirSessionOperation::Edit(request) => {
            is_root_relative(&request.path)
                && request.old_string.len() <= MAX_EXTERNAL_WRITE_BYTES
                && request.new_string.len() <= MAX_EXTERNAL_WRITE_BYTES
                && request
                    .old_string
                    .len()
                    .checked_add(request.new_string.len())
                    .is_some_and(|size| size <= MAX_EXTERNAL_WRITE_BYTES)
        }
        WorkdirSessionOperation::CommandStart(request) => {
            !request.command.is_empty()
                && request.validate().is_ok()
                && request.command.len() <= MAX_EXTERNAL_COMMAND_BYTES
                && (1..=MAX_EXTERNAL_COMMAND_TIMEOUT_SECS).contains(&request.timeout_secs)
                && is_root_relative(&request.cwd)
                && request.tool_call_id.as_ref().is_none_or(|tool_call_id| {
                    !tool_call_id.is_empty()
                        && tool_call_id.len() <= MAX_PROTOCOL_ID_BYTES
                        && !tool_call_id.chars().any(char::is_control)
                })
        }
        WorkdirSessionOperation::CommandStatus(handle)
        | WorkdirSessionOperation::CommandCancel(handle) => valid_command_handle(handle),
        WorkdirSessionOperation::CommandOutput(request) => {
            valid_command_handle(&request.handle)
                && request.cursor <= MAX_EXTERNAL_COMMAND_CURSOR
                && (1..=MAX_EXTERNAL_COMMAND_OUTPUT_BYTES).contains(&request.limit)
        }
    };
    if path_is_valid {
        Ok(())
    } else {
        Err(
            "External Workdir operation exceeds protocol bounds or uses an invalid path"
                .to_string(),
        )
    }
}

/// Validated filesystem-only subset of the shared Workdir operation contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ExternalWorkdirOperation(WorkdirSessionOperation);

impl ExternalWorkdirOperation {
    pub fn into_inner(self) -> WorkdirSessionOperation {
        self.0
    }

    pub fn as_inner(&self) -> &WorkdirSessionOperation {
        &self.0
    }
}

impl TryFrom<WorkdirSessionOperation> for ExternalWorkdirOperation {
    type Error = String;

    fn try_from(operation: WorkdirSessionOperation) -> Result<Self, Self::Error> {
        validate_external_operation(&operation)?;
        Ok(Self(operation))
    }
}

impl<'de> Deserialize<'de> for ExternalWorkdirOperation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let operation = WorkdirSessionOperation::deserialize(deserializer)?;
        Self::try_from(operation).map_err(serde::de::Error::custom)
    }
}

fn result_paths_fit<'a>(paths: impl IntoIterator<Item = &'a WorkdirPath>) -> bool {
    paths
        .into_iter()
        .try_fold(0_usize, |retained, path| {
            retained.checked_add(path.as_str().len().saturating_add(64))
        })
        .is_some_and(|retained| retained <= fs_operation::MAX_RESULT_PATH_BYTES)
}

fn valid_checkout_observation(observation: &crate::CheckoutObservation) -> bool {
    is_root_relative(&observation.path)
        && !observation.validator.is_empty()
        && observation.validator.len() <= 256
        && matches!(
            observation.kind,
            crate::EntryKind::File | crate::EntryKind::Directory
        )
        && (observation.kind == crate::EntryKind::Directory
            || observation.size <= BoundedReadLimits::EXTERNAL_DEFAULT.max_source_bytes)
}

fn validate_external_result(result: &WorkdirSessionOperationResult) -> Result<(), String> {
    let result_is_valid = match result {
        WorkdirSessionOperationResult::AuthorizeScope
        | WorkdirSessionOperationResult::ScopeRulesOverlap { .. } => true,
        WorkdirSessionOperationResult::CheckoutSearch(result) => {
            validate_external_result(&match result {
                crate::CheckoutSearchResult::List(r) => {
                    WorkdirSessionOperationResult::List(r.clone())
                }
                crate::CheckoutSearchResult::Glob(r) => {
                    WorkdirSessionOperationResult::Glob(r.clone())
                }
                crate::CheckoutSearchResult::Grep(r) => {
                    WorkdirSessionOperationResult::Grep(r.clone())
                }
            })
            .is_ok()
        }
        WorkdirSessionOperationResult::CheckoutObserve(observation) => {
            valid_checkout_observation(observation)
        }
        WorkdirSessionOperationResult::CheckoutExecute(result) => {
            valid_checkout_observation(&result.observation)
                && match &result.output {
                    crate::CheckoutOutput::ReadBytes(read) => {
                        read.path == result.observation.path
                            && validate_external_result(&WorkdirSessionOperationResult::ReadBytes(
                                read.clone(),
                            ))
                            .is_ok()
                    }
                    crate::CheckoutOutput::Read(read) => {
                        read.path == result.observation.path
                            && validate_external_result(&WorkdirSessionOperationResult::Read(
                                read.clone(),
                            ))
                            .is_ok()
                    }
                    crate::CheckoutOutput::Write(write) => validate_external_result(
                        &WorkdirSessionOperationResult::Write(write.clone()),
                    )
                    .is_ok(),
                    crate::CheckoutOutput::Edit(edit) => {
                        validate_external_result(&WorkdirSessionOperationResult::Edit(edit.clone()))
                            .is_ok()
                    }
                }
        }
        WorkdirSessionOperationResult::FilesystemCapacity(result)
        | WorkdirSessionOperationResult::CheckedFilesystemCapacity(result) => {
            is_root_relative(&result.path) && result.validate().is_ok()
        }
        WorkdirSessionOperationResult::Stat(result) => is_root_relative(&result.path),
        WorkdirSessionOperationResult::Read(result) => {
            is_root_relative(&result.path)
                && result.bytes.len() <= BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes
        }
        WorkdirSessionOperationResult::ReadBytes(result) => {
            let returned_end = result.offset.checked_add(result.bytes.len() as u64);
            is_root_relative(&result.path)
                && result.bytes.len() <= BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes
                && result.total_bytes <= BoundedReadLimits::EXTERNAL_DEFAULT.max_source_bytes
                && returned_end.is_some_and(|end| {
                    end <= result.total_bytes && result.eof == (end == result.total_bytes)
                })
        }
        WorkdirSessionOperationResult::List(result) => {
            result.entries.len() <= MAX_EXTERNAL_RESULT_ITEMS
                && result
                    .entries
                    .iter()
                    .all(|entry| is_root_relative(&entry.path))
                && result.next_after.as_ref().is_none_or(|after| {
                    is_root_relative(&after.path)
                        && result.truncated
                        && result.entries.last().is_some_and(|entry| {
                            entry.kind == after.kind && entry.path == after.path
                        })
                })
                && result_paths_fit(
                    result
                        .entries
                        .iter()
                        .map(|entry| &entry.path)
                        .chain(result.next_after.iter().map(|after| &after.path)),
                )
        }
        WorkdirSessionOperationResult::Glob(result) => {
            result.paths.len() <= MAX_EXTERNAL_RESULT_ITEMS
                && result.paths.iter().all(is_root_relative)
                && result_paths_fit(&result.paths)
        }
        WorkdirSessionOperationResult::Grep(result) => {
            result.output.len() <= BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes
                && result.match_count <= MAX_EXTERNAL_RESULT_ITEMS
                && result.matched_files <= MAX_EXTERNAL_RESULT_ITEMS
                && result.paths.len() <= MAX_EXTERNAL_RESULT_ITEMS
                && result.paths.iter().all(is_root_relative)
                && result_paths_fit(&result.paths)
        }
        WorkdirSessionOperationResult::Write(result) => {
            result.bytes_written <= MAX_EXTERNAL_WRITE_BYTES
        }
        WorkdirSessionOperationResult::Edit(result) => {
            result.bytes_written <= MAX_EXTERNAL_WRITE_BYTES
                && result.replacements <= MAX_EXTERNAL_RESULT_ITEMS
        }
        WorkdirSessionOperationResult::CommandStart(handle) => valid_command_handle(handle),
        WorkdirSessionOperationResult::CommandStatus(_) => true,
        WorkdirSessionOperationResult::CommandOutput(output) => {
            output.transport_bounds_valid()
                && output.chunks.len() <= MAX_EXTERNAL_COMMAND_OUTPUT_BYTES
                && output
                    .chunks
                    .iter()
                    .map(|chunk| chunk.bytes.len())
                    .sum::<usize>()
                    <= MAX_EXTERNAL_COMMAND_OUTPUT_BYTES
                && output.next_cursor <= MAX_EXTERNAL_COMMAND_CURSOR
                && output
                    .terminal
                    .as_ref()
                    .is_none_or(|terminal| terminal.status != crate::CommandStatus::Running)
        }
        WorkdirSessionOperationResult::CommandCancel => true,
    };
    if result_is_valid {
        Ok(())
    } else {
        Err("External Workdir result exceeds path or response bounds".to_string())
    }
}

/// Validated filesystem-only subset of the shared Workdir operation result contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct ExternalWorkdirOperationResult(WorkdirSessionOperationResult);

impl ExternalWorkdirOperationResult {
    pub fn into_inner(self) -> WorkdirSessionOperationResult {
        self.0
    }

    pub fn as_inner(&self) -> &WorkdirSessionOperationResult {
        &self.0
    }
}

impl TryFrom<WorkdirSessionOperationResult> for ExternalWorkdirOperationResult {
    type Error = String;

    fn try_from(result: WorkdirSessionOperationResult) -> Result<Self, Self::Error> {
        validate_external_result(&result)?;
        Ok(Self(result))
    }
}

impl<'de> Deserialize<'de> for ExternalWorkdirOperationResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let result = WorkdirSessionOperationResult::deserialize(deserializer)?;
        Self::try_from(result).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalWorkdirOperationError {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_authorization: Option<crate::authorization::HostAuthorizationFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    operation_ref: Option<crate::diagnostic::OperationRef>,
    code: crate::http::WorkdirTransportErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    denial_reason: Option<crate::WorkdirDenialReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure_reason: Option<crate::WorkdirFailureReason>,
}

impl ExternalWorkdirOperationError {
    /// Keep only closed error codes and typed refusal reasons. Provider-authored
    /// text never crosses the External Workdir trust boundary.
    pub fn from_transport_error(error: WorkdirTransportError) -> Self {
        Self {
            host_authorization: error.host_authorization,
            operation_ref: error.operation_ref,
            code: error.code,
            denial_reason: error.denial_reason,
            failure_reason: error.failure_reason,
        }
    }

    pub fn into_transport_error(self) -> WorkdirTransportError {
        WorkdirTransportError {
            host_authorization: self.host_authorization,
            operation_ref: self.operation_ref,
            failure_reason: self.failure_reason,
            code: self.code,
            denial_reason: self.denial_reason,
            message: format!("External Workdir provider reported {}", self.code.as_str()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalWorkdirOperationOutcome {
    Completed {
        result: ExternalWorkdirOperationResult,
    },
    Failed {
        error: ExternalWorkdirOperationError,
    },
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalWorkdirRevokeReason {
    UserRequested,
    Expired,
    AuthorityWithdrawn,
}

/// Frames sent by the authenticated Backend to the outbound provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalWorkdirServerMessage {
    Registered {
        generation: u64,
        heartbeat_interval_ms: u64,
        max_in_flight_operations: usize,
    },
    Operation {
        generation: u64,
        operation_id: ExternalWorkdirOperationId,
        operation: ExternalWorkdirOperation,
        /// Backend-authenticated attachment policy, applied inside the provider's
        /// pinned root for this operation without replacing its grant/command owner.
        source_policy: Option<crate::http::ProviderWorkdirSourcePolicy>,
    },
    Cancel {
        generation: u64,
        operation_id: ExternalWorkdirOperationId,
    },
    Revoke {
        generation: u64,
        reason: ExternalWorkdirRevokeReason,
    },
    Heartbeat {
        generation: u64,
        sequence: u64,
    },
}

/// Frames sent by the client-hosted provider over its outbound connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExternalWorkdirProviderMessage {
    Register {
        registration: ExternalWorkdirProviderRegistration,
    },
    OperationResult {
        generation: u64,
        operation_id: ExternalWorkdirOperationId,
        outcome: ExternalWorkdirOperationOutcome,
    },
    Heartbeat {
        generation: u64,
        sequence: u64,
    },
    RevokeAcknowledged {
        generation: u64,
    },
}

/// Versioned server-to-provider websocket envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalWorkdirServerFrame {
    pub version: ExternalWorkdirProtocolVersion,
    pub message: ExternalWorkdirServerMessage,
}

impl ExternalWorkdirServerFrame {
    pub fn current(message: ExternalWorkdirServerMessage) -> Self {
        Self {
            version: ExternalWorkdirProtocolVersion::CURRENT,
            message,
        }
    }
}

/// Versioned provider-to-server websocket envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalWorkdirProviderFrame {
    pub version: ExternalWorkdirProtocolVersion,
    pub message: ExternalWorkdirProviderMessage,
}

impl ExternalWorkdirProviderFrame {
    pub fn current(message: ExternalWorkdirProviderMessage) -> Self {
        Self {
            version: ExternalWorkdirProtocolVersion::CURRENT,
            message,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::{
        CommandRequest, EditRequest, GrepResult, ListRequest, ReadBytesRequest, ReadBytesResult,
        ReadRequest, Workdir, WorkdirPath, WriteRequest,
    };

    fn assert_no_provider_authority(value: &Value) {
        match value {
            Value::Object(object) => {
                for (key, value) in object {
                    assert!(
                        ![
                            "host_path",
                            "root",
                            "credential",
                            "session_key",
                            "session_credential",
                            "session_credential_digest",
                            EXTERNAL_WORKDIR_SESSION_KEY_HEADER,
                            "credentials",
                            "token",
                            "access_token",
                            "bearer_token",
                            "endpoint",
                            "url",
                        ]
                        .contains(&key.as_str()),
                        "provider authority field leaked into protocol: {key}"
                    );
                    assert_no_provider_authority(value);
                }
            }
            Value::Array(values) => values.iter().for_each(assert_no_provider_authority),
            Value::String(value) => {
                assert!(!value.contains("/home/operator/private"));
                assert!(!value.contains("provider-secret"));
            }
            _ => {}
        }
    }

    #[test]
    fn protocol_is_versioned_correlated_and_contains_no_provider_authority() {
        let workdir = Workdir::new("working-directory-1");
        let registration =
            ExternalWorkdirProviderFrame::current(ExternalWorkdirProviderMessage::Register {
                registration: ExternalWorkdirProviderRegistration {
                    provider_instance_id: ExternalProviderInstanceId::new("provider-1").unwrap(),
                    grant_id: ExternalWorkdirGrantId::new("grant-1").unwrap(),
                    workdir_id: workdir.id().clone(),
                    generation: 7,
                    capabilities: WorkdirSessionCapabilities::READ_ONLY,
                    read_limits: BoundedReadLimits::new(4096, 1024).unwrap(),
                },
            });
        let operation =
            ExternalWorkdirServerFrame::current(ExternalWorkdirServerMessage::Operation {
                generation: 7,
                operation_id: ExternalWorkdirOperationId::new("operation-1").unwrap(),
                source_policy: None,
                operation: WorkdirSessionOperation::Read(ReadRequest {
                    path: WorkdirPath::new("sessions/events.jsonl").unwrap(),
                    offset: 0,
                    limit: 20,
                    max_bytes: 1024,
                })
                .try_into()
                .unwrap(),
            });

        for value in [
            serde_json::to_value(registration).unwrap(),
            serde_json::to_value(operation).unwrap(),
            serde_json::to_value(ExternalWorkdirServerFrame::current(
                ExternalWorkdirServerMessage::Cancel {
                    generation: 7,
                    operation_id: ExternalWorkdirOperationId::new("operation-1").unwrap(),
                },
            ))
            .unwrap(),
            serde_json::to_value(ExternalWorkdirServerFrame::current(
                ExternalWorkdirServerMessage::Revoke {
                    generation: 7,
                    reason: ExternalWorkdirRevokeReason::Expired,
                },
            ))
            .unwrap(),
            serde_json::to_value(ExternalWorkdirProviderFrame::current(
                ExternalWorkdirProviderMessage::Heartbeat {
                    generation: 7,
                    sequence: 3,
                },
            ))
            .unwrap(),
        ] {
            assert_eq!(
                value.get("version").and_then(Value::as_u64),
                Some(EXTERNAL_WORKDIR_PROVIDER_PROTOCOL_VERSION.into())
            );
            assert_no_provider_authority(&value);
        }
    }

    #[test]
    fn provider_registration_rejects_session_credential_fields_in_frames() {
        for field in [
            "session_key",
            "session_credential",
            "session_credential_digest",
            EXTERNAL_WORKDIR_SESSION_KEY_HEADER,
        ] {
            let mut input = serde_json::json!({
                "version": EXTERNAL_WORKDIR_PROVIDER_PROTOCOL_VERSION,
                "message": {
                    "kind": "register",
                    "registration": {
                        "provider_instance_id": "provider-a",
                        "grant_id": "grant-a",
                        "workdir_id": "workdir-a",
                        "generation": 1,
                        "capabilities": serde_json::to_value(WorkdirSessionCapabilities::READ_ONLY).unwrap(),
                        "read_limits": serde_json::to_value(BoundedReadLimits::EXTERNAL_DEFAULT).unwrap()
                    }
                }
            });
            assert!(serde_json::from_value::<ExternalWorkdirProviderFrame>(input.clone()).is_ok());
            input["message"]["registration"][field] = Value::String("a".repeat(64));
            assert!(serde_json::from_value::<ExternalWorkdirProviderFrame>(input).is_err());
        }
    }

    #[test]
    fn external_error_wire_forwards_allowlisted_reasons_without_provider_text() {
        use crate::WorkdirDenialReason as Reason;
        use crate::http::WorkdirTransportErrorCode as Code;
        for reason in [
            Some(Reason::ExternalScopeSymlink),
            Some(Reason::OsPermissionDenied),
            None,
        ] {
            let external =
                ExternalWorkdirOperationError::from_transport_error(WorkdirTransportError {
                    host_authorization: None,
                    operation_ref: None,
                    failure_reason: None,
                    code: Code::Denied,
                    message: "/home/operator/private provider-secret".repeat(4096),
                    denial_reason: reason,
                });
            let wire = serde_json::to_string(&external).unwrap();
            assert!(wire.len() < 128);
            assert_no_provider_authority(&serde_json::from_str(&wire).unwrap());
            let decoded: ExternalWorkdirOperationError = serde_json::from_str(&wire).unwrap();
            let error = decoded.into_transport_error().into_workdir_error();
            let forwarded = WorkdirTransportError::from_workdir_error(&error);
            assert_eq!(forwarded.code, Code::Denied);
            assert_eq!(forwarded.denial_reason, reason);
            assert_eq!(forwarded.message, "Workdir operation was denied");
        }
        let old: ExternalWorkdirOperationError =
            serde_json::from_str(r#"{"code":"denied"}"#).unwrap();
        assert_eq!(old.into_transport_error().denial_reason, None);
        for reason in ["/home/operator/private", &"provider-secret".repeat(4096)] {
            let input = serde_json::json!({"code":"denied", "denial_reason":reason});
            assert!(serde_json::from_value::<ExternalWorkdirOperationError>(input).is_err());
        }
    }

    #[test]
    fn provider_failures_are_closed_and_drop_provider_authored_diagnostics() {
        let error = ExternalWorkdirOperationError::from_transport_error(WorkdirTransportError {
            host_authorization: None,
            operation_ref: None,
            failure_reason: None,
            code: crate::http::WorkdirTransportErrorCode::Internal,
            denial_reason: None,
            message: "/home/operator/private provider-secret\ncontrol".to_string(),
        });
        let frame = ExternalWorkdirProviderFrame::current(
            ExternalWorkdirProviderMessage::OperationResult {
                generation: 1,
                operation_id: ExternalWorkdirOperationId::new("operation-failed").unwrap(),
                outcome: ExternalWorkdirOperationOutcome::Failed {
                    error: error.clone(),
                },
            },
        );
        let value = serde_json::to_value(&frame).unwrap();
        assert_no_provider_authority(&value);
        assert!(value.to_string().len() < 512);
        assert_eq!(
            error.into_transport_error().message,
            "External Workdir provider reported internal"
        );

        let provider_message = serde_json::to_string(&frame).unwrap().replace(
            r#""code":"internal""#,
            r#""code":"internal","message":"provider-secret""#,
        );
        assert!(
            serde_json::from_str::<ExternalWorkdirProviderFrame>(&provider_message).is_err(),
            "provider-authored diagnostics must not be accepted"
        );
    }

    #[test]
    fn unsupported_protocol_versions_and_invalid_read_limits_fail_closed() {
        for version in [
            EXTERNAL_WORKDIR_PROVIDER_PROTOCOL_VERSION - 1,
            EXTERNAL_WORKDIR_PROVIDER_PROTOCOL_VERSION + 1,
        ] {
            let unsupported = serde_json::json!({
                "version": version,
                "message": {"kind": "heartbeat", "generation": 1, "sequence": 1}
            });
            assert!(serde_json::from_value::<ExternalWorkdirServerFrame>(unsupported).is_err());
        }

        let invalid_limits = r#"{
            "max_source_bytes": 1024,
            "max_response_bytes": 2048
        }"#;
        assert!(serde_json::from_str::<BoundedReadLimits>(invalid_limits).is_err());
    }

    #[test]
    fn capacity_v5_admits_current_frames_and_rejects_v4_before_operation_dispatch() {
        let registration =
            ExternalWorkdirProviderFrame::current(ExternalWorkdirProviderMessage::Register {
                registration: ExternalWorkdirProviderRegistration {
                    provider_instance_id: ExternalProviderInstanceId::new("capacity-provider")
                        .unwrap(),
                    grant_id: ExternalWorkdirGrantId::new("capacity-grant").unwrap(),
                    workdir_id: Workdir::new("capacity-workdir").id().clone(),
                    generation: 1,
                    capabilities: WorkdirSessionCapabilities::READ_ONLY,
                    read_limits: BoundedReadLimits::EXTERNAL_DEFAULT,
                },
            });
        let mut wire = serde_json::to_value(&registration).unwrap();
        assert_eq!(wire["version"], 5);
        assert_eq!(
            serde_json::from_value::<ExternalWorkdirProviderFrame>(wire.clone()).unwrap(),
            registration
        );
        wire["version"] = serde_json::json!(4);
        let error = serde_json::from_value::<ExternalWorkdirProviderFrame>(wire).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported External Workdir provider protocol version 4")
        );

        for operation in [
            WorkdirSessionOperation::FilesystemCapacity(crate::FilesystemCapacityRequest {
                path: WorkdirPath::root(),
            }),
            WorkdirSessionOperation::CheckedFilesystemCapacity(
                crate::CheckedFilesystemCapacityRequest::new(crate::FilesystemCapacityRequest {
                    path: WorkdirPath::root(),
                }),
            ),
        ] {
            let frame =
                ExternalWorkdirServerFrame::current(ExternalWorkdirServerMessage::Operation {
                    generation: 1,
                    operation_id: ExternalWorkdirOperationId::new("capacity-operation").unwrap(),
                    source_policy: None,
                    operation: ExternalWorkdirOperation::try_from(operation).unwrap(),
                });
            let mut wire = serde_json::to_value(&frame).unwrap();
            assert_eq!(wire["version"], 5);
            assert_eq!(
                serde_json::from_value::<ExternalWorkdirServerFrame>(wire.clone()).unwrap(),
                frame
            );
            wire["version"] = serde_json::json!(4);
            assert!(serde_json::from_value::<ExternalWorkdirServerFrame>(wire).is_err());
        }
    }

    #[test]
    fn capacity_results_reject_unsafe_observation_times_before_external_encoding() {
        let invalid = crate::FilesystemCapacityResult {
            path: WorkdirPath::root(),
            observed_at_epoch_millis: 9_007_199_254_740_992,
            total_bytes: 0.into(),
            free_bytes: 0.into(),
            available_bytes: 0.into(),
            inodes: None,
        };
        for result in [
            WorkdirSessionOperationResult::FilesystemCapacity(invalid.clone()),
            WorkdirSessionOperationResult::CheckedFilesystemCapacity(invalid),
        ] {
            assert!(ExternalWorkdirOperationResult::try_from(result).is_err());
        }
    }

    #[test]
    fn filesystem_capacity_wire_preserves_checked_scope_layers() {
        let rule = serde_json::json!({
            "target": "src", "permission": "read", "recursive": true,
            "symlink_policy": "resolved"
        });
        for wire in [
            serde_json::json!({
                "operation": "filesystem_capacity", "request": {"path": "src"}
            }),
            serde_json::json!({
                "operation": "checked_filesystem_capacity",
                "request": {"request": {"path": "src"}, "scope_layers": []}
            }),
            serde_json::json!({
                "operation": "checked_filesystem_capacity",
                "request": {"request": {"path": "src"}, "scope_layers": [[rule.clone()], [rule]]}
            }),
        ] {
            let decoded: ExternalWorkdirOperation = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
        }
    }

    #[test]
    fn filesystem_capacity_wire_rejects_unsafe_paths_and_unbounded_checked_scopes() {
        for path in [
            "/home/operator/private",
            "../escape",
            &"x".repeat(MAX_EXTERNAL_PATH_BYTES + 1),
        ] {
            for wire in [
                serde_json::json!({
                    "operation": "filesystem_capacity", "request": {"path": path}
                }),
                serde_json::json!({
                    "operation": "checked_filesystem_capacity",
                    "request": {"request": {"path": path}, "scope_layers": []}
                }),
                serde_json::json!({
                    "operation": "checked_filesystem_capacity",
                    "request": {"request": {"path": "src"}, "scope_layers": [[{
                        "target": path, "permission": "read", "recursive": true
                    }]]}
                }),
            ] {
                assert!(serde_json::from_value::<ExternalWorkdirOperation>(wire).is_err());
            }
        }
        let rule = serde_json::json!({
            "target": "src", "permission": "read", "recursive": true
        });
        for layers in [
            serde_json::json!([[]]),
            serde_json::json!(vec![vec![rule.clone()]; 17]),
            serde_json::json!(vec![Vec::<Value>::new(); MAX_EXTERNAL_SCOPE_RULES + 1]),
            serde_json::json!([vec![rule.clone(); MAX_EXTERNAL_SCOPE_RULES + 1]]),
            serde_json::json!([vec![rule.clone(); MAX_EXTERNAL_SCOPE_RULES], [rule]]),
        ] {
            let wire = serde_json::json!({
                "operation": "checked_filesystem_capacity",
                "request": {"request": {"path": "src"}, "scope_layers": layers}
            });
            assert!(serde_json::from_value::<ExternalWorkdirOperation>(wire).is_err());
        }
    }

    #[test]
    fn external_command_timeout_matches_shared_finite_lifetime_contract() {
        for seconds in [
            0,
            1,
            600,
            601,
            crate::MAX_COMMAND_TIMEOUT_SECS,
            crate::MAX_COMMAND_TIMEOUT_SECS + 1,
        ] {
            let request: CommandRequest = serde_json::from_value(serde_json::json!({
                "start_id": "00000000-0000-0000-0000-000000000001", "command": "true", "timeout_secs": seconds, "cwd": "", "transport_byte_budget": 0
            })).unwrap();
            // Exercise the closed External conversion used before wire dispatch.
            let result =
                ExternalWorkdirOperation::try_from(WorkdirSessionOperation::CommandStart(request));
            assert_eq!(
                result.is_ok(),
                (1..=crate::MAX_COMMAND_TIMEOUT_SECS).contains(&seconds),
                "timeout_secs={seconds}"
            );
        }
    }

    #[test]
    fn protocol_rejects_host_paths_and_unbounded_commands_but_allows_bounded_operations() {
        let absolute = WorkdirSessionOperation::Read(ReadRequest {
            path: WorkdirPath::new_scoped("/home/operator/private/session.log").unwrap(),
            offset: 0,
            limit: 1,
            max_bytes: 1024,
        });
        assert!(ExternalWorkdirOperation::try_from(absolute).is_err());

        let command = WorkdirSessionOperation::CommandStart(CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
            command: "printf unsafe".to_string(),
            timeout_secs: 1,

            cwd: serde_json::from_value(serde_json::json!("/absolute")).unwrap(),

            tool_call_id: None,
        });
        assert!(ExternalWorkdirOperation::try_from(command).is_err());

        let command = WorkdirSessionOperation::CommandStart(CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
            command: "printf bounded".to_string(),
            timeout_secs: 30,

            cwd: WorkdirPath::root(),

            tool_call_id: Some("tool-call-1".to_string()),
        });
        assert!(ExternalWorkdirOperation::try_from(command).is_ok());
        assert!(
            ExternalWorkdirOperation::try_from(WorkdirSessionOperation::CommandStart(
                CommandRequest {
                    start_id: uuid::Uuid::now_v7().to_string(),
                    transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                    command: "x".repeat(MAX_EXTERNAL_COMMAND_BYTES + 1),
                    timeout_secs: 30,

                    cwd: WorkdirPath::root(),

                    tool_call_id: None,
                }
            ))
            .is_err()
        );

        assert!(
            ExternalWorkdirOperation::try_from(WorkdirSessionOperation::Write(WriteRequest {
                path: WorkdirPath::new("created.txt").unwrap(),
                content: b"bounded".to_vec(),
                expected_hash: None,
            }))
            .is_ok()
        );
        assert!(
            ExternalWorkdirOperation::try_from(WorkdirSessionOperation::Edit(EditRequest {
                path: WorkdirPath::new("item.txt").unwrap(),
                old_string: "old".to_string(),
                new_string: "new".to_string(),
                replace_all: false,
                expected_hash: [0; 32],
            }))
            .is_ok()
        );
        assert!(
            ExternalWorkdirOperation::try_from(WorkdirSessionOperation::Write(WriteRequest {
                path: WorkdirPath::new("large.txt").unwrap(),
                content: vec![0; MAX_EXTERNAL_WRITE_BYTES + 1],
                expected_hash: None,
            }))
            .is_err()
        );

        assert!(
            ExternalWorkdirOperationResult::try_from(WorkdirSessionOperationResult::CommandOutput(
                crate::CommandOutput {
                    chunks: vec![],
                    next_cursor: 0,
                    terminal: Some(crate::CommandTerminal {
                        process_failure: None,
                        signal: None,
                        resource_outcome: None,
                        output_collection: crate::CommandOutputCollection::Complete,
                        status: crate::CommandStatus::Completed,
                        exit_code: Some(0),
                        stdout_bytes: 0,
                        stderr_bytes: 0,
                        stdout_delivered_bytes: 0,
                        stderr_delivered_bytes: 0,
                        truncation_reason: None,
                    })
                }
            ))
            .is_ok()
        );
        assert!(
            ExternalWorkdirOperationResult::try_from(WorkdirSessionOperationResult::CommandOutput(
                crate::CommandOutput {
                    chunks: vec![crate::CommandByteChunk {
                        sequence: 0,
                        stream: crate::CommandStream::Stdout,
                        offset: 0,
                        bytes: vec![0; MAX_EXTERNAL_COMMAND_OUTPUT_BYTES + 1]
                    }],
                    next_cursor: 0,
                    terminal: None
                }
            ))
            .is_err()
        );
    }

    #[test]
    fn protocol_bounds_binary_read_requests_and_rejects_partial_results() {
        let path = WorkdirPath::new("image.png").unwrap();
        let bounded = WorkdirSessionOperation::ReadBytes(ReadBytesRequest {
            path: path.clone(),
            offset: 0,
            max_bytes: BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes,
            expected_hash: None,
        });
        assert!(ExternalWorkdirOperation::try_from(bounded).is_ok());

        let oversized = WorkdirSessionOperation::ReadBytes(ReadBytesRequest {
            path: path.clone(),
            offset: 0,
            max_bytes: BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes + 1,
            expected_hash: None,
        });
        assert!(ExternalWorkdirOperation::try_from(oversized).is_err());

        let hash = [7; 32];
        let complete = WorkdirSessionOperationResult::ReadBytes(ReadBytesResult {
            path: path.clone(),
            bytes: vec![1, 2, 3],
            offset: 0,
            total_bytes: 3,
            content_hash: hash,
            eof: true,
        });
        assert!(ExternalWorkdirOperationResult::try_from(complete).is_ok());

        let partial_marked_complete = WorkdirSessionOperationResult::ReadBytes(ReadBytesResult {
            path,
            bytes: vec![1, 2],
            offset: 0,
            total_bytes: 3,
            content_hash: hash,
            eof: true,
        });
        assert!(ExternalWorkdirOperationResult::try_from(partial_marked_complete).is_err());
    }

    #[test]
    fn protocol_rejects_unknown_nested_fields_and_unbounded_requests() {
        let unknown = serde_json::json!({
            "version": EXTERNAL_WORKDIR_PROVIDER_PROTOCOL_VERSION,
            "message": {
                "kind": "heartbeat",
                "generation": 1,
                "sequence": 1,
                "credential": "must-not-be-ignored"
            }
        });
        assert!(serde_json::from_value::<ExternalWorkdirServerFrame>(unknown).is_err());

        let mut nested = serde_json::to_value(ExternalWorkdirServerFrame::current(
            ExternalWorkdirServerMessage::Operation {
                generation: 1,
                operation_id: ExternalWorkdirOperationId::new("operation-1").unwrap(),
                source_policy: None,
                operation: WorkdirSessionOperation::Read(ReadRequest {
                    path: WorkdirPath::new("events.jsonl").unwrap(),
                    offset: 0,
                    limit: 1,
                    max_bytes: 1024,
                })
                .try_into()
                .unwrap(),
            },
        ))
        .unwrap();
        nested["message"]["operation"]["request"]["credential"] =
            Value::String("must-not-be-ignored".to_string());
        assert!(serde_json::from_value::<ExternalWorkdirServerFrame>(nested).is_err());

        let unbounded = WorkdirSessionOperation::List(ListRequest {
            after: None,
            path: WorkdirPath::root(),
            limit: MAX_EXTERNAL_RESULT_ITEMS + 1,
        });
        assert!(ExternalWorkdirOperation::try_from(unbounded).is_err());

        let oversized_result = WorkdirSessionOperationResult::Grep(GrepResult {
            paths: Vec::new(),
            output: "x".repeat(BoundedReadLimits::EXTERNAL_DEFAULT.max_response_bytes + 1),
            match_count: 1,
            matched_files: 1,
            truncated: true,
        });
        assert!(ExternalWorkdirOperationResult::try_from(oversized_result).is_err());
    }

    #[test]
    fn protocol_ids_are_bounded_and_control_free() {
        assert!(ExternalWorkdirOperationId::new("").is_err());
        assert!(ExternalWorkdirOperationId::new(" operation-1").is_err());
        assert!(ExternalWorkdirOperationId::new("operation\n1").is_err());
        assert!(ExternalWorkdirOperationId::new("x".repeat(129)).is_err());
        assert!(ExternalWorkdirOperationId::new("operation-1").is_ok());
    }

    #[test]
    fn command_budget_and_page_metadata_obey_external_hard_bounds() {
        fn request(budget: u64) -> WorkdirSessionOperation {
            WorkdirSessionOperation::CommandStart(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                command: "true".into(),
                timeout_secs: 1,
                cwd: WorkdirPath::root(),
                transport_byte_budget: budget,
                tool_call_id: None,
            })
        }
        for budget in [0, crate::MAX_COMMAND_TRANSPORT_BYTES] {
            let operation = ExternalWorkdirOperation::try_from(request(budget)).unwrap();
            let wire = serde_json::to_value(operation).unwrap();
            assert!(serde_json::from_value::<ExternalWorkdirOperation>(wire).is_ok());
        }
        assert!(
            ExternalWorkdirOperation::try_from(request(crate::MAX_COMMAND_TRANSPORT_BYTES + 1))
                .is_err()
        );
        fn page() -> crate::CommandOutput {
            crate::CommandOutput {
                chunks: vec![crate::CommandByteChunk {
                    sequence: 0,
                    stream: crate::CommandStream::Stdout,
                    offset: 0,
                    bytes: b"abc".to_vec(),
                }],
                next_cursor: 3,
                terminal: Some(crate::CommandTerminal {
                    process_failure: None,
                    signal: None,
                    resource_outcome: None,
                    output_collection: crate::CommandOutputCollection::Complete,
                    status: crate::CommandStatus::Completed,
                    exit_code: Some(0),
                    stdout_bytes: 100 * 1024 * 1024,
                    stderr_bytes: 7,
                    stdout_delivered_bytes: 3,
                    stderr_delivered_bytes: 0,
                    truncation_reason: Some(crate::CommandOutputTruncation::ByteBudget),
                }),
            }
        }
        let accepted = ExternalWorkdirOperationResult::try_from(
            WorkdirSessionOperationResult::CommandOutput(page()),
        )
        .unwrap();
        assert!(
            serde_json::from_value::<ExternalWorkdirOperationResult>(
                serde_json::to_value(accepted).unwrap()
            )
            .is_ok()
        );
        for mutate in [
            |p: &mut crate::CommandOutput| p.next_cursor = crate::MAX_COMMAND_TRANSPORT_BYTES + 1,
            |p: &mut crate::CommandOutput| p.chunks[0].offset = crate::MAX_COMMAND_TRANSPORT_BYTES,
            |p: &mut crate::CommandOutput| p.chunks[0].sequence = u64::MAX,
            |p: &mut crate::CommandOutput| p.terminal.as_mut().unwrap().stdout_delivered_bytes = 4,
            |p: &mut crate::CommandOutput| p.terminal.as_mut().unwrap().stdout_bytes = 2,
            |p: &mut crate::CommandOutput| p.terminal.as_mut().unwrap().truncation_reason = None,
        ] {
            let mut invalid = page();
            mutate(&mut invalid);
            let wire = serde_json::to_value(WorkdirSessionOperationResult::CommandOutput(invalid))
                .unwrap();
            assert!(serde_json::from_value::<ExternalWorkdirOperationResult>(wire).is_err());
        }
        assert!(
            ExternalWorkdirOperation::try_from(WorkdirSessionOperation::CommandOutput(
                crate::CommandOutputRequest {
                    handle: crate::CommandHandle("command-1".into()),
                    cursor: crate::MAX_COMMAND_TRANSPORT_BYTES + 1,
                    limit: 1,
                    wait: false,
                }
            ))
            .is_err()
        );
    }
}
