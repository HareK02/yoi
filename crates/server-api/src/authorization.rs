//! Neutral explicit-allow authorization contracts. Resource containment never crosses kinds.
//!
//! # Trusted operation boundary
//!
//! A Profile requests local composition, not authority. Feature registration and
//! session-local state need no authorization. Trusted Feature/Host adapters check
//! each protected read, model supply, subscription or effect immediately before
//! it occurs; continued background work repeats that check. MCP alone retains
//! temporary exact activation permission on [`PermissionResource::Feature`]
//! before discovery can spawn a process.
//!
//! Identity is absent from requests: the Host authenticates the bound Runtime/Worker
//! and resolves current source policy, body ownership, delegation and Job attenuation.
//! Bound target queries resolve existing connections, never caller-supplied source
//! IDs. A remembered receipt, Profile or shared client is not authority; transport
//! failure never means standalone.
//!
//! Workspace permissions cover collection operations only, not individual resources
//! of another kind. Exact names never imply dotted descendants. Legacy Feature and
//! Workspace grants retain their wire representation and exact meaning; reading saved
//! policy/grants does not issue permissions for newly protected operations/resources.
//! Non-MCP Feature grants remain inert; no schema rewrite or baseline grants are needed.
//!
//! Authorization composes with provider checks: ownership, resolved paths, capabilities,
//! Ticket actor conditions, observation/CAS, review capability, immutable Job batch and
//! attempt/writer fences remain mandatory. Queries use identity metadata, not protected
//! bodies, and do not certify existence. Missing targets are still refused by providers.
//! Connection tests observe permitted real work and zero downstream work on refusal,
//! including revocation. Missing calls are trusted Feature bugs, not interception by a
//! universal Tool executor or a sandbox for malicious Feature code.
//!
//! # Delegation callers and recovery
//!
//! Callers such as a chat Feature supply explicit operation/resource selections
//! and retain the same public operation ID and full request after an unknown
//! result. Normal Profile/Worker allocation and control/resource grants are reused;
//! there is no Subject Worker registry. Effective grants bind immutable Profile
//! resolution, the reserved Worker and source assignment. Permission replacement
//! invalidates existing children rather than refreshing them. Body replacement,
//! retirement and restore must recheck current authority; historical result lookup
//! is not new execution permission. Cancellation acceptance is distinct from
//! terminal confirmation and does not undo completed effects.
//!
//! A child receives no Subject body identity, singleton, whole Memory or public
//! conversation-post authority. `worker.messaging` permits the messaging operation;
//! the Worker Feature's Backend control grant separately limits its target and direction.
//! Stored `worker.result` and `worker.notify` names are read compatibility only, not
//! result publication, arbitrary control or current request names. Chat delivery and
//! conversation correlation belong to the caller integration, not this contract.
//! Unset existing Subject policies deny new Subject execution/delegation; ordinary
//! non-Subject Workers explicitly retain existing Backend/provider contracts.
//! Standalone non-Workspace activation compatibility grants no Workspace operation.
mod core_worker_grant;
pub use core_worker_grant::{
    CoreWorkerExecutionGrant, CoreWorkerGrantParent, CoreWorkerGrantSource,
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

mod catalog;
pub use catalog::*;
mod current_policy;
pub use current_policy::*;
mod permission_references;
pub use permission_references::*;
mod subject_defaults;
pub use subject_defaults::*;

pub const MAX_SCOPED_PERMISSIONS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PermissionResource {
    PluginInstallation {
        workspace_id: String,
        installation_id: String,
    },
    Job {
        workspace_id: String,
        job_id: String,
    },
    Ticket {
        workspace_id: String,
        ticket_id: String,
    },
    /// Storage-only compatibility for frozen grants and receipts. Never authorizes work.
    #[serde(rename = "objective")]
    #[schemars(skip)]
    #[cfg_attr(feature = "typescript", ts(skip))]
    LegacyObjective {
        workspace_id: String,
        objective_id: String,
    },
    MergeRequest {
        workspace_id: String,
        merge_request_id: String,
    },
    Subject {
        workspace_id: String,
        subject_id: String,
    },
    DriveEntry {
        workspace_id: String,
        node_id: String,
    },
    DriveRequest {
        workspace_id: String,
        request_id: String,
    },
    Repository {
        workspace_id: String,
        repository_key: String,
    },
    WorkdirAttachment {
        workspace_id: String,
        connection_id: String,
    },
    WorkspaceConfig {
        workspace_id: String,
        path: String,
        recursive: bool,
    },
    Network {
        url: String,
    },
    Feature,
    Workspace {
        workspace_id: String,
    },
    Workdir {
        working_directory_id: String,
        path: String,
        recursive: bool,
    },
    /// Authorizes operation use, not a target Worker or a Workspace collection.
    /// The Worker Feature must still enforce its directional target control grant.
    WorkerOperation {
        workspace_id: String,
    },
    Worker {
        runtime_id: String,
        worker_id: String,
    },
}

// Serde's internally tagged unit variants ignore extra fields even with deny_unknown_fields.
// A struct-shaped wire variant preserves the public unit variant while rejecting those claims.
impl<'de> Deserialize<'de> for PermissionResource {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
        enum Wire {
            PluginInstallation {
                workspace_id: String,
                installation_id: String,
            },
            Job {
                workspace_id: String,
                job_id: String,
            },
            Ticket {
                workspace_id: String,
                ticket_id: String,
            },
            #[serde(rename = "objective")]
            LegacyObjective {
                workspace_id: String,
                objective_id: String,
            },
            MergeRequest {
                workspace_id: String,
                merge_request_id: String,
            },
            Subject {
                workspace_id: String,
                subject_id: String,
            },
            DriveEntry {
                workspace_id: String,
                node_id: String,
            },
            DriveRequest {
                workspace_id: String,
                request_id: String,
            },
            Repository {
                workspace_id: String,
                repository_key: String,
            },
            WorkdirAttachment {
                workspace_id: String,
                connection_id: String,
            },
            WorkspaceConfig {
                workspace_id: String,
                path: String,
                recursive: bool,
            },
            Network {
                url: String,
            },
            Feature {},
            Workspace {
                workspace_id: String,
            },
            Workdir {
                working_directory_id: String,
                path: String,
                recursive: bool,
            },
            WorkerOperation {
                workspace_id: String,
            },
            Worker {
                runtime_id: String,
                worker_id: String,
            },
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::PluginInstallation {
                workspace_id,
                installation_id,
            } => Self::PluginInstallation {
                workspace_id,
                installation_id,
            },
            Wire::Job {
                workspace_id,
                job_id,
            } => Self::Job {
                workspace_id,
                job_id,
            },
            Wire::Ticket {
                workspace_id,
                ticket_id,
            } => Self::Ticket {
                workspace_id,
                ticket_id,
            },
            Wire::LegacyObjective {
                workspace_id,
                objective_id,
            } => Self::LegacyObjective {
                workspace_id,
                objective_id,
            },
            Wire::MergeRequest {
                workspace_id,
                merge_request_id,
            } => Self::MergeRequest {
                workspace_id,
                merge_request_id,
            },
            Wire::Subject {
                workspace_id,
                subject_id,
            } => Self::Subject {
                workspace_id,
                subject_id,
            },
            Wire::DriveEntry {
                workspace_id,
                node_id,
            } => Self::DriveEntry {
                workspace_id,
                node_id,
            },
            Wire::DriveRequest {
                workspace_id,
                request_id,
            } => Self::DriveRequest {
                workspace_id,
                request_id,
            },
            Wire::Repository {
                workspace_id,
                repository_key,
            } => Self::Repository {
                workspace_id,
                repository_key,
            },
            Wire::WorkdirAttachment {
                workspace_id,
                connection_id,
            } => Self::WorkdirAttachment {
                workspace_id,
                connection_id,
            },
            Wire::WorkspaceConfig {
                workspace_id,
                path,
                recursive,
            } => Self::WorkspaceConfig {
                workspace_id,
                path,
                recursive,
            },
            Wire::Network { url } => Self::Network { url },
            Wire::Feature {} => Self::Feature,
            Wire::Workspace { workspace_id } => Self::Workspace { workspace_id },
            Wire::Workdir {
                working_directory_id,
                path,
                recursive,
            } => Self::Workdir {
                working_directory_id,
                path,
                recursive,
            },
            Wire::WorkerOperation { workspace_id } => Self::WorkerOperation { workspace_id },
            Wire::Worker {
                runtime_id,
                worker_id,
            } => Self::Worker {
                runtime_id,
                worker_id,
            },
        })
    }
}

impl PermissionResource {
    /// Checks Workspace membership without a target existence or data lookup.
    pub fn workspace_id(&self) -> Option<&str> {
        match self {
            Self::PluginInstallation { workspace_id, .. }
            | Self::Job { workspace_id, .. }
            | Self::Ticket { workspace_id, .. }
            | Self::LegacyObjective { workspace_id, .. }
            | Self::MergeRequest { workspace_id, .. }
            | Self::Subject { workspace_id, .. }
            | Self::DriveEntry { workspace_id, .. }
            | Self::DriveRequest { workspace_id, .. }
            | Self::Repository { workspace_id, .. }
            | Self::WorkdirAttachment { workspace_id, .. }
            | Self::WorkspaceConfig { workspace_id, .. }
            | Self::WorkerOperation { workspace_id }
            | Self::Workspace { workspace_id } => Some(workspace_id),
            _ => None,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::PluginInstallation {
                workspace_id,
                installation_id,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(installation_id)
            }
            Self::Job {
                workspace_id,
                job_id,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(job_id)
            }
            Self::Ticket {
                workspace_id,
                ticket_id,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(ticket_id)
            }
            Self::LegacyObjective {
                workspace_id,
                objective_id,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(objective_id)
            }
            Self::MergeRequest {
                workspace_id,
                merge_request_id,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(merge_request_id)
            }
            Self::Subject {
                workspace_id,
                subject_id,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(subject_id)
            }
            Self::DriveEntry {
                workspace_id,
                node_id,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(node_id)
            }
            Self::DriveRequest {
                workspace_id,
                request_id,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(request_id)
            }
            Self::Repository {
                workspace_id,
                repository_key,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(repository_key)
            }
            Self::WorkdirAttachment {
                workspace_id,
                connection_id,
            } => {
                validate_authorization_identifier(workspace_id)?;
                validate_authorization_identifier(connection_id)
            }
            Self::WorkspaceConfig {
                workspace_id, path, ..
            } => {
                validate_authorization_identifier(workspace_id)?;
                if path.is_empty() {
                    Ok(())
                } else {
                    validate_relative_permission_path(path)
                }
            }
            Self::Network { url } => {
                let parsed = url::Url::parse(url)
                    .map_err(|_| "network resource must be an absolute HTTP(S) URL")?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.host_str().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || url.len() > 8192
                    || url.chars().any(char::is_control)
                {
                    return Err("network resource must be a bounded absolute HTTP(S) URL without credentials".into());
                }
                Ok(())
            }
            Self::Feature => Ok(()),
            Self::Workspace { workspace_id } | Self::WorkerOperation { workspace_id } => {
                validate_authorization_identifier(workspace_id)
            }
            Self::Workdir {
                working_directory_id,
                path,
                ..
            } => {
                validate_authorization_identifier(working_directory_id)?;
                validate_relative_permission_path(path)
            }
            Self::Worker {
                runtime_id,
                worker_id,
            } => {
                validate_authorization_identifier(runtime_id)?;
                validate_authorization_identifier(worker_id)
            }
        }
    }

    pub fn covers(&self, other: &Self) -> bool {
        if self.validate().is_err() || other.validate().is_err() {
            return false;
        }
        match (self, other) {
            (
                Self::PluginInstallation {
                    workspace_id: a,
                    installation_id: ai,
                },
                Self::PluginInstallation {
                    workspace_id: b,
                    installation_id: bi,
                },
            ) => a == b && ai == bi,
            (
                Self::Job {
                    workspace_id: a,
                    job_id: ai,
                },
                Self::Job {
                    workspace_id: b,
                    job_id: bi,
                },
            ) => a == b && ai == bi,
            (
                Self::Ticket {
                    workspace_id: a,
                    ticket_id: ai,
                },
                Self::Ticket {
                    workspace_id: b,
                    ticket_id: bi,
                },
            ) => a == b && ai == bi,
            // Saved Objective selectors are decodable, but never cover live work.
            (Self::LegacyObjective { .. }, _) | (_, Self::LegacyObjective { .. }) => false,
            (
                Self::MergeRequest {
                    workspace_id: a,
                    merge_request_id: ai,
                },
                Self::MergeRequest {
                    workspace_id: b,
                    merge_request_id: bi,
                },
            ) => a == b && ai == bi,
            (
                Self::Subject {
                    workspace_id: a,
                    subject_id: ai,
                },
                Self::Subject {
                    workspace_id: b,
                    subject_id: bi,
                },
            ) => a == b && ai == bi,
            (
                Self::DriveEntry {
                    workspace_id: a,
                    node_id: ai,
                },
                Self::DriveEntry {
                    workspace_id: b,
                    node_id: bi,
                },
            ) => a == b && ai == bi,
            (
                Self::DriveRequest {
                    workspace_id: a,
                    request_id: ai,
                },
                Self::DriveRequest {
                    workspace_id: b,
                    request_id: bi,
                },
            ) => a == b && ai == bi,
            (
                Self::Repository {
                    workspace_id: a,
                    repository_key: ai,
                },
                Self::Repository {
                    workspace_id: b,
                    repository_key: bi,
                },
            ) => a == b && ai == bi,
            (
                Self::WorkdirAttachment {
                    workspace_id: a,
                    connection_id: ai,
                },
                Self::WorkdirAttachment {
                    workspace_id: b,
                    connection_id: bi,
                },
            ) => a == b && ai == bi,
            (Self::Network { url: a }, Self::Network { url: b }) => a == b,
            (
                Self::WorkspaceConfig {
                    workspace_id: a,
                    path: ap,
                    recursive: ar,
                },
                Self::WorkspaceConfig {
                    workspace_id: b,
                    path: bp,
                    recursive: br,
                },
            ) => {
                a == b
                    && if *ar {
                        ap.is_empty()
                            || ap == "."
                            || ap == bp
                            || bp
                                .strip_prefix(ap)
                                .is_some_and(|tail| tail.starts_with("/"))
                    } else {
                        ap == bp && !br
                    }
            }
            (Self::Feature, Self::Feature) => true,
            (Self::Workspace { workspace_id: a }, Self::Workspace { workspace_id: b }) => a == b,
            (
                Self::WorkerOperation { workspace_id: a },
                Self::WorkerOperation { workspace_id: b },
            ) => a == b,
            (
                Self::Worker {
                    runtime_id: ar,
                    worker_id: aw,
                },
                Self::Worker {
                    runtime_id: br,
                    worker_id: bw,
                },
            ) => ar == br && aw == bw,
            (
                Self::Workdir {
                    working_directory_id: a,
                    path: ap,
                    recursive: ar,
                },
                Self::Workdir {
                    working_directory_id: b,
                    path: bp,
                    recursive: br,
                },
            ) => {
                a == b
                    && if *ar {
                        ap == "."
                            || ap == bp
                            || bp
                                .strip_prefix(ap)
                                .is_some_and(|tail| tail.starts_with('/'))
                    } else {
                        ap == bp && !br
                    }
            }
            _ => false,
        }
    }
}

/// Stored scopes retain their original resources and exact operation names.
///
/// A legacy Worker read adapter may use [`canonical_worker_operation`] to project
/// operation use, but must retain the original target separately for the Worker
/// Feature's control-grant check, including direction, revocation and delegation
/// limits. Replacing an old Worker resource with WorkerOperation and discarding
/// that target would broaden authority. Neither validation nor `covers` performs
/// that conversion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct ScopedPermission {
    pub operation: String,
    pub resource: PermissionResource,
}

impl ScopedPermission {
    pub fn validate(&self) -> Result<(), String> {
        validate_operation_name(&self.operation)?;
        self.resource.validate()?;
        if matches!(self.resource, PermissionResource::Feature) && self.operation.contains('.') {
            return Err("Feature resources authorize activation names only, not operations".into());
        }
        if matches!(self.resource, PermissionResource::WorkerOperation { .. })
            && canonical_worker_operation(&self.operation) != Some(self.operation.as_str())
        {
            return Err(
                "WorkerOperation resources authorize only exact current Worker control operations"
                    .into(),
            );
        }
        Ok(())
    }

    pub fn covers(&self, other: &Self) -> bool {
        self.validate().is_ok()
            && other.validate().is_ok()
            && self.operation == other.operation
            && self.resource.covers(&other.resource)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SubjectPermissions {
    pub change_id: String,
    pub execution: Vec<ScopedPermission>,
    pub delegation: Vec<ScopedPermission>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct SubjectPermissionsUpdate {
    pub operation_id: String,
    pub expected_change_id: Option<String>,
    pub execution: Vec<ScopedPermission>,
    pub delegation: Vec<ScopedPermission>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerExecutionGrant {
    pub subject_id: String,
    pub origin_runtime_id: String,
    pub origin_worker_id: String,
    pub source_change_id: String,
    pub runtime_id: String,
    pub worker_id: String,
    pub profile: String,
    pub profile_digest: String,
    pub permissions: Vec<ScopedPermission>,
    pub redelegation: Vec<ScopedPermission>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct WorkerDelegationRequest {
    pub permissions: Vec<ScopedPermission>,
    pub redelegation: Vec<ScopedPermission>,
}

impl WorkerDelegationRequest {
    pub fn validate(&self) -> Result<(), String> {
        validate_scoped_permissions(&self.permissions)?;
        validate_scoped_permissions(&self.redelegation)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct OperationAuthorizationRequest {
    pub operation: String,
    pub resource: PermissionResource,
}

impl OperationAuthorizationRequest {
    pub fn validate(&self) -> Result<(), String> {
        if self.operation.starts_with("objective.")
            || matches!(self.resource, PermissionResource::LegacyObjective { .. })
        {
            return Err("Objective authorization is storage-only compatibility".into());
        }
        if let Some(operation) = canonical_worker_operation(&self.operation) {
            if operation != self.operation {
                return Err(
                    "legacy Worker message names are storage-only; request worker.messaging".into(),
                );
            }
            if !matches!(self.resource, PermissionResource::WorkerOperation { .. }) {
                return Err(
                    "current Worker control requests require a WorkerOperation resource".into(),
                );
            }
        }
        ScopedPermission {
            operation: self.operation.clone(),
            resource: self.resource.clone(),
        }
        .validate()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct OperationAuthorizationResponse {
    /// Matching granted scope for provider-resolved checks, not a credential.
    /// Ordinary checks return `None` on the non-Subject legacy path. Bound
    /// metadata lookups can still return the concrete target for consistency checks.
    #[serde(default)]
    pub scope: Option<PermissionResource>,
}

/// Selects existing Host metadata; caller-supplied selectors are not ownership proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BoundAuthorizationTarget {
    Subject {},
    WorkdirAttachment {
        alias: String,
        expected_connection_id: Option<String>,
    },
    NotificationSource {
        source_event_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct BoundOperationAuthorizationRequest {
    pub operation: String,
    pub target: BoundAuthorizationTarget,
}

/// Maps exact runtime Worker control names to the current operation-use contract.
///
/// `worker.notify` and `worker.result` are accepted here only to read saved
/// policy/grants; current requests must use `worker.messaging`. This helper does
/// not grant authority or convert resources: adapters must preserve legacy Worker
/// target restrictions separately. Spawn, discovery/list and Internal SubWorker
/// operations are not part of this contract. Unknown names return `None`.
pub fn canonical_worker_operation(operation: &str) -> Option<&'static str> {
    match operation {
        "worker.messaging" | "worker.notify" | "worker.result" => Some("worker.messaging"),
        "worker.send_input" => Some("worker.send_input"),
        "worker.cancel" => Some("worker.cancel"),
        "worker.stop" => Some("worker.stop"),
        "worker.restore" => Some("worker.restore"),
        "worker.remove" => Some("worker.remove"),
        "worker.observe" => Some("worker.observe"),
        "worker.workdir_connections" => Some("worker.workdir_connections"),
        _ => None,
    }
}

pub fn validate_operation_name(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 256
        || !value.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
    {
        return Err(
            "permission operation must be an exact, nonempty dot-separated name (no wildcards)"
                .into(),
        );
    }
    Ok(())
}

pub fn validate_scoped_permissions(permissions: &[ScopedPermission]) -> Result<(), String> {
    if permissions.len() > MAX_SCOPED_PERMISSIONS {
        return Err("too many scoped permissions".into());
    }
    for permission in permissions {
        permission.validate()?;
    }
    Ok(())
}

pub fn validate_authorization_identifier(value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 256
        || value.trim() != value
        || value.chars().any(|c| c.is_control() || c == '*')
    {
        return Err("authorization identity must be nonempty, bounded and exact".into());
    }
    Ok(())
}

/// Paths are already-normalized lexical paths, not host filesystem paths. The Host must
/// still enforce symlink/provider boundaries; lexical containment grants no filesystem access.
pub fn validate_relative_permission_path(path: &str) -> Result<(), String> {
    if path == "." {
        return Ok(());
    }
    if path.is_empty()
        || path.len() > 4096
        || path.contains(['\\', ':'])
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("permission path must be a normalized relative path without escape".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_authorization_schemas_exclude_storage_only_objective_selectors() {
        for schema in [
            schemars::schema_for!(OperationAuthorizationRequest),
            schemars::schema_for!(PermissionResource),
            schemars::schema_for!(PermissionResourceKind),
        ] {
            let wire = serde_json::to_string(&schema).unwrap();
            assert!(wire.contains("\"ticket\""));
            for retired in ["\"objective\"", "objective_id", "legacy_objective"] {
                assert!(!wire.contains(retired), "{retired}: {wire}");
            }
        }
    }

    #[cfg(feature = "typescript")]
    #[test]
    fn live_authorization_typescript_excludes_storage_only_objective_selectors() {
        let config = ts_rs::Config::default();
        for declaration in [
            <PermissionResource as ts_rs::TS>::decl(&config),
            <PermissionResourceKind as ts_rs::TS>::decl(&config),
        ] {
            assert!(declaration.contains("\"ticket\""));
            assert!(!declaration.contains("objective"), "{declaration}");
            assert!(!declaration.contains("LegacyObjective"), "{declaration}");
        }
    }

    #[test]
    fn saved_objective_resources_round_trip_without_authorizing_operations() {
        let kind: PermissionResourceKind =
            serde_json::from_value(serde_json::json!("objective")).unwrap();
        assert_eq!(kind, PermissionResourceKind::LegacyObjective);
        assert_eq!(serde_json::to_value(kind).unwrap(), "objective");
        let wire = serde_json::json!({
            "kind": "objective", "workspace_id": "ws", "objective_id": "O-17"
        });
        let resource: PermissionResource = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&resource).unwrap(), wire);
        assert_eq!(resource.workspace_id(), Some("ws"));
        assert!(resource.validate().is_ok());
        assert!(!resource.covers(&resource));
        for other in [
            PermissionResource::Ticket {
                workspace_id: "ws".into(),
                ticket_id: "O-17".into(),
            },
            PermissionResource::Workspace {
                workspace_id: "ws".into(),
            },
        ] {
            assert!(!resource.covers(&other));
            assert!(!other.covers(&resource));
        }
        for operation in ["objective.read", "ticket.read"] {
            let saved = ScopedPermission {
                operation: operation.into(),
                resource: resource.clone(),
            };
            assert!(saved.validate().is_ok());
            assert!(!saved.covers(&saved));
            assert!(
                OperationAuthorizationRequest {
                    operation: operation.into(),
                    resource: resource.clone(),
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            OperationAuthorizationRequest {
                operation: "objective.query".into(),
                resource: PermissionResource::Workspace {
                    workspace_id: "ws".into(),
                },
            }
            .validate()
            .is_err()
        );
        let receipt_wire = serde_json::json!({"scope": wire});
        let receipt: OperationAuthorizationResponse =
            serde_json::from_value(receipt_wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(receipt).unwrap(), receipt_wire);
        for invalid in [
            serde_json::json!({"kind":"legacy_objective","workspace_id":"ws","objective_id":"O-17"}),
            serde_json::json!({"kind":"objective","workspace_id":"ws"}),
            serde_json::json!({"kind":"objective","workspace_id":"ws","objective_id":"O-17","ticket_id":"T-17"}),
        ] {
            assert!(serde_json::from_value::<PermissionResource>(invalid).is_err());
        }
    }

    #[test]
    fn frozen_grants_preserve_objective_wire_without_ticket_conversion() {
        let wire = serde_json::json!({
            "subject_id":"s", "origin_runtime_id":"r", "origin_worker_id":"origin",
            "source_change_id":"change", "runtime_id":"r", "worker_id":"child",
            "profile":"coder", "profile_digest":"digest",
            "permissions":[{"operation":"objective.read","resource":{
                "kind":"objective","workspace_id":"ws","objective_id":"O-17"
            }}],
            "redelegation":[]
        });
        let grant: WorkerExecutionGrant = serde_json::from_value(wire.clone()).unwrap();
        validate_scoped_permissions(&grant.permissions).unwrap();
        assert_eq!(serde_json::to_value(&grant).unwrap(), wire);
        assert!(!grant.permissions[0].covers(&grant.permissions[0]));
    }

    #[test]
    fn internal_children_are_not_server_authorization_resources_or_targets() {
        assert!(
            serde_json::from_value::<PermissionResource>(serde_json::json!({
                "kind": "sub_worker", "runtime_id": "r", "worker_id": "w", "name": "child"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<BoundAuthorizationTarget>(serde_json::json!({
                "kind": "sub_worker", "name": "child"
            }))
            .is_err()
        );
        assert!(
            subject_permission_operations()
                .iter()
                .all(|operation| !operation.operation.starts_with("subworker."))
        );
    }

    #[test]
    fn plugin_installation_permissions_require_exact_workspace_and_installation() {
        let resource = PermissionResource::PluginInstallation {
            workspace_id: "ws".into(),
            installation_id: "install".into(),
        };
        assert_eq!(resource.workspace_id(), Some("ws"));
        let wire = serde_json::json!({"kind":"plugin_installation","workspace_id":"ws","installation_id":"install"});
        assert_eq!(serde_json::to_value(&resource).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<PermissionResource>(wire.clone()).unwrap(),
            resource
        );
        assert!(resource.covers(&resource));
        for other in [
            PermissionResource::PluginInstallation {
                workspace_id: "other".into(),
                installation_id: "install".into(),
            },
            PermissionResource::PluginInstallation {
                workspace_id: "ws".into(),
                installation_id: "other".into(),
            },
            PermissionResource::Workspace {
                workspace_id: "ws".into(),
            },
            PermissionResource::Feature,
        ] {
            assert!(!resource.covers(&other));
            assert!(!other.covers(&resource));
        }
        for (field, value) in [
            ("workspace_id", ""),
            ("installation_id", "*"),
            ("installation_id", " install"),
        ] {
            let mut invalid = wire.clone();
            invalid[field] = value.into();
            assert!(
                serde_json::from_value::<PermissionResource>(invalid)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let mut claims = wire;
        claims["subject"] = "owner".into();
        assert!(serde_json::from_value::<PermissionResource>(claims).is_err());
    }

    fn workdir(path: &str, recursive: bool) -> PermissionResource {
        PermissionResource::Workdir {
            working_directory_id: "wd".into(),
            path: path.into(),
            recursive,
        }
    }

    #[test]
    fn lexical_containment_rejects_escape_and_respects_component_and_recursion_boundaries() {
        for path in [
            "",
            "/src",
            "../src",
            "src/../secret",
            "src/./a",
            "src//a",
            "src/",
            "C:/src",
            "src\\a",
        ] {
            assert!(workdir(path, true).validate().is_err(), "{path}");
        }
        let root = workdir(".", true);
        let src = workdir("src", true);
        assert!(root.covers(&src));
        assert!(src.covers(&workdir("src/a", true)));
        assert!(!src.covers(&workdir("src-other", false)));
        assert!(!workdir("src", false).covers(&src));
        assert!(workdir("src", false).covers(&workdir("src", false)));
        assert!(!workdir("src", false).covers(&workdir("src/a", false)));
        assert!(!src.covers(&PermissionResource::Workdir {
            working_directory_id: "other".into(),
            path: "src".into(),
            recursive: false
        }));
    }

    #[test]
    fn operation_hierarchy_never_implies_inheritance_or_feature_activation() {
        for name in [
            "",
            "*",
            "ticket.*",
            ".ticket",
            "ticket.",
            "ticket..read",
            "ticket read",
        ] {
            assert!(validate_operation_name(name).is_err(), "{name}");
        }
        let activation = ScopedPermission {
            operation: "ticket".into(),
            resource: PermissionResource::Feature,
        };
        let create = ScopedPermission {
            operation: "ticket.create".into(),
            resource: PermissionResource::Workspace {
                workspace_id: "ws".into(),
            },
        };
        let parent_name = ScopedPermission {
            operation: "ticket".into(),
            resource: create.resource.clone(),
        };
        assert!(!parent_name.covers(&create));
        assert!(!create.covers(&parent_name));
        assert!(!activation.covers(&create));
        assert!(!create.covers(&activation));
        assert!(
            ScopedPermission {
                operation: "ticket.create".into(),
                resource: PermissionResource::Feature
            }
            .validate()
            .is_err()
        );
        assert!(
            !PermissionResource::Workspace {
                workspace_id: "ws".into()
            }
            .covers(&workdir(".", true))
        );
    }

    #[test]
    fn wire_contract_rejects_self_claimed_identity_and_unknown_fields() {
        let request = serde_json::json!({"permissions":[],"redelegation":[],"subject_id":"forged"});
        assert!(serde_json::from_value::<WorkerDelegationRequest>(request).is_err());
        let resource: PermissionResource =
            serde_json::from_value(serde_json::json!({"kind":"feature"})).unwrap();
        assert_eq!(resource, PermissionResource::Feature);
        assert!(
            serde_json::from_value::<PermissionResource>(
                serde_json::json!({"kind":"feature","workspace_id":"ws"})
            )
            .is_err()
        );
    }

    #[test]
    fn worker_operation_wire_and_schema_require_only_workspace_identity() {
        let wire = serde_json::json!({"kind":"worker_operation","workspace_id":"ws"});
        let resource: PermissionResource = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&resource).unwrap(), wire);
        assert_eq!(resource.workspace_id(), Some("ws"));
        assert!(resource.validate().is_ok());
        for invalid in [
            serde_json::json!({"kind":"worker_operation"}),
            serde_json::json!({"kind":"worker_operation","workspace_id":"ws","worker_id":"w"}),
            serde_json::json!({"kind":"worker_operation","workspace_id":"ws","runtime_id":"r"}),
        ] {
            assert!(serde_json::from_value::<PermissionResource>(invalid).is_err());
        }
        for workspace_id in ["", " ws", "ws\n", "*", &"x".repeat(257)] {
            let resource: PermissionResource = serde_json::from_value(
                serde_json::json!({"kind":"worker_operation","workspace_id":workspace_id}),
            )
            .unwrap();
            assert!(resource.validate().is_err(), "{workspace_id:?}");
            assert!(!resource.covers(&resource));
        }
        let schema = serde_json::to_value(schemars::schema_for!(PermissionResource)).unwrap();
        let variant = schema["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|variant| variant["properties"]["kind"]["const"] == "worker_operation")
            .unwrap();
        assert_eq!(variant["properties"]["workspace_id"]["type"], "string");
        assert_eq!(
            variant["required"],
            serde_json::json!(["kind", "workspace_id"])
        );
        assert_eq!(variant["additionalProperties"], false);
    }

    #[test]
    fn worker_operation_containment_never_crosses_workspace_or_resource_kind() {
        let resource = PermissionResource::WorkerOperation {
            workspace_id: "ws".into(),
        };
        assert!(resource.covers(&resource));
        for other in [
            PermissionResource::WorkerOperation {
                workspace_id: "other".into(),
            },
            PermissionResource::Workspace {
                workspace_id: "ws".into(),
            },
            PermissionResource::Worker {
                runtime_id: "r".into(),
                worker_id: "w".into(),
            },
        ] {
            assert!(!resource.covers(&other), "{other:?}");
            assert!(!other.covers(&resource), "{other:?}");
        }
    }

    #[test]
    fn worker_operation_scopes_accept_only_exact_current_operations() {
        let resource = PermissionResource::WorkerOperation {
            workspace_id: "ws".into(),
        };
        for operation in [
            "worker.messaging",
            "worker.send_input",
            "worker.cancel",
            "worker.stop",
            "worker.restore",
            "worker.remove",
            "worker.observe",
            "worker.workdir_connections",
        ] {
            assert_eq!(canonical_worker_operation(operation), Some(operation));
            let permission = ScopedPermission {
                operation: operation.into(),
                resource: resource.clone(),
            };
            assert!(permission.validate().is_ok(), "{operation}");
            assert!(permission.covers(&permission));
            assert!(
                OperationAuthorizationRequest {
                    operation: operation.into(),
                    resource: resource.clone(),
                }
                .validate()
                .is_ok()
            );
            for old_resource in [
                PermissionResource::Worker {
                    runtime_id: "r".into(),
                    worker_id: "w".into(),
                },
                PermissionResource::Workspace {
                    workspace_id: "ws".into(),
                },
            ] {
                assert!(
                    OperationAuthorizationRequest {
                        operation: operation.into(),
                        resource: old_resource,
                    }
                    .validate()
                    .is_err()
                );
            }
            let descendant = format!("{operation}.extra");
            assert_eq!(canonical_worker_operation(&descendant), None);
            assert!(
                ScopedPermission {
                    operation: descendant,
                    resource: resource.clone(),
                }
                .validate()
                .is_err()
            );
        }
        for operation in [
            "worker",
            "worker.spawn",
            "worker.lifecycle",
            "worker.list",
            "worker.input",
            "subworker.stop",
            "sub_worker.stop",
            "ticket.read",
            "worker.notify",
            "worker.result",
        ] {
            assert!(
                ScopedPermission {
                    operation: operation.into(),
                    resource: resource.clone(),
                }
                .validate()
                .is_err(),
                "{operation}"
            );
            if !matches!(operation, "worker.notify" | "worker.result") {
                assert_eq!(canonical_worker_operation(operation), None);
            }
        }
    }

    #[test]
    fn legacy_worker_message_storage_stays_exact_and_cannot_authorize_current_requests() {
        let current = ScopedPermission {
            operation: "worker.messaging".into(),
            resource: PermissionResource::WorkerOperation {
                workspace_id: "ws".into(),
            },
        };
        for operation in ["worker.notify", "worker.result"] {
            assert_eq!(
                canonical_worker_operation(operation),
                Some("worker.messaging")
            );
            let wire = serde_json::json!({
                "operation":operation,
                "resource":{"kind":"worker","runtime_id":"r","worker_id":"w"}
            });
            let stored: ScopedPermission = serde_json::from_value(wire.clone()).unwrap();
            assert!(stored.validate().is_ok());
            assert_eq!(serde_json::to_value(&stored).unwrap(), wire);
            assert!(stored.covers(&stored));
            assert!(!stored.covers(&current));
            assert!(!current.covers(&stored));
            let renamed = ScopedPermission {
                operation: "worker.messaging".into(),
                resource: stored.resource.clone(),
            };
            assert!(!stored.covers(&renamed));
            assert!(!renamed.covers(&stored));
            for resource in [
                stored.resource,
                current.resource.clone(),
                PermissionResource::Workspace {
                    workspace_id: "ws".into(),
                },
            ] {
                assert!(
                    OperationAuthorizationRequest {
                        operation: operation.into(),
                        resource,
                    }
                    .validate()
                    .is_err()
                );
            }
        }
        // Creation and discovery remain outside runtime control operation-use scopes.
        assert!(
            OperationAuthorizationRequest {
                operation: "worker.lifecycle".into(),
                resource: PermissionResource::Workspace {
                    workspace_id: "ws".into()
                },
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn authorization_response_carries_matching_scope_and_defaults_legacy_absence() {
        let legacy: OperationAuthorizationResponse =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(legacy.scope, None);
        assert_eq!(
            serde_json::to_value(legacy).unwrap(),
            serde_json::json!({"scope":null})
        );
        let granted = OperationAuthorizationResponse {
            scope: Some(workdir("src", true)),
        };
        let wire = serde_json::to_value(&granted).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"scope":{"kind":"workdir","working_directory_id":"wd","path":"src","recursive":true}})
        );
        assert_eq!(
            serde_json::from_value::<OperationAuthorizationResponse>(wire).unwrap(),
            granted
        );
    }
}
