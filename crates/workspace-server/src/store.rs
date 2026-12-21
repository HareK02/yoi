//! SQLite persistence and schema consistency for Workspace resources.
//!
//! # Startup and migrations
//!
//! Normal open, migration preflight, and explicit application share connection preparation.
//! Preflight copies a read-only source into memory and exercises the full migration without
//! changing the source DB. Existing DBs apply retained migrations in order; new DBs use the
//! latest canonical schema. A partially committed migration sequence is a valid history prefix
//! from which the next attempt resumes.
//!
//! Schema history must match the retained baseline's version/name sequence. Unknown, modified,
//! misordered, or unsupported histories are rejected. Workspace table rebuilds across domains
//! align with Ticket/Merge Request validation and ordering, then validate resource references
//! and foreign keys. Recovery requirements, such as unresolved legacy deletion receipts, block
//! migration before it starts. Updating only the new schema would diverge from existing DBs;
//! both creation paths must maintain the same contract.
//!
//! # Hosting administrator setup
//!
//! Fresh and migrated databases have no hosting administrators and disable public
//! self-registration. Users, Workspace owners and holders of the legacy bootstrap token
//! are not promoted automatically. Hosting grants are separate from Workspace permissions.
//!
//! On the trusted Server host, run `yoi-server hosting-admin --database <PATH> --handle
//! <NEW_HANDLE> --create-user` for a fresh installation. This atomically creates a user
//! and explicit hosting grant, and intentionally prints one bearer token, valid for
//! fifteen minutes. Keep stdout private: the token is a full user bearer, not a scoped
//! activation code. Start the Server with its normal Web static assets and configured
//! WebAuthn origin (HTTPS, or localhost). Open `/hosting/setup` on that trusted origin,
//! enter the host-issued token in its password field, and choose Add administrator
//! passkey. The page uses actor-derived addition, not public registration; it never
//! stores the token or puts it in URLs. After enrollment choose Sign in with new
//! passkey, then Open hosting settings. No Workspace or public registration is needed.
//! The initial bearer expires automatically; never put it in URLs, docs or shared logs.
//!
//! For an existing installation, back up the DB and run migrations, then explicitly
//! select a known user with `yoi-server hosting-admin --database <PATH> --handle
//! <EXISTING_HANDLE>` without `--create-user`. Verify the handle belongs to the intended
//! person first. This grants authority without minting or replacing login credentials;
//! that person uses their existing passkey. `bootstrap-auth` retains its old host-user
//! setup behavior but grants no hosting authority.
//!
//! Repeated creation refuses an existing handle and never refreshes a token. If the
//! initial token is lost or expires before enrollment, a trusted host operator can
//! explicitly create a different administrator handle and enroll it, then remove the
//! unused user's grant and tokens through trusted DB maintenance after a backup.
//! Selecting an existing user is not a credential recovery mechanism; no public
//! bootstrap or unauthenticated administrator recovery endpoint exists.
//!
//! # Resource state and operation records
//!
//! Workspace bootstrap commits resources and creation receipts in one transaction. Jobs and
//! Workdir deletion span Runtime/providers, so immutable intent and evidence of external results
//! are stored separately. The Worker registry retains persistent identity, retention,
//! and observation projections; it does not replace controller input admission or Runtime lifecycle.
//!
//! The internal Restore journal records client intent with a request ID and observation token
//! fixed before sending. Unknown outcomes and restarts reuse that pair, settling on a confirmed
//! result. This is not a second lifecycle state machine duplicating Runtime operations or receipts.
//!
//! Ticket composes case judgments, classification and delegation/handling independently of
//! operational work/delivery/start fences. Migration retains immutable legacy snapshots and
//! receipts, never promotes legacy done to fulfillment or unknown handling to a fresh request,
//! and never starts Workers. Existing case/tag histories and auth archives survive composition.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use flow::{CompiledFlowDefinition, FlowSourceKind, compile_flow_source};
use protocol::subscription::{
    SubscriptionWorker, SubscriptionWorkerAvailability, SubscriptionWorkerId,
};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use server_api::{RepositoryObservedStatus, RepositorySource};
use worker_runtime::identity::{RuntimeWorkerRef, WorkerId};

use crate::backend_job::{
    BackendJobAttemptRecord, BackendJobAttemptState, BackendJobRecord, BackendJobRequest,
    BackendJobReservation, BackendJobResultAcceptance, BackendJobResultApplicationReceipt,
    BackendJobResultSubmission, BackendJobState, BackendJobWorkerBinding,
    BackendJobWorkerCleanupState, JobResultApplicationDisposition, attempt_id,
    bounded_failure_detail, result_digest,
};
use crate::workspace_deletion::WorkspaceDeletionStore;
use crate::{Error, Result};

#[path = "subject_deletion_store.rs"]
mod subject_deletion_store;
pub(crate) use subject_deletion_store::{
    SubjectDeletionRemoval, prior_removal_matches as subject_deletion_prior_removal_matches,
    removal_reconciliation_matches as subject_deletion_removal_matches,
    worker_kind as subject_deletion_worker_kind,
};

#[path = "activation.rs"]
mod activation;
pub use activation::ActivationCodeIssue;
#[path = "notification_diagnostics.rs"]
mod notification_diagnostics;
#[path = "notification_routing.rs"]
mod notification_routing;
#[path = "notification_scan.rs"]
mod notification_scan;
#[path = "worker_lifecycle_notifications.rs"]
mod worker_lifecycle_notifications;
pub use notification_routing::{
    JobNotificationFacts, JobNotificationSource, NotificationDeliveryKey, NotificationEventKind,
    NotificationFailureCode, NotificationPurpose, NotificationReason, TicketWorkerNotification,
    TicketWorkerNotificationTarget,
};
pub use worker_lifecycle_notifications::{
    WorkerLifecycleEvent, WorkerLifecycleNotification, WorkerLifecycleOutcome, WorkerLifecycleScan,
};
#[path = "implementation_result.rs"]
mod implementation_result;

const OLDEST_SCHEMA_VERSION: i64 = 146;
#[path = "backend_job_recording_input.rs"]
mod backend_job_recording_input;
pub use backend_job_recording_input::{
    BackendJobRecordingInput, BackendJobRecordingOutcome, BackendJobRecordingScope,
    MAX_RECORDING_CHUNK_BYTES, MAX_RECORDING_CHUNKS, MAX_RECORDING_INPUT_BYTES,
};
#[path = "backend_job_current.rs"]
mod backend_job_current;
#[path = "backend_job_finalizing.rs"]
mod backend_job_finalizing;
#[path = "backend_job_recovery_store.rs"]
mod backend_job_recovery_store;
#[path = "backend_job_reference_migration.rs"]
mod backend_job_reference_migration;
#[path = "backend_job_result_application.rs"]
mod backend_job_result_application;
#[path = "backend_job_result_handling.rs"]
mod backend_job_result_handling;
pub use backend_job_result_handling::BackendJobResultHandling;

#[path = "storage_formats.rs"]
mod storage_formats;
pub use backend_job_recovery_store::BackendJobReconciliation;

#[path = "worker_input_handoff_store.rs"]
mod worker_input_handoff_store;
pub use worker_input_handoff_store::{
    InputHandoffStatus, PendingWorkerRemovalIntent, WorkerInputHandoffBinding,
    WorkerInputHandoffCause, WorkerInputHandoffMember, WorkerInputHandoffMetadata,
    WorkerInputHandoffPhase, WorkerInputHandoffProgress,
};
pub(crate) use worker_input_handoff_store::{
    complete as complete_journal_removal,
    record_physical_failure as record_journal_removal_physical_failure,
};

#[path = "subject_release_input_handoff_store.rs"]
mod subject_release_input_handoff_store;
pub(crate) use subject_release_input_handoff_store::{
    SubjectReleaseInputHandoff, SubjectReleaseInputHandoffProgress,
};

#[path = "store/feature_initialization.rs"]
pub(crate) mod feature_initialization;
#[cfg(all(
    unix,
    feature = "test-support",
    feature = "postgres-catalog-validation"
))]
pub(crate) use feature_initialization::validate_imported_worker_initialization;

#[path = "passkey_addition_code.rs"]
mod passkey_addition_code;
#[path = "workspace_members.rs"]
mod workspace_members;
use protocol::feature_initialization::FeatureInitializations;
pub(crate) use workspace_members::require_member;
pub(crate) const LATEST_SCHEMA_VERSION: i64 = 157;
#[path = "store/branch_convergence.rs"]
mod branch_convergence;
#[path = "store/external_workdir_owner.rs"]
pub(crate) mod external_workdir_owner;
#[path = "store/external_workdir_retirement.rs"]
pub(crate) mod external_workdir_retirement;
#[path = "store/feature_worker_launch.rs"]
mod feature_worker_launch;
#[path = "store/job_repository_convergence.rs"]
mod job_repository_convergence;
#[path = "store/managed_workdirs.rs"]
pub(crate) mod managed_workdirs;
#[path = "store/memory_retirement.rs"]
mod memory_retirement;
#[path = "store/objective_retirement.rs"]
mod objective_retirement;
#[path = "store/repository_unregistration.rs"]
mod repository_unregistration;
#[path = "retire_assignment_routing.rs"]
mod retire_assignment_routing;
mod retire_ticket_assignments;
#[path = "runtime_enrollment_store.rs"]
mod runtime_enrollment_store;
#[path = "store/schema_convergence.rs"]
mod schema_convergence;
#[path = "store/ticket_comment_inputs.rs"]
mod ticket_comment_inputs;
#[path = "store/ticket_worker_separation.rs"]
mod ticket_worker_separation;
pub(crate) use feature_worker_launch::SavedFeatureWorkerLaunch;
#[path = "store/core_worker_launch.rs"]
mod core_worker_launch;
#[path = "store/launch_policy.rs"]
mod launch_policy;
#[path = "store/worker_management.rs"]
mod worker_management;
const TICKET_PLAN_RETIREMENT_MIGRATION_NAME: &str =
    "Retire Ticket orchestration plans into historical comments";
pub(crate) const DOMAIN_FAILURE_OBSERVATIONS_MIGRATION_NAME: &str =
    "Independent configuration publication and Workdir connection observations";
const WORKER_CREATE_FAILURE_MIGRATION_NAME: &str =
    "Worker create coordinator returned startup failure";
pub(crate) const WORKER_CREATE_FAILURE_MAX_BYTES: usize = 32 * 1024;
const SERVICE_OUTCOME_MIGRATION_NAME: &str = "Plugin Service retained outcomes and causes";
const RETAINED_STARTUP_MIGRATION_NAME: &str =
    "Worker create coordinator returned startup failure after retained Job and Service causes";
const WORKSPACE_DRIVE_GRANTS_MIGRATION_NAME: &str = "durable Workspace Drive grants";
const WORKSPACE_CONFIG_GRANTS_MIGRATION_NAME: &str = "Workspace config grants and logical Workdirs";
const SCHEMA_BASELINE_NAME: &str = "workspace schema baseline";
const WORKSPACE_RUNTIME_BINDINGS_MIGRATION_NAME: &str = "workspace runtime bindings";
const RUNTIME_BINDING_AUDIT_MIGRATION_NAME: &str = "workspace Runtime binding revision and audit";
const WORKSPACE_DELETION_MIGRATION_NAME: &str = "durable Workspace deletion operations";
const WORKSPACE_SIGNING_IDENTITY_MIGRATION_NAME: &str = "Workspace signing identity authority";
const WORKSPACE_RUNTIME_BINDING_STATE_MIGRATION_NAME: &str =
    "Workspace Runtime binding state and identity mode";
const WORKSPACE_RUNTIME_VERIFICATION_MIGRATION_NAME: &str =
    "Workspace-signed Runtime verification evidence";
const LEGACY_EXTERNAL_RUNTIME_BINDING_CUTOVER_MIGRATION_NAME: &str =
    "convert legacy Server-issued Runtime bindings to Workspace identity";
const REMOVE_WORKDIR_CACHE_GENERATION_MIGRATION_NAME: &str =
    "remove obsolete Workdir Repository cache generation";
const WORKDIR_CREDENTIAL_CANDIDATE_SNAPSHOT_MIGRATION_NAME: &str =
    "Workdir create credential candidate snapshots";
const RUNTIME_REMOVAL_OPERATION_MIGRATION_NAME: &str = "guarded Runtime removal operations";
const REMOVE_WORKER_RUN_GENERATION_MIGRATION_NAME: &str = "remove obsolete Worker run generation";
const WORKER_REGISTRY_PROJECTION_MIGRATION_NAME: &str =
    "durable Runtime-backed Worker registry projection";
const MULTI_WORKDIR_ATTACHMENTS_MIGRATION_NAME: &str =
    "multiple Worker Workdir attachments and Workdir display names";
const EXTERNAL_WORKDIR_SESSION_MIGRATION_NAME: &str =
    "authenticated External Workdir sessions and durable reconnect deadlines";
const EXTERNAL_WORKDIR_GRANTS_MIGRATION_NAME: &str = "typed client-hosted External Workdir grants";
const EXTERNAL_WORKDIR_CLEANUP_MIGRATION_NAME: &str =
    "durable External Workdir expiry cleanup state";
const TICKET_TARGETS_AND_WORKDIR_CAPABILITIES_MIGRATION_NAME: &str =
    "Ticket target collection and Workdir attachment capabilities";
const EXTERNAL_WORKDIR_ACCESS_AND_OPTIONAL_EXPIRY_MIGRATION_NAME: &str =
    "External Workdir read-write access and optional expiry";
const EXTERNAL_WORKDIR_COMMAND_PERMISSION_MIGRATION_NAME: &str =
    "External Workdir explicit command permission";
const WORKDIR_COMMAND_ATTACHMENT_CAPABILITIES_MIGRATION_NAME: &str =
    "External Workdir command attachment capabilities";
const BACKEND_JOB_RUNNER_MIGRATION_NAME: &str =
    "Backend-owned Runtime Worker jobs and structured results";
const BACKEND_JOB_DELIVERY_CLAIM_MIGRATION_NAME: &str =
    "atomic Backend Job notification delivery claims";
const BACKEND_JOB_DISPATCH_QUEUE_MIGRATION_NAME: &str =
    "durable bounded Backend Job dispatch queue";
const WORKER_SINGLETON_OWNERSHIP_MIGRATION_NAME: &str =
    "durable Workspace Worker singleton ownership";
const ORDERED_WORKER_PROJECTION_MIGRATION_NAME: &str =
    "ordered Worker projection subscriptions without revision reconciliation";
const RUNTIME_SCOPED_WORKER_IDENTITY_MIGRATION_NAME: &str =
    "Runtime-scoped durable Worker catalog identity";
const ARCHIVE_OBSERVE_GRANTS_MIGRATION_NAME: &str =
    "preserve explicit observe grants for committed Worker Session archives";
const BACKEND_JOB_WORKER_CLEANUP_MIGRATION_NAME: &str =
    "durable terminal Backend Job Worker cleanup";
const WORKDIR_CONNECTION_ID_MIGRATION_NAME: &str = "durable Workdir attachment connection identity";
const WORKER_RESTORE_INTENTS_MIGRATION_NAME: &str =
    "durable internal Worker Restore request identity";
const TICKET_SCHEMA_VERSION_WITH_TARGETS: i64 = 7;
const TICKET_SCHEMA_BASELINE_NAME: &str = "ticket schema baseline";

// Historical names validate receipts, not executable upgrade routes.
const HISTORICAL_MIGRATION_NAMES: &[(i64, &str)] = &[
    (51, WORKSPACE_RUNTIME_BINDINGS_MIGRATION_NAME),
    (52, RUNTIME_BINDING_AUDIT_MIGRATION_NAME),
    (53, WORKSPACE_DELETION_MIGRATION_NAME),
    (54, WORKSPACE_SIGNING_IDENTITY_MIGRATION_NAME),
    (55, WORKSPACE_RUNTIME_BINDING_STATE_MIGRATION_NAME),
    (56, WORKSPACE_RUNTIME_VERIFICATION_MIGRATION_NAME),
    (57, LEGACY_EXTERNAL_RUNTIME_BINDING_CUTOVER_MIGRATION_NAME),
    (58, REMOVE_WORKDIR_CACHE_GENERATION_MIGRATION_NAME),
    (59, WORKDIR_CREDENTIAL_CANDIDATE_SNAPSHOT_MIGRATION_NAME),
    (60, RUNTIME_REMOVAL_OPERATION_MIGRATION_NAME),
    (61, REMOVE_WORKER_RUN_GENERATION_MIGRATION_NAME),
    (62, WORKER_REGISTRY_PROJECTION_MIGRATION_NAME),
    (63, MULTI_WORKDIR_ATTACHMENTS_MIGRATION_NAME),
    (64, EXTERNAL_WORKDIR_GRANTS_MIGRATION_NAME),
    (65, EXTERNAL_WORKDIR_CLEANUP_MIGRATION_NAME),
    (66, TICKET_TARGETS_AND_WORKDIR_CAPABILITIES_MIGRATION_NAME),
    (
        67,
        EXTERNAL_WORKDIR_ACCESS_AND_OPTIONAL_EXPIRY_MIGRATION_NAME,
    ),
    (68, EXTERNAL_WORKDIR_COMMAND_PERMISSION_MIGRATION_NAME),
    (69, WORKDIR_COMMAND_ATTACHMENT_CAPABILITIES_MIGRATION_NAME),
    (70, BACKEND_JOB_RUNNER_MIGRATION_NAME),
    (71, BACKEND_JOB_DELIVERY_CLAIM_MIGRATION_NAME),
    (72, BACKEND_JOB_DISPATCH_QUEUE_MIGRATION_NAME),
    (73, WORKER_SINGLETON_OWNERSHIP_MIGRATION_NAME),
    (74, ORDERED_WORKER_PROJECTION_MIGRATION_NAME),
    (75, RUNTIME_SCOPED_WORKER_IDENTITY_MIGRATION_NAME),
    (76, ARCHIVE_OBSERVE_GRANTS_MIGRATION_NAME),
    (77, BACKEND_JOB_WORKER_CLEANUP_MIGRATION_NAME),
    (78, WORKDIR_CONNECTION_ID_MIGRATION_NAME),
    (79, WORKSPACE_CONFIG_GRANTS_MIGRATION_NAME),
    (80, WORKER_RESTORE_INTENTS_MIGRATION_NAME),
    (81, "Backend Job immutable resource serialization"),
    (82, "Ticket responsibility and unfinished work separation"),
    (83, "Generic Ticket Worker roles and durable claims"),
    (84, WORKSPACE_DRIVE_GRANTS_MIGRATION_NAME),
    (85, "content-addressed Flow sources"),
    (86, "content-fenced config, Memory settings and Jobs"),
    (
        87,
        "Repository SSH key identities and encrypted operation objects",
    ),
    (
        88,
        "Runtime binding identities and retention content contracts",
    ),
    (89, "descriptive legacy evidence columns"),
    (
        90,
        "Runtime binding connection configuration and historical verification archive",
    ),
    (91, "Ticket open/closed cases and retained routing evidence"),
    (92, "Ticket-owned assignment tracking"),
    (
        93,
        "Durable assignment deliveries and source-bound startup fences",
    ),
    (94, "Canonical Ticket posts"),
    (
        95,
        "Common notification routing and durable Worker delivery",
    ),
    (96, "Backend Job common notification routing"),
    (
        97,
        "MR notifications and authenticated implementation results",
    ),
    (98, "Assignment-independent implementation reports"),
    (
        99,
        "Explicit hosting administrators and self-registration policy",
    ),
    (100, "Provisional users and scoped passkey activation"),
    (101, "Durable explicit Subject body release"),
    (102, "Durable failed Subject creation recovery"),
    (103, "Passkey metadata and atomic addition results"),
    (104, "Converge Passkey results and Job input retention"),
    (
        105,
        "Durable Subject deletion snapshots and Job admission fences",
    ),
    (106, crate::plugin_catalog::MIGRATION_NAME),
    (107, "Immutable Worker Plugin plans and retained pins"),
    (
        108,
        "Subject Ticket responsibility and current-body notification routing",
    ),
    (
        109,
        "Durable Plugin Host invocations and HTTPS effect receipts",
    ),
    (110, "Worker Plugin launch selection associations"),
    (
        111,
        "Typed Plugin Ticket extension data and atomic mutation receipts",
    ),
    (112, "Ticket Service outbox and fenced consumers"),
    (113, "Ticket work-decomposition parent links"),
    (122, crate::config_adoption::MIGRATION_NAME),
    (
        123,
        "Backend Job execution retirement and owned reconciliation",
    ),
    (124, WORKER_CREATE_FAILURE_MIGRATION_NAME),
    (125, backend_job_recovery_store::CAUSE_MIGRATION_NAME),
    (126, SERVICE_OUTCOME_MIGRATION_NAME),
    (127, worker_input_handoff_store::MIGRATION_NAME),
    (128, TICKET_PLAN_RETIREMENT_MIGRATION_NAME),
    (129, DOMAIN_FAILURE_OBSERVATIONS_MIGRATION_NAME),
    (130, backend_job_current::MIGRATION_NAME),
    (131, crate::launch_policy::MIGRATION_NAME),
    (133, crate::subject_policy::MIGRATION_NAME),
    (134, backend_job_finalizing::MIGRATION_NAME),
    (135, subject_release_input_handoff_store::MIGRATION_NAME),
    (136, "Launch policy authorization operation identities"),
    (137, worker_lifecycle_notifications::MIGRATION_NAME),
    (138, notification_routing::merge_requests::MIGRATION_NAME),
    (139, backend_job_result_application::MIGRATION_NAME),
    (140, backend_job_recording_input::MIGRATION_NAME),
    (141, EXTERNAL_WORKDIR_SESSION_MIGRATION_NAME),
    (142, feature_initialization::MIGRATION_NAME),
    (143, feature_worker_launch::MIGRATION_NAME),
    (144, memory_retirement::MIGRATION_NAME),
    (145, branch_convergence::DEVELOP_NAME),
];
const JOB_INPUT_RETENTION_NAME: &str = "Job input retirement independent of immutable receipts";

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 147,
        name: objective_retirement::MIGRATION_NAME,
        apply: objective_retirement::migrate,
    },
    Migration {
        version: 148,
        name: schema_convergence::MIGRATION_NAME,
        apply: schema_convergence::migrate,
    },
    Migration {
        version: 149,
        name: external_workdir_owner::MIGRATION_NAME,
        apply: external_workdir_owner::migrate,
    },
    Migration {
        version: 150,
        name: runtime_enrollment_store::MIGRATION_NAME,
        apply: runtime_enrollment_store::migrate,
    },
    Migration {
        version: 151,
        name: ticket_worker_separation::MIGRATION_NAME,
        apply: ticket_worker_separation::migrate,
    },
    Migration {
        version: 152,
        name: external_workdir_retirement::MIGRATION_NAME,
        apply: external_workdir_retirement::migrate,
    },
    Migration {
        version: 153,
        name: ticket_comment_inputs::MIGRATION_NAME,
        apply: ticket_comment_inputs::migrate,
    },
    Migration {
        version: 154,
        name: backend_job_result_handling::CONVERGENCE_NAME,
        apply: backend_job_result_handling::converge,
    },
    Migration {
        version: 155,
        name: job_repository_convergence::MIGRATION_NAME,
        apply: job_repository_convergence::migrate,
    },
    Migration {
        version: 156,
        name: crate::user_notifications::MIGRATION_NAME,
        apply: crate::user_notifications::migrate,
    },
    Migration {
        version: 157,
        name: retire_ticket_assignments::MIGRATION_NAME,
        apply: retire_ticket_assignments::migrate,
    },
];

#[derive(Clone, Copy)]
struct Migration {
    version: i64,
    name: &'static str,
    apply: fn(&Connection) -> Result<()>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceSchemaMigrationStep {
    pub version: i64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceSchemaMigrationPlan {
    pub current_schema_version: i64,
    pub target_schema_version: i64,
    pub migrations: Vec<WorkspaceSchemaMigrationStep>,
}

impl WorkspaceSchemaMigrationPlan {
    pub fn migration_required(&self) -> bool {
        !self.migrations.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceRecord {
    pub workspace_id: String,
    /// Existing user Account that owns this Workspace. Owner transfer is a separate
    /// audited domain operation; ordinary upserts must preserve this identity.
    pub owner_account_id: String,
    pub display_name: String,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerCreateReservation {
    pub worker_id: WorkerId,
    pub create_fingerprint: String,
    pub subjektiv_memory_settings: Option<manifest::SubjektivMemorySettingsSnapshot>,
    pub feature_initialization: FeatureInitializations,
    pub singleton: Option<WorkerSingletonLease>,
}

/// Durable lease proving which Worker generation owns one opaque Workspace singleton key.
///
/// The current owner lives in `worker_singleton_owners`; matching lease data remains on every
/// create reservation so a displaced generation can be fenced from later restore attempts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerSingletonLease {
    pub key: String,
    pub generation: u64,
    pub worker: RuntimeWorkerRef,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepositoryRecord {
    pub workspace_id: String,
    pub repository_id: String,
    pub repository_key: String,
    pub kind: String,
    pub provider: Option<String>,
    pub source: RepositorySource,
    pub default_ref: Option<String>,
    pub source_fingerprint: String,
    pub observed_status: RepositoryObservedStatus,
    pub observed_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepositoryInsertOutcome {
    Created,
    Existing(RepositoryRecord),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceBootstrapRecord {
    pub operation_key: String,
    pub request_fingerprint: String,
    pub workspace: WorkspaceRecord,
    pub repository: Option<RepositoryRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceBootstrapResult {
    pub workspace: WorkspaceRecord,
    pub repository: Option<RepositoryRecord>,
    pub replayed: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub struct WorkspaceSigningIdentityRecord {
    pub workspace_id: String,
    pub key_id: String,
    pub algorithm: String,
    pub public_key: Option<String>,
    pub public_key_fingerprint: Option<String>,
    pub private_material_ref: String,
    pub state: String,
    pub created_at: String,
    pub provisioned_at: Option<String>,
    pub updated_at: String,
}

impl std::fmt::Debug for WorkspaceSigningIdentityRecord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkspaceSigningIdentityRecord")
            .field("workspace_id", &self.workspace_id)
            .field("key_id", &self.key_id)
            .field("algorithm", &self.algorithm)
            .field("public_key", &self.public_key)
            .field("public_key_fingerprint", &self.public_key_fingerprint)
            .field("private_material_ref", &"[REDACTED]")
            .field("state", &self.state)
            .field("created_at", &self.created_at)
            .field("provisioned_at", &self.provisioned_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSigningIdentityActivation {
    pub workspace_id: String,
    pub key_id: String,
    pub public_key: String,
    pub public_key_fingerprint: String,
    pub private_material_ref: String,
    pub provisioned_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSigningIdentityProvisioningOperation {
    pub operation_key: String,
    pub request_fingerprint: String,
    pub operation_kind: String,
    pub workspace_id: String,
    pub key_id: String,
    pub private_material_ref: String,
    pub actor_account_id: String,
    pub state: String,
    pub created_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceRuntimeBinding {
    pub workspace_id: String,
    pub runtime_id: String,
    pub display_name: String,
    pub base_url: String,
    pub public_key: String,
    pub public_key_fingerprint: String,
    pub binding_id: String,
    pub authentication_mode: WorkspaceRuntimeAuthenticationMode,
    pub created_at: String,
    pub updated_at: String,
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeRemovalOperation {
    pub operation_id: String,
    pub workspace_id: String,
    pub runtime_id: String,
    pub request_fingerprint: String,
    pub expected_binding_id: String,
    pub config_digest: String,
    pub state: RuntimeRemovalOperationState,
    pub failure_category: Option<String>,
    pub binding_removed: bool,
    pub runtime_registration_removed: Option<bool>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeRemovalOperationState {
    Pending,
    CleanupPending,
    Succeeded,
    Failed,
}

impl RuntimeRemovalOperationState {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "cleanup_pending" => Ok(Self::CleanupPending),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            other => Err(Error::Store(format!(
                "unknown Runtime removal operation state `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeRemovalReservation {
    pub operation: RuntimeRemovalOperation,
    pub replay: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceRuntimeAuthenticationMode {
    LegacyServerIssuer,
    WorkspaceIdentity,
}

impl WorkspaceRuntimeAuthenticationMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::LegacyServerIssuer => "legacy_server_issuer",
            Self::WorkspaceIdentity => "workspace_identity",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceRuntimeBindingUpsert {
    Created,
    Unchanged,
    Replaced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceRuntimeBindingMutation {
    Created,
    Unchanged,
    Replaced,
    Reactivated,
    Revoked,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceRuntimeBindingAuditRecord {
    pub workspace_id: String,
    pub runtime_id: String,
    pub actor_account_id: String,
    pub action: String,
    pub old_fingerprint: Option<String>,
    pub new_fingerprint: Option<String>,
    pub binding_id: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountRecord {
    pub account_id: String,
    pub kind: String,
    pub handle: String,
    pub display_name: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserRecord {
    pub user_id: String,
    pub account_id: String,
    pub handle: String,
    pub display_name: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Enrollment authority persisted with the WebAuthn verifier, never supplied by a client.
/// New-account identities are only allocations until verified completion commits them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "purpose", rename_all = "snake_case", deny_unknown_fields)]
pub enum PasskeyRegistrationTarget {
    NewAccount {
        user: UserRecord,
    },
    Activation {
        user: UserRecord,
        issuance_id: String,
    },
    AdditionCode {
        user: UserRecord,
        issuance_id: String,
        target_origin: String,
        rp_id: String,
    },
    Addition {
        user: UserRecord,
        authentication: PasskeyAuthenticationBinding,
    },
}

/// Hash of the exact transport credential that authorized an addition. A second
/// session for the same user cannot complete its ceremony; revocation is checked
/// again in the credential insertion transaction.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "method", content = "token_hash", rename_all = "snake_case")]
pub enum PasskeyAuthenticationBinding {
    BrowserSession(String),
    ApiToken(String),
}

impl PasskeyAuthenticationBinding {
    pub(crate) fn reference(&self) -> String {
        let hash = match self {
            Self::BrowserSession(hash) | Self::ApiToken(hash) => hash,
        };
        crate::auth::authentication_reference(hash)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PasskeyCredentialRecord {
    pub credential_id: String,
    pub user_id: String,
    pub public_key_cose: String,
    pub transports_json: Option<String>,
    pub sign_count: u64,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthChallengeRecord {
    pub challenge_id: String,
    pub ceremony: String,
    pub challenge: String,
    pub user_id: Option<String>,
    pub rp_id: String,
    pub origin: String,
    pub state_json: Option<String>,
    pub expires_at: String,
    pub created_at: String,
    pub consumed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserSessionRecord {
    pub session_id: String,
    pub token_hash: String,
    pub user_id: String,
    pub created_at: String,
    pub expires_at: String,
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiTokenRecord {
    pub token_id: String,
    pub token_hash: String,
    pub user_id: String,
    pub label: String,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
    pub last_used_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceLoginFlowRecord {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub client_name: Option<String>,
    pub user_id: Option<String>,
    pub api_token_id: Option<String>,
    pub issued_access_token: Option<String>,
    pub created_at: String,
    pub expires_at: String,
    pub approved_at: Option<String>,
    pub consumed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerRegistryRecord {
    pub workspace_id: String,
    pub worker: RuntimeWorkerRef,
    pub display_name: String,
    pub profile: Option<String>,
    /// Retention state is explicit so `pinned` can be represented before prune exists.
    pub retention_state: String,
    pub transcript_ref: Option<String>,
    pub session_ref: Option<String>,
    pub summary_ref: Option<String>,
    pub diagnostics_ref: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Runtime-backed observation joined to the durable Worker catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRegistryObservationRecord {
    pub worker: SubscriptionWorker,
    pub availability: SubscriptionWorkerAvailability,
    pub observed_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRegistryProjectionRecord {
    pub registry: WorkerRegistryRecord,
    pub resource_key: Option<String>,
    pub observation: Option<WorkerRegistryObservationRecord>,
    pub job: Option<BackendJobWorkerBinding>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerCatalogChange {
    Upsert(WorkerRegistryProjectionRecord),
    Removed(RuntimeWorkerRef),
}

/// A catalog mutation and the exact projection payload captured in its transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRegistryProjectionCommit {
    pub changes: Vec<WorkerCatalogChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerRetentionUpdate {
    Updated(WorkerRegistryProjectionCommit),
    WorkerMissing,
    BlockedByRemoval,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRemovalCommit {
    pub plan: crate::retention::WorkerRemovalPlan,
    pub catalog: WorkerRegistryProjectionCommit,
}

/// Durable authority describing which Runtime Worker another Runtime Worker may
/// discover and control. Revoked grants remain as audit evidence but are never
/// returned by active-grant queries. Identity/operation lookups return immutable
/// issuance endpoints; active queries project an explicitly connected current
/// management owner without modifying those stored endpoints.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerControlGrantRecord {
    pub workspace_id: String,
    pub grant_id: String,
    pub controller: RuntimeWorkerRef,
    pub subject: RuntimeWorkerRef,
    pub relation: String,
    pub origin: String,
    pub permissions: Vec<String>,
    pub operation_id: String,
    pub created_at: String,
    pub revoked_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WorkdirCreateCredentialCandidateRole {
    Primary,
    WorkspaceDefaultFallback,
}

impl WorkdirCreateCredentialCandidateRole {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::WorkspaceDefaultFallback => "workspace_default_fallback",
        }
    }

    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "primary" => Ok(Self::Primary),
            "workspace_default_fallback" => Ok(Self::WorkspaceDefaultFallback),
            other => Err(Error::Store(format!(
                "invalid Workdir create credential candidate role `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkdirCreateCredentialCandidate {
    pub role: WorkdirCreateCredentialCandidateRole,
    pub credential_id: String,
    pub credential_fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkdirCreateOperationRecord {
    pub workspace_id: String,
    pub operation_id: String,
    pub request_fingerprint: String,
    pub repository_id: String,
    pub selector: Option<String>,
    pub requested_runtime_id: Option<String>,
    pub resolved_runtime_id: String,
    pub config_projection_digest: String,
    pub source_kind: Option<String>,
    pub source_uri: Option<String>,
    pub source_fingerprint: Option<String>,
    pub credential_id: Option<String>,
    pub credential_fingerprint: Option<String>,
    pub host_trust_id: Option<String>,
    pub host_trust_fingerprint: Option<String>,
    pub repository_access_mode: Option<String>,
    #[serde(default)]
    pub credential_candidates: Vec<WorkdirCreateCredentialCandidate>,
    pub working_directory_id: String,
    pub state: String,
    pub failure: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkdirRegistrySource {
    WorkspaceConfig {
        grant_id: String,
    },
    Repository {
        runtime_id: String,
        repository_id: String,
    },
    ExternalGrant {
        grant_id: String,
    },
}

impl WorkdirRegistrySource {
    pub fn runtime_id(&self) -> Option<&str> {
        match self {
            Self::Repository { runtime_id, .. } => Some(runtime_id),
            Self::ExternalGrant { .. } | Self::WorkspaceConfig { .. } => None,
        }
    }

    pub fn repository_id(&self) -> Option<&str> {
        match self {
            Self::Repository { repository_id, .. } => Some(repository_id),
            Self::ExternalGrant { .. } | Self::WorkspaceConfig { .. } => None,
        }
    }

    pub fn external_grant_id(&self) -> Option<&str> {
        match self {
            Self::Repository { .. } | Self::WorkspaceConfig { .. } => None,
            Self::ExternalGrant { grant_id } => Some(grant_id),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkdirRegistryRecord {
    pub workspace_id: String,
    pub workdir_id: String,
    pub display_name: Option<String>,
    pub source: WorkdirRegistrySource,
    pub creation_selector: Option<String>,
    pub creation_ref: Option<String>,
    pub creation_tree: Option<String>,
    pub current_selector: Option<String>,
    pub current_ref: Option<String>,
    pub current_tree: Option<String>,
    pub observed_at_epoch_seconds: Option<u64>,
    pub materialization_status: String,
    pub cleanliness: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Projection inputs captured together with the catalog digest in one SQLite snapshot.
#[derive(Debug, Clone)]
pub struct WorkdirCatalogEntry {
    pub record: WorkdirRegistryRecord,
    pub repository_key: Option<String>,
    /// None for Repository records and unsupported legacy External grants.
    pub external_grant_permissions: Option<workdir::workspace::WorkdirPermissionSummary>,
    pub occupied_by: Option<workdir::workspace::WorkingDirectoryOccupancy>,
}

#[derive(Debug, Clone)]
pub struct WorkdirCatalogPage {
    pub entries: Vec<WorkdirCatalogEntry>,
    pub next_cursor: Option<String>,
    /// SHA-256 of the full safe public catalog projection, independent of this page.
    /// The entries and digest are read in one SQLite transaction.
    pub catalog_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalWorkdirGrantRecord {
    pub grant_id: String,
    pub workspace_id: String,
    pub workdir_id: String,
    pub provider_instance_id: String,
    pub display_name: String,
    pub permissions: String,
    pub created_by: String,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub session_credential_digest: Option<String>,
    pub reconnect_deadline_at: Option<String>,
    pub generation: u64,
    pub status: String,
    pub updated_at: String,
}

pub struct WorkerWorkdirProjectionRow {
    pub alias: String,
    pub linked_at: String,
    pub capabilities: workdir::WorkdirSessionCapabilities,
    pub workdir: Option<WorkdirRegistryRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerWorkdirLinkRecord {
    /// Assigned by the ledger on attach; preserved only by explicit compensation.
    pub connection_id: String,
    pub workspace_id: String,
    pub worker: RuntimeWorkerRef,
    pub workdir_id: String,
    pub alias: String,
    pub capabilities: workdir::WorkdirSessionCapabilities,
    pub linked_at: String,
    pub unlinked_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlowSourceRecord {
    pub workspace_id: String,
    pub flow_id: String,
    pub source_kind: FlowSourceKind,
    pub name: String,
    pub path: String,
    pub content: String,
    pub content_digest: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlowSourceContentRecord {
    pub workspace_id: String,
    pub flow_id: String,
    pub content: String,
    pub content_digest: String,
    pub definition: CompiledFlowDefinition,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceResourceKind {
    Ticket,
    Objective,
    Worker,
}

impl WorkspaceResourceKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ticket => "ticket",
            Self::Objective => "objective",
            Self::Worker => "worker",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Ticket => "T",
            Self::Objective => "O",
            Self::Worker => "W",
        }
    }
}

/// Result of an explicitly trusted host setup. Secrets deliberately have no Debug output.
pub struct HostingAdminSetup {
    pub user: UserRecord,
    pub initial_bearer: Option<HostingAdminInitialBearer>,
}

pub struct HostingAdminInitialBearer {
    pub access_token: String,
    pub expires_at: String,
}

/// Immutable boundary for the all-state startup recovery scan, not an execution claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendJobRecoveryCursor {
    pub job_id: String,
    pub attempt_id: String,
}

#[async_trait]
pub trait ControlPlaneStore: Send + Sync + WorkspaceDeletionStore {
    fn workspace_account_has_access(&self, workspace: &str, account: &str) -> Result<bool>;
    fn workspace_account_is_deleting_owner(
        &self,
        workspace: &str,
        account: &str,
        user: &str,
    ) -> Result<bool>;
    fn workspace_members_list(
        &self,
        workspace: &str,
        actor: &str,
        query: &server_api::WorkspaceMemberListQuery,
    ) -> Result<server_api::WorkspaceMemberListResponse>;
    fn workspace_members_add(
        &self,
        workspace: &str,
        actor: &str,
        request: &server_api::WorkspaceMemberAddRequest,
    ) -> Result<server_api::WorkspaceMemberMutationResponse>;
    fn workspace_members_remove(
        &self,
        workspace: &str,
        actor: &str,
        account: &str,
        request: &server_api::WorkspaceMemberRemoveRequest,
    ) -> Result<server_api::WorkspaceMemberMutationResponse>;

    fn plugin_upload(
        &self,
        root: &Path,
        workspace: &str,
        actor: &str,
        bytes: &[u8],
    ) -> Result<server_api::PluginUploadResponse>;
    fn plugin_install(
        &self,
        workspace: &str,
        actor: &str,
        request: &server_api::PluginInstallRequest,
    ) -> Result<server_api::PluginOperationResponse>;
    fn plugin_add_artifact(
        &self,
        workspace: &str,
        actor: &str,
        installation: &str,
        request: &server_api::PluginAddArtifactRequest,
    ) -> Result<server_api::PluginOperationResponse>;
    fn plugin_revoke(
        &self,
        workspace: &str,
        actor: &str,
        installation: &str,
        request: &server_api::PluginRevokeRequest,
    ) -> Result<server_api::PluginOperationResponse>;
    fn plugin_uninstall(
        &self,
        workspace: &str,
        actor: &str,
        installation: &str,
        request: &server_api::PluginUninstallRequest,
    ) -> Result<server_api::PluginOperationResponse>;
    fn plugin_show(
        &self,
        workspace: &str,
        installation: &str,
    ) -> Result<server_api::PluginInstallation>;
    fn plugin_list(
        &self,
        workspace: &str,
        request: &server_api::PluginListRequest,
    ) -> Result<server_api::PluginListResponse>;
    fn plugin_operation(
        &self,
        workspace: &str,
        operation: &str,
    ) -> Result<server_api::PluginOperationResponse>;
    fn plugin_artifact_bytes(
        &self,
        root: &Path,
        workspace: &str,
        installation: &str,
        artifact_digest: &str,
    ) -> Result<Vec<u8>>;
    fn plugin_gc(&self, root: &Path) -> Result<u64>;

    /// Bounded owner for whole synchronous operations from async callers. Move owned inputs
    /// and services into one closure covering connection/mutex waits, source authorization,
    /// receipts, CAS, audit, commit and ordered publication. Do not split checks around awaits
    /// or introduce a read pool; Runtime/network waits use the separate Host lane.
    fn db_executor(&self) -> crate::db_executor::DbExecutor {
        crate::db_executor::DbExecutor::shared()
    }

    async fn schema_version(&self) -> Result<i64>;
    fn resource_key(
        &self,
        workspace_id: &str,
        kind: WorkspaceResourceKind,
        resource_id: &str,
    ) -> Result<Option<String>>;
    fn resolve_resource_reference(
        &self,
        workspace_id: &str,
        kind: WorkspaceResourceKind,
        reference: &str,
    ) -> Result<Option<String>>;
    fn worker_resource_key(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<String>>;
    fn worker_resource_keys(
        &self,
        workspace_id: &str,
        workers: &std::collections::BTreeSet<RuntimeWorkerRef>,
    ) -> Result<std::collections::BTreeMap<RuntimeWorkerRef, String>>;
    fn resolve_worker_resource_reference(
        &self,
        workspace_id: &str,
        reference: &str,
    ) -> Result<Option<RuntimeWorkerRef>>;
    async fn upsert_workspace(&self, record: &WorkspaceRecord) -> Result<()>;
    async fn get_workspace(&self, workspace_id: &str) -> Result<Option<WorkspaceRecord>>;
    async fn update_workspace_display_name(
        &self,
        workspace_id: &str,
        expected_updated_at: &str,
        display_name: &str,
    ) -> Result<Option<WorkspaceRecord>>;
    fn create_workspace_bootstrap(
        &self,
        record: &WorkspaceBootstrapRecord,
        signing_identity: &WorkspaceSigningIdentityActivation,
        identity_provisioning_operation_key: &str,
    ) -> Result<WorkspaceBootstrapResult>;
    fn reserve_workspace_signing_identity_provisioning(
        &self,
        operation: &WorkspaceSigningIdentityProvisioningOperation,
    ) -> Result<WorkspaceSigningIdentityProvisioningOperation>;
    fn get_workspace_signing_identity(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceSigningIdentityRecord>>;
    fn activate_workspace_signing_identity(
        &self,
        activation: &WorkspaceSigningIdentityActivation,
        identity_provisioning_operation_key: &str,
        actor_account_id: &str,
    ) -> Result<WorkspaceSigningIdentityRecord>;
    fn workspace_runtime_binding_matches(&self, expected: &WorkspaceRuntimeBinding)
    -> Result<bool>;
    async fn get_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<Option<WorkspaceRuntimeBinding>>;
    async fn list_workspace_runtime_bindings(
        &self,
        workspace_id: &str,
        include_revoked: bool,
    ) -> Result<Vec<WorkspaceRuntimeBinding>>;
    async fn has_other_active_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<bool>;
    async fn delete_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<bool>;
    async fn reserve_runtime_removal(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        operation_id: &str,
        request_fingerprint: &str,
        expected_binding_id: &str,
        config_digest: &str,
    ) -> Result<RuntimeRemovalReservation>;
    async fn get_runtime_removal(
        &self,
        operation_id: &str,
    ) -> Result<Option<RuntimeRemovalOperation>>;
    async fn mark_runtime_removal_failed(
        &self,
        operation_id: &str,
        failure_category: &str,
    ) -> Result<RuntimeRemovalOperation>;
    async fn commit_runtime_binding_removal(
        &self,
        operation_id: &str,
    ) -> Result<RuntimeRemovalOperation>;
    async fn complete_runtime_removal(
        &self,
        operation_id: &str,
        runtime_registration_removed: bool,
    ) -> Result<RuntimeRemovalOperation>;
    async fn list_resumable_runtime_removals(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<RuntimeRemovalOperation>>;
    async fn upsert_workspace_runtime_binding_record(
        &self,
        record: WorkspaceRuntimeBinding,
        replace: bool,
    ) -> Result<WorkspaceRuntimeBindingUpsert>;
    async fn revoke_workspace_runtime_binding_record(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        revoked_at: &str,
    ) -> Result<bool>;
    async fn put_workspace_runtime_binding_key(
        &self,
        record: WorkspaceRuntimeBinding,
        expected_binding_id: Option<&str>,
        actor_account_id: &str,
    ) -> Result<(WorkspaceRuntimeBindingMutation, WorkspaceRuntimeBinding)>;
    async fn update_workspace_runtime_binding_metadata(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        display_name: &str,
        base_url: &str,
        updated_at: &str,
    ) -> Result<WorkspaceRuntimeBinding>;
    async fn revoke_workspace_runtime_binding_key(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        expected_binding_id: &str,
        actor_account_id: &str,
        revoked_at: &str,
    ) -> Result<(WorkspaceRuntimeBindingMutation, WorkspaceRuntimeBinding)>;
    async fn list_workspace_runtime_binding_audit(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkspaceRuntimeBindingAuditRecord>>;
    async fn consume_worker_mutation_source_jti(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        jti: &str,
        expires_at: u64,
        now_seconds: u64,
        consumed_at: &str,
    ) -> Result<bool>;
    fn plan_job_cleanup_worker_removal(
        &self,
        request: &crate::retention::WorkerRemovalPlanRequest,
        inventory: &worker_runtime::retention::WorkerRetentionInventory,
    ) -> std::result::Result<
        crate::retention::WorkerRemovalPlan,
        crate::retention::WorkerRetentionError,
    >;
    fn plan_worker_removal(
        &self,
        request: &crate::retention::WorkerRemovalPlanRequest,
        inventory: &worker_runtime::retention::WorkerRetentionInventory,
    ) -> std::result::Result<
        crate::retention::WorkerRemovalPlan,
        crate::retention::WorkerRetentionError,
    > {
        let _ = (request, inventory);
        Err(crate::retention::WorkerRetentionError::Invalid(
            "Worker retention authority is unavailable".to_string(),
        ))
    }
    fn prepare_worker_removal_execution(
        &self,
        workspace_id: &str,
        plan_id: &str,
        input_fingerprint: &str,
    ) -> std::result::Result<
        crate::retention::PreparedWorkerRemoval,
        crate::retention::WorkerRetentionError,
    > {
        let _ = (workspace_id, plan_id, input_fingerprint);
        Err(crate::retention::WorkerRetentionError::Invalid(
            "Worker retention authority is unavailable".to_string(),
        ))
    }
    /// Observe the canonical plan without requiring Runtime execution source metadata.
    fn recover_worker_removal_plan(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> std::result::Result<
        Option<crate::retention::WorkerRemovalPlan>,
        crate::retention::WorkerRetentionError,
    > {
        let _ = (workspace_id, worker);
        Ok(None)
    }
    fn recover_worker_removal_execution(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> std::result::Result<
        Option<crate::retention::PreparedWorkerRemoval>,
        crate::retention::WorkerRetentionError,
    > {
        let _ = (workspace_id, worker);
        Ok(None)
    }
    fn list_pending_released_input_handoffs(
        &self,
        workspace_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkerInputHandoffProgress>> {
        let _ = (workspace_id, after, limit);
        Err(Error::InvalidInput(
            "Journal recording persistence unavailable".into(),
        ))
    }
    fn update_released_input_handoff(
        &self,
        expected: &WorkerInputHandoffProgress,
        status: InputHandoffStatus,
        cause: Option<WorkerInputHandoffCause>,
    ) -> Result<WorkerInputHandoffProgress> {
        let _ = (expected, status, cause);
        Err(Error::InvalidInput(
            "Journal recording persistence unavailable".into(),
        ))
    }
    fn get_worker_input_handoff(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
    ) -> Result<Option<WorkerInputHandoffProgress>> {
        let _ = prepared;
        Err(Error::InvalidInput(
            "Journal removal persistence unavailable".into(),
        ))
    }
    fn get_worker_input_handoff_for_plan(
        &self,
        plan: &crate::retention::WorkerRemovalPlan,
    ) -> Result<Option<WorkerInputHandoffProgress>> {
        let _ = plan;
        Err(Error::InvalidInput(
            "Journal removal persistence unavailable".into(),
        ))
    }
    fn init_worker_input_handoff(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        binding: &WorkerInputHandoffBinding,
    ) -> Result<WorkerInputHandoffProgress> {
        let _ = (prepared, binding);
        Err(Error::InvalidInput(
            "Journal removal persistence unavailable".into(),
        ))
    }
    fn freeze_worker_input_handoff(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
        members: &[WorkerInputHandoffMember],
    ) -> Result<WorkerInputHandoffProgress> {
        let _ = (prepared, expected, members);
        Err(Error::InvalidInput(
            "Journal removal persistence unavailable".into(),
        ))
    }
    fn update_worker_input_handoff_progress(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
        phase: WorkerInputHandoffPhase,
        cause: Option<WorkerInputHandoffCause>,
    ) -> Result<WorkerInputHandoffProgress> {
        let _ = (prepared, expected, phase, cause);
        Err(Error::InvalidInput(
            "Journal removal persistence unavailable".into(),
        ))
    }
    fn approve_worker_removal_unrecorded_discard(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
    ) -> Result<WorkerInputHandoffProgress> {
        let _ = (prepared, expected);
        Err(Error::InvalidInput(
            "Worker removal discard approval persistence unavailable".into(),
        ))
    }
    fn list_pending_worker_removal_intents(
        &self,
        workspace_id: &str,
        after_operation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PendingWorkerRemovalIntent>> {
        let _ = (workspace_id, after_operation_id, limit);
        Err(Error::InvalidInput(
            "Worker removal continuation persistence unavailable".into(),
        ))
    }
    fn list_pending_worker_input_handoffs(
        &self,
        workspace_id: &str,
        after_operation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkerInputHandoffProgress>> {
        let _ = (workspace_id, after_operation_id, limit);
        Err(Error::InvalidInput(
            "Journal removal persistence unavailable".into(),
        ))
    }
    fn fail_worker_removal(
        &self,
        workspace_id: &str,
        operation_id: &str,
        input_fingerprint: &str,
        category: &str,
    ) -> std::result::Result<(), crate::retention::WorkerRetentionError> {
        let _ = (workspace_id, operation_id, input_fingerprint, category);
        Err(crate::retention::WorkerRetentionError::Invalid(
            "Worker retention authority is unavailable".to_string(),
        ))
    }
    fn recover_succeeded_worker_removal_catalog(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<WorkerRegistryProjectionCommit> {
        let _ = (workspace_id, worker);
        Err(Error::Store(
            "Worker removal catalog recovery authority is unavailable".to_string(),
        ))
    }
    fn commit_worker_removal(
        &self,
        workspace_id: &str,
        operation_id: &str,
        input_fingerprint: &str,
        result: &worker_runtime::retention::WorkerRetentionExecutionResult,
    ) -> std::result::Result<WorkerRemovalCommit, crate::retention::WorkerRetentionError> {
        let _ = (workspace_id, operation_id, input_fingerprint, result);
        Err(crate::retention::WorkerRetentionError::Invalid(
            "Worker retention authority is unavailable".to_string(),
        ))
    }
    fn supersede_erased_worker_removal(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        proof: &crate::retention::RuntimeJournalErasureAck,
        inventory: &worker_runtime::retention::WorkerRetentionInventory,
    ) -> std::result::Result<(), crate::retention::WorkerRetentionError> {
        let _ = (prepared, proof, inventory);
        Err(crate::retention::WorkerRetentionError::Invalid(
            "Erased removal reconciliation authority is unavailable".into(),
        ))
    }
    fn audit_erased_worker_removal_receipt(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        proof: &crate::retention::RuntimeJournalErasureAck,
        result: &worker_runtime::retention::WorkerRetentionExecutionResult,
    ) -> std::result::Result<(), crate::retention::WorkerRetentionError> {
        let _ = (prepared, proof, result);
        Err(crate::retention::WorkerRetentionError::Invalid(
            "Erased removal reconciliation authority is unavailable".into(),
        ))
    }
    fn commit_erased_worker_removal(
        &self,
        workspace_id: &str,
        prepared: &crate::retention::PreparedWorkerRemoval,
        result: &worker_runtime::retention::WorkerRetentionExecutionResult,
        proof: &crate::retention::RuntimeJournalErasureAck,
    ) -> std::result::Result<WorkerRemovalCommit, crate::retention::WorkerRetentionError> {
        let _ = (workspace_id, prepared, result, proof);
        Err(crate::retention::WorkerRetentionError::Invalid(
            "Erased removal reconciliation authority is unavailable".into(),
        ))
    }
    fn commit_retired_archive_receipt(
        &self,
        workspace_id: &str,
        prepared: &crate::retention::PreparedWorkerRemoval,
        result: &worker_runtime::retention::WorkerRetentionExecutionResult,
    ) -> std::result::Result<WorkerRemovalCommit, crate::retention::WorkerRetentionError> {
        let _ = (workspace_id, prepared, result);
        Err(crate::retention::WorkerRetentionError::Invalid(
            "Retired archive reconciliation is unavailable".into(),
        ))
    }
    fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>>;
    fn upsert_repository(&self, record: &RepositoryRecord) -> Result<()>;
    fn insert_repository(&self, record: &RepositoryRecord) -> Result<RepositoryInsertOutcome>;
    fn get_repository(
        &self,
        workspace_id: &str,
        repository_id: &str,
    ) -> Result<Option<RepositoryRecord>>;
    fn get_repository_by_key(
        &self,
        workspace_id: &str,
        repository_key: &str,
    ) -> Result<Option<RepositoryRecord>> {
        Ok(self
            .list_repositories(workspace_id)?
            .into_iter()
            .find(|repository| repository.repository_key == repository_key))
    }
    fn list_repositories(&self, workspace_id: &str) -> Result<Vec<RepositoryRecord>>;
    fn repository_was_unregistered(&self, workspace_id: &str, repository_key: &str)
    -> Result<bool>;
    fn unregister_repository(
        &self,
        workspace_id: &str,
        repository_key: &str,
        actor_account_id: &str,
        request: &server_api::UnregisterWorkspaceRepositoryRequest,
        now: &str,
    ) -> Result<server_api::UnregisterWorkspaceRepositoryResponse>;

    fn put_flow_source_for_kind(
        &self,
        workspace_id: &str,
        source_kind: FlowSourceKind,
        path: &str,
        content: &str,
        now: &str,
    ) -> Result<FlowSourceRecord>;
    fn get_flow_source_by_name(
        &self,
        workspace_id: &str,
        source_kind: FlowSourceKind,
        name: &str,
    ) -> Result<Option<FlowSourceRecord>>;
    fn list_flow_sources(&self, workspace_id: &str) -> Result<Vec<FlowSourceRecord>>;
    fn get_flow_source(
        &self,
        workspace_id: &str,
        flow_id: &str,
    ) -> Result<Option<FlowSourceRecord>>;
    fn get_flow_source_content(
        &self,
        workspace_id: &str,
        flow_id: &str,
        content_digest: &str,
    ) -> Result<Option<FlowSourceContentRecord>>;

    fn upsert_account(&self, record: &AccountRecord) -> Result<()>;
    fn get_account(&self, account_id: &str) -> Result<Option<AccountRecord>>;
    fn get_account_by_handle(&self, kind: &str, handle: &str) -> Result<Option<AccountRecord>>;
    fn upsert_user(&self, record: &UserRecord) -> Result<()>;
    fn get_user(&self, user_id: &str) -> Result<Option<UserRecord>>;
    fn get_user_by_handle(&self, handle: &str) -> Result<Option<UserRecord>>;
    fn any_user(&self) -> Result<Option<UserRecord>>;
    fn create_provisional_user(
        &self,
        actor: &server_api::RequestActor,
        handle: &str,
    ) -> Result<ActivationCodeIssue>;
    fn reissue_activation_code(
        &self,
        actor: &server_api::RequestActor,
        handle: &str,
    ) -> Result<ActivationCodeIssue>;
    fn verify_activation_code(&self, handle: &str, code: &str)
    -> Result<PasskeyRegistrationTarget>;
    fn addition_code_status(
        &self,
        user: &UserRecord,
        session_hash: &str,
    ) -> Result<Option<server_api::PasskeyAdditionCodeStatus>>;
    fn issue_addition_code(
        &self,
        user: &UserRecord,
        session_hash: &str,
        origin: &str,
        rp_id: &str,
    ) -> Result<server_api::PasskeyAdditionCodeResponse>;
    fn revoke_addition_code(
        &self,
        user: &UserRecord,
        session_hash: &str,
        issuance_id: &str,
    ) -> Result<bool>;
    fn verify_addition_code(
        &self,
        handle: &str,
        code: &str,
        origin: &str,
        rp_id: &str,
    ) -> Result<PasskeyRegistrationTarget>;
    fn is_user_pending_activation(&self, user_id: &str) -> Result<bool>;
    /// Checks an explicit grant for a currently existing user, not Workspace ownership.
    fn is_hosting_admin(&self, user_id: &str) -> Result<bool>;
    fn hosting_self_registration_enabled(&self) -> Result<bool>;
    /// Rechecks the actor's live user/account and hosting grant in the write transaction.
    fn set_hosting_self_registration_enabled(
        &self,
        actor: &server_api::RequestActor,
        enabled: bool,
    ) -> Result<()>;
    /// Atomically creates a new account/user/credential, or inserts a credential
    /// for a still-authenticated existing target. Never overwrites a credential.
    fn register_verified_passkey(
        &self,
        target: &PasskeyRegistrationTarget,
        credential: &PasskeyCredentialRecord,
    ) -> Result<()> {
        self.register_verified_passkey_with_result(target, credential, None)
    }
    /// Receipt and credential commit together; no receipt claims session issuance.
    fn register_verified_passkey_with_result(
        &self,
        target: &PasskeyRegistrationTarget,
        credential: &PasskeyCredentialRecord,
        addition_challenge_id: Option<&str>,
    ) -> Result<()>;
    fn list_passkey_summaries(&self, user_id: &str) -> Result<Vec<server_api::PasskeySummary>>;
    fn read_passkey_addition_result(
        &self,
        user_id: &str,
        original_authentication_reference: &str,
        challenge_id: &str,
    ) -> Result<Option<server_api::PasskeySummary>>;
    fn mark_passkey_normal_login_verified(
        &self,
        credential_id: &str,
        verified_at: &str,
    ) -> Result<()>;
    fn upsert_passkey_credential(&self, record: &PasskeyCredentialRecord) -> Result<()>;
    fn get_passkey_credential(
        &self,
        credential_id: &str,
    ) -> Result<Option<PasskeyCredentialRecord>>;
    fn list_passkey_credentials_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<PasskeyCredentialRecord>>;
    fn put_auth_challenge(&self, record: &AuthChallengeRecord) -> Result<()>;
    fn consume_auth_challenge(
        &self,
        challenge: &str,
        ceremony: &str,
        consumed_at: &str,
    ) -> Result<Option<AuthChallengeRecord>>;
    fn consume_auth_challenge_by_id(
        &self,
        challenge_id: &str,
        ceremony: &str,
        consumed_at: &str,
    ) -> Result<Option<AuthChallengeRecord>>;
    fn create_browser_session(&self, record: &BrowserSessionRecord) -> Result<()>;
    fn resolve_browser_session(&self, token_hash: &str) -> Result<Option<BrowserSessionRecord>>;
    fn revoke_browser_session(&self, token_hash: &str, revoked_at: &str) -> Result<bool>;
    fn create_api_token(&self, record: &ApiTokenRecord) -> Result<()>;
    fn resolve_api_token(&self, token_hash: &str) -> Result<Option<ApiTokenRecord>>;
    fn mark_api_token_used(&self, token_hash: &str, used_at: &str) -> Result<()>;
    fn try_create_device_login_flow(&self, record: &DeviceLoginFlowRecord) -> Result<bool>;
    fn get_device_login_flow_by_user_code(
        &self,
        user_code: &str,
    ) -> Result<Option<DeviceLoginFlowRecord>>;
    fn get_device_login_flow_by_device_code(
        &self,
        device_code: &str,
    ) -> Result<Option<DeviceLoginFlowRecord>>;
    fn approve_device_login_flow(
        &self,
        device_code: &str,
        user_id: &str,
        api_token_id: &str,
        issued_access_token: &str,
        approved_at: &str,
    ) -> Result<bool>;
    fn consume_device_login_token(
        &self,
        device_code: &str,
        consumed_at: &str,
    ) -> Result<Option<DeviceLoginFlowRecord>>;

    fn reserve_backend_job(
        &self,
        workspace_id: &str,
        request: &BackendJobRequest,
        now: &str,
    ) -> Result<BackendJobReservation>;

    fn finalize_backend_job(
        &self,
        workspace_id: &str,
        job_id: &str,
        now: &str,
    ) -> Result<BackendJobRecord>;

    fn reclaim_backend_job_input(
        &self,
        workspace_id: &str,
        job_id: &str,
        expected_input_digest: &str,
        reason: crate::backend_job::JobInputRetirementReason,
    ) -> Result<BackendJobRecord>;
    fn reserve_backend_job_retry(
        &self,
        workspace_id: &str,
        job_id: &str,
        now: &str,
    ) -> Result<BackendJobReservation>;
    fn get_backend_job(&self, workspace_id: &str, job_id: &str)
    -> Result<Option<BackendJobRecord>>;
    /// Latest retained Journal Job and current attempt from one read snapshot.
    /// Observation does not execute recovery or attest full Journal coverage.
    fn latest_backend_journal_job(
        &self,
        workspace_id: &str,
        journal_id: &str,
    ) -> Result<Option<(BackendJobRecord, BackendJobAttemptRecord)>>;
    /// Pending/Finalizing Jobs and terminal Jobs with unfinished execution retain
    /// their resource. Management removal is separate; this is not a lock ledger.
    fn find_active_backend_job_for_resource(
        &self,
        workspace_id: &str,
        resource_key: &str,
    ) -> Result<Option<BackendJobRecord>>;
    /// Current dispatched Job bound to this Worker and Runtime run. Returns the
    /// immutable grants for Backend authorization without trusting caller input.
    fn get_active_backend_job_for_worker(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<BackendJobRecord>>;
    fn get_backend_job_attempt(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
    ) -> Result<Option<BackendJobAttemptRecord>>;
    /// Host-only domain settlement. The consumer must supply authoritative
    /// deletion proof before choosing NotRequired; missing Runtime/registry state
    /// is not deletion proof. This API neither performs domain application nor
    /// changes execution, result, failure, cleanup or input-retirement state.
    /// Only immutable attempt/input/Worker/run binding is compared, allowing an
    /// identical replay after cleanup or retirement has progressed.
    fn record_backend_job_result_application(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        expected_intent_fingerprint: &str,
        disposition: JobResultApplicationDisposition,
        now: &str,
    ) -> Result<BackendJobResultApplicationReceipt>;
    /// Full ordered execution history for exact-owner release CAS.
    fn list_backend_job_attempts(
        &self,
        workspace_id: &str,
        job_id: &str,
    ) -> Result<Vec<BackendJobAttemptRecord>>;
    fn record_backend_job_reconciliation(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        failure_category: &str,
        failure_detail: &str,
        next_action: &str,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        self.record_backend_job_reconciliation_with_cause(
            workspace_id,
            expected,
            failure_category,
            failure_detail,
            next_action,
            None,
            now,
        )
    }
    fn record_backend_job_reconciliation_with_cause(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        failure_category: &str,
        failure_detail: &str,
        next_action: &str,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord>;
    fn probe_backend_job_recovery(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
    ) -> Result<bool>;
    fn record_backend_job_execution_fence(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        controller_evidence: &str,
        host_evidence: &str,
        now: &str,
    ) -> Result<BackendJobAttemptRecord>;
    fn has_backend_job_execution_fence(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
    ) -> Result<bool>;
    /// Host-only saved non-Journal result reconciliation; no model/finalizer rerun.
    fn reconcile_backend_job_domain_result(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        submission: &BackendJobResultSubmission,
        now: &str,
    ) -> Result<BackendJobAttemptRecord>;
    fn get_backend_job_reconciliation(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
    ) -> Result<Option<BackendJobReconciliation>>;
    fn claim_backend_job_worker_cleanup_owned(
        &self,
        workspace_id: &str,
        expected_history: &[BackendJobAttemptRecord],
        expected: &BackendJobAttemptRecord,
        now: &str,
    ) -> Result<(BackendJobAttemptRecord, bool)>;
    /// Diagnose failed Host preflight without claiming cleanup or proving termination.
    fn record_backend_job_cleanup_preflight_failure(
        &self,
        workspace_id: &str,
        expected_history: &[BackendJobAttemptRecord],
        expected: &BackendJobAttemptRecord,
        failure_detail: &str,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        self.record_backend_job_cleanup_preflight_failure_with_cause(
            workspace_id,
            expected_history,
            expected,
            failure_detail,
            None,
            now,
        )
    }
    fn record_backend_job_cleanup_preflight_failure_with_cause(
        &self,
        workspace_id: &str,
        expected_history: &[BackendJobAttemptRecord],
        expected: &BackendJobAttemptRecord,
        failure_detail: &str,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord>;
    fn finish_backend_job_worker_cleanup_owned(
        &self,
        workspace_id: &str,
        expected_history: &[BackendJobAttemptRecord],
        expected: &BackendJobAttemptRecord,
        state: BackendJobWorkerCleanupState,
        failure_category: Option<&str>,
        failure_detail: Option<&str>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        self.finish_backend_job_worker_cleanup_owned_with_cause(
            workspace_id,
            expected_history,
            expected,
            state,
            failure_category,
            failure_detail,
            None,
            now,
        )
    }
    fn finish_backend_job_worker_cleanup_owned_with_cause(
        &self,
        workspace_id: &str,
        expected_history: &[BackendJobAttemptRecord],
        expected: &BackendJobAttemptRecord,
        state: BackendJobWorkerCleanupState,
        failure_category: Option<&str>,
        failure_detail: Option<&str>,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord>;
    /// Read the first bounded page; use the paged variant to enumerate all owners.
    fn list_recoverable_backend_job_attempts(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<BackendJobAttemptRecord>> {
        self.list_recoverable_backend_job_attempts_page(workspace_id, None, limit)
    }
    /// Read one bounded page without claiming or changing any attempt.
    /// Startup must traverse every page, independently of admitted owner progress.
    fn list_recoverable_backend_job_attempts_page(
        &self,
        workspace_id: &str,
        after: Option<&BackendJobRecoveryCursor>,
        limit: usize,
    ) -> Result<Vec<BackendJobAttemptRecord>>;
    fn claim_backend_job_attempt_dispatch(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        now: &str,
    ) -> Result<(BackendJobReservation, bool)>;
    fn list_reserved_backend_job_attempts(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<BackendJobAttemptRecord>>;
    fn bind_backend_job_attempt_worker(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        worker: &RuntimeWorkerRef,
        runtime_run_id: Option<&str>,
        now: &str,
    ) -> Result<(WorkerRegistryProjectionCommit, bool)>;
    fn bind_backend_job_attempt_runtime_run(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        worker: &RuntimeWorkerRef,
        runtime_run_id: &str,
        now: &str,
    ) -> Result<BackendJobAttemptRecord>;
    fn accept_backend_job_result(
        &self,
        workspace_id: &str,
        source_worker: &RuntimeWorkerRef,
        submission: &BackendJobResultSubmission,
        now: &str,
    ) -> Result<BackendJobResultAcceptance>;
    /// Host-only reconciliation of a saved domain completion, never model claims.
    /// None requires completed canonical cleanup, not Worker liveness inference.
    fn reconcile_backend_journal_attempt(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        completion: Option<&BackendJobResultSubmission>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord>;
    /// Bounded keyset over current Journal Pending attempts, independent of source liveness.
    fn list_backend_journal_pending_attempts(
        &self,
        workspace_id: &str,
        after_job_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BackendJobAttemptRecord>>;
    fn list_backend_journal_jobs(
        &self,
        workspace_id: &str,
        session_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BackendJobRecord>>;
    fn finish_backend_job_attempt(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        state: BackendJobAttemptState,
        failure_category: &str,
        failure_detail: &str,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        self.finish_backend_job_attempt_with_cause(
            workspace_id,
            job_id,
            attempt_id,
            state,
            failure_category,
            failure_detail,
            None,
            now,
        )
    }
    fn finish_backend_job_attempt_with_cause(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        state: BackendJobAttemptState,
        failure_category: &str,
        failure_detail: &str,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord>;
    fn list_backend_job_worker_cleanups(
        &self,
        workspace_id: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<BackendJobAttemptRecord>>;
    fn claim_backend_job_worker_cleanup(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        now: &str,
    ) -> Result<(BackendJobAttemptRecord, bool)>;
    fn finish_backend_job_worker_cleanup(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        state: BackendJobWorkerCleanupState,
        failure_category: Option<&str>,
        failure_detail: Option<&str>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        self.finish_backend_job_worker_cleanup_with_cause(
            workspace_id,
            job_id,
            attempt_id,
            state,
            failure_category,
            failure_detail,
            None,
            now,
        )
    }
    fn finish_backend_job_worker_cleanup_with_cause(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        state: BackendJobWorkerCleanupState,
        failure_category: Option<&str>,
        failure_detail: Option<&str>,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord>;
    fn lifecycle_scan_targets(
        &self,
        workspace: &str,
        limit: usize,
    ) -> Result<Vec<WorkerLifecycleScan>>;
    fn checkpoint_worker_lifecycle(
        &self,
        workspace: &str,
        scan: &WorkerLifecycleScan,
        run_cursor: Option<&str>,
        stop_after: Option<&str>,
    ) -> Result<()>;
    fn capture_worker_lifecycle(
        &self,
        workspace: &str,
        grant_id: &str,
        event: &WorkerLifecycleEvent,
    ) -> Result<()>;
    fn pending_worker_lifecycle(
        &self,
        workspace: &str,
        limit: usize,
    ) -> Result<Vec<WorkerLifecycleNotification>>;
    fn prepare_worker_lifecycle(
        &self,
        workspace: &str,
        source: &WorkerLifecycleNotification,
        content: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<String>;
    fn ack_worker_lifecycle(
        &self,
        workspace: &str,
        id: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<()>;
    fn job_notification_source(
        &self,
        workspace: &str,
        job: &str,
        attempt: &str,
    ) -> Result<JobNotificationSource>;
    fn list_pending_job_notifications(
        &self,
        workspace: &str,
        limit: usize,
    ) -> Result<Vec<JobNotificationSource>>;
    fn route_job_notification(
        &self,
        workspace: &str,
        source: &JobNotificationSource,
        facts: &JobNotificationFacts,
    ) -> Result<bool>;
    fn job_notification_request(
        &self,
        workspace: &str,
        id: &str,
    ) -> Result<Option<(String, RuntimeWorkerRef)>>;
    fn authorize_job_notification(
        &self,
        workspace: &str,
        id: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<Option<NotificationFailureCode>>;
    fn ack_job_notification(
        &self,
        workspace: &str,
        id: &str,
        target: &RuntimeWorkerRef,
    ) -> Result<()>;
    fn current_worker_singleton_owner(
        &self,
        workspace_id: &str,
        singleton_key: &str,
    ) -> Result<Option<WorkerSingletonLease>>;
    fn retained_worker_singleton_lease(
        &self,
        _workspace_id: &str,
        _worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerSingletonLease>> {
        Err(Error::Store(
            "retained singleton lookup is unavailable".into(),
        ))
    }
    fn require_current_worker_singleton_owner(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerSingletonLease>>;
    fn upsert_worker_registry(
        &self,
        record: &WorkerRegistryRecord,
    ) -> Result<WorkerRegistryProjectionCommit>;
    fn get_worker_registry(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerRegistryRecord>>;
    fn has_active_worker_create_reservation(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<bool>;
    fn has_reserved_worker_create_for_runtime(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<bool>;
    fn list_worker_registry(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkerRegistryRecord>>;
    fn worker_discovery_candidates(
        &self,
        workspace_id: &str,
        query: Option<&str>,
        after: &str,
        limit: usize,
    ) -> Result<Vec<WorkerRegistryProjectionRecord>>;
    fn worker_registry_projection_snapshot(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkerRegistryProjectionRecord>>;
    fn worker_registry_projection(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerRegistryProjectionRecord>>;
    fn reconcile_worker_registry_snapshot(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        workers: &[SubscriptionWorker],
        observed_at: &str,
    ) -> Result<WorkerRegistryProjectionCommit>;
    fn apply_worker_registry_observation(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        worker: &SubscriptionWorker,
        observed_at: &str,
    ) -> Result<WorkerRegistryProjectionCommit>;
    fn mark_worker_registry_observation_unavailable(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        worker_id: Option<&str>,
        observed_at: &str,
    ) -> Result<WorkerRegistryProjectionCommit>;
    fn commit_worker_registry_projection_refresh(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<WorkerRegistryProjectionCommit>;
    fn update_worker_retention(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        retention_state: &str,
        updated_at: &str,
    ) -> Result<WorkerRetentionUpdate>;
    fn delete_worker_registry(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<WorkerRegistryProjectionCommit>;

    fn create_worker_control_grant(
        &self,
        record: &WorkerControlGrantRecord,
    ) -> Result<WorkerControlGrantRecord>;
    fn get_worker_control_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<WorkerControlGrantRecord>>;
    fn get_worker_control_grant_by_operation(
        &self,
        workspace_id: &str,
        controller: &RuntimeWorkerRef,
        operation_id: &str,
    ) -> Result<Option<WorkerControlGrantRecord>>;
    fn get_active_worker_control_grant(
        &self,
        workspace_id: &str,
        controller: &RuntimeWorkerRef,
        subject: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerControlGrantRecord>>;
    fn list_active_worker_control_grants(
        &self,
        workspace_id: &str,
        controller: &RuntimeWorkerRef,
        limit: usize,
    ) -> Result<Vec<WorkerControlGrantRecord>>;
    fn revoke_worker_control_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
        revoked_at: &str,
    ) -> Result<bool>;
    /// Resolve only persisted source ownership metadata, never notification content.
    /// Missing and ambiguous identities both return None.
    fn notification_source_resource(
        &self,
        workspace_id: &str,
        source_event_id: &str,
    ) -> Result<Option<server_api::authorization::PermissionResource>>;
    fn notification_diagnostics(
        &self,
        workspace_id: &str,
        query: &server_api::NotificationDiagnosticsQuery,
    ) -> Result<server_api::NotificationDiagnosticsPage>;
    fn list_pending_ticket_worker_notifications(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<TicketWorkerNotification>>;
    fn prepare_ticket_worker_notification_content(
        &self,
        workspace_id: &str,
        delivery_id: &str,
        content: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<String>;
    fn admit_ticket_worker_notification_send(
        &self,
        workspace_id: &str,
        delivery_id: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<Option<String>>;
    fn ack_ticket_worker_notification(
        &self,
        workspace_id: &str,
        delivery_id: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<()>;
    fn record_notification_delivery_failure(
        &self,
        workspace_id: &str,
        key: &NotificationDeliveryKey,
        code: NotificationFailureCode,
    ) -> Result<()>;

    fn upsert_workdir_registry(&self, record: &WorkdirRegistryRecord) -> Result<()>;
    /// Returns true only when a previously unseen connection was imported.
    fn sync_worker_repository_workdir(
        &self,
        record: &WorkdirRegistryRecord,
        worker: &RuntimeWorkerRef,
        alias: &workdir::WorkdirAttachmentAlias,
        observed_connection: Option<&str>,
    ) -> Result<bool>;
    fn get_workdir_registry(
        &self,
        workspace_id: &str,
        workdir_id: &str,
    ) -> Result<Option<WorkdirRegistryRecord>>;
    fn list_workdir_registry(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkdirRegistryRecord>>;
    fn workdir_catalog_page(
        &self,
        workspace_id: &str,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<WorkdirCatalogPage>;
    fn delete_workdir_registry(&self, workspace_id: &str, workdir_id: &str) -> Result<bool>;

    fn create_workspace_drive_grant(
        &self,
        grant: &server_api::DriveGrantResponse,
    ) -> Result<server_api::DriveGrantResponse>;
    fn get_workspace_drive_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<server_api::DriveGrantResponse>>;
    fn list_workspace_drive_grants(
        &self,
        workspace_id: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<server_api::DriveGrantResponse>>;
    fn revoke_workspace_drive_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
        actor: &str,
    ) -> Result<Option<server_api::DriveGrantResponse>>;

    fn create_workspace_config_grant(
        &self,
        grant: &server_api::WorkspaceConfigGrantResponse,
        actor: &str,
    ) -> Result<()>;
    fn get_workspace_config_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<server_api::WorkspaceConfigGrantResponse>>;
    fn current_workspace_config_grant(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<server_api::WorkspaceConfigGrantResponse>>;
    fn revoke_workspace_config_grant(&self, workspace_id: &str, grant_id: &str) -> Result<()>;

    fn create_external_workdir_grant(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        workdir: &WorkdirRegistryRecord,
    ) -> Result<()>;
    fn get_external_workdir_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<ExternalWorkdirGrantRecord>>;
    fn list_external_workdir_grants(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<ExternalWorkdirGrantRecord>>;
    fn is_retired_external_workdir(&self, workspace: &str, workdir: &str) -> Result<bool>;
    fn completed_external_workdir_receipt(
        &self,
        workspace: &str,
        grant: &str,
    ) -> Result<Option<(String, server_api::ExternalWorkdirGrantResponse)>>;
    fn retire_external_workdir_registration(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        response: &server_api::ExternalWorkdirGrantResponse,
        now: &str,
    ) -> Result<bool>;
    fn external_workdir_cleanup_observation(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<(String, Vec<protocol::background_failure::StoredFailure>)>;
    fn external_workdir_cleanup_operation(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<crate::grant_cleanup_operation::LoadedCleanupOperation>>;
    fn external_workdir_legacy_completed(
        &self,
        workspace: &str,
        grant: &str,
    ) -> Result<Option<crate::grant_cleanup_operation::LoadedLegacyCleanup>>;
    fn begin_external_workdir_legacy_observation(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedLegacyCleanup,
        request: &crate::grant_cleanup_operation::CleanupRequest,
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation>;
    fn external_workdir_cleanup_intent(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<crate::grant_cleanup_operation::LoadedCleanupIntent>>;
    fn append_external_workdir_cleanup_intent_failures(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupIntent,
        failures: &[protocol::background_failure::BackgroundFailure],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupIntent>;
    fn external_workdir_cleanup_has_intent(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<bool>;
    fn begin_external_workdir_cleanup_operation(
        &self,
        request: &crate::grant_cleanup_operation::CleanupRequest,
        failures: &[protocol::background_failure::BackgroundFailure],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::CleanupAdmission>;
    fn validate_external_workdir_cleanup_release(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
    ) -> Result<()>;
    fn confirm_external_workdir_cleanup_release(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation>;
    fn mark_external_workdir_cleanup_runtime_dispatched(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation>;
    fn record_external_workdir_cleanup_runtime_observation(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        status: crate::hosts::RuntimeOperationStatus,
        failures: &[protocol::background_failure::BackgroundFailure],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation>;
    fn refresh_external_workdir_cleanup_runtime_request(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        generation: &str,
        attachments: &[worker_runtime::catalog::LogicalWorkdirAttachment],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation>;
    fn settle_external_workdir_cleanup_resources(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        attachments: &[worker_runtime::catalog::LogicalWorkdirAttachment],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation>;
    fn settle_external_workdir_cleanup_operation(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        observation: Option<&runtime_api::WorkerWorkdirAttachmentsOperationObservation>,
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation>;
    fn append_external_workdir_cleanup_failures(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        failures: &[protocol::background_failure::BackgroundFailure],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation>;
    fn record_external_workdir_connection_observation(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        connection_generation: u64,
        reason: server_api::ExternalWorkdirConnectionClosedReason,
        failures: Option<&str>,
        now: &str,
    ) -> Result<bool>;
    fn external_workdir_connection_observations(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Vec<crate::external_workdir_connection_observations::ConnectionObservation>>;
    fn activate_external_workdir_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
        provider_instance_id: &str,
        generation: u64,
        updated_at: &str,
    ) -> Result<bool>;
    fn update_external_workdir_grant_state(
        &self,
        workspace_id: &str,
        grant_id: &str,
        provider_instance_id: &str,
        generation: u64,
        status: &str,
        updated_at: &str,
    ) -> Result<bool>;
    fn reconcile_external_workdir_grants_after_restart(
        &self,
        workspace_id: &str,
        now: &str,
    ) -> Result<Vec<String>>;
    fn update_external_workdir_cleanup_state(
        &self,
        workspace_id: &str,
        grant_id: &str,
        state: &str,
        error: Option<&str>,
        updated_at: &str,
    ) -> Result<bool>;
    #[allow(clippy::too_many_arguments)]
    fn record_external_workdir_audit(
        &self,
        workspace_id: &str,
        actor_kind: &str,
        actor_key: &str,
        action: &str,
        grant_id: &str,
        operation_id: Option<&str>,
        outcome: &str,
        summary: &str,
        created_at: &str,
    ) -> Result<()>;

    /// Snapshot admission before opening providers or dispatching Restore/restart.
    /// Callers retain Worker/Workdir use guards through activation and dispatch.
    fn require_worker_workdir_binding_admission(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        planned_workdir_ids: &[&str],
    ) -> Result<()>;
    /// Fenced binding reader; inspection/history readers remain unfenced.
    fn list_worker_workdir_links_for_binding(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>>;
    fn reserve_worker_workdir_attachment(
        &self,
        workspace_id: &str,
        workdir_id: &str,
        reservation_id: &str,
        reserved_at: &str,
    ) -> Result<()>;
    fn release_worker_workdir_attachment_reservation(
        &self,
        workspace_id: &str,
        workdir_id: &str,
        reservation_id: &str,
    ) -> Result<()>;
    fn finalize_reserved_worker_workdir_attachment(
        &self,
        record: &WorkerWorkdirLinkRecord,
        reservation_id: &str,
    ) -> Result<WorkerWorkdirLinkRecord>;
    fn attach_worker_workdir(
        &self,
        record: &WorkerWorkdirLinkRecord,
    ) -> Result<WorkerWorkdirLinkRecord>;
    fn replace_worker_workdir_link_capabilities(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        active_links: &[WorkerWorkdirLinkRecord],
    ) -> Result<()>;
    fn detach_removal_workdir(
        &self,
        plan: &crate::retention::WorkerRemovalPlan,
        unlinked_at: &str,
    ) -> Result<Option<WorkerWorkdirLinkRecord>>;
    fn detach_worker_workdir(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        expected_workdir_id: Option<&str>,
        unlinked_at: &str,
    ) -> Result<Option<WorkerWorkdirLinkRecord>>;
    fn detach_worker_workdir_connection(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        alias: &str,
        expected_connection_id: &str,
        unlinked_at: &str,
    ) -> Result<WorkerWorkdirLinkRecord>;
    fn restore_worker_workdir_connection(&self, record: &WorkerWorkdirLinkRecord) -> Result<()>;
    fn list_worker_workdir_links_page(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        limit: u32,
        offset: u32,
        connection_id: Option<&str>,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>>;
    fn list_worker_workdir_links_page_with_digest(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        limit: u32,
        offset: u32,
        connection_id: Option<&str>,
    ) -> Result<(Vec<WorkerWorkdirLinkRecord>, String)>;
    fn worker_workdir_link_history_exists(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<bool>;
    fn list_worker_workdir_links(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>>;
    fn worker_workdir_projection_rows(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirProjectionRow>>;
    fn list_workdir_worker_links(
        &self,
        workspace_id: &str,
        workdir_id: &str,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>>;
    fn latest_workdir_worker_link(
        &self,
        workspace_id: &str,
        workdir_id: &str,
    ) -> Result<Option<WorkerWorkdirLinkRecord>>;
}

#[derive(Clone)]
enum StoreConnection {
    Managed(feature_storage::FeatureDatabase),
    AuthorityReader(Arc<Mutex<feature_storage::DatabaseWriterFence>>),
    Fixture(Arc<Mutex<Connection>>),
}

impl From<feature_storage::FeatureStorageError> for Error {
    fn from(error: feature_storage::FeatureStorageError) -> Self {
        Error::Store(error.to_string())
    }
}

#[derive(Clone)]
pub struct SqliteWorkspaceStore {
    conn: StoreConnection,
    pub(crate) plugin_manifest_cache: Arc<crate::plugin_catalog::ArtifactManifestCache>,
    db_executor: crate::db_executor::DbExecutor,
}

#[cfg(feature = "test-support")]
#[path = "test_support.rs"]
pub mod fixture_support;

impl SqliteWorkspaceStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let owner = feature_storage::FeatureStorage::for_server_database(path)?;
        let database = owner.open_host_catalog(
            path,
            "server-catalog",
            "Host configured Server database",
            |conn| prepare_connection(conn),
        )?;
        let store = Self {
            conn: StoreConnection::Managed(database),
            plugin_manifest_cache: Arc::default(),
            db_executor: crate::db_executor::DbExecutor::shared(),
        };
        // Cross-database migration continuation is an open prerequisite, not
        // later Server API recovery. Dry-run/fixture preparation never calls it.
        backend_job_reference_migration::drain(&store, &owner, path)?;
        Ok(store)
    }

    pub fn in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    pub fn migration_plan(path: impl AsRef<Path>) -> Result<WorkspaceSchemaMigrationPlan> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(Error::Store(format!(
                "database does not exist: {}",
                path.display()
            )));
        }
        let source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let plan = workspace_schema_migration_plan(&source)?;
        let mut candidate = Connection::open_in_memory()?;
        Backup::new(&source, &mut candidate)?.run_to_completion(
            128,
            Duration::from_millis(1),
            None,
        )?;
        prepare_connection(&candidate)?;
        Ok(plan)
    }

    pub fn migrate_database(path: impl AsRef<Path>) -> Result<WorkspaceSchemaMigrationPlan> {
        let path = path.as_ref();
        let plan = Self::migration_plan(path)?;
        drop(Self::open(path)?);
        Ok(plan)
    }

    pub fn from_connection(conn: Connection) -> Result<Self> {
        Self::from_connection_with_executor(conn, crate::db_executor::DbExecutor::shared())
    }

    fn from_connection_with_executor(
        conn: Connection,
        db_executor: crate::db_executor::DbExecutor,
    ) -> Result<Self> {
        prepare_connection(&conn)?;
        Ok(Self {
            conn: StoreConnection::Fixture(Arc::new(Mutex::new(conn))),
            plugin_manifest_cache: Arc::default(),
            db_executor,
        })
    }

    // Ordinary fixtures own the same finite budget as production, not another
    // fixture's admission/SQL/drain lifetime or a permanent global worker.
    #[cfg(test)]
    pub(crate) fn open_for_test(path: impl AsRef<Path>) -> Result<Self> {
        Ok(
            Self::open(path)?.with_db_executor(crate::db_executor::DbExecutor::new(
                crate::db_executor::DbExecutorLimits::default(),
            )?),
        )
    }

    #[cfg(test)]
    pub(crate) fn in_memory_for_test() -> Result<Self> {
        Self::from_connection_for_test(Connection::open_in_memory()?)
    }

    #[cfg(test)]
    pub(crate) fn from_connection_for_test(conn: Connection) -> Result<Self> {
        Self::from_connection_with_executor(
            conn,
            crate::db_executor::DbExecutor::new(crate::db_executor::DbExecutorLimits::default())?,
        )
    }

    /// Override execution limits for a hermetic fixture; subsequent clones share it.
    pub fn with_db_executor(mut self, executor: crate::db_executor::DbExecutor) -> Self {
        self.db_executor = executor;
        self
    }

    pub fn db_executor(&self) -> crate::db_executor::DbExecutor {
        self.db_executor.clone()
    }

    pub(crate) fn drive_authority(
        &self,
        fixture_path: &Path,
    ) -> Result<crate::workspace_drive_host::DriveAuthority> {
        match &self.conn {
            StoreConnection::Managed(database) => Ok(
                crate::workspace_drive_host::DriveAuthority::Managed(database.clone()),
            ),
            #[cfg(test)]
            StoreConnection::Fixture(_) => Ok(
                crate::workspace_drive_host::DriveAuthority::Fixture(fixture_path.to_owned()),
            ),
            #[cfg(not(test))]
            StoreConnection::Fixture(_) => {
                let _ = fixture_path;
                Err(Error::Store(
                    "Drive requires a managed Server catalog".into(),
                ))
            }
            StoreConnection::AuthorityReader(_) => Err(Error::Store(
                "reserved authority readers cannot issue Drive authority".into(),
            )),
        }
    }

    /// Independent read owner for nested checks inside this catalog's write
    /// transaction. The outer owner, not this read connection, fences authority.
    pub(crate) fn transaction_query_reader(&self) -> Result<Self> {
        let StoreConnection::Managed(database) = &self.conn else {
            return Err(Error::Store(
                "query reader requires a managed Host catalog".into(),
            ));
        };
        Ok(Self {
            conn: StoreConnection::Managed(database.query_reader()?),
            plugin_manifest_cache: self.plugin_manifest_cache.clone(),
            db_executor: self.db_executor.clone(),
        })
    }

    /// Pin a WAL view on an independent query-only connection, without holding
    /// a connection mutex or lifecycle guard during the Runtime request. The caller
    /// collects targeted connection IDs and drops the view before the write stage.
    pub(crate) fn worker_workdir_observation_snapshot(&self, workspace_id: &str) -> Result<Self> {
        let reader = self.transaction_query_reader()?;
        reader.with_conn(|conn| {
            conn.execute_batch("BEGIN DEFERRED")?;
            conn.query_row(
                "SELECT 1 FROM workspaces WHERE workspace_id=?1",
                [workspace_id],
                |_| Ok(()),
            )?;
            Ok(())
        })?;
        Ok(reader)
    }

    /// Reserve Host authority and route every nested read through that transaction.
    /// Using the ordinary connection could deadlock against a writer that holds its
    /// mutex while waiting for this reservation. Clones retain the reservation, not
    /// the ordinary connection; native query-only mode rejects accidental effects.
    pub(crate) fn subject_authority_reader(&self) -> Result<Self> {
        let fence = match &self.conn {
            StoreConnection::Managed(database) => database.writer_fence()?,
            StoreConnection::Fixture(_) | StoreConnection::AuthorityReader(_) => {
                return Err(Error::Store(
                    "Subject effect authority requires a managed Host catalog".into(),
                ));
            }
        };
        fence.with_connection(|connection| connection.pragma_update(None, "query_only", true))?;
        Ok(Self {
            conn: StoreConnection::AuthorityReader(Arc::new(Mutex::new(fence))),
            plugin_manifest_cache: self.plugin_manifest_cache.clone(),
            db_executor: self.db_executor.clone(),
        })
    }

    fn detach_worker_workdir_inner(
        &self,
        removal: Option<&crate::retention::WorkerRemovalPlan>,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        expected_workdir_id: Option<&str>,
        unlinked_at: &str,
    ) -> Result<Option<WorkerWorkdirLinkRecord>> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            if let Some(plan) = removal {
                managed_workdirs::admit_removal(&tx, plan, protocol::control_failure::RemovalConflictStage::Detach)?;
            } else {
                managed_workdirs::require_managed_workdir_admission_on(
                    &tx, workspace_id, Some(worker), &[], None,
                )?;
            }
            let active = tx
                .query_row(
                    r#"SELECT workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at, unlinked_at, connection_id
                       FROM worker_workdir_links
                       WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                         AND (?4 IS NULL OR workdir_id = ?4) AND unlinked_at IS NULL"#,
                    params![workspace_id, worker.runtime_id, worker.worker_id, expected_workdir_id],
                    read_worker_workdir_link_record,
                )
                .optional()?;
            let Some(active) = active else {
                if let Some(expected_workdir_id) = expected_workdir_id {
                    return Err(Error::WorkdirAttachmentConflict(format!(
                        "Worker {}:{} is not attached to Workdir {expected_workdir_id}",
                        worker.runtime_id, worker.worker_id
                    )));
                }
                tx.commit()?;
                return Ok(None);
            };
            let changed = tx.execute(
                r#"UPDATE worker_workdir_links
                   SET unlinked_at = ?4
                   WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                     AND (?5 IS NULL OR workdir_id = ?5) AND unlinked_at IS NULL"#,
                params![workspace_id, worker.runtime_id, worker.worker_id, unlinked_at, expected_workdir_id],
            )?;
            if changed == 0 || (expected_workdir_id.is_some() && changed != 1) {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Worker {}:{} attachment changed during detach",
                    worker.runtime_id, worker.worker_id
                )));
            }
            tx.commit()?;
            Ok(Some(WorkerWorkdirLinkRecord {
                unlinked_at: Some(unlinked_at.to_string()),
                ..active
            }))
        })
    }

    pub(crate) fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        match &self.conn {
            StoreConnection::Managed(database) => database.try_with_connection(f),
            StoreConnection::AuthorityReader(fence) => fence
                .lock()
                .map_err(|_| Error::Store("authority reader lock poisoned".into()))?
                .with_connection(f),
            StoreConnection::Fixture(connection) => {
                let conn = connection
                    .lock()
                    .map_err(|_| Error::Store("sqlite connection lock poisoned".into()))?;
                f(&conn)
            }
        }
    }

    pub(crate) fn with_conn_mut<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        match &self.conn {
            StoreConnection::Managed(database) => database.try_with_connection_mut(f),
            StoreConnection::AuthorityReader(_) => Err(Error::Store(
                "reserved authority readers cannot enter a write transaction".into(),
            )),
            StoreConnection::Fixture(connection) => {
                let mut conn = connection
                    .lock()
                    .map_err(|_| Error::Store("sqlite connection lock poisoned".into()))?;
                f(&mut conn)
            }
        }
    }

    /// Acquire SQLite write ownership before the first authority/journal read (Restore and
    /// Workspace deletion). A DEFERRED read-to-write upgrade can return BUSY without invoking
    /// the busy handler. Offload this whole helper; never automatically retry the mutation.
    pub(crate) fn with_immediate_transaction<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_conn_mut(|conn| {
            // These callers read authority/journal state before mutating it.
            // Acquire write ownership before the first read: a DEFERRED read
            // upgrade against another connection's writer can return BUSY
            // without invoking the busy handler. Never retry the domain mutation.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let value = f(&tx)?;
            tx.commit()?;
            Ok(value)
        })
    }

    /// The current catalog row authorizes Host storage setup, not model access
    /// or past provisioning. Persisted Feature attribution must independently
    /// match before adopting a data-bearing legacy file.
    pub(crate) fn adopt_workspace_feature_storage(
        &self,
        storage: &feature_storage::ScopedFeatureStorage,
        registration: &feature_storage::RegisteredFeature,
        attribution_table: &str,
    ) -> Result<()> {
        let table = match attribution_table {
            "store_scope" => "store_scope",
            "drive_state" => "drive_state",
            _ => {
                return Err(Error::InvalidInput(
                    "unsupported storage attribution owner".into(),
                ));
            }
        };
        self.with_immediate_transaction(|tx| {
            let row: Option<(String,String,String)> = tx.query_row(
                "SELECT owner_account_id,created_at,state FROM workspaces WHERE workspace_id=?1",[storage.scope_id()],
                |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?;
            let (owner,created,state) = row.ok_or_else(|| Error::Store("Workspace storage requires a current catalog owner".into()))?;
            if state == "deleting" {
                // A retained deletion consumer can validate completed ownership,
                // but cannot authorize new legacy adoption or replacement storage.
                let reserved: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM workspace_deletion_operations WHERE workspace_id=?1 AND owner_account_id=?2 AND state!='succeeded')",
                    params![storage.scope_id(),owner], |row| row.get(0))?;
                if !reserved {
                    return Err(Error::Store("Workspace storage requires a retained deletion reservation".into()));
                }
                storage.verify_owned_if_present(registration)?;
                return Ok(());
            }
            if state != "active" {
                return Err(Error::Store("Workspace storage adoption requires an active catalog owner".into()));
            }
            let evidence = format!("catalog:{}:{owner}:{created}",storage.scope_id());
            let request = format!("legacy-storage:{}:{}",storage.scope_id(),registration.feature_id());
            storage.adopt_legacy_if_present(registration,&request,&evidence,|feature_tx| {
                let stored: String = feature_tx.query_row(
                    &format!("SELECT workspace_id FROM {table} WHERE singleton=1"),[],|row|row.get(0))?;
                if stored != storage.scope_id() {
                    return Err(feature_storage::FeatureStorageError::Identity("legacy Feature attribution differs from authorized Workspace".into()));
                }
                Ok(())
            })?;
            Ok(())
        })
    }

    /// Host-only setup; never expose this operation through a public bootstrap route.
    /// Creating a user, granting hosting authority and issuing its short-lived initial
    /// bearer are atomic. Selecting an existing user never issues credentials. A repeat
    /// create is refused, including after output loss; it cannot mint another bearer.
    pub fn setup_hosting_admin(
        &self,
        handle: &str,
        create_user: bool,
    ) -> Result<HostingAdminSetup> {
        let handle = crate::auth::normalize_handle(handle)?;
        self.with_immediate_transaction(|tx| {
            let existing = tx.query_row(
                user_select_sql("WHERE handle = ?1").as_str(),
                [&handle], read_user_record,
            ).optional()?;
            let now = chrono::Utc::now();
            let created_at = now.to_rfc3339();
            let (user, initial_bearer) = match (existing, create_user) {
                (Some(_), true) => return Err(Error::Store("hosting-admin --create-user requires a new handle; no credentials issued".into())),
                (None, false) => return Err(Error::Store("hosting-admin requires an existing user; use --create-user explicitly for a new user".into())),
                (Some(user), false) => {
                    activation::require_active(tx, &user.user_id)?;
                    (user, None)
                },
                (None, true) => {
                    let user = UserRecord {
                        user_id: crate::auth::new_id("user"),
                        account_id: crate::auth::new_id("acct-user"),
                        handle: handle.clone(),
                        display_name: handle.clone(),
                        created_at: created_at.clone(),
                        updated_at: created_at.clone(),
                    };
                    tx.execute(
                        "INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES(?1,'user',?2,?3,?4,?4)",
                        params![user.account_id, user.handle, user.display_name, created_at],
                    )?;
                    tx.execute(
                        "INSERT INTO users(user_id,account_id,handle,display_name,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?5)",
                        params![user.user_id, user.account_id, user.handle, user.display_name, created_at],
                    )?;
                    let access_token = crate::auth::mint_secret("yoi_api");
                    let expires_at = (now + chrono::Duration::minutes(15)).to_rfc3339();
                    tx.execute(
                        "INSERT INTO api_tokens(token_id,token_hash,user_id,label,created_at,expires_at) VALUES(?1,?2,?3,'initial hosting administrator passkey setup',?4,?5)",
                        params![crate::auth::new_id("api-token"), crate::auth::token_hash(&access_token), user.user_id, created_at, expires_at],
                    )?;
                    (user, Some(HostingAdminInitialBearer { access_token, expires_at }))
                }
            };
            tx.execute(
                "INSERT INTO hosting_administrators(user_id,created_at) VALUES(?1,?2) ON CONFLICT(user_id) DO NOTHING",
                params![user.user_id, created_at],
            )?;
            Ok(HostingAdminSetup { user, initial_bearer })
        })
    }

    pub(crate) fn get_internal_worker_restore_intent(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        request_id: &str,
    ) -> Result<Option<server_api::WorkerRestoreRequest>> {
        self.with_conn(|conn| {
            conn.query_row("SELECT request_id, expected_token FROM worker_restore_intents WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND request_id=?4",
                params![workspace_id,worker.runtime_id,worker.worker_id,request_id], |row| Ok(server_api::WorkerRestoreRequest { request_id:row.get(0)?, expected_observation_token:row.get(1)? }))
                .optional().map_err(Error::from)
        })
    }

    /// Client intent journal, not a lifecycle state machine: pin the public tuple
    /// before dispatch and keep it unchanged until a terminal receipt is obtained.
    pub(crate) fn pin_internal_worker_restore_intent(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        domain_key: &str,
        observed_token: Option<&str>,
        explicit_request_id: Option<&str>,
    ) -> Result<server_api::WorkerRestoreRequest> {
        self.with_immediate_transaction(|tx| {
            let existing: Option<(String, String)> = if let Some(id) = explicit_request_id {
                tx.query_row("SELECT request_id, expected_token FROM worker_restore_intents WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND request_id=?4",
                    params![workspace_id, worker.runtime_id, worker.worker_id, id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?
            } else {
                tx.query_row("SELECT request_id, expected_token FROM worker_restore_intents WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND domain_key=?4 AND settled=0",
                    params![workspace_id, worker.runtime_id, worker.worker_id, domain_key], |row| Ok((row.get(0)?, row.get(1)?))).optional()?
            };
            if let Some((request_id, expected_observation_token)) = existing {
                return Ok(server_api::WorkerRestoreRequest { request_id, expected_observation_token });
            }
            let observed_token = observed_token.ok_or(Error::RestoreObservationConflict)?;
            // A separate deliberate invocation after a settled conflict may
            // still observe the same generation (e.g. another owner is pending).
            // Give it a new identity rather than colliding with a retired row;
            // retries of unsettled delivery always return the pinned tuple above.
            let request_id = explicit_request_id.map(str::to_owned).unwrap_or_else(|| format!("{domain_key}:{}", uuid::Uuid::now_v7()));
            tx.execute("INSERT INTO worker_restore_intents(workspace_id,runtime_id,worker_id,domain_key,request_id,expected_token,settled) VALUES(?1,?2,?3,?4,?5,?6,0)",
                params![workspace_id, worker.runtime_id, worker.worker_id, domain_key, request_id, observed_token])?;
            Ok(server_api::WorkerRestoreRequest { request_id, expected_observation_token: observed_token.to_owned() })
        })
    }

    pub(crate) fn settle_internal_worker_restore_intent(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        request_id: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE worker_restore_intents SET settled=1 WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND request_id=?4",
                params![workspace_id, worker.runtime_id, worker.worker_id, request_id])?;
            Ok(())
        })
    }

    pub(crate) fn reserve_worker_create(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        allocation_key: &str,
        request_fingerprint: &str,
        singleton_key: Option<&str>,
    ) -> Result<WorkerCreateReservation> {
        self.reserve_worker_create_with_initialization(
            workspace_id,
            runtime_id,
            allocation_key,
            request_fingerprint,
            singleton_key,
            &FeatureInitializations::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reserve_worker_create_with_initialization(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        allocation_key: &str,
        request_fingerprint: &str,
        singleton_key: Option<&str>,
        feature_initialization: &FeatureInitializations,
    ) -> Result<WorkerCreateReservation> {
        self.reserve_worker_create_with(
            workspace_id,
            runtime_id,
            allocation_key,
            request_fingerprint,
            singleton_key,
            feature_initialization,
            |_| Ok(None),
            |_, _| Ok(()),
        )
    }

    // Keep reservation validation, Feature binding and writes in one transaction. The
    // nondefault test-support module supplies fixed identity / offline catalog hooks;
    // ordinary creation always supplies a newly generated ID and no completion hook.
    #[allow(clippy::too_many_arguments)]
    fn reserve_worker_create_with(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        allocation_key: &str,
        request_fingerprint: &str,
        singleton_key: Option<&str>,
        feature_initialization: &FeatureInitializations,
        prepare: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<Option<WorkerId>>,
        complete: impl FnOnce(&rusqlite::Transaction<'_>, &WorkerCreateReservation) -> Result<()>,
    ) -> Result<WorkerCreateReservation> {
        self.reserve_worker_create_with_binding(
            workspace_id,
            runtime_id,
            allocation_key,
            request_fingerprint,
            singleton_key,
            feature_initialization,
            prepare,
            complete,
            |_, _| Ok(()),
        )
    }

    // Unlike `complete` (new allocation only), `bind` runs for every successful
    // outcome, including exact replay and manual singleton reuse. Its writes and
    // the reservation are committed together, or neither is retained.
    #[allow(clippy::too_many_arguments)]
    fn reserve_worker_create_with_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        allocation_key: &str,
        request_fingerprint: &str,
        singleton_key: Option<&str>,
        feature_initialization: &FeatureInitializations,
        prepare: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<Option<WorkerId>>,
        complete: impl FnOnce(&rusqlite::Transaction<'_>, &WorkerCreateReservation) -> Result<()>,
        bind: impl FnOnce(&rusqlite::Transaction<'_>, &WorkerCreateReservation) -> Result<()>,
    ) -> Result<WorkerCreateReservation> {
        if allocation_key.trim().is_empty() || request_fingerprint.trim().is_empty() {
            return Err(Error::InvalidInput(
                "Worker create allocation key and fingerprint must be non-empty".to_string(),
            ));
        }
        if let Some(key) = singleton_key {
            validate_worker_singleton_key(key)?;
        }
        let initialization_json = serde_json::to_string(feature_initialization)
            .map_err(|_| Error::Store("Feature initialization could not be encoded".into()))?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            subject_deletion_store::require_worker_admission(&tx, workspace_id, allocation_key, singleton_key)?;
            let fixed_worker_id = prepare(&tx)?;
            let existing = tx
                .query_row(
                    "SELECT worker_id, runtime_id, request_fingerprint, create_fingerprint, \
                            initialization_binding, state, singleton_key, \
                            singleton_generation, feature_initialization_json \
                     FROM worker_create_reservations \
                     WHERE workspace_id = ?1 AND allocation_key = ?2",
                    params![workspace_id, allocation_key],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, Option<i64>>(7)?,
                            row.get::<_, Option<String>>(8)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((worker_id, reserved_runtime_id, stored_request_fingerprint, create_fingerprint, _binding, state, stored_singleton_key, singleton_generation, saved_initialization)) = existing {
                if state == "removed" {
                    return Err(Error::InvalidInput(format!(
                        "Worker create allocation {allocation_key} was terminally removed"
                    )));
                }
                if reserved_runtime_id != runtime_id
                    || stored_request_fingerprint.as_deref() != Some(request_fingerprint)
                    || stored_singleton_key.as_deref() != singleton_key
                {
                    return Err(Error::InvalidInput(format!(
                        "Worker create allocation {allocation_key} was already used with different input"
                    )));
                }
                let worker_id = worker_id.parse::<WorkerId>().map_err(|_| {
                    Error::Store(format!(
                        "Worker create allocation {allocation_key} has a non-UUIDv7 worker id"
                    ))
                })?;
                let saved_initialization = feature_initialization::read_bound(
                    &tx, &RuntimeWorkerRef::new(runtime_id, worker_id.to_string()),
                    saved_initialization.as_deref(), request_fingerprint, workspace_id, &create_fingerprint,
                )?;
                feature_initialization::require_same(&saved_initialization, feature_initialization)?;
                let singleton = match (stored_singleton_key, singleton_generation) {
                    (Some(key), Some(generation)) => Some(WorkerSingletonLease {
                        key,
                        generation: generation.try_into().map_err(|_| {
                            Error::Store(format!(
                                "Worker create allocation {allocation_key} has an invalid singleton generation"
                            ))
                        })?,
                        worker: RuntimeWorkerRef::new(reserved_runtime_id, worker_id.to_string()),
                    }),
                    (None, None) => None,
                    _ => {
                        return Err(Error::Store(format!(
                            "Worker create allocation {allocation_key} has an incomplete singleton lease"
                        )));
                    }
                };
                if let Some(lease) = singleton.as_ref() {
                    require_current_worker_singleton_lease(&tx, workspace_id, lease)?;
                }
                let reservation = WorkerCreateReservation {
                    worker_id,
                    create_fingerprint,
                    subjektiv_memory_settings: reserved_subjektiv_settings(&tx, workspace_id, &RuntimeWorkerRef::new(runtime_id, worker_id.to_string()))?,
                    feature_initialization: saved_initialization,
                    singleton,
                };
                bind(&tx, &reservation)?;
                tx.commit()?;
                return Ok(reservation);
            }

            let singleton_owner = singleton_key
                .map(|key| current_worker_singleton_owner(&tx, workspace_id, key))
                .transpose()?
                .flatten();
            if let Some((owner, state)) = singleton_owner.as_ref()
                && state.as_deref() != Some("removed")
            {
                let stored = tx
                    .query_row(
                        "SELECT allocation_key, request_fingerprint, create_fingerprint, \
                                initialization_binding, singleton_key, \
                                singleton_generation, state, feature_initialization_json \
                         FROM worker_create_reservations \
                         WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
                        params![
                            workspace_id,
                            owner.worker.runtime_id,
                            owner.worker.worker_id
                        ],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<String>>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<String>>(4)?,
                                row.get::<_, Option<i64>>(5)?,
                                row.get::<_, String>(6)?,
                                row.get::<_, Option<String>>(7)?,
                            ))
                        },
                    )
                    .optional()?;
                // An unconfirmed legacy removal cannot release Subject occupancy.
                // Completed removal or explicit release does; never resurrect a reservation:
                // Runtime callbacks require a live reservation or catalog member.
                if stored.as_ref().is_some_and(|row| row.6 == "removed") {
                    return Err(Error::RepositoryConflict(format!(
                        "worker_singleton_release_required: Worker {}:{} has a terminal create reservation but still owns the Subject; complete Subject release before creating a replacement",
                        owner.worker.runtime_id, owner.worker.worker_id
                    )));
                }
                if let Some((stored_allocation_key, stored_request_fingerprint, create_fingerprint, _binding, stored_singleton_key, stored_generation, _, saved_initialization)) = stored
                    && allocation_key.starts_with("manual:")
                    && stored_allocation_key.starts_with("manual:")
                    && owner.worker.runtime_id == runtime_id
                    && stored_request_fingerprint.as_deref() == Some(request_fingerprint)
                    && stored_singleton_key.as_deref() == singleton_key
                    && stored_generation.and_then(|generation| u64::try_from(generation).ok())
                        == Some(owner.generation)
                {
                    let worker_id = owner.worker.worker_id.parse::<WorkerId>().map_err(|_| {
                        Error::Store(format!(
                            "Worker singleton reservation {}:{} has a non-UUIDv7 worker id",
                            owner.worker.runtime_id, owner.worker.worker_id
                        ))
                    })?;
                    let saved_initialization = feature_initialization::read_bound(
                        &tx, &RuntimeWorkerRef::new(runtime_id, worker_id.to_string()),
                    saved_initialization.as_deref(), request_fingerprint, workspace_id, &create_fingerprint,
                    )?;
                    feature_initialization::require_same(&saved_initialization, feature_initialization)?;
                    let reservation = WorkerCreateReservation {
                        worker_id,
                        create_fingerprint,
                        subjektiv_memory_settings: reserved_subjektiv_settings(&tx, workspace_id, &RuntimeWorkerRef::new(runtime_id, worker_id.to_string()))?,
                        feature_initialization: saved_initialization,
                        singleton: Some(owner.clone()),
                    };
                    bind(&tx, &reservation)?;
                    tx.commit()?;
                    return Ok(reservation);
                }
                return Err(Error::RepositoryConflict(format!(
                    "worker_singleton_owned: singleton key is already owned by Worker {}:{}",
                    owner.worker.runtime_id, owner.worker.worker_id
                )));
            }

            let subjektiv_memory_settings = if feature_initialization.get(subjektiv_api::worker_initialization::FEATURE_ID).is_some() { Some(read_subjektiv_settings(&tx,workspace_id)?) } else { None };
            let create_fingerprint =
                bound_worker_create_fingerprint(request_fingerprint, workspace_id, subjektiv_memory_settings.as_ref(), &initialization_json);
            let worker_id = fixed_worker_id.unwrap_or_else(WorkerId::now_v7);
            let worker_id_text = worker_id.to_string();
            let now = chrono::Utc::now().to_rfc3339();
            let singleton_generation = match singleton_owner.as_ref() {
                None if singleton_key.is_some() => Some(1_u64),
                None => None,
                Some((owner, state)) if state.as_deref() == Some("removed") => {
                    Some(owner.generation.saturating_add(1))
                }
                Some((owner, _)) => {
                    return Err(Error::RepositoryConflict(format!(
                        "worker_singleton_owned: singleton key is already owned by Worker {}:{}",
                        owner.worker.runtime_id, owner.worker.worker_id
                    )));
                }
            };
            let worker_resource_id =
                worker_resource_id(&RuntimeWorkerRef::new(runtime_id, worker_id_text.clone()));
            allocate_resource_key(
                &tx,
                workspace_id,
                WorkspaceResourceKind::Worker,
                &worker_resource_id,
                &now,
            )?;
            tx.execute(
                "INSERT INTO worker_create_reservations(\
                    workspace_id, allocation_key, worker_id, runtime_id, create_fingerprint,\
                    state, created_at, updated_at, request_fingerprint,\
                    initialization_binding, singleton_key, singleton_generation, feature_initialization_json, subjektiv_memory_language\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'reserved', ?6, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    workspace_id,
                    allocation_key,
                    worker_id_text,
                    runtime_id,
                    create_fingerprint,
                    now,
                    request_fingerprint,
                    Option::<String>::None,
                    singleton_key,
                    singleton_generation.map(|generation| generation as i64),
                    initialization_json,
                    subjektiv_memory_settings.as_ref().map(|s|s.language.as_str()),
                ],
            )?;
            refresh_worker_create_evidence(&tx, workspace_id, &RuntimeWorkerRef::new(runtime_id, worker_id_text.clone()))?;
            let singleton = singleton_key.zip(singleton_generation).map(|(key, generation)| {
                WorkerSingletonLease {
                    key: key.to_string(),
                    generation,
                    worker: RuntimeWorkerRef::new(runtime_id, worker_id_text.clone()),
                }
            });
            if let Some(lease) = singleton.as_ref() {
                let changed = if let Some((previous, _)) = singleton_owner {
                    tx.execute(
                        "UPDATE worker_singleton_owners \
                         SET runtime_id = ?4, worker_id = ?5, generation = ?6, updated_at = ?7 \
                         WHERE workspace_id = ?1 AND singleton_key = ?2 AND worker_id = ?3",
                        params![
                            workspace_id,
                            lease.key,
                            previous.worker.worker_id,
                            runtime_id,
                            worker_id_text,
                            lease.generation as i64,
                            now,
                        ],
                    )?
                } else {
                    tx.execute(
                        "INSERT INTO worker_singleton_owners(\
                            workspace_id, singleton_key, runtime_id, worker_id, generation, created_at, updated_at\
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                        params![
                            workspace_id,
                            lease.key,
                            runtime_id,
                            worker_id_text,
                            lease.generation as i64,
                            now,
                        ],
                    )?
                };
                if changed != 1 {
                    return Err(Error::RepositoryConflict(
                        "worker_singleton_raced: singleton ownership changed during create reservation"
                            .to_string(),
                    ));
                }
            }
            let reservation = WorkerCreateReservation {
                worker_id,
                create_fingerprint,
                subjektiv_memory_settings,
                feature_initialization: feature_initialization.clone(),
                singleton,
            };
            complete(&tx, &reservation)?;
            bind(&tx, &reservation)?;
            tx.commit()?;
            Ok(reservation)
        })
    }

    /// Retained identity for lifecycle/retention reconciliation only, never execution authority.
    pub(crate) fn retained_worker_singleton_lease(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerSingletonLease>> {
        self.with_conn(|conn| {
            let row: Option<(Option<String>, Option<i64>)> = conn.query_row(
                "SELECT singleton_key,singleton_generation FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",
                params![workspace_id,worker.runtime_id,worker.worker_id], |r| Ok((r.get(0)?,r.get(1)?)),
            ).optional()?;
            match row {
                Some((Some(key),Some(generation))) => Ok(Some(WorkerSingletonLease {
                    key, generation: generation.try_into().map_err(|_| Error::Store("invalid singleton generation".into()))?, worker:worker.clone(),
                })),
                Some((None,None)) | None => Ok(None),
                _ => Err(Error::Store("incomplete singleton lease".into())),
            }
        })
    }

    /// Eligibility is Backend evidence only. The Host must separately prove that Subjektiv
    /// never published this body and obtain the Runtime's exact create-fence receipt.
    pub(crate) fn subject_create_recovery_candidate(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
    ) -> Result<Option<String>> {
        self.with_conn(|conn| subject_create_recovery_candidate(conn, workspace, lease))
    }

    pub(crate) fn prepare_subject_create_recovery(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        operation_id: &str,
    ) -> Result<String> {
        if operation_id.trim().is_empty() || operation_id.len() > 512 {
            return Err(Error::InvalidInput(
                "invalid Subject create recovery operation".into(),
            ));
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let fingerprint = subject_create_recovery_candidate(&tx, workspace, lease)?
                .ok_or_else(|| Error::RepositoryConflict("Subject create recovery requires the current removed reservation without a registry row".into()))?;
            let saved: Option<(String, String, String, u64, String)> = tx.query_row(
                "SELECT runtime_id,worker_id,singleton_key,singleton_generation,create_fingerprint FROM subject_create_recoveries WHERE workspace_id=?1 AND operation_id=?2",
                params![workspace, operation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            ).optional()?;
            if let Some(saved) = saved {
                if saved != (lease.worker.runtime_id.clone(), lease.worker.worker_id.clone(), lease.key.clone(), lease.generation, fingerprint.clone()) {
                    return Err(Error::RepositoryConflict("Subject create recovery operation was used with different input".into()));
                }
                return Ok(fingerprint);
            }
            let busy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM subject_create_recoveries WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND singleton_key=?4 AND singleton_generation=?5)",
                params![workspace, lease.worker.runtime_id, lease.worker.worker_id, lease.key, lease.generation as i64],
                |row| row.get(0),
            )?;
            if busy {
                return Err(Error::RepositoryConflict("Subject create recovery already has a durable operation".into()));
            }
            tx.execute(
                "INSERT INTO subject_create_recoveries(workspace_id,runtime_id,worker_id,singleton_key,singleton_generation,operation_id,create_fingerprint) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![workspace, lease.worker.runtime_id, lease.worker.worker_id, lease.key, lease.generation as i64, operation_id, fingerprint],
            )?;
            tx.commit()?;
            Ok(fingerprint)
        })
    }

    /// Called only after the Host verifies the Runtime's typed receipt for this exact create.
    /// The completed bit records that proof; it neither creates a writer binding nor rewrites
    /// the reservation. An exact completed replay is a receipt, not authority over a successor.
    pub(crate) fn complete_subject_create_recovery(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        operation_id: &str,
        create_fingerprint: &str,
    ) -> Result<()> {
        let generation = i64::try_from(lease.generation)
            .map_err(|_| Error::InvalidInput("invalid singleton generation".into()))?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let completed: Option<bool> = tx.query_row(
                "SELECT completed FROM subject_create_recoveries WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND singleton_key=?4 AND singleton_generation=?5 AND operation_id=?6 AND create_fingerprint=?7",
                params![workspace, lease.worker.runtime_id, lease.worker.worker_id, lease.key, generation, operation_id, create_fingerprint],
                |row| row.get(0),
            ).optional()?;
            match completed {
                Some(true) => return Ok(()),
                Some(false) => {},
                None => return Err(Error::RepositoryConflict("Subject create recovery intent absent or mismatched".into())),
            }
            let current = subject_create_recovery_candidate(&tx, workspace, lease)?;
            if current.as_deref() != Some(create_fingerprint) {
                return Err(Error::RepositoryConflict("Subject create recovery reservation or singleton ownership changed".into()));
            }
            let changed = tx.execute(
                "UPDATE subject_create_recoveries SET completed=1 WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND singleton_key=?4 AND singleton_generation=?5 AND operation_id=?6 AND create_fingerprint=?7 AND completed=0",
                params![workspace, lease.worker.runtime_id, lease.worker.worker_id, lease.key, generation, operation_id, create_fingerprint],
            )?;
            if changed != 1 {
                return Err(Error::RepositoryConflict("Subject create recovery completion lost its exact intent".into()));
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub(crate) fn retained_subject_release_operation(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
    ) -> Result<Option<String>> {
        self.with_conn(|c| Ok(c.query_row("SELECT operation_id FROM subject_worker_releases WHERE workspace_id=?1 AND worker_id=?2 AND runtime_id=?3 AND singleton_generation=?4 AND binding_id=?5 AND cancelled=0",params![workspace,lease.worker.worker_id,lease.worker.runtime_id,lease.generation as i64,binding],|r|r.get(0)).optional()?))
    }

    pub(crate) fn subject_release_pending(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<bool> {
        self.with_conn(|c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM subject_worker_releases WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND cancelled=0 AND completed=0) OR EXISTS(SELECT 1 FROM subject_create_recoveries WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND completed=0)",params![workspace,worker.runtime_id,worker.worker_id],|r|r.get(0))?))
    }

    pub(crate) fn require_subject_release_intent(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<()> {
        self.with_conn(|c| {
            let active: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM subject_worker_releases WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND singleton_key=?4 AND singleton_generation=?5 AND binding_id=?6 AND operation_id=?7 AND cancelled=0)",params![workspace,lease.worker.runtime_id,lease.worker.worker_id,lease.key,lease.generation as i64,binding,operation],|r|r.get(0))?;
            if !active {return Err(Error::RepositoryConflict("Subject release intent absent, cancelled or mismatched".into()));} Ok(())
        })
    }

    pub(crate) fn reserve_subject_release(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<()> {
        if binding.trim().is_empty()
            || operation.trim().is_empty()
            || binding.len() > 512
            || operation.len() > 512
        {
            return Err(Error::InvalidInput(
                "invalid Subject release identity".into(),
            ));
        }
        self.with_conn_mut(|c| {
            let tx=c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let saved: Option<(String,String,String,u64,String,bool)> = tx.query_row("SELECT runtime_id,worker_id,singleton_key,singleton_generation,binding_id,cancelled FROM subject_worker_releases WHERE workspace_id=?1 AND operation_id=?2",params![workspace,operation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?;
            if let Some(saved)=saved {
                if saved != (lease.worker.runtime_id.clone(),lease.worker.worker_id.clone(),lease.key.clone(),lease.generation,binding.into(),false) {return Err(Error::RepositoryConflict("release operation mismatched or terminally cancelled; use a new operation".into()));} return Ok(());
            }
            require_current_worker_singleton_lease(&tx,workspace,lease)?;
            let busy: bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM subject_worker_releases WHERE workspace_id=?1 AND worker_id=?2 AND cancelled=0)",params![workspace,lease.worker.worker_id],|r|r.get(0))?;
            if busy {return Err(Error::RepositoryConflict("another Subject release intent is active".into()));}
            tx.execute("INSERT INTO subject_worker_releases(workspace_id,runtime_id,worker_id,singleton_key,singleton_generation,binding_id,operation_id) VALUES(?1,?2,?3,?4,?5,?6,?7)",params![workspace,lease.worker.runtime_id,lease.worker.worker_id,lease.key,lease.generation as i64,binding,operation])?;
            tx.commit()?; Ok(())
        })
    }

    pub(crate) fn cancel_subject_release(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<()> {
        self.with_conn_mut(|c| {
            let tx=c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_current_worker_singleton_lease(&tx,workspace,lease)?;
            let changed=tx.execute("UPDATE subject_worker_releases SET cancelled=1 WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND singleton_key=?4 AND singleton_generation=?5 AND binding_id=?6 AND operation_id=?7 AND proof IS NULL AND completed=0 AND cancelled=0",params![workspace,lease.worker.runtime_id,lease.worker.worker_id,lease.key,lease.generation as i64,binding,operation])?;
            if changed!=1 {return Err(Error::RepositoryConflict("cannot confirm cancellation of different or committed Subject release".into()));}
            tx.commit()?;
            Ok(())
        })
    }

    pub(crate) fn subject_release_proven(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<bool> {
        self.with_conn(|c|Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM subject_worker_releases WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND singleton_key=?4 AND singleton_generation=?5 AND binding_id=?6 AND operation_id=?7 AND proof IS NOT NULL AND cancelled=0)",params![workspace,lease.worker.runtime_id,lease.worker.worker_id,lease.key,lease.generation as i64,binding,operation],|r|r.get(0))?))
    }

    pub(crate) fn confirm_subject_release_proof(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
        erased: bool,
    ) -> Result<()> {
        let proof = if erased {
            "erased"
        } else {
            "runtime_disconnected"
        };
        self.with_conn(|c| {
            let changed=c.execute("UPDATE subject_worker_releases SET proof=?8 WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND singleton_key=?4 AND singleton_generation=?5 AND binding_id=?6 AND operation_id=?7 AND cancelled=0 AND (proof IS NULL OR proof=?8)",params![workspace,lease.worker.runtime_id,lease.worker.worker_id,lease.key,lease.generation as i64,binding,operation,proof])?;
            if changed!=1 {return Err(Error::RepositoryConflict("Subject release proof does not match active intent".into()));} Ok(())
        })
    }

    pub(crate) fn release_subject_singleton(
        &self,
        workspace: &str,
        lease: &WorkerSingletonLease,
        binding: &str,
        operation: &str,
    ) -> Result<()> {
        self.require_subject_release_intent(workspace, lease, binding, operation)?;
        if !lease
            .key
            .starts_with(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
        {
            return Err(Error::InvalidInput("not a Subject singleton".into()));
        }
        self.with_conn_mut(|c| {
            let tx=c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (proof,completed,cancelled):(Option<String>,bool,bool)=tx.query_row("SELECT proof,completed,cancelled FROM subject_worker_releases WHERE workspace_id=?1 AND operation_id=?2",params![workspace,operation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            if cancelled || proof.is_none() {return Err(Error::RepositoryConflict("Subject release lacks confirmed proof; retain occupancy".into()));}
            if completed {return Ok(());}
            require_current_worker_singleton_lease(&tx,workspace,lease)?;
            tx.execute("UPDATE subject_worker_releases SET completed=1 WHERE workspace_id=?1 AND operation_id=?2 AND cancelled=0",params![workspace,operation])?;
            let changed=tx.execute("UPDATE worker_create_reservations SET state='removed',updated_at=?6 WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND singleton_key=?4 AND singleton_generation=?5 AND state IN ('reserved','created','removed')",params![workspace,lease.worker.runtime_id,lease.worker.worker_id,lease.key,lease.generation as i64,chrono::Utc::now().to_rfc3339()])?;
            if changed!=1 {return Err(Error::RepositoryConflict("Subject owner changed before release".into()));}
            tx.commit()?; Ok(())
        })
    }

    /// Terminal create evidence for a specific allocation, independent of retained Subject occupancy.
    pub(crate) fn worker_create_allocation_removed(
        &self,
        workspace_id: &str,
        allocation_key: &str,
    ) -> Result<bool> {
        self.with_conn(|conn| {
            let allocation_key = feature_worker_launch::allocation_for_operation(conn, workspace_id, allocation_key)?;
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_create_reservations WHERE workspace_id=?1 AND allocation_key=?2 AND state='removed')",
                params![workspace_id, allocation_key], |row| row.get(0),
            )?)
        })
    }

    /// Read only: recover the original create reservation, never create/restore a
    /// Worker. The workspace-store caller must separately check registry Job binding.
    pub(crate) fn lookup_backend_job_allocation(
        &self,
        workspace_id: &str,
        job: &BackendJobRecord,
        attempt: &BackendJobAttemptRecord,
    ) -> Result<Option<(WorkerCreateReservation, String)>> {
        if job.workspace_id != workspace_id
            || attempt.workspace_id != workspace_id
            || job.request.job_id != attempt.job_id
            || job.current_attempt != attempt.attempt
            || job.input_digest != attempt.input_digest
            || attempt.attempt_id
                != crate::backend_job::attempt_id(&job.request.job_id, attempt.attempt)
        {
            return Err(Error::InvalidInput(
                "allocation lookup requires the exact current Job intent".into(),
            ));
        }
        if job.input_disposition == crate::backend_job::JobInputDisposition::Available {
            job.load_executable_request()?;
        }
        let key = crate::backend_job::allocation_key(&attempt.attempt_id);
        self.with_conn(|conn| {
            let saved_job = read_backend_job(conn, workspace_id, &attempt.job_id)?
                .ok_or_else(||Error::RepositoryConflict("Original Job identity missing".into()))?;
            let saved_attempt = read_backend_job_attempt(conn, workspace_id, &attempt.job_id, &attempt.attempt_id)?
                .ok_or_else(||Error::RepositoryConflict("Original attempt identity missing".into()))?;
            if saved_job.intent_fingerprint != job.intent_fingerprint || saved_job.input_digest != job.input_digest
                || saved_job.request.grants != job.request.grants || saved_attempt.worker != attempt.worker
                || saved_attempt.runtime_run_id != attempt.runtime_run_id || saved_attempt.input_digest != attempt.input_digest {
                return Err(Error::RepositoryConflict("Original Job allocation binding changed".into()));
            }
            let saved = conn.query_row("SELECT worker_id,runtime_id,request_fingerprint,create_fingerprint,initialization_binding,state,singleton_key,singleton_generation,feature_initialization_json FROM worker_create_reservations WHERE workspace_id=?1 AND allocation_key=?2",params![workspace_id,key],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,Option<String>>(2)?,row.get::<_,String>(3)?,row.get::<_,Option<String>>(4)?,row.get::<_,String>(5)?,row.get::<_,Option<String>>(6)?,row.get::<_,Option<i64>>(7)?,row.get::<_,Option<String>>(8)?))).optional()?;
            let Some((worker_id,runtime,request_fingerprint,create_fingerprint,_binding,state,singleton,generation,saved_initialization))=saved else { return Ok(None); };
            if state == "removed" || singleton.is_some() || generation.is_some() {
                return Err(Error::RepositoryConflict("original Job allocation is removed or has different create intent".into()));
            }
            // The trusted reservation fixes the original create intent, including
            // its then-selected Profile. Reading that evidence does not resolve
            // today's Profile/default or issue any new execution grant.
            let request_fingerprint = request_fingerprint.filter(|fingerprint| !fingerprint.is_empty())
                .ok_or_else(|| Error::Store("original Job create fingerprint missing".into()))?;
            let feature_initialization = feature_initialization::read_bound(
                conn, &RuntimeWorkerRef::new(&runtime, &worker_id),
                saved_initialization.as_deref(), &request_fingerprint, workspace_id, &create_fingerprint,
            )?;
            let worker_id = worker_id.parse::<WorkerId>().map_err(|_|Error::Store("invalid original Job Worker identity".into()))?;
            if attempt.worker.as_ref().is_some_and(|worker| worker.runtime_id != runtime || worker.worker_id != worker_id.to_string()) {
                return Err(Error::RepositoryConflict("Job allocation differs from saved execution binding".into()));
            }
            Ok(Some((WorkerCreateReservation{worker_id,create_fingerprint,subjektiv_memory_settings:reserved_subjektiv_settings(conn,workspace_id,&RuntimeWorkerRef::new(&runtime,worker_id.to_string()))?,feature_initialization,singleton:None},runtime)))
        })
    }

    pub(crate) fn reserved_worker_create_runtime(
        &self,
        workspace_id: &str,
        allocation_key: &str,
    ) -> Result<Option<String>> {
        self.with_conn(|conn| {
            let allocation_key = feature_worker_launch::allocation_for_operation(conn, workspace_id, allocation_key)?;
            Ok(conn.query_row(
                "SELECT runtime_id FROM worker_create_reservations WHERE workspace_id = ?1 AND allocation_key = ?2",
                params![workspace_id, allocation_key],
                |row| row.get(0),
            ).optional()?)
        })
    }

    pub(crate) fn current_worker_singleton_owner(
        &self,
        workspace_id: &str,
        singleton_key: &str,
    ) -> Result<Option<WorkerSingletonLease>> {
        validate_worker_singleton_key(singleton_key)?;
        self.with_conn(|conn| {
            Ok(
                current_worker_singleton_owner(conn, workspace_id, singleton_key)?.and_then(
                    |(lease, state)| (state.as_deref() != Some("removed")).then_some(lease),
                ),
            )
        })
    }

    /// Returns the Worker's historical singleton lease and rejects it when another generation is
    /// current. Workers without a singleton lease continue through the ordinary lifecycle path.
    pub(crate) fn require_current_worker_singleton_owner(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerSingletonLease>> {
        self.with_conn(|conn| {
            let stored = conn
                .query_row(
                    "SELECT singleton_key, singleton_generation, state \
                     FROM worker_create_reservations \
                     WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
                    params![workspace_id, worker.runtime_id, worker.worker_id],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<i64>>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((key, generation, state)) = stored else {
                return Ok(None);
            };
            let lease = match (key, generation) {
                (None, None) => return Ok(None),
                (Some(key), Some(generation)) => WorkerSingletonLease {
                    key,
                    generation: generation.try_into().map_err(|_| {
                        Error::Store(format!(
                            "Worker {}:{} has an invalid singleton generation",
                            worker.runtime_id, worker.worker_id
                        ))
                    })?,
                    worker: worker.clone(),
                },
                _ => {
                    return Err(Error::Store(format!(
                        "Worker {}:{} has an incomplete singleton lease",
                        worker.runtime_id, worker.worker_id
                    )));
                }
            };
            if state == "removed" {
                return Err(Error::RepositoryConflict(format!(
                    "worker_singleton_fenced: Worker {}:{} generation {} has been terminally removed from singleton key {:?}",
                    worker.runtime_id, worker.worker_id, lease.generation, lease.key
                )));
            }
            require_current_worker_singleton_lease(conn, workspace_id, &lease)?;
            Ok(Some(lease))
        })
    }

    #[cfg(test)]
    pub(crate) fn with_current_subject_body<T>(
        &self,
        workspace_id: &str,
        subject_id: &str,
        expected: &WorkerSingletonLease,
        publish: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.with_current_subject_body_transaction(workspace_id, subject_id, expected, |_| {
            publish()
        })
    }

    /// Check the original signed identity on the authority connection retained
    /// through the protected result or effect, never a new trust lookup as proof.
    pub(crate) fn require_authenticated_subject_request(
        connection: &Connection,
        workspace_id: &str,
        source: &server_api::ServerRuntimeSource,
        worker: &RuntimeWorkerRef,
    ) -> Result<()> {
        let current: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_runtime_bindings WHERE workspace_id=?1 AND runtime_id=?2 AND binding_id=?3 AND revoked_at IS NULL)",
            params![workspace_id, source.runtime_id, source.authentication_binding_id],
            |row| row.get(0),
        )?;
        if !current
            || source.runtime_id != worker.runtime_id
            || source.worker_id.as_deref() != Some(worker.worker_id.as_str())
        {
            return Err(Error::WorkspacePermissionDenied(
                "Subject request authentication binding changed".into(),
            ));
        }
        Ok(())
    }

    /// Current policy, signed binding and singleton ownership stay fenced through
    /// the bounded native Feature commit. The callback must not reenter either store.
    pub(crate) fn with_current_subject_body_policy<T>(
        &self,
        workspace_id: &str,
        subject_id: &str,
        expected: &WorkerSingletonLease,
        source: &crate::subjektiv::chat::ChatPolicySource,
        request_source: &server_api::ServerRuntimeSource,
        publish: impl FnOnce(&server_api::authorization::SubjectPolicySource) -> Result<T>,
    ) -> Result<T> {
        self.with_current_subject_body_transaction(workspace_id, subject_id, expected, |tx| {
            let policy = Self::subject_body_policy_on_connection(
                tx,
                workspace_id,
                subject_id,
                expected,
                source,
                request_source,
            )?;
            publish(&policy)
        })
    }

    /// Reuse the exact body/policy fence on a domain-owned commit connection.
    /// The caller holds native Feature and registry admission before Server SQL.
    pub(crate) fn subject_body_policy_on_connection(
        tx: &Connection,
        workspace_id: &str,
        subject_id: &str,
        expected: &WorkerSingletonLease,
        source: &crate::subjektiv::chat::ChatPolicySource,
        request_source: &server_api::ServerRuntimeSource,
    ) -> Result<server_api::authorization::SubjectPolicySource> {
        use crate::subjektiv::chat::ChatPolicySource;
        use server_api::authorization::SubjectPolicySource;
        let key = crate::subjektiv::subject_worker_singleton_key(subject_id)
            .map_err(|error| Error::InvalidInput(error.to_string()))?;
        if expected.key != key {
            return Err(Error::WorkspacePermissionDenied(
                "Subject body ownership is required".into(),
            ));
        }
        require_current_worker_singleton_lease(tx, workspace_id, expected)?;
        if current_worker_singleton_owner(tx, workspace_id, &key)?
            .is_none_or(|(_, state)| state.as_deref() == Some("removed"))
        {
            return Err(Error::WorkspacePermissionDenied(
                "Subject body was released".into(),
            ));
        }
        Self::require_authenticated_subject_request(
            tx,
            workspace_id,
            request_source,
            &expected.worker,
        )?;
        let policy = match source {
            ChatPolicySource::Canonical => {
                let raw: Option<String> = tx.query_row(
                    "SELECT policy_json FROM workspace_configuration_policies WHERE workspace_id=?1 AND subject_id=?2",
                    params![workspace_id, subject_id], |row| row.get(0),
                ).optional()?;
                let adopted: crate::policy_config::AdoptedSubjectPolicy =
                    serde_json::from_str(&raw.ok_or_else(|| {
                        Error::WorkspacePermissionDenied("Subject policy is unset".into())
                    })?)
                    .map_err(|error| {
                        Error::Store(format!("invalid adopted Subject policy: {error}"))
                    })?;
                SubjectPolicySource::Feature(adopted.current())
            }
            _ => {
                return Err(Error::WorkspacePermissionDenied(
                    "Subject policy is unset or authority location changed".into(),
                ));
            }
        };
        Ok(policy)
    }

    fn with_current_subject_body_transaction<T>(
        &self,
        workspace_id: &str,
        subject_id: &str,
        expected: &WorkerSingletonLease,
        publish: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let key = crate::subjektiv::subject_worker_singleton_key(subject_id)
            .map_err(|error| Error::InvalidInput(error.to_string()))?;
        if expected.key != key {
            return Err(Error::WorkspacePermissionDenied(
                "chat requires Subject body ownership".into(),
            ));
        }
        self.with_immediate_transaction(|tx| {
            require_current_worker_singleton_lease(tx, workspace_id, expected)?;
            if current_worker_singleton_owner(tx, workspace_id, &expected.key)?
                .is_none_or(|(_, state)| state.as_deref() == Some("removed"))
            {
                return Err(Error::WorkspacePermissionDenied(
                    "Subject body was released".into(),
                ));
            }
            publish(tx)
        })
    }

    pub(crate) fn complete_worker_create_reservation(
        &self,
        workspace_id: &str,
        worker_id: WorkerId,
    ) -> Result<()> {
        self.with_immediate_transaction(|tx| {
            let runtime: String = tx.query_row("SELECT runtime_id FROM worker_create_reservations WHERE workspace_id=?1 AND worker_id=?2", params![workspace_id, worker_id.to_string()], |row| row.get(0))?;
            crate::plugin_plan::transition_worker_launch_plan(tx, workspace_id, &runtime, &worker_id.to_string(), crate::plugin_plan::PlanPinState::Active)?;
            let changed = tx.execute(
                "UPDATE worker_create_reservations \
                 SET state = 'created', updated_at = ?3 \
                 WHERE workspace_id = ?1 AND worker_id = ?2 AND state IN ('reserved', 'created')",
                params![
                    workspace_id,
                    worker_id.to_string(),
                    chrono::Utc::now().to_rfc3339()
                ],
            )?;
            if changed != 1 {
                return Err(Error::Store(format!(
                    "Worker create reservation {} was not found",
                    worker_id
                )));
            }
            Ok(())
        })
    }

    pub(crate) fn fail_worker_create_reservation(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        worker_id: WorkerId,
        create_fingerprint: &str,
    ) -> Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let reservation = tx
                .query_row(
                    "SELECT runtime_id, create_fingerprint, state \
                     FROM worker_create_reservations \
                     WHERE workspace_id = ?1 AND worker_id = ?2",
                    params![workspace_id, worker_id.to_string()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(|| {
                    Error::Store(format!(
                        "Worker create reservation {} was not found",
                        worker_id
                    ))
                })?;
            if reservation.0 != runtime_id || reservation.1 != create_fingerprint {
                return Err(Error::InvalidInput(format!(
                    "Worker create reservation {} does not match the failed create",
                    worker_id
                )));
            }
            let registry_exists = tx
                .query_row(
                    "SELECT 1 FROM worker_registry \
                     WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3 LIMIT 1",
                    params![workspace_id, runtime_id, worker_id.to_string()],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if registry_exists {
                return Err(Error::InvalidInput(format!(
                    "Worker create reservation {} cannot fail while its registry row exists",
                    worker_id
                )));
            }
            match reservation.2.as_str() {
                "reserved" | "created" => {
                    tx.execute(
                        "UPDATE worker_create_reservations \
                         SET state = 'removed', updated_at = ?3 \
                         WHERE workspace_id = ?1 AND worker_id = ?2 AND state IN ('reserved', 'created')",
                        params![
                            workspace_id,
                            worker_id.to_string(),
                            chrono::Utc::now().to_rfc3339()
                        ],
                    )?;
                }
                "removed" => {}
                state => {
                    return Err(Error::InvalidInput(format!(
                        "Worker create reservation {} cannot fail from state {state}",
                        worker_id
                    )));
                }
            }
            crate::plugin_plan::transition_worker_launch_plan(&tx, workspace_id, &runtime_id, &worker_id.to_string(), crate::plugin_plan::PlanPinState::Released)?;
            let resource_id = worker_resource_id(&RuntimeWorkerRef::new(
                runtime_id,
                worker_id.to_string(),
            ));
            tx.execute(
                "DELETE FROM workspace_resource_keys \
                 WHERE workspace_id = ?1 AND resource_kind = ?2 AND resource_id = ?3",
                params![
                    workspace_id,
                    WorkspaceResourceKind::Worker.as_str(),
                    resource_id
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub(crate) fn release_removed_worker_resource_key(
        &self,
        workspace_id: &str,
        worker_id: WorkerId,
    ) -> Result<bool> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let reservation = tx
                .query_row(
                    "SELECT state, runtime_id FROM worker_create_reservations \
                     WHERE workspace_id = ?1 AND worker_id = ?2",
                    params![workspace_id, worker_id.to_string()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            let Some((reservation_state, runtime_id)) = reservation else {
                tx.commit()?;
                return Ok(false);
            };
            if reservation_state != "removed" {
                return Err(Error::InvalidInput(format!(
                    "Worker resource key {} cannot be released from create reservation state {reservation_state}",
                    worker_id
                )));
            }
            let registry_exists = tx
                .query_row(
                    "SELECT 1 FROM worker_registry \
                     WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3 LIMIT 1",
                    params![workspace_id, runtime_id, worker_id.to_string()],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if registry_exists {
                return Err(Error::InvalidInput(format!(
                    "Worker resource key {} cannot be released while its registry row exists",
                    worker_id
                )));
            }
            crate::plugin_plan::transition_worker_launch_plan(&tx, workspace_id, &runtime_id, &worker_id.to_string(), crate::plugin_plan::PlanPinState::Released)?;
            let resource_id = worker_resource_id(&RuntimeWorkerRef::new(
                runtime_id,
                worker_id.to_string(),
            ));
            let released = tx.execute(
                "DELETE FROM workspace_resource_keys \
                 WHERE workspace_id = ?1 AND resource_kind = ?2 AND resource_id = ?3",
                params![
                    workspace_id,
                    WorkspaceResourceKind::Worker.as_str(),
                    resource_id
                ],
            )? > 0;
            tx.commit()?;
            Ok(released)
        })
    }

    fn materialize_workspace_config(&self, workspace_id: &str, created_at: &str) -> Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if crate::config_source::load_state(&tx, workspace_id)?.is_none() {
                let state = crate::config_source::initial_state()?;
                crate::config_source::insert_materialized_state(
                    &tx,
                    workspace_id,
                    &state,
                    created_at,
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn list_workspace_runtime_bindings(
        &self,
        workspace_id: &str,
        include_revoked: bool,
    ) -> Result<Vec<WorkspaceRuntimeBinding>> {
        validate_identifier("workspace_id", workspace_id)?;
        self.with_conn(|conn| {
            let sql = if include_revoked {
                r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                          public_key_fingerprint, binding_id, authentication_mode,
                          created_at, updated_at, revoked_at
                   FROM workspace_runtime_bindings
                   WHERE workspace_id = ?1
                   ORDER BY runtime_id ASC"#
            } else {
                r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                          public_key_fingerprint, binding_id, authentication_mode,
                          created_at, updated_at, revoked_at
                   FROM workspace_runtime_bindings
                   WHERE workspace_id = ?1 AND revoked_at IS NULL
                   ORDER BY runtime_id ASC"#
            };
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(params![workspace_id], read_workspace_runtime_binding)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    pub fn get_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<Option<WorkspaceRuntimeBinding>> {
        validate_identifier("workspace_id", workspace_id)?;
        validate_identifier("runtime_id", runtime_id)?;
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                          public_key_fingerprint, binding_id, authentication_mode,
                          created_at, updated_at, revoked_at
                   FROM workspace_runtime_bindings
                   WHERE workspace_id = ?1 AND runtime_id = ?2"#,
                params![workspace_id, runtime_id],
                read_workspace_runtime_binding,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    pub fn has_other_active_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<bool> {
        validate_identifier("workspace_id", workspace_id)?;
        validate_identifier("runtime_id", runtime_id)?;
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM workspace_runtime_bindings
                    WHERE runtime_id = ?1 AND workspace_id <> ?2 AND revoked_at IS NULL
                )",
                params![runtime_id, workspace_id],
                |row| row.get(0),
            )
            .map_err(Into::into)
        })
    }

    pub fn delete_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<bool> {
        validate_identifier("workspace_id", workspace_id)?;
        validate_identifier("runtime_id", runtime_id)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let revoked_at = tx
                .query_row(
                    "SELECT revoked_at FROM workspace_runtime_bindings WHERE workspace_id = ?1 AND runtime_id = ?2",
                    params![workspace_id, runtime_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?;
            let Some(revoked_at) = revoked_at else {
                tx.commit()?;
                return Ok(false);
            };
            if revoked_at.is_none() {
                return Err(crate::Error::RuntimeBindingConflict(format!(
                    "Runtime binding `{runtime_id}` must be revoked before deletion"
                )));
            }
            let worker_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM worker_registry WHERE workspace_id = ?1 AND runtime_id = ?2",
                params![workspace_id, runtime_id],
                |row| row.get(0),
            )?;
            if worker_count > 0 {
                return Err(crate::Error::RuntimeBindingConflict(format!(
                    "Runtime binding `{runtime_id}` still has {worker_count} registered Worker(s) in Workspace `{workspace_id}`"
                )));
            }
            let workdir_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM workdir_registry WHERE workspace_id = ?1 AND runtime_id = ?2",
                params![workspace_id, runtime_id],
                |row| row.get(0),
            )?;
            if workdir_count > 0 {
                return Err(crate::Error::RuntimeBindingConflict(format!(
                    "Runtime binding `{runtime_id}` still has {workdir_count} registered Workdir(s) in Workspace `{workspace_id}`"
                )));
            }
            tx.execute(
                "DELETE FROM worker_mutation_source_proof_jtis WHERE workspace_id = ?1 AND runtime_id = ?2",
                params![workspace_id, runtime_id],
            )?;
            tx.execute(
                "DELETE FROM workspace_runtime_binding_audit WHERE workspace_id = ?1 AND runtime_id = ?2",
                params![workspace_id, runtime_id],
            )?;
            let deleted = tx.execute(
                "DELETE FROM workspace_runtime_bindings WHERE workspace_id = ?1 AND runtime_id = ?2",
                params![workspace_id, runtime_id],
            )?;
            tx.commit()?;
            Ok(deleted == 1)
        })
    }

    pub fn reserve_runtime_removal(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        operation_id: &str,
        request_fingerprint: &str,
        expected_binding_id: &str,
        config_digest: &str,
    ) -> Result<RuntimeRemovalReservation> {
        validate_identifier("workspace_id", workspace_id)?;
        validate_identifier("runtime_id", runtime_id)?;
        validate_identifier("operation_id", operation_id)?;
        validate_non_empty("request_fingerprint", request_fingerprint)?;
        validate_identifier("expected_binding_id", expected_binding_id)?;
        validate_non_empty("config_digest", config_digest)?;
        if operation_id.len() > 128 || request_fingerprint.len() > 128 {
            return Err(Error::InvalidInput(
                "Runtime removal operation identity is too long".to_string(),
            ));
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(existing) = load_runtime_removal_operation(&tx, operation_id)? {
                if existing.workspace_id != workspace_id
                    || existing.runtime_id != runtime_id
                    || existing.request_fingerprint != request_fingerprint
                    || existing.expected_binding_id != expected_binding_id
                    || existing.config_digest != config_digest
                {
                    return Err(Error::RuntimeBindingConflict(
                        "runtime_removal_operation_id_reused".to_string(),
                    ));
                }
                if existing.state != RuntimeRemovalOperationState::Failed {
                    tx.commit()?;
                    return Ok(RuntimeRemovalReservation {
                        operation: existing,
                        replay: true,
                    });
                }
                runtime_removal_preflight(
                    &tx,
                    workspace_id,
                    runtime_id,
                    expected_binding_id,
                )?;
                let now = chrono::Utc::now().to_rfc3339();
                tx.execute(
                    "UPDATE runtime_removal_operations \
                     SET state = 'pending', failure_category = NULL, updated_at = ?2, \
                         completed_at = NULL \
                     WHERE operation_id = ?1 AND state = 'failed'",
                    params![operation_id, now],
                )?;
                let operation = load_runtime_removal_operation(&tx, operation_id)?.ok_or_else(|| {
                    Error::Store("Runtime removal operation disappeared".to_string())
                })?;
                tx.commit()?;
                return Ok(RuntimeRemovalReservation {
                    operation,
                    replay: true,
                });
            }

            let active_operation_id = tx
                .query_row(
                    "SELECT operation_id FROM runtime_removal_operations \
                     WHERE runtime_id = ?1 AND state IN ('pending', 'cleanup_pending')",
                    params![runtime_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            if active_operation_id.is_some() {
                return Err(Error::RuntimeBindingConflict(
                    "runtime_removal_already_in_progress".to_string(),
                ));
            }
            runtime_removal_preflight(
                &tx,
                workspace_id,
                runtime_id,
                expected_binding_id,
            )?;
            let now = chrono::Utc::now().to_rfc3339();
            tx.execute(
                "INSERT INTO runtime_removal_operations(\
                     operation_id, workspace_id, runtime_id, request_fingerprint, \
                     expected_binding_id, config_digest, state, failure_category, \
                     binding_removed, runtime_registration_removed, created_at, updated_at, completed_at\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', NULL, 0, NULL, ?7, ?7, NULL)",
                params![
                    operation_id,
                    workspace_id,
                    runtime_id,
                    request_fingerprint,
                    expected_binding_id,
                    config_digest,
                    now,
                ],
            )?;
            let operation = load_runtime_removal_operation(&tx, operation_id)?.ok_or_else(|| {
                Error::Store("Runtime removal operation was not persisted".to_string())
            })?;
            tx.commit()?;
            Ok(RuntimeRemovalReservation {
                operation,
                replay: false,
            })
        })
    }

    pub fn get_runtime_removal(
        &self,
        operation_id: &str,
    ) -> Result<Option<RuntimeRemovalOperation>> {
        validate_identifier("operation_id", operation_id)?;
        self.with_conn(|conn| load_runtime_removal_operation(conn, operation_id))
    }

    pub fn mark_runtime_removal_failed(
        &self,
        operation_id: &str,
        failure_category: &str,
    ) -> Result<RuntimeRemovalOperation> {
        validate_identifier("operation_id", operation_id)?;
        validate_non_empty("failure_category", failure_category)?;
        let failure_category = failure_category.chars().take(256).collect::<String>();
        self.with_conn(|conn| {
            let now = chrono::Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE runtime_removal_operations \
                 SET state = 'failed', failure_category = ?2, updated_at = ?3, completed_at = ?3 \
                 WHERE operation_id = ?1 AND state = 'pending'",
                params![operation_id, failure_category, now],
            )?;
            load_runtime_removal_operation(conn, operation_id)?
                .ok_or_else(|| Error::Store("Runtime removal operation not found".to_string()))
        })
    }

    pub fn commit_runtime_binding_removal(
        &self,
        operation_id: &str,
    ) -> Result<RuntimeRemovalOperation> {
        validate_identifier("operation_id", operation_id)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let operation = load_runtime_removal_operation(&tx, operation_id)?
                .ok_or_else(|| Error::Store("Runtime removal operation not found".to_string()))?;
            if matches!(
                operation.state,
                RuntimeRemovalOperationState::CleanupPending
                    | RuntimeRemovalOperationState::Succeeded
            ) {
                tx.commit()?;
                return Ok(operation);
            }
            if operation.state != RuntimeRemovalOperationState::Pending {
                return Err(Error::RuntimeBindingConflict(
                    "runtime_removal_operation_not_pending".to_string(),
                ));
            }
            runtime_removal_preflight(
                &tx,
                &operation.workspace_id,
                &operation.runtime_id,
                &operation.expected_binding_id,
            )?;
            tx.execute(
                "DELETE FROM worker_mutation_source_proof_jtis \
                 WHERE workspace_id = ?1 AND runtime_id = ?2",
                params![operation.workspace_id, operation.runtime_id],
            )?;
            tx.execute(
                "DELETE FROM workspace_runtime_binding_audit \
                 WHERE workspace_id = ?1 AND runtime_id = ?2",
                params![operation.workspace_id, operation.runtime_id],
            )?;
            let removed = tx.execute(
                "DELETE FROM workspace_runtime_bindings \
                 WHERE workspace_id = ?1 AND runtime_id = ?2 AND binding_id = ?3",
                params![
                    operation.workspace_id,
                    operation.runtime_id,
                    &operation.expected_binding_id,
                ],
            )?;
            if removed != 1 {
                return Err(Error::RuntimeBindingIdConflict {
                    expected: Some(operation.expected_binding_id.clone()),
                    actual: None,
                });
            }
            let now = chrono::Utc::now().to_rfc3339();
            tx.execute(
                "UPDATE runtime_removal_operations \
                 SET state = 'cleanup_pending', failure_category = NULL, binding_removed = 1, \
                     updated_at = ?2, completed_at = NULL \
                 WHERE operation_id = ?1 AND state = 'pending'",
                params![operation_id, now],
            )?;
            let operation = load_runtime_removal_operation(&tx, operation_id)?
                .ok_or_else(|| Error::Store("Runtime removal operation disappeared".to_string()))?;
            tx.commit()?;
            Ok(operation)
        })
    }

    pub fn complete_runtime_removal(
        &self,
        operation_id: &str,
        runtime_registration_removed: bool,
    ) -> Result<RuntimeRemovalOperation> {
        validate_identifier("operation_id", operation_id)?;
        self.with_conn(|conn| {
            let now = chrono::Utc::now().to_rfc3339();
            conn.execute(
                "UPDATE runtime_removal_operations \
                 SET state = 'succeeded', runtime_registration_removed = ?2, \
                     failure_category = NULL, updated_at = ?3, completed_at = ?3 \
                 WHERE operation_id = ?1 AND state = 'cleanup_pending'",
                params![operation_id, i64::from(runtime_registration_removed), now],
            )?;
            load_runtime_removal_operation(conn, operation_id)?
                .ok_or_else(|| Error::Store("Runtime removal operation not found".to_string()))
        })
    }

    pub fn list_resumable_runtime_removals(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<RuntimeRemovalOperation>> {
        validate_identifier("workspace_id", workspace_id)?;
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "{RUNTIME_REMOVAL_OPERATION_SELECT} \
                 WHERE workspace_id = ?1 AND state IN ('pending', 'cleanup_pending') \
                 ORDER BY created_at ASC, operation_id ASC"
            ))?;
            stmt.query_map(params![workspace_id], read_runtime_removal_operation)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    pub fn upsert_workspace_runtime_binding(
        &self,
        mut record: WorkspaceRuntimeBinding,
        replace: bool,
    ) -> Result<WorkspaceRuntimeBindingUpsert> {
        validate_identifier("workspace_id", &record.workspace_id)?;
        validate_identifier("runtime_id", &record.runtime_id)?;
        validate_non_empty("runtime display_name", &record.display_name)?;
        validate_runtime_base_url(&record.base_url)?;
        normalize_workspace_runtime_binding_key(&mut record)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = tx
                .query_row(
                    r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                              public_key_fingerprint, binding_id, authentication_mode,
                          created_at, updated_at, revoked_at
                       FROM workspace_runtime_bindings
                       WHERE workspace_id = ?1 AND runtime_id = ?2"#,
                    params![record.workspace_id, record.runtime_id],
                    read_workspace_runtime_binding,
                )
                .optional()?;
            if let Some(existing) = existing {
                let exact_active_match = existing.revoked_at.is_none()
                    && record.revoked_at.is_none()
                    && existing.display_name == record.display_name
                    && existing.base_url == record.base_url
                    && existing.public_key == record.public_key
                    && existing.public_key_fingerprint == record.public_key_fingerprint
                    && existing.authentication_mode == record.authentication_mode;
                if exact_active_match {
                    tx.commit()?;
                    return Ok(WorkspaceRuntimeBindingUpsert::Unchanged);
                }
                if !replace {
                    return Err(Error::RuntimeBindingConflict(format!(
                        "binding {}/{} already exists with different endpoint, pinned key, authentication mode, or administrative revocation; retry with explicit replacement",
                        record.workspace_id, record.runtime_id
                    )));
                }
                tx.execute(
                    r#"UPDATE workspace_runtime_bindings
                       SET display_name = ?3, base_url = ?4, public_key = ?5,
                           public_key_fingerprint = ?6, binding_id = ?10,
                           authentication_mode = ?7, updated_at = ?8, revoked_at = ?9
                       WHERE workspace_id = ?1 AND runtime_id = ?2"#,
                    params![record.workspace_id, record.runtime_id, record.display_name,
                        record.base_url, record.public_key, record.public_key_fingerprint,
                        record.authentication_mode.as_str(), record.updated_at, record.revoked_at,
                        new_runtime_binding_id()],
                )
                .map_err(map_runtime_binding_write_error)?;
                tx.commit()?;
                return Ok(WorkspaceRuntimeBindingUpsert::Replaced);
            }
            tx.execute(
                r#"INSERT INTO workspace_runtime_bindings (
                       workspace_id, runtime_id, display_name, base_url, public_key,
                       public_key_fingerprint, binding_id, authentication_mode,
                       created_at, updated_at, revoked_at
                   ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"#,
                params![record.workspace_id, record.runtime_id, record.display_name,
                    record.base_url, record.public_key, record.public_key_fingerprint,
                    new_runtime_binding_id(), record.authentication_mode.as_str(),
                    record.created_at, record.updated_at, record.revoked_at],
            )
            .map_err(map_runtime_binding_write_error)?;
            tx.commit()?;
            Ok(WorkspaceRuntimeBindingUpsert::Created)
        })
    }

    pub fn revoke_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        revoked_at: &str,
    ) -> Result<bool> {
        validate_identifier("workspace_id", workspace_id)?;
        validate_identifier("runtime_id", runtime_id)?;
        validate_non_empty("revoked_at", revoked_at)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute(
                r#"UPDATE workspace_runtime_bindings
                   SET revoked_at = ?3, updated_at = ?3,
                       binding_id = ?4
                   WHERE workspace_id = ?1 AND runtime_id = ?2 AND revoked_at IS NULL"#,
                params![
                    workspace_id,
                    runtime_id,
                    revoked_at,
                    new_runtime_binding_id()
                ],
            )?;
            tx.commit()?;
            Ok(changed > 0)
        })
    }

    pub fn put_workspace_runtime_binding_key(
        &self,
        record: WorkspaceRuntimeBinding,
        expected_binding_id: Option<&str>,
        actor_account_id: &str,
    ) -> Result<(WorkspaceRuntimeBindingMutation, WorkspaceRuntimeBinding)> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = put_workspace_runtime_binding_key_on_conn(
                &tx,
                record,
                expected_binding_id,
                actor_account_id,
            )?;
            tx.commit()?;
            Ok(result)
        })
    }

    pub fn update_workspace_runtime_binding_metadata(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        display_name: &str,
        base_url: &str,
        updated_at: &str,
    ) -> Result<WorkspaceRuntimeBinding> {
        validate_identifier("workspace_id", workspace_id)?;
        validate_identifier("runtime_id", runtime_id)?;
        validate_non_empty("runtime display_name", display_name)?;
        validate_runtime_base_url(base_url)?;
        validate_non_empty("updated_at", updated_at)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = tx
                .query_row(
                    r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                              public_key_fingerprint, binding_id, authentication_mode,
                          created_at, updated_at, revoked_at
                       FROM workspace_runtime_bindings
                       WHERE workspace_id = ?1 AND runtime_id = ?2"#,
                    params![workspace_id, runtime_id],
                    read_workspace_runtime_binding,
                )
                .optional()?
                .ok_or_else(|| Error::RuntimeBindingNotFound {
                    runtime_id: runtime_id.to_string(),
                })?;
            if existing.display_name == display_name && existing.base_url == base_url {
                tx.commit()?;
                return Ok(existing);
            }
            tx.execute(
                r#"UPDATE workspace_runtime_bindings
                   SET display_name = ?3, base_url = ?4, updated_at = ?5,
                       binding_id = ?6
                   WHERE workspace_id = ?1 AND runtime_id = ?2"#,
                params![
                    workspace_id,
                    runtime_id,
                    display_name,
                    base_url,
                    updated_at,
                    if existing.base_url != base_url {
                        new_runtime_binding_id()
                    } else {
                        existing.binding_id.clone()
                    }
                ],
            )?;
            let updated = tx.query_row(
                r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                          public_key_fingerprint, binding_id, authentication_mode,
                          created_at, updated_at, revoked_at
                   FROM workspace_runtime_bindings
                   WHERE workspace_id = ?1 AND runtime_id = ?2"#,
                params![workspace_id, runtime_id],
                read_workspace_runtime_binding,
            )?;
            tx.commit()?;
            Ok(updated)
        })
    }

    pub fn revoke_workspace_runtime_binding_key(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        expected_binding_id: &str,
        actor_account_id: &str,
        revoked_at: &str,
    ) -> Result<(WorkspaceRuntimeBindingMutation, WorkspaceRuntimeBinding)> {
        validate_identifier("workspace_id", workspace_id)?;
        validate_identifier("runtime_id", runtime_id)?;
        validate_identifier("actor_account_id", actor_account_id)?;
        validate_non_empty("revoked_at", revoked_at)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = tx
                .query_row(
                    r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                              public_key_fingerprint, binding_id, authentication_mode,
                          created_at, updated_at, revoked_at
                       FROM workspace_runtime_bindings
                       WHERE workspace_id = ?1 AND runtime_id = ?2"#,
                    params![workspace_id, runtime_id],
                    read_workspace_runtime_binding,
                )
                .optional()?
                .ok_or_else(|| Error::RuntimeBindingNotFound {
                    runtime_id: runtime_id.to_string(),
                })?;
            if expected_binding_id != existing.binding_id {
                return Err(Error::RuntimeBindingIdConflict {
                    expected: Some(expected_binding_id.to_owned()),
                    actual: Some(existing.binding_id.clone()),
                });
            }
            if existing.revoked_at.is_some() {
                tx.commit()?;
                return Ok((WorkspaceRuntimeBindingMutation::Unchanged, existing));
            }
            let next_binding_id = new_runtime_binding_id();
            tx.execute(
                r#"UPDATE workspace_runtime_bindings
                   SET revoked_at = ?3, updated_at = ?3, binding_id = ?4
                   WHERE workspace_id = ?1 AND runtime_id = ?2"#,
                params![workspace_id, runtime_id, revoked_at, next_binding_id],
            )?;
            insert_workspace_runtime_binding_audit(
                &tx,
                workspace_id,
                runtime_id,
                actor_account_id,
                "revoked",
                Some(&existing.public_key_fingerprint),
                None,
                &next_binding_id,
                revoked_at,
            )?;
            let updated = tx.query_row(
                r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                          public_key_fingerprint, binding_id, authentication_mode,
                          created_at, updated_at, revoked_at
                   FROM workspace_runtime_bindings
                   WHERE workspace_id = ?1 AND runtime_id = ?2"#,
                params![workspace_id, runtime_id],
                read_workspace_runtime_binding,
            )?;
            tx.commit()?;
            Ok((WorkspaceRuntimeBindingMutation::Revoked, updated))
        })
    }

    pub fn list_workspace_runtime_binding_audit(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkspaceRuntimeBindingAuditRecord>> {
        validate_identifier("workspace_id", workspace_id)?;
        validate_identifier("runtime_id", runtime_id)?;
        let limit = limit.clamp(1, 50) as i64;
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                r#"SELECT workspace_id, runtime_id, actor_account_id, action,
                          old_fingerprint, new_fingerprint, binding_id, at
                   FROM workspace_runtime_binding_audit
                   WHERE workspace_id = ?1 AND runtime_id = ?2
                   ORDER BY at DESC, binding_id DESC
                   LIMIT ?3"#,
            )?;
            let rows = stmt.query_map(params![workspace_id, runtime_id, limit], |row| {
                Ok(WorkspaceRuntimeBindingAuditRecord {
                    workspace_id: row.get(0)?,
                    runtime_id: row.get(1)?,
                    actor_account_id: row.get(2)?,
                    action: row.get(3)?,
                    old_fingerprint: row.get(4)?,
                    new_fingerprint: row.get(5)?,
                    binding_id: row.get(6)?,
                    at: row.get(7)?,
                })
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }
}

// The caller owns the transaction so enrollment approval and binding/audit
// mutation commit atomically through the same conflict algorithm.
fn put_workspace_runtime_binding_key_on_conn(
    tx: &Connection,
    mut record: WorkspaceRuntimeBinding,
    expected_binding_id: Option<&str>,
    actor_account_id: &str,
) -> Result<(WorkspaceRuntimeBindingMutation, WorkspaceRuntimeBinding)> {
    validate_identifier("workspace_id", &record.workspace_id)?;
    validate_identifier("runtime_id", &record.runtime_id)?;
    validate_identifier("actor_account_id", actor_account_id)?;
    validate_non_empty("runtime display_name", &record.display_name)?;
    validate_runtime_base_url(&record.base_url)?;
    validate_non_empty("updated_at", &record.updated_at)?;
    normalize_workspace_runtime_binding_key(&mut record)?;
    let existing = tx
        .query_row(
            r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                      public_key_fingerprint, binding_id, authentication_mode,
                  created_at, updated_at, revoked_at
               FROM workspace_runtime_bindings
               WHERE workspace_id = ?1 AND runtime_id = ?2"#,
            params![record.workspace_id, record.runtime_id],
            read_workspace_runtime_binding,
        )
        .optional()?;

    if let Some(existing) = existing {
        if expected_binding_id.is_some_and(|id| id != existing.binding_id) {
            return Err(Error::RuntimeBindingIdConflict {
                expected: expected_binding_id.map(str::to_owned),
                actual: Some(existing.binding_id.clone()),
            });
        }
        if existing.revoked_at.is_none()
            && existing.display_name == record.display_name
            && existing.base_url == record.base_url
            && existing.public_key == record.public_key
            && existing.public_key_fingerprint == record.public_key_fingerprint
            && existing.authentication_mode == record.authentication_mode
        {
            return Ok((WorkspaceRuntimeBindingMutation::Unchanged, existing));
        }
        if expected_binding_id != Some(existing.binding_id.as_str()) {
            return Err(Error::RuntimeBindingIdConflict {
                expected: expected_binding_id.map(str::to_owned),
                actual: Some(existing.binding_id.clone()),
            });
        }
        let fingerprint_owner = tx
            .query_row(
                r#"SELECT runtime_id FROM workspace_runtime_bindings
                   WHERE workspace_id = ?1 AND public_key_fingerprint = ?2
                     AND runtime_id != ?3"#,
                params![
                    record.workspace_id,
                    record.public_key_fingerprint,
                    record.runtime_id
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if fingerprint_owner.is_some() {
            return Err(Error::RuntimeBindingFingerprintConflict {
                fingerprint: record.public_key_fingerprint,
            });
        }
        let action = if existing.revoked_at.is_some() {
            WorkspaceRuntimeBindingMutation::Reactivated
        } else {
            WorkspaceRuntimeBindingMutation::Replaced
        };
        let action_name = match action {
            WorkspaceRuntimeBindingMutation::Reactivated => "reactivated",
            WorkspaceRuntimeBindingMutation::Replaced => "replaced",
            _ => unreachable!("action is selected above"),
        };
        let next_binding_id = new_runtime_binding_id();
        tx.execute(
            r#"UPDATE workspace_runtime_bindings
               SET display_name = ?3, base_url = ?4,
                   public_key = ?5, public_key_fingerprint = ?6,
                   authentication_mode = ?7, binding_id = ?8,
                   updated_at = ?9, revoked_at = NULL
               WHERE workspace_id = ?1 AND runtime_id = ?2"#,
            params![
                record.workspace_id,
                record.runtime_id,
                record.display_name,
                record.base_url,
                record.public_key,
                record.public_key_fingerprint,
                record.authentication_mode.as_str(),
                &next_binding_id,
                record.updated_at
            ],
        )?;
        insert_workspace_runtime_binding_audit(
            tx,
            &record.workspace_id,
            &record.runtime_id,
            actor_account_id,
            action_name,
            Some(&existing.public_key_fingerprint),
            Some(&record.public_key_fingerprint),
            &next_binding_id,
            &record.updated_at,
        )?;
        let updated = tx.query_row(
            r#"SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                      public_key_fingerprint, binding_id, authentication_mode,
                  created_at, updated_at, revoked_at
               FROM workspace_runtime_bindings
               WHERE workspace_id = ?1 AND runtime_id = ?2"#,
            params![record.workspace_id, record.runtime_id],
            read_workspace_runtime_binding,
        )?;
        return Ok((action, updated));
    }

    if expected_binding_id.is_some() {
        return Err(Error::RuntimeBindingIdConflict {
            expected: expected_binding_id.map(str::to_owned),
            actual: None,
        });
    }
    let fingerprint_owner = tx
        .query_row(
            r#"SELECT runtime_id FROM workspace_runtime_bindings
               WHERE workspace_id = ?1 AND public_key_fingerprint = ?2"#,
            params![record.workspace_id, record.public_key_fingerprint],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if fingerprint_owner.is_some() {
        return Err(Error::RuntimeBindingFingerprintConflict {
            fingerprint: record.public_key_fingerprint,
        });
    }
    record.binding_id = new_runtime_binding_id();
    record.revoked_at = None;
    tx.execute(
        r#"INSERT INTO workspace_runtime_bindings (
               workspace_id, runtime_id, display_name, base_url, public_key,
               public_key_fingerprint, binding_id, authentication_mode,
               created_at, updated_at, revoked_at
           ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)"#,
        params![
            record.workspace_id,
            record.runtime_id,
            record.display_name,
            record.base_url,
            record.public_key,
            record.public_key_fingerprint,
            record.binding_id,
            record.authentication_mode.as_str(),
            record.created_at,
            record.updated_at
        ],
    )?;
    insert_workspace_runtime_binding_audit(
        tx,
        &record.workspace_id,
        &record.runtime_id,
        actor_account_id,
        "created",
        None,
        Some(&record.public_key_fingerprint),
        &record.binding_id,
        &record.updated_at,
    )?;
    Ok((WorkspaceRuntimeBindingMutation::Created, record))
}

fn insert_workspace_runtime_binding_audit(
    tx: &Connection,
    workspace_id: &str,
    runtime_id: &str,
    actor_account_id: &str,
    action: &str,
    old_fingerprint: Option<&str>,
    new_fingerprint: Option<&str>,
    binding_id: &str,
    at: &str,
) -> Result<()> {
    tx.execute(
        r#"INSERT INTO workspace_runtime_binding_audit (
               workspace_id, runtime_id, actor_account_id, action,
               old_fingerprint, new_fingerprint, binding_id, at
           ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
        params![
            workspace_id,
            runtime_id,
            actor_account_id,
            action,
            old_fingerprint,
            new_fingerprint,
            binding_id,
            at,
        ],
    )?;
    Ok(())
}

impl SqliteWorkspaceStore {
    fn write_workdir_registry_on(
        conn: &Connection,
        record: &WorkdirRegistryRecord,
        sync_worker_repository: bool,
    ) -> Result<bool> {
        // Cached Worker attachment summaries cannot displace a timed Workdir
        // observation without a strictly newer timestamp. Equal seconds do not
        // establish an order, and an untimed report cannot establish freshness.
        let changed = conn.execute(
                r#"INSERT INTO workdir_registry (
                    workspace_id, workdir_id, display_name, source_kind, runtime_id, repository_id,
                    external_grant_id, creation_selector, creation_ref, creation_tree,
                    current_selector, current_ref, current_tree, observed_at_epoch_seconds,
                    materialization_status, cleanliness, created_at, updated_at, workspace_config_grant_id
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
                ON CONFLICT(workspace_id, workdir_id) DO UPDATE SET
                    display_name = excluded.display_name,
                    source_kind = excluded.source_kind,
                    runtime_id = excluded.runtime_id,
                    repository_id = excluded.repository_id,
                    external_grant_id = excluded.external_grant_id,
                    creation_selector = excluded.creation_selector,
                    creation_ref = excluded.creation_ref,
                    creation_tree = excluded.creation_tree,
                    current_selector = excluded.current_selector,
                    current_ref = excluded.current_ref,
                    current_tree = excluded.current_tree,
                    observed_at_epoch_seconds = excluded.observed_at_epoch_seconds,
                    materialization_status = excluded.materialization_status,
                    cleanliness = excluded.cleanliness,
                    updated_at = excluded.updated_at, workspace_config_grant_id = excluded.workspace_config_grant_id
                    WHERE (workdir_registry.source_kind != 'workspace_config' OR (excluded.source_kind = 'workspace_config' AND workdir_registry.workspace_config_grant_id = excluded.workspace_config_grant_id))
                      AND (NOT ?20 OR (workdir_registry.source_kind = 'repository'
                          AND workdir_registry.runtime_id = excluded.runtime_id
                          AND workdir_registry.repository_id = excluded.repository_id
                          AND (workdir_registry.observed_at_epoch_seconds IS NULL
                               OR excluded.observed_at_epoch_seconds > workdir_registry.observed_at_epoch_seconds)))"#,
                params![
                    record.workspace_id,
                    record.workdir_id,
                    record.display_name,
                    match &record.source { WorkdirRegistrySource::Repository { .. } => "repository", WorkdirRegistrySource::ExternalGrant { .. } => "external_grant", WorkdirRegistrySource::WorkspaceConfig { .. } => "workspace_config" },
                    record.source.runtime_id(),
                    record.source.repository_id(),
                    record.source.external_grant_id(),
                    record.creation_selector,
                    record.creation_ref,
                    record.creation_tree,
                    record.current_selector,
                    record.current_ref,
                    record.current_tree,
                    record.observed_at_epoch_seconds.map(|value| value as i64),
                    record.materialization_status,
                    record.cleanliness,
                    record.created_at,
                    record.updated_at,
                    match &record.source { WorkdirRegistrySource::WorkspaceConfig { grant_id } => Some(grant_id.as_str()), _ => None },
                    sync_worker_repository,
                ],
            )?;
        Ok(changed != 0)
    }
}

#[async_trait]
impl ControlPlaneStore for SqliteWorkspaceStore {
    /// Batch display lookup against retained keys only; registry and Runtime access are unrelated.
    fn worker_resource_keys(
        &self,
        workspace_id: &str,
        workers: &std::collections::BTreeSet<RuntimeWorkerRef>,
    ) -> Result<std::collections::BTreeMap<RuntimeWorkerRef, String>> {
        if workers.is_empty() {
            return Ok(Default::default());
        }
        let ids =
            serde_json::to_string(&workers.iter().map(worker_resource_id).collect::<Vec<_>>())
                .map_err(|error| Error::Store(error.to_string()))?;
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT resource_id, resource_key FROM workspace_resource_keys
                 WHERE workspace_id = ?1 AND resource_kind = 'worker'
                 AND resource_id IN (SELECT value FROM json_each(?2))",
            )?;
            let rows = statement.query_map(params![workspace_id, ids], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.map(|row| {
                let (id, key) = row?;
                let worker = parse_worker_resource_id(&id).ok_or_else(|| {
                    Error::Store("Invalid retained Worker resource identity".into())
                })?;
                Ok((worker, key))
            })
            .collect()
        })
    }

    fn workspace_account_has_access(&self, workspace: &str, account: &str) -> Result<bool> {
        self.with_conn(|conn| workspace_members::access(conn, workspace, account))
    }
    fn workspace_account_is_deleting_owner(
        &self,
        workspace: &str,
        account: &str,
        user: &str,
    ) -> Result<bool> {
        self.with_conn(|conn| workspace_members::is_deleting_owner(conn, workspace, account, user))
    }
    fn workspace_members_list(
        &self,
        workspace: &str,
        actor: &str,
        query: &server_api::WorkspaceMemberListQuery,
    ) -> Result<server_api::WorkspaceMemberListResponse> {
        workspace_members::list(self, workspace, actor, query)
    }
    fn workspace_members_add(
        &self,
        workspace: &str,
        actor: &str,
        request: &server_api::WorkspaceMemberAddRequest,
    ) -> Result<server_api::WorkspaceMemberMutationResponse> {
        workspace_members::add(self, workspace, actor, request)
    }
    fn workspace_members_remove(
        &self,
        workspace: &str,
        actor: &str,
        account: &str,
        request: &server_api::WorkspaceMemberRemoveRequest,
    ) -> Result<server_api::WorkspaceMemberMutationResponse> {
        workspace_members::remove(self, workspace, actor, account, request)
    }

    fn plugin_upload(
        &self,
        root: &Path,
        workspace: &str,
        actor: &str,
        bytes: &[u8],
    ) -> Result<server_api::PluginUploadResponse> {
        SqliteWorkspaceStore::plugin_upload(self, root, workspace, actor, bytes)
    }
    fn plugin_install(
        &self,
        workspace: &str,
        actor: &str,
        request: &server_api::PluginInstallRequest,
    ) -> Result<server_api::PluginOperationResponse> {
        SqliteWorkspaceStore::plugin_install(self, workspace, actor, request)
    }
    fn plugin_add_artifact(
        &self,
        workspace: &str,
        actor: &str,
        installation: &str,
        request: &server_api::PluginAddArtifactRequest,
    ) -> Result<server_api::PluginOperationResponse> {
        SqliteWorkspaceStore::plugin_add_artifact(self, workspace, actor, installation, request)
    }
    fn plugin_revoke(
        &self,
        workspace: &str,
        actor: &str,
        installation: &str,
        request: &server_api::PluginRevokeRequest,
    ) -> Result<server_api::PluginOperationResponse> {
        SqliteWorkspaceStore::plugin_revoke(self, workspace, actor, installation, request)
    }
    fn plugin_uninstall(
        &self,
        workspace: &str,
        actor: &str,
        installation: &str,
        request: &server_api::PluginUninstallRequest,
    ) -> Result<server_api::PluginOperationResponse> {
        SqliteWorkspaceStore::plugin_uninstall(self, workspace, actor, installation, request)
    }
    fn plugin_show(
        &self,
        workspace: &str,
        installation: &str,
    ) -> Result<server_api::PluginInstallation> {
        SqliteWorkspaceStore::plugin_show(self, workspace, installation)
    }
    fn plugin_list(
        &self,
        workspace: &str,
        request: &server_api::PluginListRequest,
    ) -> Result<server_api::PluginListResponse> {
        SqliteWorkspaceStore::plugin_list(self, workspace, request)
    }
    fn plugin_operation(
        &self,
        workspace: &str,
        operation: &str,
    ) -> Result<server_api::PluginOperationResponse> {
        SqliteWorkspaceStore::plugin_operation(self, workspace, operation)
    }
    fn plugin_artifact_bytes(
        &self,
        root: &Path,
        workspace: &str,
        installation: &str,
        artifact_digest: &str,
    ) -> Result<Vec<u8>> {
        SqliteWorkspaceStore::plugin_artifact_bytes(
            self,
            root,
            workspace,
            installation,
            artifact_digest,
        )
    }
    fn plugin_gc(&self, root: &Path) -> Result<u64> {
        SqliteWorkspaceStore::plugin_gc(self, root)
    }

    fn db_executor(&self) -> crate::db_executor::DbExecutor {
        self.db_executor.clone()
    }

    async fn schema_version(&self) -> Result<i64> {
        let store = self.clone();

        self.db_executor
            .run(move || store.with_conn(current_schema_version))
            .await
    }

    fn resource_key(
        &self,
        workspace_id: &str,
        kind: WorkspaceResourceKind,
        resource_id: &str,
    ) -> Result<Option<String>> {
        if kind == WorkspaceResourceKind::Worker {
            return Err(Error::InvalidInput(
                "Worker resource keys require a RuntimeWorkerRef".to_string(),
            ));
        }
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT resource_key FROM workspace_resource_keys
                 WHERE workspace_id = ?1 AND resource_kind = ?2 AND resource_id = ?3",
                params![workspace_id, kind.as_str(), resource_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn resolve_resource_reference(
        &self,
        workspace_id: &str,
        kind: WorkspaceResourceKind,
        reference: &str,
    ) -> Result<Option<String>> {
        if kind == WorkspaceResourceKind::Worker {
            return Err(Error::InvalidInput(
                "Worker references require a Runtime-scoped resolver".to_string(),
            ));
        }
        self.with_conn(|conn| {
            if kind == WorkspaceResourceKind::Ticket {
                let ids = ticket::resolve_ticket_identity(conn, workspace_id, reference)?;
                return Ok(match ids.as_slice() { [id] => Some(id.clone()), _ => None });
            }
            if let Some(resource_id) = conn
                .query_row(
                    "SELECT resource_id FROM workspace_resource_keys
                     WHERE workspace_id = ?1 AND resource_kind = ?2 AND resource_key = ?3",
                    params![workspace_id, kind.as_str(), reference],
                    |row| row.get(0),
                )
                .optional()?
            {
                return Ok(Some(resource_id));
            }
            let exists = match kind {
                WorkspaceResourceKind::Ticket => conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM typed_tickets WHERE workspace_id = ?1 AND ticket_id = ?2)",
                    params![workspace_id, reference],
                    |row| row.get::<_, i64>(0),
                )?,
                WorkspaceResourceKind::Objective => conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM ticket_objective_origins WHERE workspace_id = ?1 AND objective_id = ?2)",
                    params![workspace_id, reference],
                    |row| row.get::<_, i64>(0),
                )?,
                WorkspaceResourceKind::Worker => conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM worker_registry WHERE workspace_id = ?1 AND worker_id = ?2)",
                    params![workspace_id, reference],
                    |row| row.get::<_, i64>(0),
                )?,
            };
            Ok((exists != 0).then(|| reference.to_string()))
        })
    }

    fn worker_resource_key(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<String>> {
        let resource_id = worker_resource_id(worker);
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT resource_key FROM workspace_resource_keys
                 WHERE workspace_id = ?1 AND resource_kind = 'worker' AND resource_id = ?2",
                params![workspace_id, resource_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn resolve_worker_resource_reference(
        &self,
        workspace_id: &str,
        reference: &str,
    ) -> Result<Option<RuntimeWorkerRef>> {
        self.with_conn(|conn| {
            if let Some(resource_id) = conn
                .query_row(
                    "SELECT resource_id FROM workspace_resource_keys
                     WHERE workspace_id = ?1 AND resource_kind = 'worker' AND resource_key = ?2",
                    params![workspace_id, reference],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                return parse_worker_resource_id(resource_id.as_str())
                    .map(Some)
                    .ok_or_else(|| {
                        Error::Store(format!(
                            "Worker resource key `{reference}` has an invalid composite resource identity"
                        ))
                    });
            }
            let mut statement = conn.prepare(
                "SELECT runtime_id, worker_id FROM worker_registry
                 WHERE workspace_id = ?1 AND worker_id = ?2
                 ORDER BY runtime_id LIMIT 2",
            )?;
            let identities = statement
                .query_map(params![workspace_id, reference], |row| {
                    Ok(RuntimeWorkerRef::new(
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(match identities.as_slice() {
                [worker] => Some(worker.clone()),
                _ => None,
            })
        })
    }

    async fn upsert_workspace(&self, record: &WorkspaceRecord) -> Result<()> {
        let store = self.clone();
        let record = record.clone();
        self.db_executor
            .run(move || {
                let store = &store;
                let record = &record;
                store.with_conn_mut(|conn| {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    #[cfg(test)]
                    if record.owner_account_id == "owner-account" {
                        // Unrelated store tests use this explicit fixture identity. Keep the
                        // production owner contract strict while giving those fixtures a real
                        // User Account row instead of reviving ownerless Workspace setup.
                        tx.execute(
                            "INSERT OR IGNORE INTO accounts (
                             account_id, kind, handle, display_name, created_at, updated_at
                         ) VALUES (?1, 'user', 'owner-account', 'Owner Account', ?2, ?2)",
                            params![record.owner_account_id.as_str(), record.created_at.as_str()],
                        )?;
                    }
                    let owner_kind = tx
                        .query_row(
                            "SELECT kind FROM accounts WHERE account_id = ?1",
                            params![record.owner_account_id.as_str()],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?;
                    activation::require_active_account(&tx, &record.owner_account_id)?;
                    if owner_kind.as_deref() != Some("user") {
                        return Err(Error::Store(format!(
                            "Workspace owner `{}` must reference an existing User Account",
                            record.owner_account_id
                        )));
                    }
                    let current_owner = tx
                        .query_row(
                            "SELECT owner_account_id FROM workspaces WHERE workspace_id = ?1",
                            params![record.workspace_id.as_str()],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?;
                    if current_owner
                        .as_deref()
                        .is_some_and(|owner| owner != record.owner_account_id)
                    {
                        return Err(Error::Store(format!(
                            "Workspace `{}` owner is immutable through upsert",
                            record.workspace_id
                        )));
                    }
                    tx.execute(
                        r#"INSERT INTO workspaces (
                        workspace_id, owner_account_id, display_name, state, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                    ON CONFLICT(workspace_id) DO UPDATE SET
                        display_name = excluded.display_name,
                        state = excluded.state,
                        updated_at = excluded.updated_at"#,
                        params![
                            record.workspace_id,
                            record.owner_account_id,
                            record.display_name,
                            record.state,
                            record.created_at,
                            record.updated_at,
                        ],
                    )?;
                    tx.execute(
                        r#"INSERT OR IGNORE INTO workspace_signing_identities (
                        workspace_id, key_id, algorithm, public_key, public_key_fingerprint,
                        private_material_ref, state, created_at, provisioned_at, updated_at
                    ) VALUES (
                        ?1, 'WK-' || lower(hex(randomblob(16))), 'ed25519', NULL, NULL,
                        'workspace-signing/' || ?1 || '/ed25519-v1',
                        'pending_provisioning', ?2, NULL, ?3
                    )"#,
                        params![record.workspace_id, record.created_at, record.updated_at],
                    )?;
                    tx.execute("INSERT OR IGNORE INTO subjektiv_memory_settings(workspace_id,language,created_at,updated_at) VALUES(?1,'English',?2,?3)",params![record.workspace_id,record.created_at,record.updated_at])?;
                    tx.commit()?;
                    Ok(())
                })?;
                store.materialize_workspace_config(&record.workspace_id, &record.created_at)
            })
            .await
    }

    async fn get_workspace(&self, workspace_id: &str) -> Result<Option<WorkspaceRecord>> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        self.db_executor.run(move || {
                let store = &store;
            let workspace_id = workspace_id.as_str();
            store.with_conn(|conn| {
                conn.query_row(
                    r#"SELECT workspace_id, owner_account_id, display_name, state, created_at, updated_at
                       FROM workspaces WHERE workspace_id = ?1"#,
                    params![workspace_id],
                    read_workspace_record,
                )
                .optional()
                .map_err(Error::from)
            })
        }).await
    }

    async fn update_workspace_display_name(
        &self,
        workspace_id: &str,
        expected_updated_at: &str,
        display_name: &str,
    ) -> Result<Option<WorkspaceRecord>> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let expected_updated_at = expected_updated_at.to_owned();
        let display_name = display_name.to_owned();
        self.db_executor.run(move || {
                let store = &store;
            let workspace_id = workspace_id.as_str();
            let expected_updated_at = expected_updated_at.as_str();
            let display_name = display_name.as_str();
            validate_identifier("workspace_id", workspace_id)?;
            validate_non_empty("expected_updated_at", expected_updated_at)?;
            validate_non_empty("display_name", display_name)?;
            store.with_conn_mut(|conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let current = tx
                    .query_row(
                        r#"SELECT workspace_id, owner_account_id, display_name, state, created_at, updated_at
                           FROM workspaces WHERE workspace_id = ?1"#,
                        params![workspace_id],
                        read_workspace_record,
                    )
                    .optional()?;
                let Some(current) = current else {
                    tx.commit()?;
                    return Ok(None);
                };
                if current.updated_at != expected_updated_at {
                    tx.commit()?;
                    return Ok(None);
                }
                if current.display_name == display_name {
                    tx.commit()?;
                    return Ok(Some(current));
                }

                let now = chrono::Utc::now();
                let updated_at = chrono::DateTime::parse_from_rfc3339(&current.updated_at)
                    .ok()
                    .map(|previous| previous.with_timezone(&chrono::Utc))
                    .filter(|previous| *previous >= now)
                    .map(|previous| previous + chrono::Duration::nanoseconds(1))
                    .unwrap_or(now)
                    .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
                let changed = tx.execute(
                    r#"UPDATE workspaces
                       SET display_name = ?3, updated_at = ?4
                       WHERE workspace_id = ?1 AND updated_at = ?2"#,
                    params![workspace_id, expected_updated_at, display_name, updated_at],
                )?;
                if changed != 1 {
                    tx.commit()?;
                    return Ok(None);
                }
                let updated = WorkspaceRecord {
                    display_name: display_name.to_string(),
                    updated_at,
                    ..current
                };
                tx.commit()?;
                Ok(Some(updated))
            })
        }).await
    }

    fn create_workspace_bootstrap(
        &self,
        record: &WorkspaceBootstrapRecord,
        signing_identity: &WorkspaceSigningIdentityActivation,
        identity_provisioning_operation_key: &str,
    ) -> Result<WorkspaceBootstrapResult> {
        if let Some(repository) = &record.repository {
            validate_repository_record_identity(repository)?;
            if repository.workspace_id != record.workspace.workspace_id {
                return Err(Error::Store(
                    "Initial Repository does not belong to the Workspace bootstrap".to_string(),
                ));
            }
        }
        if signing_identity.workspace_id != record.workspace.workspace_id {
            return Err(Error::Store(
                "Workspace signing identity does not belong to the Workspace bootstrap".to_string(),
            ));
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let owner_kind = tx
                .query_row(
                    "SELECT kind FROM accounts WHERE account_id = ?1",
                    params![record.workspace.owner_account_id.as_str()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            activation::require_active_account(&tx, &record.workspace.owner_account_id)?;
            if owner_kind.as_deref() != Some("user") {
                return Err(Error::Store(format!(
                    "Workspace owner `{}` must reference an existing User Account",
                    record.workspace.owner_account_id
                )));
            }
            if let Some((fingerprint, workspace_id)) = tx
                .query_row(
                    "SELECT request_fingerprint, workspace_id FROM workspace_create_operations WHERE operation_key = ?1",
                    params![record.operation_key],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?
            {
                if fingerprint != record.request_fingerprint {
                    return Err(Error::WorkspaceConfigConflict(
                        "Workspace create operation key was already used with different input"
                            .to_string(),
                    ));
                }
                let workspace = tx.query_row(
                    r#"SELECT workspace_id, owner_account_id, display_name, state, created_at, updated_at
                       FROM workspaces WHERE workspace_id = ?1"#,
                    params![workspace_id],
                    read_workspace_record,
                )?;
                let repository = if let Some(initial) = &record.repository { tx.query_row(
                    r#"SELECT workspace_id, repository_id, repository_key, kind, provider,
                              source_kind, source_uri, default_ref,
                              source_fingerprint, observed_status, observed_at, created_at, updated_at
                       FROM repositories WHERE workspace_id = ?1 AND repository_key = ?2"#,
                    params![workspace.workspace_id, initial.repository_key],
                    read_repository_record,
                ).optional()? } else { None };
                let persisted_identity = tx.query_row(
                    r#"SELECT workspace_id, key_id, algorithm, public_key,
                              public_key_fingerprint, private_material_ref, state,
                              created_at, provisioned_at, updated_at
                       FROM workspace_signing_identities WHERE workspace_id = ?1"#,
                    params![workspace.workspace_id],
                    read_workspace_signing_identity,
                )?;
                if persisted_identity.workspace_id != signing_identity.workspace_id
                    || persisted_identity.key_id != signing_identity.key_id
                    || persisted_identity.public_key.as_deref()
                        != Some(signing_identity.public_key.as_str())
                    || persisted_identity.public_key_fingerprint.as_deref()
                        != Some(signing_identity.public_key_fingerprint.as_str())
                    || persisted_identity.private_material_ref
                        != signing_identity.private_material_ref

                    || persisted_identity.state != "active"
                {
                    return Err(Error::Store(
                        "Workspace create replay signing identity does not match persisted authority"
                            .to_string(),
                    ));
                }
                let provisioning_state: Option<String> = tx
                    .query_row(
                        "SELECT state FROM workspace_signing_identity_provisioning_operations WHERE operation_key = ?1",
                        params![identity_provisioning_operation_key],
                        |row| row.get(0),
                    )
                    .optional()?;
                if provisioning_state.as_deref() != Some("completed") {
                    return Err(Error::Store(
                        "Workspace create replay lacks completed signing identity provisioning evidence"
                            .to_string(),
                    ));
                }
                crate::config_source::load_state(&tx, &workspace.workspace_id)?
                    .ok_or_else(|| Error::Store("Workspace config is missing".to_string()))?;
                tx.commit()?;
                return Ok(WorkspaceBootstrapResult {
                    workspace,
                    repository,
                    replayed: true,
                });
            }

            if tx
                .query_row(
                    "SELECT 1 FROM workspaces WHERE workspace_id = ?1",
                    params![record.workspace.workspace_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some()
            {
                return Err(Error::WorkspaceConfigConflict(
                    "Workspace identity already exists".to_string(),
                ));
            } else {
                tx.execute(
                    r#"INSERT INTO workspaces (
                        workspace_id, owner_account_id, display_name, state, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"#,
                    params![
                        record.workspace.workspace_id,
                        record.workspace.owner_account_id,
                        record.workspace.display_name,
                        record.workspace.state,
                        record.workspace.created_at,
                        record.workspace.updated_at,
                    ],
                )?;
                tx.execute("INSERT INTO subjektiv_memory_settings(workspace_id,language,created_at,updated_at) VALUES(?1,'English',?2,?3)",params![record.workspace.workspace_id,record.workspace.created_at,record.workspace.updated_at])?;
                if let Some(repository) = &record.repository {
                tx.execute(
                    r#"INSERT INTO repositories (
                        workspace_id, repository_id, repository_key, kind, provider, uri,
                        source_kind, source_uri, default_ref,
                        source_fingerprint, observed_status, observed_at, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"#,
                    params![
                        repository.workspace_id,
                        repository.repository_id,
                        repository.repository_key,
                        repository.kind,
                        repository.provider,
                        repository.source.uri,
                        repository.source.kind.as_str(),
                        repository.source.uri,
                        repository.default_ref,
                        repository.source_fingerprint,
                        repository.observed_status.as_str(),
                        repository.observed_at,
                        repository.created_at,
                        repository.updated_at,
                    ],
                )?;
                }
            }
            if crate::config_source::load_state(&tx, &record.workspace.workspace_id)?.is_none() {
                let state = crate::config_source::initial_state()?;
                crate::config_source::insert_materialized_state(
                    &tx,
                    &record.workspace.workspace_id,
                    &state,
                    &record.workspace.created_at,
                )?;
            }
            for resource_kind in ["ticket", "worker"] {
                tx.execute(
                    r#"INSERT OR IGNORE INTO workspace_resource_key_counters (
                        workspace_id, resource_kind, next_sequence
                    ) VALUES (?1, ?2, 1)"#,
                    params![record.workspace.workspace_id, resource_kind],
                )?;
            }
            crate::config_source::load_state(
                &tx,
                &record.workspace.workspace_id,
            )?
            .ok_or_else(|| Error::Store("Workspace config is missing".to_string()))?;
            tx.execute(
                r#"INSERT INTO workspace_signing_identities (
                    workspace_id, key_id, algorithm, public_key, public_key_fingerprint,
                    private_material_ref, state, created_at, provisioned_at, updated_at
                ) VALUES (?1, ?2, 'ed25519', ?3, ?4, ?5, 'active', ?6, ?7, ?7)"#,
                params![
                    signing_identity.workspace_id,
                    signing_identity.key_id,
                    signing_identity.public_key,
                    signing_identity.public_key_fingerprint,
                    signing_identity.private_material_ref,

                    record.workspace.created_at,
                    signing_identity.provisioned_at,
                ],
            )?;
            tx.execute(
                r#"INSERT INTO workspace_signing_identity_audit (
                    event_id, workspace_id, key_id, action,
                    public_key_fingerprint, actor_account_id, created_at
                ) VALUES (?1, ?2, ?3, 'provisioned', ?4, ?5, ?6)"#,
                params![
                    uuid::Uuid::now_v7().to_string(),
                    signing_identity.workspace_id,
                    signing_identity.key_id,

                    signing_identity.public_key_fingerprint,
                    record.workspace.owner_account_id,
                    signing_identity.provisioned_at,
                ],
            )?;
            let completed = tx.execute(
                r#"UPDATE workspace_signing_identity_provisioning_operations
                   SET state = 'completed', completed_at = ?2
                   WHERE operation_key = ?1 AND state = 'pending'
                     AND workspace_id = ?3 AND key_id = ?4
                     AND private_material_ref = ?5"#,
                params![
                    identity_provisioning_operation_key,
                    signing_identity.provisioned_at,
                    signing_identity.workspace_id,
                    signing_identity.key_id,
                    signing_identity.private_material_ref,

                ],
            )?;
            if completed != 1 {
                return Err(Error::Store(
                    "Workspace signing identity provisioning reservation is missing or inconsistent"
                        .to_string(),
                ));
            }
            tx.execute(
                r#"INSERT INTO workspace_create_operations (
                    operation_key, request_fingerprint, workspace_id, created_at
                ) VALUES (?1, ?2, ?3, ?4)"#,
                params![
                    record.operation_key,
                    record.request_fingerprint,
                    record.workspace.workspace_id,
                    record.workspace.created_at,
                ],
            )?;
            tx.commit()?;
            Ok(WorkspaceBootstrapResult {
                workspace: record.workspace.clone(),
                repository: record.repository.clone(),
                replayed: false,
            })
        })
    }

    fn reserve_workspace_signing_identity_provisioning(
        &self,
        operation: &WorkspaceSigningIdentityProvisioningOperation,
    ) -> Result<WorkspaceSigningIdentityProvisioningOperation> {
        for (label, value) in [
            ("operation_key", operation.operation_key.as_str()),
            (
                "request_fingerprint",
                operation.request_fingerprint.as_str(),
            ),
            ("workspace_id", operation.workspace_id.as_str()),
            ("key_id", operation.key_id.as_str()),
            (
                "private_material_ref",
                operation.private_material_ref.as_str(),
            ),
            ("actor_account_id", operation.actor_account_id.as_str()),
        ] {
            validate_non_empty(label, value)?;
        }
        if !matches!(
            operation.operation_kind.as_str(),
            "workspace_create" | "existing_workspace"
        ) {
            return Err(Error::Store(
                "Workspace signing identity provisioning reservation is invalid".to_string(),
            ));
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(existing) = tx
                .query_row(
                    r#"SELECT operation_key, request_fingerprint, operation_kind, workspace_id,
                              key_id, private_material_ref, actor_account_id, state,
                              created_at, completed_at
                       FROM workspace_signing_identity_provisioning_operations
                       WHERE operation_key = ?1"#,
                    params![operation.operation_key],
                    read_workspace_signing_identity_provisioning_operation,
                )
                .optional()?
            {
                if existing.request_fingerprint != operation.request_fingerprint
                    || existing.operation_kind != operation.operation_kind
                {
                    return Err(Error::WorkspaceConfigConflict(
                        "Workspace signing identity operation key was already used with different input"
                            .to_string(),
                    ));
                }
                tx.commit()?;
                return Ok(existing);
            }
            tx.execute(
                r#"INSERT INTO workspace_signing_identity_provisioning_operations (
                    operation_key, request_fingerprint, operation_kind, workspace_id,
                    key_id, private_material_ref, actor_account_id, state,
                    created_at, completed_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, NULL)"#,
                params![
                    operation.operation_key,
                    operation.request_fingerprint,
                    operation.operation_kind,
                    operation.workspace_id,
                    operation.key_id,
                    operation.private_material_ref,

                    operation.actor_account_id,
                    operation.created_at,
                ],
            )
            .map_err(|error| {
                if matches!(error, rusqlite::Error::SqliteFailure(_, _)) {
                    Error::WorkspaceConfigConflict(
                        "Workspace already has a signing identity provisioning operation"
                            .to_string(),
                    )
                } else {
                    Error::from(error)
                }
            })?;
            tx.commit()?;
            Ok(operation.clone())
        })
    }

    fn get_workspace_signing_identity(
        &self,
        workspace_id: &str,
    ) -> Result<Option<WorkspaceSigningIdentityRecord>> {
        validate_identifier("workspace_id", workspace_id)?;
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT workspace_id, key_id, algorithm, public_key,
                          public_key_fingerprint, private_material_ref, state,
                          created_at, provisioned_at, updated_at
                   FROM workspace_signing_identities WHERE workspace_id = ?1"#,
                params![workspace_id],
                read_workspace_signing_identity,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn activate_workspace_signing_identity(
        &self,
        activation: &WorkspaceSigningIdentityActivation,
        identity_provisioning_operation_key: &str,
        actor_account_id: &str,
    ) -> Result<WorkspaceSigningIdentityRecord> {
        validate_identifier("workspace_id", &activation.workspace_id)?;
        validate_non_empty(
            "identity_provisioning_operation_key",
            identity_provisioning_operation_key,
        )?;
        validate_identifier("actor_account_id", actor_account_id)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let operation = tx
                .query_row(
                    r#"SELECT operation_key, request_fingerprint, operation_kind, workspace_id,
                              key_id, private_material_ref, actor_account_id, state,
                              created_at, completed_at
                       FROM workspace_signing_identity_provisioning_operations
                       WHERE operation_key = ?1"#,
                    params![identity_provisioning_operation_key],
                    read_workspace_signing_identity_provisioning_operation,
                )
                .optional()?
                .ok_or_else(|| {
                    Error::Store(
                        "Workspace signing identity provisioning operation is missing".to_string(),
                    )
                })?;
            if operation.workspace_id != activation.workspace_id
                || operation.key_id != activation.key_id
                || operation.private_material_ref != activation.private_material_ref
                || operation.actor_account_id != actor_account_id
            {
                return Err(Error::Store(
                    "Workspace signing identity provisioning operation is inconsistent".to_string(),
                ));
            }
            let existing = tx.query_row(
                r#"SELECT workspace_id, key_id, algorithm, public_key,
                          public_key_fingerprint, private_material_ref, state,
                          created_at, provisioned_at, updated_at
                   FROM workspace_signing_identities WHERE workspace_id = ?1"#,
                params![activation.workspace_id],
                read_workspace_signing_identity,
            )?;
            if existing.key_id != activation.key_id
                || existing.private_material_ref != activation.private_material_ref
            {
                return Err(Error::Store(
                    "Workspace signing identity activation does not match persisted metadata"
                        .to_string(),
                ));
            }
            if existing.state == "active" {
                if existing.public_key.as_deref() != Some(activation.public_key.as_str())
                    || existing.public_key_fingerprint.as_deref()
                        != Some(activation.public_key_fingerprint.as_str())
                {
                    return Err(Error::Store(
                        "Workspace signing identity replay does not match active authority"
                            .to_string(),
                    ));
                }
                tx.execute(
                    r#"UPDATE workspace_signing_identity_provisioning_operations
                       SET state = 'completed', completed_at = COALESCE(completed_at, ?2)
                       WHERE operation_key = ?1"#,
                    params![
                        identity_provisioning_operation_key,
                        activation.provisioned_at
                    ],
                )?;
                tx.commit()?;
                return Ok(existing);
            }
            if existing.state != "pending_provisioning" {
                return Err(Error::Store(
                    "Workspace signing identity has an unknown lifecycle state".to_string(),
                ));
            }
            tx.execute(
                r#"UPDATE workspace_signing_identities
                   SET public_key = ?2, public_key_fingerprint = ?3, state = 'active',
                       provisioned_at = ?4, updated_at = ?4
                   WHERE workspace_id = ?1 AND state = 'pending_provisioning'"#,
                params![
                    activation.workspace_id,
                    activation.public_key,
                    activation.public_key_fingerprint,
                    activation.provisioned_at,
                ],
            )?;
            tx.execute(
                r#"INSERT INTO workspace_signing_identity_audit (
                    event_id, workspace_id, key_id, action,
                    public_key_fingerprint, actor_account_id, created_at
                ) VALUES (?1, ?2, ?3, 'provisioned', ?4, ?5, ?6)"#,
                params![
                    uuid::Uuid::now_v7().to_string(),
                    activation.workspace_id,
                    activation.key_id,
                    activation.public_key_fingerprint,
                    actor_account_id,
                    activation.provisioned_at,
                ],
            )?;
            tx.execute(
                r#"UPDATE workspace_signing_identity_provisioning_operations
                   SET state = 'completed', completed_at = ?2
                   WHERE operation_key = ?1"#,
                params![
                    identity_provisioning_operation_key,
                    activation.provisioned_at
                ],
            )?;
            let activated = tx.query_row(
                r#"SELECT workspace_id, key_id, algorithm, public_key,
                          public_key_fingerprint, private_material_ref, state,
                          created_at, provisioned_at, updated_at
                   FROM workspace_signing_identities WHERE workspace_id = ?1"#,
                params![activation.workspace_id],
                read_workspace_signing_identity,
            )?;
            tx.commit()?;
            Ok(activated)
        })
    }

    fn workspace_runtime_binding_matches(
        &self,
        expected: &WorkspaceRuntimeBinding,
    ) -> Result<bool> {
        Ok(SqliteWorkspaceStore::get_workspace_runtime_binding(
            self,
            &expected.workspace_id,
            &expected.runtime_id,
        )?
        .is_some_and(|binding| binding == *expected && binding.revoked_at.is_none()))
    }

    async fn get_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<Option<WorkspaceRuntimeBinding>> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let runtime_id = runtime_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                let runtime_id = runtime_id.as_str();
                SqliteWorkspaceStore::get_workspace_runtime_binding(store, workspace_id, runtime_id)
            })
            .await
    }

    async fn list_workspace_runtime_bindings(
        &self,
        workspace_id: &str,
        include_revoked: bool,
    ) -> Result<Vec<WorkspaceRuntimeBinding>> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                SqliteWorkspaceStore::list_workspace_runtime_bindings(
                    store,
                    workspace_id,
                    include_revoked,
                )
            })
            .await
    }

    async fn has_other_active_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<bool> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let runtime_id = runtime_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                let runtime_id = runtime_id.as_str();
                SqliteWorkspaceStore::has_other_active_workspace_runtime_binding(
                    store,
                    workspace_id,
                    runtime_id,
                )
            })
            .await
    }

    async fn delete_workspace_runtime_binding(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<bool> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let runtime_id = runtime_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                let runtime_id = runtime_id.as_str();
                SqliteWorkspaceStore::delete_workspace_runtime_binding(
                    store,
                    workspace_id,
                    runtime_id,
                )
            })
            .await
    }

    async fn reserve_runtime_removal(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        operation_id: &str,
        request_fingerprint: &str,
        expected_binding_id: &str,
        config_digest: &str,
    ) -> Result<RuntimeRemovalReservation> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let runtime_id = runtime_id.to_owned();
        let operation_id = operation_id.to_owned();
        let request_fingerprint = request_fingerprint.to_owned();
        let expected_binding_id = expected_binding_id.to_owned();
        let config_digest = config_digest.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                let runtime_id = runtime_id.as_str();
                let operation_id = operation_id.as_str();
                let request_fingerprint = request_fingerprint.as_str();
                let expected_binding_id = expected_binding_id.as_str();
                let config_digest = config_digest.as_str();
                SqliteWorkspaceStore::reserve_runtime_removal(
                    store,
                    workspace_id,
                    runtime_id,
                    operation_id,
                    request_fingerprint,
                    expected_binding_id,
                    config_digest,
                )
            })
            .await
    }

    async fn get_runtime_removal(
        &self,
        operation_id: &str,
    ) -> Result<Option<RuntimeRemovalOperation>> {
        let store = self.clone();
        let operation_id = operation_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let operation_id = operation_id.as_str();
                SqliteWorkspaceStore::get_runtime_removal(store, operation_id)
            })
            .await
    }

    async fn mark_runtime_removal_failed(
        &self,
        operation_id: &str,
        failure_category: &str,
    ) -> Result<RuntimeRemovalOperation> {
        let store = self.clone();
        let operation_id = operation_id.to_owned();
        let failure_category = failure_category.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let operation_id = operation_id.as_str();
                let failure_category = failure_category.as_str();
                SqliteWorkspaceStore::mark_runtime_removal_failed(
                    store,
                    operation_id,
                    failure_category,
                )
            })
            .await
    }

    async fn commit_runtime_binding_removal(
        &self,
        operation_id: &str,
    ) -> Result<RuntimeRemovalOperation> {
        let store = self.clone();
        let operation_id = operation_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let operation_id = operation_id.as_str();
                SqliteWorkspaceStore::commit_runtime_binding_removal(store, operation_id)
            })
            .await
    }

    async fn complete_runtime_removal(
        &self,
        operation_id: &str,
        runtime_registration_removed: bool,
    ) -> Result<RuntimeRemovalOperation> {
        let store = self.clone();
        let operation_id = operation_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let operation_id = operation_id.as_str();
                SqliteWorkspaceStore::complete_runtime_removal(
                    store,
                    operation_id,
                    runtime_registration_removed,
                )
            })
            .await
    }

    async fn list_resumable_runtime_removals(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<RuntimeRemovalOperation>> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                SqliteWorkspaceStore::list_resumable_runtime_removals(store, workspace_id)
            })
            .await
    }

    async fn upsert_workspace_runtime_binding_record(
        &self,
        record: WorkspaceRuntimeBinding,
        replace: bool,
    ) -> Result<WorkspaceRuntimeBindingUpsert> {
        let store = self.clone();

        self.db_executor
            .run(move || {
                let store = &store;
                SqliteWorkspaceStore::upsert_workspace_runtime_binding(store, record, replace)
            })
            .await
    }

    async fn revoke_workspace_runtime_binding_record(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        revoked_at: &str,
    ) -> Result<bool> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let runtime_id = runtime_id.to_owned();
        let revoked_at = revoked_at.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                let runtime_id = runtime_id.as_str();
                let revoked_at = revoked_at.as_str();
                SqliteWorkspaceStore::revoke_workspace_runtime_binding(
                    store,
                    workspace_id,
                    runtime_id,
                    revoked_at,
                )
            })
            .await
    }

    async fn put_workspace_runtime_binding_key(
        &self,
        record: WorkspaceRuntimeBinding,
        expected_binding_id: Option<&str>,
        actor_account_id: &str,
    ) -> Result<(WorkspaceRuntimeBindingMutation, WorkspaceRuntimeBinding)> {
        let store = self.clone();
        let expected_binding_id = expected_binding_id.map(str::to_owned);
        let actor_account_id = actor_account_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let expected_binding_id = expected_binding_id.as_deref();
                let actor_account_id = actor_account_id.as_str();
                SqliteWorkspaceStore::put_workspace_runtime_binding_key(
                    store,
                    record,
                    expected_binding_id,
                    actor_account_id,
                )
            })
            .await
    }

    async fn update_workspace_runtime_binding_metadata(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        display_name: &str,
        base_url: &str,
        updated_at: &str,
    ) -> Result<WorkspaceRuntimeBinding> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let runtime_id = runtime_id.to_owned();
        let display_name = display_name.to_owned();
        let base_url = base_url.to_owned();
        let updated_at = updated_at.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                let runtime_id = runtime_id.as_str();
                let display_name = display_name.as_str();
                let base_url = base_url.as_str();
                let updated_at = updated_at.as_str();
                SqliteWorkspaceStore::update_workspace_runtime_binding_metadata(
                    store,
                    workspace_id,
                    runtime_id,
                    display_name,
                    base_url,
                    updated_at,
                )
            })
            .await
    }

    async fn revoke_workspace_runtime_binding_key(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        expected_binding_id: &str,
        actor_account_id: &str,
        revoked_at: &str,
    ) -> Result<(WorkspaceRuntimeBindingMutation, WorkspaceRuntimeBinding)> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let runtime_id = runtime_id.to_owned();
        let expected_binding_id = expected_binding_id.to_owned();
        let actor_account_id = actor_account_id.to_owned();
        let revoked_at = revoked_at.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                let runtime_id = runtime_id.as_str();
                let expected_binding_id = expected_binding_id.as_str();
                let actor_account_id = actor_account_id.as_str();
                let revoked_at = revoked_at.as_str();
                SqliteWorkspaceStore::revoke_workspace_runtime_binding_key(
                    store,
                    workspace_id,
                    runtime_id,
                    expected_binding_id,
                    actor_account_id,
                    revoked_at,
                )
            })
            .await
    }

    async fn list_workspace_runtime_binding_audit(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkspaceRuntimeBindingAuditRecord>> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let runtime_id = runtime_id.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                let runtime_id = runtime_id.as_str();
                SqliteWorkspaceStore::list_workspace_runtime_binding_audit(
                    store,
                    workspace_id,
                    runtime_id,
                    limit,
                )
            })
            .await
    }

    async fn consume_worker_mutation_source_jti(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        jti: &str,
        expires_at: u64,
        now_seconds: u64,
        consumed_at: &str,
    ) -> Result<bool> {
        let store = self.clone();
        let workspace_id = workspace_id.to_owned();
        let runtime_id = runtime_id.to_owned();
        let jti = jti.to_owned();
        let consumed_at = consumed_at.to_owned();
        self.db_executor
            .run(move || {
                let store = &store;
                let workspace_id = workspace_id.as_str();
                let runtime_id = runtime_id.as_str();
                let jti = jti.as_str();
                let consumed_at = consumed_at.as_str();
                store.with_conn(|conn| {
                    let transaction = conn.unchecked_transaction()?;
                    transaction.execute(
                        "DELETE FROM worker_mutation_source_proof_jtis WHERE expires_at < ?1",
                        params![now_seconds],
                    )?;
                    let inserted = transaction.execute(
                        r#"INSERT OR IGNORE INTO worker_mutation_source_proof_jtis (
                        workspace_id, runtime_id, jti, expires_at, consumed_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5)"#,
                        params![workspace_id, runtime_id, jti, expires_at, consumed_at],
                    )?;
                    transaction.commit()?;
                    Ok(inserted == 1)
                })
            })
            .await
    }

    fn plan_job_cleanup_worker_removal(
        &self,
        request: &crate::retention::WorkerRemovalPlanRequest,
        inventory: &worker_runtime::retention::WorkerRetentionInventory,
    ) -> std::result::Result<
        crate::retention::WorkerRemovalPlan,
        crate::retention::WorkerRetentionError,
    > {
        SqliteWorkspaceStore::plan_job_cleanup_worker_removal(self, request, inventory)
    }

    fn plan_worker_removal(
        &self,
        request: &crate::retention::WorkerRemovalPlanRequest,
        inventory: &worker_runtime::retention::WorkerRetentionInventory,
    ) -> std::result::Result<
        crate::retention::WorkerRemovalPlan,
        crate::retention::WorkerRetentionError,
    > {
        SqliteWorkspaceStore::plan_worker_removal(self, request, inventory)
    }

    fn prepare_worker_removal_execution(
        &self,
        workspace_id: &str,
        plan_id: &str,
        input_fingerprint: &str,
    ) -> std::result::Result<
        crate::retention::PreparedWorkerRemoval,
        crate::retention::WorkerRetentionError,
    > {
        SqliteWorkspaceStore::prepare_worker_removal_execution(
            self,
            workspace_id,
            plan_id,
            input_fingerprint,
        )
    }

    fn recover_worker_removal_plan(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> std::result::Result<
        Option<crate::retention::WorkerRemovalPlan>,
        crate::retention::WorkerRetentionError,
    > {
        SqliteWorkspaceStore::recover_worker_removal_plan(self, workspace_id, worker)
    }

    fn recover_worker_removal_execution(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> std::result::Result<
        Option<crate::retention::PreparedWorkerRemoval>,
        crate::retention::WorkerRetentionError,
    > {
        SqliteWorkspaceStore::recover_worker_removal_execution(self, workspace_id, worker)
    }

    fn list_pending_released_input_handoffs(
        &self,
        workspace_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkerInputHandoffProgress>> {
        SqliteWorkspaceStore::list_pending_released_input_handoffs(self, workspace_id, after, limit)
    }
    fn update_released_input_handoff(
        &self,
        expected: &WorkerInputHandoffProgress,
        status: InputHandoffStatus,
        cause: Option<WorkerInputHandoffCause>,
    ) -> Result<WorkerInputHandoffProgress> {
        SqliteWorkspaceStore::update_released_input_handoff(self, expected, status, cause)
    }
    fn get_worker_input_handoff(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
    ) -> Result<Option<WorkerInputHandoffProgress>> {
        SqliteWorkspaceStore::get_worker_input_handoff(self, prepared)
    }
    fn get_worker_input_handoff_for_plan(
        &self,
        plan: &crate::retention::WorkerRemovalPlan,
    ) -> Result<Option<WorkerInputHandoffProgress>> {
        SqliteWorkspaceStore::get_worker_input_handoff_for_plan(self, plan)
    }
    fn init_worker_input_handoff(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        binding: &WorkerInputHandoffBinding,
    ) -> Result<WorkerInputHandoffProgress> {
        SqliteWorkspaceStore::init_worker_input_handoff(self, prepared, binding)
    }
    fn freeze_worker_input_handoff(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
        members: &[WorkerInputHandoffMember],
    ) -> Result<WorkerInputHandoffProgress> {
        SqliteWorkspaceStore::freeze_worker_input_handoff(self, prepared, expected, members)
    }
    fn update_worker_input_handoff_progress(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
        phase: WorkerInputHandoffPhase,
        cause: Option<WorkerInputHandoffCause>,
    ) -> Result<WorkerInputHandoffProgress> {
        SqliteWorkspaceStore::update_worker_input_handoff_progress(
            self, prepared, expected, phase, cause,
        )
    }
    fn approve_worker_removal_unrecorded_discard(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
    ) -> Result<WorkerInputHandoffProgress> {
        SqliteWorkspaceStore::approve_worker_removal_unrecorded_discard(self, prepared, expected)
    }
    fn list_pending_worker_removal_intents(
        &self,
        workspace_id: &str,
        after_operation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PendingWorkerRemovalIntent>> {
        SqliteWorkspaceStore::list_pending_worker_removal_intents(
            self,
            workspace_id,
            after_operation_id,
            limit,
        )
    }
    fn list_pending_worker_input_handoffs(
        &self,
        workspace_id: &str,
        after_operation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkerInputHandoffProgress>> {
        SqliteWorkspaceStore::list_pending_worker_input_handoffs(
            self,
            workspace_id,
            after_operation_id,
            limit,
        )
    }
    fn fail_worker_removal(
        &self,
        workspace_id: &str,
        operation_id: &str,
        input_fingerprint: &str,
        category: &str,
    ) -> std::result::Result<(), crate::retention::WorkerRetentionError> {
        SqliteWorkspaceStore::fail_worker_removal(
            self,
            workspace_id,
            operation_id,
            input_fingerprint,
            category,
        )
    }

    fn recover_succeeded_worker_removal_catalog(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<WorkerRegistryProjectionCommit> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let succeeded: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_removal_operations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND state='succeeded')",
                params![workspace_id, worker.runtime_id, worker.worker_id],
                |row| row.get(0),
            )?;
            if !succeeded {
                return Err(Error::InvalidInput(
                    "Worker removal operation has not succeeded".to_string(),
                ));
            }
            let commit = commit_worker_catalog_removal(&tx, workspace_id, worker)?;
            tx.commit()?;
            Ok(commit)
        })
    }

    fn commit_worker_removal(
        &self,
        workspace_id: &str,
        operation_id: &str,
        input_fingerprint: &str,
        result: &worker_runtime::retention::WorkerRetentionExecutionResult,
    ) -> std::result::Result<WorkerRemovalCommit, crate::retention::WorkerRetentionError> {
        SqliteWorkspaceStore::commit_worker_removal(
            self,
            workspace_id,
            operation_id,
            input_fingerprint,
            result,
        )
    }

    fn supersede_erased_worker_removal(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        proof: &crate::retention::RuntimeJournalErasureAck,
        inventory: &worker_runtime::retention::WorkerRetentionInventory,
    ) -> std::result::Result<(), crate::retention::WorkerRetentionError> {
        SqliteWorkspaceStore::supersede_erased_worker_removal(self, prepared, proof, inventory)
    }
    fn audit_erased_worker_removal_receipt(
        &self,
        prepared: &crate::retention::PreparedWorkerRemoval,
        proof: &crate::retention::RuntimeJournalErasureAck,
        result: &worker_runtime::retention::WorkerRetentionExecutionResult,
    ) -> std::result::Result<(), crate::retention::WorkerRetentionError> {
        SqliteWorkspaceStore::audit_erased_worker_removal_receipt(self, prepared, proof, result)
    }
    fn commit_erased_worker_removal(
        &self,
        workspace_id: &str,
        prepared: &crate::retention::PreparedWorkerRemoval,
        result: &worker_runtime::retention::WorkerRetentionExecutionResult,
        proof: &crate::retention::RuntimeJournalErasureAck,
    ) -> std::result::Result<WorkerRemovalCommit, crate::retention::WorkerRetentionError> {
        SqliteWorkspaceStore::commit_erased_worker_removal(
            self,
            workspace_id,
            prepared,
            result,
            proof,
        )
    }
    fn commit_retired_archive_receipt(
        &self,
        workspace_id: &str,
        prepared: &crate::retention::PreparedWorkerRemoval,
        result: &worker_runtime::retention::WorkerRetentionExecutionResult,
    ) -> std::result::Result<WorkerRemovalCommit, crate::retention::WorkerRetentionError> {
        SqliteWorkspaceStore::commit_retired_archive_receipt(self, workspace_id, prepared, result)
    }
    fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                r#"SELECT workspace_id, owner_account_id, display_name, state, created_at, updated_at
                   FROM workspaces
                   ORDER BY workspace_id ASC"#,
            )?;
            let rows = stmt.query_map([], read_workspace_record)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    fn upsert_repository(&self, record: &RepositoryRecord) -> Result<()> {
        validate_repository_record_identity(record)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = tx
                .query_row(
                    r#"SELECT workspace_id, repository_id, repository_key, kind, provider,
                              source_kind, source_uri, default_ref,
                              source_fingerprint, observed_status, observed_at, created_at, updated_at
                       FROM repositories
                       WHERE workspace_id = ?1 AND repository_key = ?2"#,
                    params![record.workspace_id, record.repository_key],
                    read_repository_record,
                )
                .optional()?;
            if let Some(existing) = existing {
                if !repository_registration_intent_matches(&existing, record) {
                    return Err(Error::WorkspaceConfigConflict(format!(
                        "Repository key `{}` already exists with different registration intent",
                        record.repository_key
                    )));
                }
                tx.execute(
                    r#"UPDATE repositories
                       SET observed_status = ?3,
                           observed_at = ?4,
                           updated_at = ?5
                       WHERE workspace_id = ?1 AND repository_id = ?2"#,
                    params![
                        record.workspace_id,
                        existing.repository_id,
                        record.observed_status.as_str(),
                        record.observed_at,
                        record.updated_at,
                    ],
                )?;
            } else {
                tx.execute(
                    r#"INSERT INTO repositories (
                        workspace_id, repository_id, repository_key, kind, provider, uri,
                        source_kind, source_uri, default_ref,
                        source_fingerprint, observed_status, observed_at, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"#,
                    params![
                        record.workspace_id,
                        record.repository_id,
                        record.repository_key,
                        record.kind,
                        record.provider,
                        record.source.uri,
                        record.source.kind.as_str(),
                        record.source.uri,
                        record.default_ref,
                        record.source_fingerprint,
                        record.observed_status.as_str(),
                        record.observed_at,
                        record.created_at,
                        record.updated_at,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    fn insert_repository(&self, record: &RepositoryRecord) -> Result<RepositoryInsertOutcome> {
        validate_repository_record_identity(record)?;
        self.with_conn_mut(|conn| {
            let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = transaction
                .query_row(
                    r#"SELECT workspace_id, repository_id, repository_key, kind, provider,
                              source_kind, source_uri, default_ref,
                              source_fingerprint, observed_status, observed_at, created_at, updated_at
                       FROM repositories
                       WHERE workspace_id = ?1 AND repository_key = ?2"#,
                    params![record.workspace_id, record.repository_key],
                    read_repository_record,
                )
                .optional()?;
            if let Some(existing) = existing {
                transaction.commit()?;
                return Ok(RepositoryInsertOutcome::Existing(existing));
            }

            transaction.execute(
                r#"INSERT INTO repositories (
                    workspace_id, repository_id, repository_key, kind, provider, uri,
                    source_kind, source_uri, default_ref,
                    source_fingerprint, observed_status, observed_at, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"#,
                params![
                    record.workspace_id,
                    record.repository_id,
                    record.repository_key,
                    record.kind,
                    record.provider,
                    record.source.uri,
                    record.source.kind.as_str(),
                    record.source.uri,
                    record.default_ref,
                    record.source_fingerprint,
                    record.observed_status.as_str(),
                    record.observed_at,
                    record.created_at,
                    record.updated_at,
                ],
            )?;
            transaction.commit()?;
            Ok(RepositoryInsertOutcome::Created)
        })
    }

    fn get_repository(
        &self,
        workspace_id: &str,
        repository_id: &str,
    ) -> Result<Option<RepositoryRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT workspace_id, repository_id, repository_key, kind, provider,
                          source_kind, source_uri, default_ref,
                          source_fingerprint, observed_status, observed_at, created_at, updated_at
                   FROM repositories
                   WHERE workspace_id = ?1 AND repository_id = ?2"#,
                params![workspace_id, repository_id],
                read_repository_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn get_repository_by_key(
        &self,
        workspace_id: &str,
        repository_key: &str,
    ) -> Result<Option<RepositoryRecord>> {
        self.with_conn(|conn| read_repository_by_key(conn, workspace_id, repository_key))
    }

    fn repository_was_unregistered(
        &self,
        workspace_id: &str,
        repository_key: &str,
    ) -> Result<bool> {
        self.repository_was_unregistered_impl(workspace_id, repository_key)
    }

    fn unregister_repository(
        &self,
        workspace_id: &str,
        repository_key: &str,
        actor_account_id: &str,
        request: &server_api::UnregisterWorkspaceRepositoryRequest,
        now: &str,
    ) -> Result<server_api::UnregisterWorkspaceRepositoryResponse> {
        self.unregister_repository_impl(
            workspace_id,
            repository_key,
            actor_account_id,
            request,
            now,
        )
    }

    fn list_repositories(&self, workspace_id: &str) -> Result<Vec<RepositoryRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                r#"SELECT workspace_id, repository_id, repository_key, kind, provider,
                          source_kind, source_uri, default_ref,
                          source_fingerprint, observed_status, observed_at, created_at, updated_at
                   FROM repositories
                   WHERE workspace_id = ?1
                   ORDER BY repository_key ASC"#,
            )?;
            let rows = stmt.query_map(params![workspace_id], read_repository_record)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    fn put_flow_source_for_kind(
        &self,
        workspace_id: &str,
        source_kind: FlowSourceKind,
        path: &str,
        content: &str,
        now: &str,
    ) -> Result<FlowSourceRecord> {
        if source_kind != FlowSourceKind::Workspace {
            return Err(Error::Store(
                "built-in Flow sources are resource authority and cannot be written to Workspace DB"
                    .to_string(),
            ));
        }
        let name = flow_source_name(path)?;
        let definition = compile_flow_source(content)
            .map_err(crate::flow_source_failure::FlowSourceFailure::InvalidSource)?;
        if definition.name != name {
            return Err(Error::Store(format!(
                "Flow source name {:?} does not match path slug {name:?}",
                definition.name
            )));
        }
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let existing = tx
                .query_row(
                    r#"SELECT workspace_id, flow_id, source_kind, name, path, content,
                              content_digest, created_at, updated_at
                       FROM flow_sources
                       WHERE workspace_id = ?1 AND source_kind = ?2 AND name = ?3"#,
                    params![workspace_id, source_kind.as_str(), name],
                    read_flow_source_record,
                )
                .optional()?;
            if let Some(existing) = existing {
                if existing.content_digest == definition.content_digest {
                    tx.commit()?;
                    return Ok(existing);
                }
                let definition_json = serde_json::to_string(&definition)
                    .map_err(|error| Error::Store(error.to_string()))?;
                tx.execute(
                    r#"INSERT OR IGNORE INTO flow_source_contents (
                           workspace_id, flow_id, content, content_digest,
                           definition_json, created_at
                       ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"#,
                    params![
                        workspace_id,
                        existing.flow_id,
                        content,
                        definition.content_digest,
                        definition_json,
                        now
                    ],
                )?;
                tx.execute(
                    r#"UPDATE flow_sources
                       SET path = ?4, content = ?5, content_digest = ?6,
                           updated_at = ?7
                       WHERE workspace_id = ?1 AND source_kind = ?2 AND name = ?3"#,
                    params![
                        workspace_id,
                        source_kind.as_str(),
                        name,
                        path,
                        content,
                        definition.content_digest,
                        now
                    ],
                )?;
                tx.commit()?;
                return Ok(FlowSourceRecord {
                    path: path.to_string(),
                    content: content.to_string(),
                    content_digest: definition.content_digest,
                    updated_at: now.to_string(),
                    ..existing
                });
            }

            let flow_id = Uuid::now_v7().to_string();
            let definition_json = serde_json::to_string(&definition)
                .map_err(|error| Error::Store(error.to_string()))?;
            tx.execute(
                r#"INSERT INTO flow_sources (
                       workspace_id, flow_id, source_kind, name, path, content,
                       content_digest, created_at, updated_at
                   ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)"#,
                params![
                    workspace_id,
                    flow_id,
                    source_kind.as_str(),
                    name,
                    path,
                    content,
                    definition.content_digest,
                    now
                ],
            )?;
            tx.execute(
                r#"INSERT OR IGNORE INTO flow_source_contents (
                       workspace_id, flow_id, content, content_digest,
                       definition_json, created_at
                   ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)"#,
                params![
                    workspace_id,
                    flow_id,
                    content,
                    definition.content_digest,
                    definition_json,
                    now
                ],
            )?;
            tx.commit()?;
            Ok(FlowSourceRecord {
                workspace_id: workspace_id.to_string(),
                flow_id,
                source_kind,
                name,
                path: path.to_string(),
                content: content.to_string(),
                content_digest: definition.content_digest,
                created_at: now.to_string(),
                updated_at: now.to_string(),
            })
        })
    }

    fn get_flow_source_by_name(
        &self,
        workspace_id: &str,
        source_kind: FlowSourceKind,
        name: &str,
    ) -> Result<Option<FlowSourceRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT workspace_id, flow_id, source_kind, name, path, content,
                          content_digest, created_at, updated_at
                   FROM flow_sources
                   WHERE workspace_id = ?1 AND source_kind = ?2 AND name = ?3"#,
                params![workspace_id, source_kind.as_str(), name],
                read_flow_source_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn list_flow_sources(&self, workspace_id: &str) -> Result<Vec<FlowSourceRecord>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                r#"SELECT workspace_id, flow_id, source_kind, name, path, content,
                          content_digest, created_at, updated_at
                   FROM flow_sources WHERE workspace_id = ?1
                   ORDER BY source_kind ASC, name ASC"#,
            )?;
            let rows = statement.query_map(params![workspace_id], read_flow_source_record)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    fn get_flow_source(
        &self,
        workspace_id: &str,
        flow_id: &str,
    ) -> Result<Option<FlowSourceRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT workspace_id, flow_id, source_kind, name, path, content,
                          content_digest, created_at, updated_at
                   FROM flow_sources WHERE workspace_id = ?1 AND flow_id = ?2"#,
                params![workspace_id, flow_id],
                read_flow_source_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn get_flow_source_content(
        &self,
        workspace_id: &str,
        flow_id: &str,
        content_digest: &str,
    ) -> Result<Option<FlowSourceContentRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT workspace_id, flow_id, content, content_digest,
                          definition_json, created_at
                   FROM flow_source_contents
                   WHERE workspace_id = ?1 AND flow_id = ?2 AND content_digest = ?3"#,
                params![workspace_id, flow_id, content_digest],
                read_flow_source_content_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn upsert_account(&self, record: &AccountRecord) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                r#"INSERT INTO accounts (account_id, kind, handle, display_name, created_at, updated_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                   ON CONFLICT(account_id) DO UPDATE SET
                       handle = excluded.handle,
                       display_name = excluded.display_name,
                       updated_at = excluded.updated_at"#,
                params![record.account_id, record.kind, record.handle, record.display_name, record.created_at, record.updated_at],
            )?;
            Ok(())
        })
    }

    fn get_account(&self, account_id: &str) -> Result<Option<AccountRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                account_select_sql("WHERE account_id = ?1").as_str(),
                params![account_id],
                read_account_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn get_account_by_handle(&self, kind: &str, handle: &str) -> Result<Option<AccountRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                account_select_sql("WHERE kind = ?1 AND handle = ?2").as_str(),
                params![kind, handle],
                read_account_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn upsert_user(&self, record: &UserRecord) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                r#"INSERT INTO users (user_id, account_id, handle, display_name, created_at, updated_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                   ON CONFLICT(user_id) DO UPDATE SET
                       handle = excluded.handle,
                       display_name = excluded.display_name,
                       updated_at = excluded.updated_at"#,
                params![record.user_id, record.account_id, record.handle, record.display_name, record.created_at, record.updated_at],
            )?;
            Ok(())
        })
    }

    fn get_user(&self, user_id: &str) -> Result<Option<UserRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                user_select_sql("WHERE user_id = ?1").as_str(),
                params![user_id],
                read_user_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn get_user_by_handle(&self, handle: &str) -> Result<Option<UserRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                user_select_sql("WHERE handle = ?1").as_str(),
                params![handle],
                read_user_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn any_user(&self) -> Result<Option<UserRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                user_select_sql("ORDER BY created_at ASC LIMIT 1").as_str(),
                [],
                read_user_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn create_provisional_user(
        &self,
        actor: &server_api::RequestActor,
        handle: &str,
    ) -> Result<ActivationCodeIssue> {
        activation::create(self, actor, handle)
    }

    fn reissue_activation_code(
        &self,
        actor: &server_api::RequestActor,
        handle: &str,
    ) -> Result<ActivationCodeIssue> {
        activation::reissue(self, actor, handle)
    }

    fn verify_activation_code(
        &self,
        handle: &str,
        code: &str,
    ) -> Result<PasskeyRegistrationTarget> {
        activation::verify(self, handle, code)
    }

    fn addition_code_status(
        &self,
        user: &UserRecord,
        session_hash: &str,
    ) -> Result<Option<server_api::PasskeyAdditionCodeStatus>> {
        passkey_addition_code::status(self, user, session_hash)
    }
    fn issue_addition_code(
        &self,
        user: &UserRecord,
        session_hash: &str,
        origin: &str,
        rp_id: &str,
    ) -> Result<server_api::PasskeyAdditionCodeResponse> {
        passkey_addition_code::issue(self, user, session_hash, origin, rp_id)
    }
    fn revoke_addition_code(
        &self,
        user: &UserRecord,
        session_hash: &str,
        issuance_id: &str,
    ) -> Result<bool> {
        passkey_addition_code::revoke(self, user, session_hash, issuance_id)
    }
    fn verify_addition_code(
        &self,
        handle: &str,
        code: &str,
        origin: &str,
        rp_id: &str,
    ) -> Result<PasskeyRegistrationTarget> {
        passkey_addition_code::verify(self, handle, code, origin, rp_id)
    }
    fn is_user_pending_activation(&self, user_id: &str) -> Result<bool> {
        self.with_conn(|conn| activation::pending(conn, user_id))
    }

    fn is_hosting_admin(&self, user_id: &str) -> Result<bool> {
        self.with_conn(|conn| {
            if activation::pending(conn, user_id)? {
                return Ok(false);
            }
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM hosting_administrators h JOIN users u ON u.user_id = h.user_id WHERE u.user_id = ?1)",
                [user_id], |row| row.get(0),
            ).map_err(Error::from)
        })
    }

    fn hosting_self_registration_enabled(&self) -> Result<bool> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT self_registration_enabled FROM hosting_settings WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(Error::from)
        })
    }

    fn set_hosting_self_registration_enabled(
        &self,
        actor: &server_api::RequestActor,
        enabled: bool,
    ) -> Result<()> {
        self.with_immediate_transaction(|tx| {
            activation::require_active(tx, &actor.user_id)?;
            let allowed: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM hosting_administrators h JOIN users u ON u.user_id = h.user_id WHERE u.user_id = ?1 AND u.account_id = ?2)",
                params![actor.user_id, actor.account_id], |row| row.get(0),
            )?;
            if !allowed {
                return Err(Error::WorkspacePermissionDenied(
                    "hosting_admin_required: a live hosting administrator is required".into(),
                ));
            }
            if tx.execute(
                "UPDATE hosting_settings SET self_registration_enabled = ?1 WHERE singleton = 1",
                [enabled],
            )? != 1 {
                return Err(Error::Store("hosting settings singleton is missing".into()));
            }
            Ok(())
        })
    }

    fn register_verified_passkey_with_result(
        &self,
        target: &PasskeyRegistrationTarget,
        credential: &PasskeyCredentialRecord,
        addition_challenge_id: Option<&str>,
    ) -> Result<()> {
        self.with_immediate_transaction(|tx| {
            let user = match target {
                PasskeyRegistrationTarget::NewAccount { user } => {
                    let enabled: bool = tx.query_row(
                        "SELECT self_registration_enabled FROM hosting_settings WHERE singleton = 1",
                        [], |row| row.get(0),
                    )?;
                    if !enabled {
                        return Err(Error::WorkspacePermissionDenied(
                            "self_registration_disabled: hosting self-registration is disabled".into(),
                        ));
                    }
                    let occupied: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM accounts WHERE kind = 'user' AND handle = ?1) OR EXISTS(SELECT 1 FROM users WHERE handle = ?1)",
                        params![user.handle], |row| row.get(0),
                    )?;
                    if occupied {
                        return Err(crate::auth::auth_error("auth_handle_exists", "handle is already registered"));
                    }
                    tx.execute(
                        "INSERT INTO accounts (account_id, kind, handle, display_name, created_at, updated_at) VALUES (?1, 'user', ?2, ?3, ?4, ?5)",
                        params![user.account_id, user.handle, user.display_name, user.created_at, user.updated_at],
                    )?;
                    tx.execute(
                        "INSERT INTO users (user_id, account_id, handle, display_name, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![user.user_id, user.account_id, user.handle, user.display_name, user.created_at, user.updated_at],
                    )?;
                    user
                }
                PasskeyRegistrationTarget::Activation { user, issuance_id } => {
                    activation::require_pending_target(tx, user, Some(issuance_id))?;
                    user
                }
                PasskeyRegistrationTarget::AdditionCode { user, issuance_id, target_origin, rp_id } => {
                    passkey_addition_code::require_target(tx,user,issuance_id,target_origin,rp_id)?;
                    user
                }
                PasskeyRegistrationTarget::Addition { user, authentication } => {
                    activation::require_active(tx, &user.user_id)?;
                    let current = tx.query_row(
                        user_select_sql("WHERE user_id = ?1 AND account_id = ?2").as_str(),
                        params![user.user_id, user.account_id], read_user_record,
                    ).optional()?;
                    if current.is_none() {
                        return Err(crate::auth::auth_error("passkey_target_mismatch", "addition target no longer exists"));
                    }
                    let expires_at: Option<Option<String>> = match authentication {
                        PasskeyAuthenticationBinding::BrowserSession(hash) => tx.query_row(
                            "SELECT expires_at FROM browser_sessions WHERE token_hash = ?1 AND user_id = ?2 AND revoked_at IS NULL",
                            params![hash, user.user_id], |row| row.get(0),
                        ).optional()?,
                        PasskeyAuthenticationBinding::ApiToken(hash) => tx.query_row(
                            "SELECT expires_at FROM api_tokens WHERE token_hash = ?1 AND user_id = ?2 AND revoked_at IS NULL",
                            params![hash, user.user_id], |row| row.get(0),
                        ).optional()?,
                    };
                    if !expires_at.is_some_and(|expiry| expiry.as_deref().is_none_or(|value| !crate::auth::is_expired(value))) {
                        return Err(crate::auth::auth_error("auth_required", "addition credential has expired or been revoked"));
                    }
                    user
                }
            };
            if user.user_id != credential.user_id {
                return Err(crate::auth::auth_error("passkey_target_mismatch", "credential does not match enrollment target"));
            }
            tx.execute(
                "INSERT INTO passkey_credentials (credential_id, user_id, public_key_cose, transports_json, sign_count, created_at, last_used_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![credential.credential_id, credential.user_id, credential.public_key_cose, credential.transports_json, credential.sign_count, credential.created_at, credential.last_used_at],
            )?;
            if let Some(challenge_id) = addition_challenge_id {
                let PasskeyRegistrationTarget::Addition { user, authentication } = target else {
                    return Err(crate::auth::auth_error("passkey_target_mismatch", "receipt requires an addition"));
                };
                tx.execute(
                    "INSERT INTO passkey_addition_receipts(challenge_id, credential_id, user_id, authentication_reference) VALUES (?1, ?2, ?3, ?4)",
                    params![challenge_id, credential.credential_id, user.user_id, authentication.reference()],
                )?;
            }
            if let PasskeyRegistrationTarget::AdditionCode { user, issuance_id, .. } = target {
                if tx.execute("DELETE FROM passkey_addition_codes WHERE user_id=?1 AND issuance_id=?2", params![user.user_id,issuance_id])? != 1 {
                    return Err(crate::auth::auth_error("passkey_addition_code_invalid", "addition issuance no longer exists"));
                }
            }
            if let PasskeyRegistrationTarget::Activation { user, issuance_id } = target {
                if tx.execute("DELETE FROM user_activations WHERE user_id=?1 AND issuance_id=?2", params![user.user_id, issuance_id])? != 1 {
                    return Err(crate::auth::auth_error("activation_code_invalid", "activation issuance no longer exists"));
                }
            }
            Ok(())
        })
    }

    fn list_passkey_summaries(&self, user_id: &str) -> Result<Vec<server_api::PasskeySummary>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.key_reference, c.created_at, c.last_used_at, m.normal_login_verified_at
                 FROM passkey_credentials c JOIN passkey_metadata m USING(credential_id)
                 WHERE c.user_id = ?1 ORDER BY c.created_at, m.key_reference",
            )?;
            let rows = stmt.query_map([user_id], read_passkey_summary)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    fn read_passkey_addition_result(
        &self,
        user_id: &str,
        original_authentication_reference: &str,
        challenge_id: &str,
    ) -> Result<Option<server_api::PasskeySummary>> {
        self.with_conn(|conn| {
            // Current authenticated ownership authorizes reading. The original
            // binding reference identifies the saved operation, not the current
            // session: Set-Cookie may have arrived even if its body was lost.
            let result = conn.query_row(
                "SELECT m.key_reference, c.created_at, c.last_used_at, m.normal_login_verified_at, r.authentication_reference
                 FROM passkey_addition_receipts r
                 JOIN passkey_credentials c USING(credential_id)
                 JOIN passkey_metadata m USING(credential_id)
                 WHERE r.challenge_id = ?1 AND r.user_id = ?2 AND c.user_id = ?2",
                params![challenge_id, user_id],
                |row| Ok((read_passkey_summary(row)?, row.get::<_, String>(4)?)),
            ).optional()?;
            match result {
                Some((key, reference)) if reference == original_authentication_reference => Ok(Some(key)),
                Some(_) => Err(crate::auth::auth_error("passkey_result_binding_mismatch", "original operation authentication reference does not match")),
                None => Ok(None),
            }
        })
    }

    fn mark_passkey_normal_login_verified(
        &self,
        credential_id: &str,
        verified_at: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute("UPDATE passkey_metadata SET normal_login_verified_at = ?2 WHERE credential_id = ?1", params![credential_id, verified_at])?;
            Ok(())
        })
    }

    fn upsert_passkey_credential(&self, record: &PasskeyCredentialRecord) -> Result<()> {
        self.with_immediate_transaction(|conn| {
            activation::require_active(conn, &record.user_id)?;
            conn.execute(
                r#"INSERT INTO passkey_credentials (credential_id, user_id, public_key_cose, transports_json, sign_count, created_at, last_used_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                   ON CONFLICT(credential_id) DO UPDATE SET
                       public_key_cose = excluded.public_key_cose,
                       transports_json = excluded.transports_json,
                       sign_count = excluded.sign_count,
                       last_used_at = excluded.last_used_at"#,
                params![record.credential_id, record.user_id, record.public_key_cose, record.transports_json, record.sign_count, record.created_at, record.last_used_at],
            )?;
            Ok(())
        })
    }

    fn get_passkey_credential(
        &self,
        credential_id: &str,
    ) -> Result<Option<PasskeyCredentialRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                passkey_select_sql("WHERE credential_id = ?1").as_str(),
                params![credential_id],
                read_passkey_credential_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn list_passkey_credentials_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<PasskeyCredentialRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                passkey_select_sql("WHERE user_id = ?1 ORDER BY created_at ASC").as_str(),
            )?;
            let rows = stmt.query_map(params![user_id], read_passkey_credential_record)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    fn put_auth_challenge(&self, record: &AuthChallengeRecord) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                r#"INSERT INTO auth_challenges (challenge_id, ceremony, challenge, user_id, rp_id, origin, state_json, expires_at, created_at, consumed_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"#,
                params![record.challenge_id, record.ceremony, record.challenge, record.user_id, record.rp_id, record.origin, record.state_json, record.expires_at, record.created_at, record.consumed_at],
            )?;
            Ok(())
        })
    }

    fn consume_auth_challenge(
        &self,
        challenge: &str,
        ceremony: &str,
        consumed_at: &str,
    ) -> Result<Option<AuthChallengeRecord>> {
        self.with_conn(|conn| {
            let record = conn
                .query_row(
                    auth_challenge_select_sql(
                        "WHERE challenge = ?1 AND ceremony = ?2 AND consumed_at IS NULL",
                    )
                    .as_str(),
                    params![challenge, ceremony],
                    read_auth_challenge_record,
                )
                .optional()?;
            if let Some(record) = record.as_ref() {
                conn.execute(
                    "UPDATE auth_challenges SET consumed_at = ?2 WHERE challenge_id = ?1",
                    params![record.challenge_id, consumed_at],
                )?;
            }
            Ok(record)
        })
    }

    fn consume_auth_challenge_by_id(
        &self,
        challenge_id: &str,
        ceremony: &str,
        consumed_at: &str,
    ) -> Result<Option<AuthChallengeRecord>> {
        self.with_immediate_transaction(|conn| {
            let record = conn
                .query_row(
                    auth_challenge_select_sql(
                        "WHERE challenge_id = ?1 AND ceremony = ?2 AND consumed_at IS NULL",
                    )
                    .as_str(),
                    params![challenge_id, ceremony],
                    read_auth_challenge_record,
                )
                .optional()?;
            if let Some(record) = record.as_ref() {
                conn.execute(
                    "UPDATE auth_challenges SET consumed_at = ?2 WHERE challenge_id = ?1",
                    params![record.challenge_id, consumed_at],
                )?;
            }
            Ok(record)
        })
    }

    fn create_browser_session(&self, record: &BrowserSessionRecord) -> Result<()> {
        self.with_immediate_transaction(|conn| {
            activation::require_active(conn, &record.user_id)?;
            // Retain the real row throughout the non-authenticating recovery window, not
            // forever. Issuance amortizes reclamation without extending marker lifetime or
            // introducing another store/scheduler. Inactive stores do not grow between issues.
            let cutoff = (chrono::Utc::now()
                - chrono::Duration::seconds(crate::auth::SESSION_EXPIRY_GRACE_SECONDS))
                .to_rfc3339();
            conn.execute(
                "DELETE FROM browser_sessions WHERE julianday(expires_at) <= julianday(?1) OR julianday(expires_at) IS NULL",
                params![cutoff],
            )?;
            conn.execute(
                r#"INSERT INTO browser_sessions (session_id, token_hash, user_id, created_at, expires_at, revoked_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6)"#,
                params![record.session_id, record.token_hash, record.user_id, record.created_at, record.expires_at, record.revoked_at],
            )?;
            Ok(())
        })
    }

    fn resolve_browser_session(&self, token_hash: &str) -> Result<Option<BrowserSessionRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                browser_session_select_sql("WHERE token_hash = ?1 AND revoked_at IS NULL AND NOT EXISTS (SELECT 1 FROM user_activations p WHERE p.user_id=browser_sessions.user_id)").as_str(),
                params![token_hash],
                read_browser_session_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn revoke_browser_session(&self, token_hash: &str, revoked_at: &str) -> Result<bool> {
        self.with_conn(|conn| {
            let changed = conn.execute(
                "UPDATE browser_sessions SET revoked_at = ?2 WHERE token_hash = ?1 AND revoked_at IS NULL",
                params![token_hash, revoked_at],
            )?;
            Ok(changed > 0)
        })
    }

    fn create_api_token(&self, record: &ApiTokenRecord) -> Result<()> {
        self.with_immediate_transaction(|conn| {
            activation::require_active(conn, &record.user_id)?;
            conn.execute(
                r#"INSERT INTO api_tokens (token_id, token_hash, user_id, label, created_at, expires_at, revoked_at, last_used_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
                params![record.token_id, record.token_hash, record.user_id, record.label, record.created_at, record.expires_at, record.revoked_at, record.last_used_at],
            )?;
            Ok(())
        })
    }

    fn resolve_api_token(&self, token_hash: &str) -> Result<Option<ApiTokenRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                api_token_select_sql("WHERE token_hash = ?1 AND revoked_at IS NULL AND NOT EXISTS (SELECT 1 FROM user_activations p WHERE p.user_id=api_tokens.user_id)").as_str(),
                params![token_hash],
                read_api_token_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn mark_api_token_used(&self, token_hash: &str, used_at: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE api_tokens SET last_used_at = ?2 WHERE token_hash = ?1",
                params![token_hash, used_at],
            )?;
            Ok(())
        })
    }

    fn try_create_device_login_flow(&self, record: &DeviceLoginFlowRecord) -> Result<bool> {
        self.with_immediate_transaction(|conn| {
            if let Some(user_id) = &record.user_id { activation::require_active(conn, user_id)?; }
            let changed = conn.execute(
                r#"INSERT INTO device_login_flows (device_code, user_code, verification_uri, client_name, user_id, api_token_id, issued_access_token, created_at, expires_at, approved_at, consumed_at)
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                   ON CONFLICT(user_code) DO NOTHING"#,
                params![record.device_code, record.user_code, record.verification_uri, record.client_name, record.user_id, record.api_token_id, record.issued_access_token, record.created_at, record.expires_at, record.approved_at, record.consumed_at],
            )?;
            Ok(changed == 1)
        })
    }

    fn get_device_login_flow_by_user_code(
        &self,
        user_code: &str,
    ) -> Result<Option<DeviceLoginFlowRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                device_login_select_sql("WHERE user_code = ?1").as_str(),
                params![user_code],
                read_device_login_flow_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn get_device_login_flow_by_device_code(
        &self,
        device_code: &str,
    ) -> Result<Option<DeviceLoginFlowRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                device_login_select_sql("WHERE device_code = ?1").as_str(),
                params![device_code],
                read_device_login_flow_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn approve_device_login_flow(
        &self,
        device_code: &str,
        user_id: &str,
        api_token_id: &str,
        issued_access_token: &str,
        approved_at: &str,
    ) -> Result<bool> {
        self.with_immediate_transaction(|conn| {
            activation::require_active(conn, user_id)?;
            let changed = conn.execute(
                r#"UPDATE device_login_flows
                   SET user_id = ?2, api_token_id = ?3, issued_access_token = ?4, approved_at = ?5
                   WHERE device_code = ?1 AND approved_at IS NULL AND consumed_at IS NULL"#,
                params![
                    device_code,
                    user_id,
                    api_token_id,
                    issued_access_token,
                    approved_at
                ],
            )?;
            Ok(changed > 0)
        })
    }

    fn consume_device_login_token(
        &self,
        device_code: &str,
        consumed_at: &str,
    ) -> Result<Option<DeviceLoginFlowRecord>> {
        self.with_immediate_transaction(|conn| {
            let record = conn.query_row(device_login_select_sql("WHERE device_code = ?1 AND approved_at IS NOT NULL AND consumed_at IS NULL AND NOT EXISTS(SELECT 1 FROM user_activations p WHERE p.user_id=device_login_flows.user_id)").as_str(), params![device_code], read_device_login_flow_record).optional()?;
            if record.is_some() {
                conn.execute("UPDATE device_login_flows SET consumed_at = ?2, issued_access_token = NULL WHERE device_code = ?1", params![device_code, consumed_at])?;
            }
            Ok(record)
        })
    }

    fn reserve_backend_job(
        &self,
        workspace_id: &str,
        request: &BackendJobRequest,
        now: &str,
    ) -> Result<BackendJobReservation> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let reservation = reserve_backend_job_in_transaction(&tx, workspace_id, request, now)?;
            tx.commit()?;
            Ok(reservation)
        })
    }

    fn finalize_backend_job(
        &self,
        workspace_id: &str,
        job_id: &str,
        now: &str,
    ) -> Result<BackendJobRecord> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let job = backend_job_finalizing::settle(&tx, workspace_id, job_id, now)?;
            tx.commit()?;
            Ok(job)
        })
    }

    fn reclaim_backend_job_input(
        &self,
        workspace_id: &str,
        job_id: &str,
        expected_input_digest: &str,
        reason: crate::backend_job::JobInputRetirementReason,
    ) -> Result<BackendJobRecord> {
        use crate::backend_job::{JobInputDisposition, JobInputRetirementReason};
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let job = read_backend_job(&tx, workspace_id, job_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job `{job_id}`")))?;
            if job.input_digest != expected_input_digest {
                return Err(Error::InvalidInput("Backend Job input digest mismatch".into()));
            }
            let desired = reason.disposition();
            if job.input_disposition == desired {
                tx.commit()?;
                reclaim_backend_job_input_storage(conn)?;
                return Ok(job);
            }
            if reason == JobInputRetirementReason::Completed {
                subject_deletion_store::require_job_admission(&tx, workspace_id, &job.request)?;
            job.load_executable_request()?;
                let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, &attempt_id(job_id, job.current_attempt))?
                    .ok_or_else(|| Error::Store("Backend Job current attempt missing".into()))?;
                if !matches!(job.state, BackendJobState::Finalizing | BackendJobState::Completed) || attempt.state != BackendJobAttemptState::Completed
                    || job.result.is_none() || backend_job_has_unfinished_execution(&tx, workspace_id, job_id)?
                { return Err(Error::InvalidInput("input reclaim requires known completed result and finished execution".into())); }
            }
            if job.input_disposition != JobInputDisposition::Available
                && reason != JobInputRetirementReason::ExplicitErasure
            { return Err(Error::InvalidInput("retired Backend Job input cannot be restored or reclassified".into())); }
            let mut metadata = job.request.clone();
            metadata.input = serde_json::Value::Null;
            tx.execute("UPDATE backend_jobs SET request_json=?3, input_disposition=?4 WHERE workspace_id=?1 AND job_id=?2", params![workspace_id,job_id,serde_json::to_string(&metadata).map_err(|e| Error::Store(e.to_string()))?,desired.as_str()])?;
            let job = read_backend_job(&tx, workspace_id, job_id)?.ok_or_else(|| Error::Store("retired Backend Job disappeared".into()))?;
            tx.commit()?;
            reclaim_backend_job_input_storage(conn)?;
            Ok(job)
        })
    }

    fn reserve_backend_job_retry(
        &self,
        workspace_id: &str,
        job_id: &str,
        now: &str,
    ) -> Result<BackendJobReservation> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let mut job = read_backend_job(&tx, workspace_id, job_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job `{job_id}`")))?;
            require_journal_job_recording_admission(&tx, workspace_id, &job.request)?;
            subject_deletion_store::require_job_admission(&tx, workspace_id, &job.request)?;
            job.load_executable_request()?;
            let previous_id = attempt_id(job_id, job.current_attempt);
            let previous = read_backend_job_attempt(&tx, workspace_id, job_id, &previous_id)?
                .ok_or_else(|| Error::Store("Backend Job current attempt is missing".to_string()))?;
            if job.state != BackendJobState::Failed || previous.state != BackendJobAttemptState::Failed {
                return Err(Error::InvalidInput(
                    "Backend Job re-evaluation requires a definitively failed current attempt; unknown execution outcomes cannot be retried"
                        .to_string(),
                ));
            }
            if backend_job_has_unfinished_execution(&tx, workspace_id, job_id)? {
                return Err(Error::InvalidInput(
                    "Backend Job retry requires finished execution for every prior attempt".into(),
                ));
            }
            if let Some(key) = job.request.resource_key()
                && let Some(active) = read_active_backend_job_for_resource(&tx, workspace_id, &key)?
                && active.request.job_id != job_id
            {
                return Err(Error::InvalidInput(
                    "Backend Job retry resource is reserved by another Job".into(),
                ));
            }
            if job.current_attempt >= job.request.limits.max_attempts {
                return Err(Error::InvalidInput(format!(
                    "Backend Job `{job_id}` reached its attempt limit"
                )));
            }
            let next = job.current_attempt + 1;
            let next_id = attempt_id(job_id, next);
            let deadline = backend_job_deadline(now, job.request.limits.timeout_seconds)?;
            let changed = tx.execute(
                "UPDATE backend_jobs SET state = 'pending', current_attempt = ?3, result_json = NULL, result_digest = NULL, failure_category = NULL, failure_detail = NULL, failure_cause = NULL, completed_at = NULL, updated_at = ?4 WHERE workspace_id = ?1 AND job_id = ?2 AND current_attempt = ?5",
                params![workspace_id, job_id, next as i64, now, job.current_attempt as i64],
            )?;
            if changed != 1 {
                return Err(Error::Store("Backend Job retry compare-and-set failed".to_string()));
            }
            tx.execute(
                "INSERT INTO backend_job_attempts (workspace_id, job_id, attempt_id, attempt, input_digest, state, deadline_at, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, 'reserved', ?6, ?7, ?7)",
                params![workspace_id, job_id, next_id, next as i64, job.input_digest, deadline, now],
            )?;
            job = read_backend_job(&tx, workspace_id, job_id)?
                .ok_or_else(|| Error::Store("retried Backend Job is missing".to_string()))?;
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, &next_id)?
                .ok_or_else(|| Error::Store("retried Backend Job attempt is missing".to_string()))?;
            tx.commit()?;
            Ok(BackendJobReservation { job, attempt, replayed: false, resource_reused: false })
        })
    }

    fn get_backend_job(
        &self,
        workspace_id: &str,
        job_id: &str,
    ) -> Result<Option<BackendJobRecord>> {
        self.with_conn(|conn| read_backend_job(conn, workspace_id, job_id))
    }

    fn latest_backend_journal_job(
        &self,
        workspace_id: &str,
        journal_id: &str,
    ) -> Result<Option<(BackendJobRecord, BackendJobAttemptRecord)>> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction()?;
            let id: Option<String> = tx
                .query_row(
                    "SELECT job_id FROM backend_jobs WHERE workspace_id=?1 AND resource_key=?2
                 AND json_extract(request_json,'$.grants.subjektiv_journal.journal_id')=?3
                 ORDER BY created_at DESC, job_id DESC LIMIT 1",
                    params![
                        workspace_id,
                        crate::backend_job::journal_serialization_key(journal_id),
                        journal_id
                    ],
                    |row| row.get(0),
                )
                .optional()?;
            let observed = id
                .map(|id| {
                    let job = read_backend_job(&tx, workspace_id, &id)?
                        .ok_or_else(|| Error::Store("Observed Journal Job disappeared".into()))?;
                    let current = read_backend_job_attempt(
                        &tx,
                        workspace_id,
                        &id,
                        &attempt_id(&id, job.current_attempt),
                    )?
                    .ok_or_else(|| Error::Store("Observed Journal attempt missing".into()))?;
                    Ok::<_, Error>((job, current))
                })
                .transpose()?;
            tx.commit()?;
            Ok(observed)
        })
    }

    fn find_active_backend_job_for_resource(
        &self,
        workspace_id: &str,
        resource_key: &str,
    ) -> Result<Option<BackendJobRecord>> {
        self.with_conn(|conn| {
            read_active_backend_job_for_resource(conn, workspace_id, resource_key)
        })
    }

    fn get_active_backend_job_for_worker(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<BackendJobRecord>> {
        self.with_conn(|conn| {
            let id = conn.query_row(
                "SELECT job.job_id FROM backend_jobs job JOIN backend_job_attempts attempt
                 ON attempt.workspace_id = job.workspace_id AND attempt.job_id = job.job_id
                 AND attempt.attempt = job.current_attempt
                 WHERE job.workspace_id = ?1 AND job.state = 'pending' AND job.input_disposition = 'available'
                 AND attempt.state = 'dispatched' AND attempt.runtime_id = ?2 AND attempt.worker_id = ?3
                 AND attempt.runtime_run_id IS NOT NULL",
                params![workspace_id, worker.runtime_id.as_str(), worker.worker_id.as_str()],
                |row| row.get::<_, String>(0),
            ).optional()?;
            id.map(|id| read_backend_job(conn, workspace_id, &id)).transpose().map(Option::flatten)
        })
    }

    fn get_backend_job_attempt(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
    ) -> Result<Option<BackendJobAttemptRecord>> {
        self.with_conn(|conn| read_backend_job_attempt(conn, workspace_id, job_id, attempt_id))
    }

    fn record_backend_job_result_application(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        expected_intent_fingerprint: &str,
        disposition: JobResultApplicationDisposition,
        now: &str,
    ) -> Result<BackendJobResultApplicationReceipt> {
        backend_job_result_application::record(
            self,
            workspace_id,
            expected,
            expected_intent_fingerprint,
            disposition,
            now,
        )
    }

    fn list_backend_job_attempts(
        &self,
        workspace_id: &str,
        job_id: &str,
    ) -> Result<Vec<BackendJobAttemptRecord>> {
        self.with_conn(|conn| backend_job_recovery_store::history(conn, workspace_id, job_id))
    }
    fn record_backend_job_reconciliation_with_cause(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        failure_category: &str,
        failure_detail: &str,
        next_action: &str,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        backend_job_recovery_store::record(
            self,
            workspace_id,
            expected,
            failure_category,
            failure_detail,
            next_action,
            failure_cause,
            now,
        )
    }
    fn probe_backend_job_recovery(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
    ) -> Result<bool> {
        backend_job_recovery_store::probe(self, workspace_id, expected)
    }
    fn record_backend_job_execution_fence(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        controller_evidence: &str,
        host_evidence: &str,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        backend_job_recovery_store::record_fence(
            self,
            workspace_id,
            expected,
            controller_evidence,
            host_evidence,
            now,
        )
    }
    fn has_backend_job_execution_fence(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
    ) -> Result<bool> {
        self.with_conn(|conn| backend_job_recovery_store::has_fence(conn, workspace_id, expected))
    }
    fn reconcile_backend_job_domain_result(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        submission: &BackendJobResultSubmission,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        backend_job_recovery_store::reconcile_domain_result(
            self,
            workspace_id,
            expected,
            submission,
            now,
        )
    }
    fn get_backend_job_reconciliation(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
    ) -> Result<Option<BackendJobReconciliation>> {
        self.with_conn(|conn| conn.query_row("SELECT cause,detail,next_action,updated_at FROM backend_job_reconciliation WHERE workspace_id=?1 AND job_id=?2 AND attempt_id=?3",params![workspace_id,job_id,attempt_id],|row|Ok(BackendJobReconciliation{cause:row.get(0)?,detail:row.get(1)?,next_action:row.get(2)?,updated_at:row.get(3)?})).optional().map_err(Error::from))
    }
    fn claim_backend_job_worker_cleanup_owned(
        &self,
        workspace_id: &str,
        expected_history: &[BackendJobAttemptRecord],
        expected: &BackendJobAttemptRecord,
        now: &str,
    ) -> Result<(BackendJobAttemptRecord, bool)> {
        backend_job_recovery_store::claim_cleanup_owned(
            self,
            workspace_id,
            expected_history,
            expected,
            now,
        )
    }
    fn record_backend_job_cleanup_preflight_failure_with_cause(
        &self,
        workspace_id: &str,
        expected_history: &[BackendJobAttemptRecord],
        expected: &BackendJobAttemptRecord,
        failure_detail: &str,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        backend_job_recovery_store::record_cleanup_preflight_failure(
            self,
            workspace_id,
            expected_history,
            expected,
            failure_detail,
            failure_cause,
            now,
        )
    }
    fn finish_backend_job_worker_cleanup_owned_with_cause(
        &self,
        workspace_id: &str,
        expected_history: &[BackendJobAttemptRecord],
        expected: &BackendJobAttemptRecord,
        state: BackendJobWorkerCleanupState,
        failure_category: Option<&str>,
        failure_detail: Option<&str>,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        if state == BackendJobWorkerCleanupState::Completed {
            self.with_conn(|conn| {
                let tx = conn.unchecked_transaction()?;
                backend_job_recovery_store::require_history(
                    &tx,
                    workspace_id,
                    expected_history,
                    expected,
                )?;
                if !backend_job_recovery_store::has_fence(&tx, workspace_id, expected)? {
                    return Err(Error::RepositoryConflict(
                        "Backend Job cleanup requires the exact execution fence".into(),
                    ));
                }
                tx.commit()?;
                Ok(())
            })?;
        }
        // Fences are immutable. The completion transaction below compares this
        // entire history again before changing cleanup, fencing a concurrent rebind.
        backend_job_recovery_store::finish_cleanup_owned(
            self,
            workspace_id,
            expected_history,
            expected,
            state,
            failure_category,
            failure_detail,
            failure_cause,
            now,
        )
    }
    fn list_recoverable_backend_job_attempts_page(
        &self,
        workspace_id: &str,
        after: Option<&BackendJobRecoveryCursor>,
        limit: usize,
    ) -> Result<Vec<BackendJobAttemptRecord>> {
        self.with_conn(|conn| {
            // A deferred read snapshot keeps identities and records consistent
            // without reserving the writer or changing the last dispatch fact.
            let tx = conn.unchecked_transaction()?;
            let mut statement = tx.prepare(
                "SELECT a.job_id, a.attempt_id FROM backend_job_attempts a JOIN backend_jobs j USING(workspace_id,job_id) WHERE a.workspace_id = ?1 AND (?3 IS NULL OR (a.job_id,a.attempt_id) > (?3,?4)) AND a.attempt=j.current_attempt AND j.input_disposition='available' AND ((a.state IN ('reserved', 'dispatching', 'dispatched') AND j.state='pending') OR (a.state='failed' AND j.state='failed' AND j.failure_category IN ('journal_attempt_fenced','journal_execution_terminated') AND j.current_attempt < json_extract(j.request_json,'$.limits.max_attempts'))) ORDER BY a.job_id, a.attempt_id LIMIT ?2",
            )?;
            // Identities remain stable when earlier owners update state or
            // timestamps. Reading a page never grants allocation/Submit authority.
            let limit = limit.min(usize::from(crate::backend_job::ABSOLUTE_MAX_CONCURRENT_JOBS));
            let identities = statement
                .query_map(
                    params![
                        workspace_id,
                        limit as i64,
                        after.map(|cursor| cursor.job_id.as_str()),
                        after.map(|cursor| cursor.attempt_id.as_str()),
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            let attempts = identities
                .into_iter()
                .map(|(job_id, attempt_id)| {
                    read_backend_job_attempt(&tx, workspace_id, &job_id, &attempt_id)?.ok_or_else(|| {
                        Error::Store("recoverable Backend Job attempt disappeared".to_string())
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            tx.commit()?;
            Ok(attempts)
        })
    }

    fn claim_backend_job_attempt_dispatch(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        now: &str,
    ) -> Result<(BackendJobReservation, bool)> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let job = read_backend_job(&tx, workspace_id, job_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job `{job_id}`")))?;
            subject_deletion_store::require_job_admission(&tx, workspace_id, &job.request)?;
            job.load_executable_request()?;
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job attempt `{attempt_id}`")))?;
            if attempt.state != BackendJobAttemptState::Reserved {
                tx.commit()?;
                return Ok((BackendJobReservation { job, attempt, replayed: true, resource_reused: false }, false));
            }
            require_journal_job_recording_admission(&tx, workspace_id, &job.request)?;
            let active: i64 = tx.query_row(
                "SELECT COUNT(*) FROM backend_job_attempts WHERE workspace_id = ?1 AND state IN ('dispatching', 'dispatched')",
                params![workspace_id],
                |row| row.get(0),
            )?;
            if active >= i64::from(job.request.limits.max_concurrent_jobs) {
                tx.commit()?;
                return Ok((BackendJobReservation { job, attempt, replayed: true, resource_reused: false }, false));
            }
            // Admission already fixed this attempt's deadline. Recovering prepare or
            // waiting for a slot must not extend the same accepted operation's budget.
            let deadline = &attempt.deadline_at;
            let changed = tx.execute(
                "UPDATE backend_job_attempts SET state = 'dispatching', deadline_at = ?4, updated_at = ?5 WHERE workspace_id = ?1 AND job_id = ?2 AND attempt_id = ?3 AND state = 'reserved' AND worker_id IS NULL",
                params![workspace_id, job_id, attempt_id, deadline, now],
            )?;
            if changed != 1 {
                return Err(Error::Store("Backend Job dispatch claim compare-and-set failed".to_string()));
            }
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| Error::Store("claimed Backend Job attempt disappeared".to_string()))?;
            tx.commit()?;
            Ok((BackendJobReservation { job, attempt, replayed: false, resource_reused: false }, true))
        })
    }

    fn list_reserved_backend_job_attempts(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<BackendJobAttemptRecord>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT a.job_id, a.attempt_id FROM backend_job_attempts a JOIN backend_jobs j ON j.workspace_id=a.workspace_id AND j.job_id=a.job_id WHERE a.workspace_id=?1 AND a.state='reserved' AND j.input_disposition='available' ORDER BY a.created_at, a.attempt_id LIMIT ?2",
            )?;
            let identities = statement.query_map(params![workspace_id, limit as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            identities.into_iter().map(|(job_id, attempt_id)| {
                read_backend_job_attempt(conn, workspace_id, &job_id, &attempt_id)?
                    .ok_or_else(|| Error::Store("reserved Backend Job attempt disappeared".to_string()))
            }).collect()
        })
    }

    fn bind_backend_job_attempt_worker(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        worker: &RuntimeWorkerRef,
        runtime_run_id: Option<&str>,
        now: &str,
    ) -> Result<(WorkerRegistryProjectionCommit, bool)> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let job = read_backend_job(&tx, workspace_id, job_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job `{job_id}`")))?;
            subject_deletion_store::require_job_admission(&tx, workspace_id, &job.request)?;
            job.load_executable_request()?;
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job attempt `{attempt_id}`")))?;
            if attempt.attempt != job.current_attempt || attempt.input_digest != job.input_digest {
                return Err(Error::InvalidInput(
                    "Backend Job attempt is stale for the current input digest".to_string(),
                ));
            }
            if let Some(bound) = &attempt.worker {
                let conflicting_run = runtime_run_id
                    .is_some_and(|run_id| attempt.runtime_run_id.as_deref() != Some(run_id));
                if bound != worker || conflicting_run {
                    return Err(Error::InvalidInput(
                        "Backend Job attempt is already bound to different Runtime evidence".to_string(),
                    ));
                }
                let commit = WorkerRegistryProjectionCommit {
                    changes: Vec::new(),
                };
                tx.commit()?;
                return Ok((commit, false));
            }
            if !worker_registry_identity_exists(&tx, workspace_id, worker)? {
                return Err(Error::InvalidInput(
                    "Backend Job Worker must be registered before binding".to_string(),
                ));
            }
            let changed = tx.execute(
                "UPDATE backend_job_attempts SET state = 'dispatched', runtime_id = ?4, worker_id = ?5, runtime_run_id = ?6, dispatched_at = ?7, updated_at = ?7 WHERE workspace_id = ?1 AND job_id = ?2 AND attempt_id = ?3 AND state = 'dispatching' AND worker_id IS NULL",
                params![workspace_id, job_id, attempt_id, worker.runtime_id, worker.worker_id, runtime_run_id, now],
            )?;
            if changed != 1 {
                return Err(Error::InvalidInput(
                    "Backend Job attempt is not available for Worker binding".to_string(),
                ));
            }
            let changed_workers = vec![worker.clone()];
            let changes = worker_catalog_upsert_changes(&tx, workspace_id, &changed_workers)?;
            tx.commit()?;
            Ok((WorkerRegistryProjectionCommit { changes }, true))
        })
    }

    fn bind_backend_job_attempt_runtime_run(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        worker: &RuntimeWorkerRef,
        runtime_run_id: &str,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        if runtime_run_id.is_empty()
            || runtime_run_id.len() > 512
            || runtime_run_id.chars().any(char::is_control)
        {
            return Err(Error::InvalidInput(
                "Backend Job Runtime run identity is invalid".to_string(),
            ));
        }
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let job = read_backend_job(&tx, workspace_id, job_id)?.ok_or_else(|| Error::InvalidInput("Backend Job missing".into()))?;
            subject_deletion_store::require_job_admission(&tx, workspace_id, &job.request)?;
            job.load_executable_request()?;
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| {
                    Error::InvalidInput(format!("unknown Backend Job attempt `{attempt_id}`"))
                })?;
            if attempt.state != BackendJobAttemptState::Dispatched
                || attempt.worker.as_ref() != Some(worker)
            {
                return Err(Error::InvalidInput(
                    "Backend Job Runtime run does not match the dispatched attempt".to_string(),
                ));
            }
            if let Some(existing) = attempt.runtime_run_id.as_deref() {
                if existing != runtime_run_id {
                    return Err(Error::InvalidInput(
                        "Backend Job attempt is already bound to a different Runtime run"
                            .to_string(),
                    ));
                }
                tx.commit()?;
                return Ok(attempt);
            }
            let changed = tx.execute(
                "UPDATE backend_job_attempts SET runtime_run_id = ?4, updated_at = ?5 WHERE workspace_id = ?1 AND job_id = ?2 AND attempt_id = ?3 AND state = 'dispatched' AND runtime_id = ?6 AND worker_id = ?7 AND runtime_run_id IS NULL",
                params![workspace_id, job_id, attempt_id, runtime_run_id, now, worker.runtime_id, worker.worker_id],
            )?;
            if changed != 1 {
                return Err(Error::Store(
                    "Backend Job Runtime run binding compare-and-set failed".to_string(),
                ));
            }
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| {
                    Error::Store("bound Backend Job Runtime run disappeared".to_string())
                })?;
            tx.commit()?;
            Ok(attempt)
        })
    }

    fn accept_backend_job_result(
        &self,
        workspace_id: &str,
        source_worker: &RuntimeWorkerRef,
        submission: &BackendJobResultSubmission,
        now: &str,
    ) -> Result<BackendJobResultAcceptance> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let job = read_backend_job(&tx, workspace_id, &submission.job_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job `{}`", submission.job_id)))?;
            let attempt = read_backend_job_attempt(&tx, workspace_id, &submission.job_id, &submission.attempt_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job attempt `{}`", submission.attempt_id)))?;
            subject_deletion_store::require_job_admission(&tx, workspace_id, &job.request)?;
            let (digest, result_json) = result_digest(&submission.result, job.request.limits.max_result_bytes)?;
            if submission.input_digest != job.input_digest
                || attempt.input_digest != submission.input_digest
                || attempt.attempt != job.current_attempt
            {
                return Err(Error::InvalidInput(
                    "Backend Job result is stale for the current attempt or input digest".to_string(),
                ));
            }
            if attempt.worker.as_ref() != Some(source_worker) {
                return Err(Error::InvalidInput(
                    "Backend Job result source is not the attempt Worker".to_string(),
                ));
            }
            if attempt.runtime_run_id.is_none() {
                return Err(Error::InvalidInput(
                    "Backend Job result source has no fenced Runtime run".to_string(),
                ));
            }
            if attempt.state == BackendJobAttemptState::Completed {
                if attempt.result_digest.as_deref() != Some(digest.as_str()) {
                    return Err(Error::InvalidInput(
                        "Backend Job result replay conflicts with the accepted result".to_string(),
                    ));
                }
                tx.commit()?;
                return Ok(BackendJobResultAcceptance { job, attempt, replayed: true });
            }
            subject_deletion_store::require_job_admission(&tx, workspace_id, &job.request)?;
            job.load_executable_request()?;

            if attempt.state != BackendJobAttemptState::Dispatched || job.state != BackendJobState::Pending {
                return Err(Error::InvalidInput(
                    "Backend Job attempt no longer accepts results".to_string(),
                ));
            }
            let attempt_changed = tx.execute(
                "UPDATE backend_job_attempts SET state = 'completed', result_json = ?4, result_digest = ?5, failure_category = NULL, failure_detail = NULL, failure_cause = NULL, worker_cleanup_state = 'pending', worker_cleanup_failure_category = NULL, worker_cleanup_failure_detail = NULL, worker_cleanup_failure_cause = NULL, worker_cleanup_updated_at = ?6, worker_cleanup_completed_at = NULL, completed_at = ?6, updated_at = ?6 WHERE workspace_id = ?1 AND job_id = ?2 AND attempt_id = ?3 AND state = 'dispatched'",
                params![workspace_id, submission.job_id, submission.attempt_id, result_json, digest, now],
            )?;
            let job_changed = tx.execute(
                "UPDATE backend_jobs SET state = 'finalizing', result_json = ?3, result_digest = ?4, failure_category = NULL, failure_detail = NULL, failure_cause = NULL, completed_at = NULL, updated_at = ?5 WHERE workspace_id = ?1 AND job_id = ?2 AND state = 'pending'",
                params![workspace_id, submission.job_id, result_json, digest, now],
            )?;
            if attempt_changed != 1 || job_changed != 1 {
                return Err(Error::Store("Backend Job result acceptance compare-and-set failed".to_string()));
            }
            let job = read_backend_job(&tx, workspace_id, &submission.job_id)?
                .ok_or_else(|| Error::Store("accepted Backend Job disappeared".to_string()))?;
            let attempt = read_backend_job_attempt(&tx, workspace_id, &submission.job_id, &submission.attempt_id)?
                .ok_or_else(|| Error::Store("accepted Backend Job attempt disappeared".to_string()))?;

            tx.commit()?;
            Ok(BackendJobResultAcceptance { job, attempt, replayed: false })
        })
    }

    fn list_backend_journal_pending_attempts(
        &self,
        workspace_id: &str,
        after_job_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BackendJobAttemptRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT a.job_id,a.attempt_id FROM backend_job_attempts a JOIN backend_jobs j ON j.workspace_id=a.workspace_id AND j.job_id=a.job_id WHERE a.workspace_id=?1 AND a.state='dispatched' AND j.state='pending' AND a.attempt=j.current_attempt AND json_type(j.request_json,'$.grants.subjektiv_journal')='object' AND (?2 IS NULL OR a.job_id>?2) ORDER BY a.job_id LIMIT ?3")?;
            let ids = stmt.query_map(params![workspace_id,after_job_id,limit.clamp(1,100) as i64], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            ids.into_iter().map(|(job,id)| read_backend_job_attempt(conn,workspace_id,&job,&id)?.ok_or_else(|| Error::Store("Journal Pending attempt disappeared".into()))).collect()
        })
    }

    fn list_backend_journal_jobs(
        &self,
        workspace_id: &str,
        session_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BackendJobRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT job_id FROM backend_jobs WHERE workspace_id=?1 AND json_extract(request_json,'$.grants.subjektiv_journal.session_id')=?2 AND (?3 IS NULL OR job_id>?3) ORDER BY job_id LIMIT ?4")?;
            let ids = stmt.query_map(params![workspace_id,session_id,after,limit.clamp(1,100) as i64], |r| r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            ids.iter().map(|id| read_backend_job(conn, workspace_id, id)?.ok_or_else(|| Error::Store("Journal Job disappeared".into()))).collect()
        })
    }

    fn reconcile_backend_journal_attempt(
        &self,
        workspace_id: &str,
        expected: &BackendJobAttemptRecord,
        completion: Option<&BackendJobResultSubmission>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let job = read_backend_job(&tx, workspace_id, &expected.job_id)?.ok_or_else(|| Error::InvalidInput("Journal Job missing".into()))?;
            subject_deletion_store::require_job_admission(&tx, workspace_id, &job.request)?;
            let attempt = read_backend_job_attempt(&tx, workspace_id, &expected.job_id, &expected.attempt_id)?.ok_or_else(|| Error::InvalidInput("Journal attempt missing".into()))?;
            // Full snapshot CAS includes Worker, tracked Run, input and cleanup evidence.
            if &attempt != expected || job.current_attempt != attempt.attempt
                || job.request.grants.subjektiv_journal.is_none()
                || attempt.input_digest != job.input_digest
                || !matches!(job.state, BackendJobState::Pending | BackendJobState::Finalizing | BackendJobState::Completed | BackendJobState::Failed) {
                return Err(Error::InvalidInput("Journal reconciliation binding changed".into()));
            }
            if let Some(submission) = completion {
                if submission.job_id != expected.job_id || submission.attempt_id != expected.attempt_id || submission.input_digest != expected.input_digest {
                    return Err(Error::InvalidInput("Journal completion binding mismatch".into()));
                }
                let (digest, json) = result_digest(&submission.result, job.request.limits.max_result_bytes)?;
                if attempt.state == BackendJobAttemptState::Completed && attempt.result_digest.as_deref() == Some(digest.as_str()) { tx.commit()?; return Ok(attempt); }
                if attempt.state != BackendJobAttemptState::Dispatched || job.state != BackendJobState::Pending {
                    return Err(Error::InvalidInput("Journal completion cannot replace definitive outcome".into()));
                }
                tx.execute("UPDATE backend_job_attempts SET state='completed',result_json=?4,result_digest=?5,failure_category=NULL,failure_detail=NULL,failure_cause=NULL,worker_cleanup_state=COALESCE(worker_cleanup_state,'pending'),worker_cleanup_updated_at=CASE WHEN worker_cleanup_state IS NULL THEN ?6 ELSE worker_cleanup_updated_at END,updated_at=?6,completed_at=?6 WHERE workspace_id=?1 AND job_id=?2 AND attempt_id=?3 AND state='dispatched'",params![workspace_id,expected.job_id,expected.attempt_id,json,digest,now])?;
                tx.execute("UPDATE backend_jobs SET state='finalizing',result_json=?3,result_digest=?4,failure_category=NULL,failure_detail=NULL,failure_cause=NULL,updated_at=?5,completed_at=NULL WHERE workspace_id=?1 AND job_id=?2 AND state='pending'",params![workspace_id,expected.job_id,json,digest,now])?;

            } else {
                if attempt.state == BackendJobAttemptState::Failed && attempt.failure_category.as_deref() == Some("journal_attempt_fenced") { tx.commit()?; return Ok(attempt); }
                if attempt.state != BackendJobAttemptState::Dispatched || job.state != BackendJobState::Pending
                    || attempt.worker_cleanup_state != Some(BackendJobWorkerCleanupState::Completed)
                    || attempt.worker_cleanup_completed_at.is_none() {
                    return Err(Error::InvalidInput("partial Journal Pending requires completed canonical cleanup fence".into()));
                }
                let purged = if let Some(worker) = &attempt.worker {
                    tx.query_row("SELECT EXISTS(SELECT 1 FROM worker_removal_operations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND state='succeeded' AND session_disposition='purge')",params![workspace_id,worker.runtime_id,worker.worker_id],|r|r.get::<_,bool>(0))?
                } else { false };
                if !purged { return Err(Error::InvalidInput("partial Journal Pending has no committed stop/Purge removal receipt".into())); }
                let cause = crate::backend_job::BackgroundJobCause::JournalAttemptFenced.storage()
                    .map_err(|_| Error::Store("Journal failure evidence projection unavailable".into()))?;
                tx.execute("UPDATE backend_job_attempts SET state='failed',failure_category='journal_attempt_fenced',failure_detail='Canonical Worker cleanup and domain generation fence confirmed; retained operations remain valid',failure_cause=?5,updated_at=?4 WHERE workspace_id=?1 AND job_id=?2 AND attempt_id=?3 AND state='dispatched'",params![workspace_id,expected.job_id,expected.attempt_id,now,cause.as_storage_str()])?;
                tx.execute("UPDATE backend_jobs SET state='finalizing',completed_at=NULL,failure_category='journal_attempt_fenced',failure_detail='Canonical Worker cleanup and domain generation fence confirmed',failure_cause=?4,updated_at=?3 WHERE workspace_id=?1 AND job_id=?2 AND state='pending'",params![workspace_id,expected.job_id,now,cause.as_storage_str()])?;
            }
            let result = read_backend_job_attempt(&tx,workspace_id,&expected.job_id,&expected.attempt_id)?.ok_or_else(|| Error::Store("Reconciled Journal attempt missing".into()))?;
            tx.commit()?; Ok(result)
        })
    }

    fn finish_backend_job_attempt_with_cause(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        state: BackendJobAttemptState,
        failure_category: &str,
        failure_detail: &str,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        if !matches!(state, BackendJobAttemptState::Failed) {
            return Err(Error::InvalidInput(
                "Backend Job failure completion requires failed state".to_string(),
            ));
        }
        let detail = bounded_failure_detail(failure_detail);
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let job = read_backend_job(&tx, workspace_id, job_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job `{job_id}`")))?;
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job attempt `{attempt_id}`")))?;
            if attempt.state == BackendJobAttemptState::Completed {
                return Err(Error::InvalidInput(
                    "accepted Backend Job result cannot be replaced by failure".to_string(),
                ));
            }
            if attempt.state.terminal() {
                // Preserve the original terminal result/evidence. Replay never
                // backfills or replaces a cause (including legacy absence).
                if attempt.state != state || attempt.failure_category.as_deref() != Some(failure_category) {
                    return Err(Error::InvalidInput(
                        "Backend Job terminal attempt replay conflicts with stored failure".to_string(),
                    ));
                }
                tx.commit()?;
                return Ok(attempt);
            }

            let failure_cause = crate::backend_job::prefer_retained_primary_cause(
                attempt.failure_cause.as_ref(), failure_cause,
            ).map_err(Error::BackendJobCauseProjection)?;
            tx.execute(
                "UPDATE backend_job_attempts SET state = ?4, failure_category = ?5, failure_detail = ?6, failure_cause = ?8, worker_cleanup_state = CASE WHEN state='reserved' AND runtime_id IS NULL AND worker_id IS NULL AND runtime_run_id IS NULL AND dispatched_at IS NULL THEN 'completed' ELSE 'pending' END, worker_cleanup_failure_category = NULL, worker_cleanup_failure_detail = NULL, worker_cleanup_failure_cause = NULL, worker_cleanup_updated_at = ?7, worker_cleanup_completed_at = CASE WHEN state='reserved' AND runtime_id IS NULL AND worker_id IS NULL AND runtime_run_id IS NULL AND dispatched_at IS NULL THEN ?7 ELSE NULL END, allocation_precluded_at = CASE WHEN state='reserved' AND runtime_id IS NULL AND worker_id IS NULL AND runtime_run_id IS NULL AND dispatched_at IS NULL THEN ?7 ELSE NULL END, completed_at = ?7, updated_at = ?7 WHERE workspace_id = ?1 AND job_id = ?2 AND attempt_id = ?3 AND state IN ('reserved', 'dispatching', 'dispatched')",
                params![workspace_id, job_id, attempt_id, state.as_str(), failure_category, detail, now, failure_cause.as_ref().map(crate::backend_job::BackgroundFailure::as_storage_str)],
            )?;
            if attempt.attempt == job.current_attempt && job.state == BackendJobState::Pending {
                let job_state = BackendJobState::Finalizing;
                tx.execute(
                    "UPDATE backend_jobs SET state = ?3, failure_category = ?4, failure_detail = ?5, failure_cause = ?7, completed_at = NULL, updated_at = ?6 WHERE workspace_id = ?1 AND job_id = ?2 AND state = 'pending'",
                    params![workspace_id, job_id, job_state.as_str(), failure_category, detail, now, failure_cause.as_ref().map(crate::backend_job::BackgroundFailure::as_storage_str)],
                )?;
            }
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| Error::Store("finished Backend Job attempt disappeared".to_string()))?;
            if attempt.allocation_precluded_at.is_some() {
                backend_job_finalizing::settle(&tx, workspace_id, job_id, now)?;
            }
            tx.commit()?;
            Ok(attempt)
        })
    }

    fn list_backend_job_worker_cleanups(
        &self,
        workspace_id: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<Vec<BackendJobAttemptRecord>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT a.job_id, a.attempt_id FROM backend_job_attempts a JOIN backend_jobs j USING(workspace_id,job_id) WHERE a.workspace_id = ?1 AND (?3 IS NULL OR (a.job_id,a.attempt_id) > (?3,?4)) AND (j.state='finalizing' OR a.worker_cleanup_state IS NOT 'completed') AND a.state IN ('completed', 'failed') ORDER BY a.job_id, a.attempt_id LIMIT ?2",
            )?;
            // Immutable identities keep the boundary stable while admitted
            // owners change cleanup state/timestamps. Selection grants no claim.
            let identities = statement
                .query_map(params![workspace_id, limit as i64, after.map(|(job, _)| job), after.map(|(_, attempt)| attempt)], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            identities
                .into_iter()
                .map(|(job_id, attempt_id)| {
                    read_backend_job_attempt(conn, workspace_id, &job_id, &attempt_id)?.ok_or_else(
                        || Error::Store("recoverable Backend Job Worker cleanup disappeared".to_string()),
                    )
                })
                .collect()
        })
    }

    fn claim_backend_job_worker_cleanup(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        now: &str,
    ) -> Result<(BackendJobAttemptRecord, bool)> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job attempt `{attempt_id}`")))?;
            if !attempt.state.terminal() || attempt.worker.is_none() {
                return Err(Error::InvalidInput(
                    "Backend Job Worker cleanup requires a terminal bound attempt".to_string(),
                ));
            }
            if !matches!(
                attempt.worker_cleanup_state,
                Some(BackendJobWorkerCleanupState::Pending | BackendJobWorkerCleanupState::Failed)
            ) {
                tx.commit()?;
                return Ok((attempt, false));
            }
            let changed = tx.execute(
                "UPDATE backend_job_attempts SET worker_cleanup_state = 'executing', worker_cleanup_failure_category = NULL, worker_cleanup_failure_detail = NULL, worker_cleanup_failure_cause = NULL, worker_cleanup_updated_at = ?4 WHERE workspace_id = ?1 AND job_id = ?2 AND attempt_id = ?3 AND worker_cleanup_state IN ('pending', 'failed')",
                params![workspace_id, job_id, attempt_id, now],
            )?;
            if changed != 1 {
                return Err(Error::Store(
                    "Backend Job Worker cleanup claim compare-and-set failed".to_string(),
                ));
            }
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| Error::Store("claimed Backend Job Worker cleanup disappeared".to_string()))?;
            tx.commit()?;
            Ok((attempt, true))
        })
    }

    fn finish_backend_job_worker_cleanup_with_cause(
        &self,
        workspace_id: &str,
        job_id: &str,
        attempt_id: &str,
        state: BackendJobWorkerCleanupState,
        failure_category: Option<&str>,
        failure_detail: Option<&str>,
        failure_cause: Option<&crate::backend_job::BackgroundFailure>,
        now: &str,
    ) -> Result<BackendJobAttemptRecord> {
        if !matches!(
            state,
            BackendJobWorkerCleanupState::Completed | BackendJobWorkerCleanupState::Failed
        ) {
            return Err(Error::InvalidInput(
                "Backend Job Worker cleanup completion requires completed or failed state"
                    .to_string(),
            ));
        }
        if state == BackendJobWorkerCleanupState::Completed && failure_cause.is_some() {
            return Err(Error::InvalidInput(
                "completed cleanup cannot carry failure evidence".into(),
            ));
        }
        let failure_detail = failure_detail.map(bounded_failure_detail);
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let current = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| Error::InvalidInput(format!("unknown Backend Job attempt `{attempt_id}`")))?;
            if current.worker_cleanup_state == Some(state) {
                // Existing replay authority wins; do not backfill or replace evidence.
                tx.commit()?;
                return Ok(current);
            }
            if current.worker_cleanup_state != Some(BackendJobWorkerCleanupState::Executing) {
                return Err(Error::InvalidInput(
                    "Backend Job Worker cleanup is not executing".to_string(),
                ));
            }
            if state == BackendJobWorkerCleanupState::Completed
                && !backend_job_recovery_store::has_fence(&tx, workspace_id, &current)?
            {
                return Err(Error::RepositoryConflict(
                    "Backend Job cleanup requires the exact execution fence".into(),
                ));
            }
            let completed_at = (state == BackendJobWorkerCleanupState::Completed).then_some(now);
            let changed = tx.execute(
                "UPDATE backend_job_attempts SET worker_cleanup_state = ?4, worker_cleanup_failure_category = ?5, worker_cleanup_failure_detail = ?6, worker_cleanup_failure_cause = ?9, worker_cleanup_updated_at = ?7, worker_cleanup_completed_at = ?8 WHERE workspace_id = ?1 AND job_id = ?2 AND attempt_id = ?3 AND worker_cleanup_state = 'executing'",
                params![workspace_id, job_id, attempt_id, state.as_str(), failure_category, failure_detail, now, completed_at, failure_cause.map(crate::backend_job::BackgroundFailure::as_storage_str)],
            )?;
            if changed != 1 {
                return Err(Error::Store(
                    "Backend Job Worker cleanup completion compare-and-set failed".to_string(),
                ));
            }
            let attempt = read_backend_job_attempt(&tx, workspace_id, job_id, attempt_id)?
                .ok_or_else(|| Error::Store("finished Backend Job Worker cleanup disappeared".to_string()))?;
            tx.commit()?;
            Ok(attempt)
        })
    }

    fn lifecycle_scan_targets(
        &self,
        workspace: &str,
        limit: usize,
    ) -> Result<Vec<WorkerLifecycleScan>> {
        worker_lifecycle_notifications::scan_targets(self, workspace, limit)
    }
    fn checkpoint_worker_lifecycle(
        &self,
        workspace: &str,
        scan: &WorkerLifecycleScan,
        run_cursor: Option<&str>,
        stop_after: Option<&str>,
    ) -> Result<()> {
        worker_lifecycle_notifications::checkpoint(self, workspace, scan, run_cursor, stop_after)
    }
    fn capture_worker_lifecycle(
        &self,
        workspace: &str,
        grant_id: &str,
        event: &WorkerLifecycleEvent,
    ) -> Result<()> {
        worker_lifecycle_notifications::capture(self, workspace, grant_id, event)
    }
    fn pending_worker_lifecycle(
        &self,
        workspace: &str,
        limit: usize,
    ) -> Result<Vec<WorkerLifecycleNotification>> {
        worker_lifecycle_notifications::pending(self, workspace, limit)
    }
    fn prepare_worker_lifecycle(
        &self,
        workspace: &str,
        source: &WorkerLifecycleNotification,
        content: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<String> {
        worker_lifecycle_notifications::prepare(self, workspace, source, content, target)
    }
    fn ack_worker_lifecycle(
        &self,
        workspace: &str,
        id: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<()> {
        worker_lifecycle_notifications::ack(self, workspace, id, target)
    }
    fn job_notification_source(
        &self,
        workspace: &str,
        job: &str,
        attempt: &str,
    ) -> Result<JobNotificationSource> {
        notification_routing::jobs::source(self, workspace, job, attempt)
    }
    fn list_pending_job_notifications(
        &self,
        workspace: &str,
        limit: usize,
    ) -> Result<Vec<JobNotificationSource>> {
        notification_routing::jobs::pending(self, workspace, limit)
    }
    fn route_job_notification(
        &self,
        workspace: &str,
        source: &JobNotificationSource,
        facts: &JobNotificationFacts,
    ) -> Result<bool> {
        notification_routing::jobs::route(self, workspace, source, facts)
    }
    fn job_notification_request(
        &self,
        workspace: &str,
        id: &str,
    ) -> Result<Option<(String, RuntimeWorkerRef)>> {
        notification_routing::jobs::request(self, workspace, id)
    }
    fn authorize_job_notification(
        &self,
        workspace: &str,
        id: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<Option<NotificationFailureCode>> {
        notification_routing::jobs::authorize(self, workspace, id, target)
    }
    fn ack_job_notification(
        &self,
        workspace: &str,
        id: &str,
        target: &RuntimeWorkerRef,
    ) -> Result<()> {
        notification_routing::jobs::ack(self, workspace, id, target)
    }

    fn current_worker_singleton_owner(
        &self,
        workspace_id: &str,
        singleton_key: &str,
    ) -> Result<Option<WorkerSingletonLease>> {
        SqliteWorkspaceStore::current_worker_singleton_owner(self, workspace_id, singleton_key)
    }

    fn retained_worker_singleton_lease(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerSingletonLease>> {
        SqliteWorkspaceStore::retained_worker_singleton_lease(self, workspace_id, worker)
    }

    fn require_current_worker_singleton_owner(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerSingletonLease>> {
        SqliteWorkspaceStore::require_current_worker_singleton_owner(self, workspace_id, worker)
    }

    fn upsert_worker_registry(
        &self,
        record: &WorkerRegistryRecord,
    ) -> Result<WorkerRegistryProjectionCommit> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let removal_blocks_upsert: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM worker_removal_operations
                    WHERE workspace_id = ?1 AND runtime_id = ?2
                      AND worker_id = ?3
                      AND state IN ('executing', 'failed', 'succeeded')
                    UNION ALL
                    SELECT 1 FROM worker_registry_projection_removals
                    WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                )",
                params![
                    record.workspace_id,
                    record.worker.runtime_id,
                    record.worker.worker_id
                ],
                |row| row.get(0),
            )?;
            if removal_blocks_upsert {
                return Ok(WorkerRegistryProjectionCommit {
                    changes: Vec::new(),
                });
            }
            let changed = tx.execute(
                r#"INSERT INTO worker_registry (
                    workspace_id, runtime_id, worker_id, display_name, profile,
                    retention_state, transcript_ref, session_ref, summary_ref,
                    diagnostics_ref, created_at, updated_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                ON CONFLICT(workspace_id, runtime_id, worker_id) DO UPDATE SET
                    display_name = excluded.display_name,
                    profile = excluded.profile,
                    retention_state = CASE
                        WHEN worker_registry.retention_state = 'pinned' AND excluded.retention_state = 'normal'
                        THEN worker_registry.retention_state
                        ELSE excluded.retention_state
                    END,
                    transcript_ref = excluded.transcript_ref,
                    session_ref = excluded.session_ref,
                    summary_ref = excluded.summary_ref,
                    diagnostics_ref = excluded.diagnostics_ref,
                    updated_at = excluded.updated_at
                WHERE NOT EXISTS (
                    SELECT 1 FROM worker_removal_operations retention
                    WHERE retention.workspace_id = excluded.workspace_id
                      AND retention.runtime_id = excluded.runtime_id
                      AND retention.worker_id = excluded.worker_id
                      AND retention.state IN ('executing', 'failed', 'succeeded')
                )"#,
                params![
                    record.workspace_id,
                    record.worker.runtime_id,
                    record.worker.worker_id,
                    record.display_name,
                    record.profile,
                    record.retention_state,
                    record.transcript_ref,
                    record.session_ref,
                    record.summary_ref,
                    record.diagnostics_ref,
                    record.created_at,
                    record.updated_at,
                ],
            )?;
            let resource_id = worker_resource_id(&record.worker);
            allocate_resource_key(
                &tx,
                &record.workspace_id,
                WorkspaceResourceKind::Worker,
                &resource_id,
                &record.created_at,
            )?;
            let changed_workers = if changed == 0 {
                Vec::new()
            } else {
                vec![record.worker.clone()]
            };
            let changes = worker_catalog_upsert_changes(
                &tx,
                &record.workspace_id,
                changed_workers.as_slice(),
            )?;
            tx.commit()?;
            Ok(WorkerRegistryProjectionCommit { changes })
        })
    }

    fn get_worker_registry(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerRegistryRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                worker_registry_select_sql(
                    "WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
                )
                .as_str(),
                params![workspace_id, worker.runtime_id, worker.worker_id],
                read_worker_registry_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn has_active_worker_create_reservation(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<bool> {
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT EXISTS(
                     SELECT 1
                     FROM worker_create_reservations
                     WHERE workspace_id = ?1
                       AND runtime_id = ?2
                       AND worker_id = ?3
                       AND state = 'reserved'
                   )"#,
                params![workspace_id, worker.runtime_id, worker.worker_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(Error::from)
        })
    }

    fn has_reserved_worker_create_for_runtime(
        &self,
        workspace_id: &str,
        runtime_id: &str,
    ) -> Result<bool> {
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT EXISTS(
                     SELECT 1
                     FROM worker_create_reservations
                     WHERE workspace_id = ?1
                       AND runtime_id = ?2
                       AND state = 'reserved'
                   )"#,
                params![workspace_id, runtime_id],
                |row| row.get::<_, bool>(0),
            )
            .map_err(Error::from)
        })
    }

    fn list_worker_registry(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkerRegistryRecord>> {
        self.with_conn(|conn| {
            let sql = worker_registry_select_sql(
                "WHERE workspace_id = ?1 ORDER BY updated_at DESC LIMIT ?2",
            );
            let mut stmt = conn.prepare(sql.as_str())?;
            let rows = stmt.query_map(
                params![workspace_id, limit as i64],
                read_worker_registry_record,
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    fn worker_discovery_candidates(
        &self,
        workspace_id: &str,
        query: Option<&str>,
        after: &str,
        limit: usize,
    ) -> Result<Vec<WorkerRegistryProjectionRecord>> {
        self.with_conn(|conn| {
            // Only Workspace registry members project as backend_registry. Do not
            // enumerate Runtime internals or dangling key reservations. Registry
            // display_name supplies both name and label. Match worker_resource_id's
            // exact encoding; a missing key is corruption, not a negative lookup.
            let mut statement = conn.prepare(
                "SELECT w.runtime_id, w.worker_id, k.resource_key
                 FROM worker_registry w LEFT JOIN workspace_resource_keys k
                   ON k.workspace_id = w.workspace_id AND k.resource_kind = 'worker'
                  AND k.resource_id = hex(w.runtime_id) || ':' || hex(w.worker_id)
                 WHERE w.workspace_id = ?1
                   AND (k.resource_key IS NULL OR (k.resource_key > ?2
                        AND (?3 IS NULL OR w.display_name = ?3 OR k.resource_key = ?3)))
                 ORDER BY k.resource_key LIMIT ?4",
            )?;
            // The narrow lookup can scan the Workspace (names aren't indexed).
            // Keep this statement live for one read snapshot and only materialize
            // observations for a page plus one matching lookahead.
            let mut rows = statement.query(params![workspace_id, after, query, limit])?;
            let mut records = Vec::new();
            while let Some(row) = rows.next()? {
                let worker =
                    RuntimeWorkerRef::new(row.get::<_, String>(0)?, row.get::<_, String>(1)?);
                let key: String = row.get(2)?;
                let record = read_worker_registry_projection(conn, workspace_id, &worker)?
                    .filter(|record| record.resource_key.as_deref() == Some(key.as_str()))
                    .ok_or_else(|| {
                        Error::Store("Worker discovery projection unavailable".into())
                    })?;
                records.push(record);
            }
            Ok(records)
        })
    }

    fn worker_registry_projection_snapshot(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkerRegistryProjectionRecord>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT runtime_id, worker_id FROM worker_registry WHERE workspace_id = ?1 ORDER BY updated_at DESC LIMIT ?2",
            )?;
            let identities = statement
                .query_map(params![workspace_id, limit as i64], |row| {
                    Ok(RuntimeWorkerRef {
                        runtime_id: row.get(0)?,
                        worker_id: row.get(1)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            identities
                .iter()
                .map(|worker| read_worker_registry_projection(conn, workspace_id, worker))
                .collect::<Result<Vec<_>>>()
                .map(|records| records.into_iter().flatten().collect())
        })
    }

    fn worker_registry_projection(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerRegistryProjectionRecord>> {
        self.with_conn(|conn| read_worker_registry_projection(conn, workspace_id, worker))
    }

    fn reconcile_worker_registry_snapshot(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        workers: &[SubscriptionWorker],
        observed_at: &str,
    ) -> Result<WorkerRegistryProjectionCommit> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let catalog = worker_registry_identities_for_runtime(&tx, workspace_id, runtime_id)?;
            let runtime_workers = workers
                .iter()
                .map(|worker| (worker.worker_id.as_str(), worker))
                .collect::<HashMap<_, _>>();
            for worker in workers {
                if !catalog
                    .iter()
                    .any(|item| item.worker_id == worker.worker_id.as_str())
                {
                    insert_worker_projection_orphan_diagnostic(
                        &tx,
                        workspace_id,
                        runtime_id,
                        worker.worker_id.as_str(),
                        "runtime_worker_without_backend_catalog",
                        observed_at,
                    )?;
                }
            }
            let mut changed_workers = Vec::new();
            for identity in catalog {
                let changed = if let Some(worker) = runtime_workers.get(identity.worker_id.as_str())
                {
                    upsert_worker_observation(
                        &tx,
                        workspace_id,
                        runtime_id,
                        worker,
                        worker.availability,
                        observed_at,
                    )?
                } else {
                    set_worker_observation_unavailable(&tx, workspace_id, &identity, observed_at)?
                };
                if changed {
                    changed_workers.push(identity);
                }
            }
            let changes = worker_catalog_upsert_changes(&tx, workspace_id, &changed_workers)?;
            tx.commit()?;
            Ok(WorkerRegistryProjectionCommit { changes })
        })
    }

    fn apply_worker_registry_observation(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        worker: &SubscriptionWorker,
        observed_at: &str,
    ) -> Result<WorkerRegistryProjectionCommit> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let identity = RuntimeWorkerRef::new(runtime_id, worker.worker_id.to_string());
            if !worker_registry_identity_exists(&tx, workspace_id, &identity)? {
                insert_worker_projection_orphan_diagnostic(
                    &tx,
                    workspace_id,
                    runtime_id,
                    worker.worker_id.as_str(),
                    "runtime_worker_without_backend_catalog",
                    observed_at,
                )?;
                tx.commit()?;
                return Ok(WorkerRegistryProjectionCommit {
                    changes: Vec::new(),
                });
            }
            let changed = upsert_worker_observation(
                &tx,
                workspace_id,
                runtime_id,
                worker,
                worker.availability,
                observed_at,
            )?;
            let changed_workers = if changed { vec![identity] } else { Vec::new() };
            let changes = worker_catalog_upsert_changes(&tx, workspace_id, &changed_workers)?;
            tx.commit()?;
            Ok(WorkerRegistryProjectionCommit { changes })
        })
    }

    fn mark_worker_registry_observation_unavailable(
        &self,
        workspace_id: &str,
        runtime_id: &str,
        worker_id: Option<&str>,
        observed_at: &str,
    ) -> Result<WorkerRegistryProjectionCommit> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let identities = if let Some(worker_id) = worker_id {
                vec![RuntimeWorkerRef::new(runtime_id, worker_id)]
            } else {
                worker_registry_identities_for_runtime(&tx, workspace_id, runtime_id)?
            };
            let mut changed_workers = Vec::new();
            for identity in identities {
                if !worker_registry_identity_exists(&tx, workspace_id, &identity)? {
                    insert_worker_projection_orphan_diagnostic(
                        &tx,
                        workspace_id,
                        runtime_id,
                        identity.worker_id.as_str(),
                        "runtime_worker_without_backend_catalog",
                        observed_at,
                    )?;
                    continue;
                }
                if set_worker_observation_unavailable(&tx, workspace_id, &identity, observed_at)? {
                    changed_workers.push(identity);
                }
            }
            let changes = worker_catalog_upsert_changes(&tx, workspace_id, &changed_workers)?;
            tx.commit()?;
            Ok(WorkerRegistryProjectionCommit { changes })
        })
    }

    fn commit_worker_registry_projection_refresh(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<WorkerRegistryProjectionCommit> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed_workers = if worker_registry_identity_exists(&tx, workspace_id, worker)? {
                vec![worker.clone()]
            } else {
                Vec::new()
            };
            let changes =
                worker_catalog_upsert_changes(&tx, workspace_id, changed_workers.as_slice())?;
            tx.commit()?;
            Ok(WorkerRegistryProjectionCommit { changes })
        })
    }

    fn update_worker_retention(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        retention_state: &str,
        updated_at: &str,
    ) -> Result<WorkerRetentionUpdate> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute(
                r#"UPDATE worker_registry
                   SET retention_state = ?4, updated_at = ?5
                   WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                     AND NOT EXISTS (
                       SELECT 1 FROM worker_removal_operations retention
                       WHERE retention.workspace_id = ?1 AND retention.runtime_id = ?2
                         AND retention.worker_id = ?3
                         AND retention.state IN ('executing', 'failed')
                     )"#,
                params![
                    workspace_id,
                    worker.runtime_id,
                    worker.worker_id,
                    retention_state,
                    updated_at
                ],
            )?;
            if changed == 0 {
                // Classify the refusal against the same write transaction, not a
                // later observation that could already see the Worker removed.
                let removal_blocks_update = tx
                    .query_row(
                        r#"SELECT EXISTS (
                            SELECT 1 FROM worker_removal_operations retention
                            WHERE retention.workspace_id = ?1 AND retention.runtime_id = ?2
                              AND retention.worker_id = ?3
                              AND retention.state IN ('executing', 'failed')
                        ) FROM worker_registry
                        WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3"#,
                        params![workspace_id, worker.runtime_id, worker.worker_id],
                        |row| row.get::<_, bool>(0),
                    )
                    .optional()?;
                return match removal_blocks_update {
                    Some(true) => Ok(WorkerRetentionUpdate::BlockedByRemoval),
                    None => Ok(WorkerRetentionUpdate::WorkerMissing),
                    Some(false) => Err(Error::RegistryInconsistency(
                        "Worker retention update affected no rows despite admission".into(),
                    )),
                };
            }
            let changes =
                worker_catalog_upsert_changes(&tx, workspace_id, std::slice::from_ref(worker))?;
            tx.commit()?;
            Ok(WorkerRetentionUpdate::Updated(
                WorkerRegistryProjectionCommit { changes },
            ))
        })
    }

    fn delete_worker_registry(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<WorkerRegistryProjectionCommit> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            managed_workdirs::require_managed_workdir_admission_on(
                &tx, workspace_id, Some(worker), &[], None,
            )?;
            tx.execute(
                r#"UPDATE worker_workdir_links
                   SET unlinked_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
                   WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3 AND unlinked_at IS NULL"#,
                params![workspace_id, worker.runtime_id, worker.worker_id],
            )?;
            let changed = tx.execute(
                "DELETE FROM worker_registry WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
                params![workspace_id, worker.runtime_id, worker.worker_id],
            )?;
            let commit = if changed != 0 {
                tx.execute(
                    "UPDATE worker_create_reservations
                     SET state = 'removed', updated_at = ?4
                     WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                       AND state IN ('reserved', 'created')",
                    params![
                        workspace_id,
                        worker.runtime_id,
                        worker.worker_id,
                        chrono::Utc::now().to_rfc3339(),
                    ],
                )?;
                crate::plugin_plan::transition_worker_launch_plan(&tx, workspace_id, &worker.runtime_id, &worker.worker_id, crate::plugin_plan::PlanPinState::Released)?;
                commit_worker_catalog_removal(&tx, workspace_id, worker)?
            } else if tx
                .query_row(
                    "SELECT 1 FROM worker_registry_projection_removals WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
                    params![workspace_id, worker.runtime_id, worker.worker_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some()
            {
                WorkerRegistryProjectionCommit {
                    changes: vec![WorkerCatalogChange::Removed(worker.clone())],
                }
            } else {
                WorkerRegistryProjectionCommit {
                    changes: Vec::new(),
                }
            };
            tx.commit()?;
            Ok(commit)
        })
    }

    fn create_worker_control_grant(
        &self,
        record: &WorkerControlGrantRecord,
    ) -> Result<WorkerControlGrantRecord> {
        self.with_conn(|conn| {
            let permissions_json = serde_json::to_string(&record.permissions)
                .map_err(|error| Error::Store(error.to_string()))?;
            conn.execute(
                r#"INSERT INTO worker_control_grants (
                    workspace_id, grant_id,
                    controller_runtime_id, controller_worker_id,
                    subject_runtime_id, subject_worker_id,
                    relation, origin, permissions_json, operation_id, created_at, revoked_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                ON CONFLICT (
                    workspace_id,
                    controller_runtime_id,
                    controller_worker_id,
                    operation_id
                ) DO NOTHING"#,
                params![
                    record.workspace_id,
                    record.grant_id,
                    record.controller.runtime_id,
                    record.controller.worker_id,
                    record.subject.runtime_id,
                    record.subject.worker_id,
                    record.relation,
                    record.origin,
                    permissions_json,
                    record.operation_id,
                    record.created_at,
                    record.revoked_at,
                ],
            )?;

            let persisted = read_worker_control_grant_by_operation(
                conn,
                record.workspace_id.as_str(),
                &record.controller,
                record.operation_id.as_str(),
            )?
            .ok_or_else(|| Error::Store("worker control grant was not persisted".to_string()))?;
            if persisted.subject != record.subject
                || persisted.relation != record.relation
                || persisted.origin != record.origin
                || persisted.permissions != record.permissions
            {
                return Err(Error::InvalidInput(format!(
                    "worker control operation `{}` was already used with different input",
                    record.operation_id
                )));
            }
            Ok(persisted)
        })
    }

    fn get_worker_control_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<WorkerControlGrantRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT workspace_id, grant_id,
                          controller_runtime_id, controller_worker_id,
                          subject_runtime_id, subject_worker_id,
                          relation, origin, permissions_json, operation_id, created_at, revoked_at
                   FROM worker_control_grants
                   WHERE workspace_id = ?1 AND grant_id = ?2"#,
                params![workspace_id, grant_id],
                read_worker_control_grant_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn get_worker_control_grant_by_operation(
        &self,
        workspace_id: &str,
        controller: &RuntimeWorkerRef,
        operation_id: &str,
    ) -> Result<Option<WorkerControlGrantRecord>> {
        self.with_conn(|conn| {
            read_worker_control_grant_by_operation(conn, workspace_id, controller, operation_id)
        })
    }

    fn get_active_worker_control_grant(
        &self,
        workspace_id: &str,
        controller: &RuntimeWorkerRef,
        subject: &RuntimeWorkerRef,
    ) -> Result<Option<WorkerControlGrantRecord>> {
        self.with_conn(|conn| {
            Ok(
                worker_management::active(conn, workspace_id, controller, Some(subject), 1)?
                    .into_iter()
                    .next(),
            )
        })
    }

    fn list_active_worker_control_grants(
        &self,
        workspace_id: &str,
        controller: &RuntimeWorkerRef,
        limit: usize,
    ) -> Result<Vec<WorkerControlGrantRecord>> {
        self.with_conn(|conn| {
            worker_management::active(conn, workspace_id, controller, None, limit)
        })
    }

    fn revoke_worker_control_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
        revoked_at: &str,
    ) -> Result<bool> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let active_changed = tx.execute(
                r#"UPDATE worker_control_grants
                   SET revoked_at = ?3
                   WHERE workspace_id = ?1 AND grant_id = ?2 AND revoked_at IS NULL"#,
                params![workspace_id, grant_id, revoked_at],
            )?;
            let archived_changed = tx.execute(
                r#"UPDATE worker_session_archive_observe_grants
                   SET revoked_at = ?3
                   WHERE workspace_id = ?1 AND source_grant_id = ?2 AND revoked_at IS NULL"#,
                params![workspace_id, grant_id, revoked_at],
            )?;
            tx.commit()?;
            Ok(active_changed > 0 || archived_changed > 0)
        })
    }

    fn notification_source_resource(
        &self,
        workspace_id: &str,
        source_event_id: &str,
    ) -> Result<Option<server_api::authorization::PermissionResource>> {
        notification_diagnostics::source_resource(self, workspace_id, source_event_id)
    }
    fn notification_diagnostics(
        &self,
        workspace_id: &str,
        query: &server_api::NotificationDiagnosticsQuery,
    ) -> Result<server_api::NotificationDiagnosticsPage> {
        notification_diagnostics::page(self, workspace_id, query)
    }
    fn list_pending_ticket_worker_notifications(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<TicketWorkerNotification>> {
        notification_routing::list_workers(self, workspace_id, limit)
    }
    fn prepare_ticket_worker_notification_content(
        &self,
        workspace_id: &str,
        delivery_id: &str,
        content: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<String> {
        notification_routing::prepare_worker(self, workspace_id, delivery_id, content, target)
    }
    fn admit_ticket_worker_notification_send(
        &self,
        workspace_id: &str,
        delivery_id: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<Option<String>> {
        notification_routing::admit_worker_send(self, workspace_id, delivery_id, target)
    }
    fn ack_ticket_worker_notification(
        &self,
        workspace_id: &str,
        delivery_id: &str,
        target: &TicketWorkerNotificationTarget,
    ) -> Result<()> {
        notification_routing::ack_worker(self, workspace_id, delivery_id, target)
    }
    fn record_notification_delivery_failure(
        &self,
        workspace_id: &str,
        key: &NotificationDeliveryKey,
        code: NotificationFailureCode,
    ) -> Result<()> {
        notification_routing::failure(self, workspace_id, key, code)
    }

    fn upsert_workdir_registry(&self, record: &WorkdirRegistryRecord) -> Result<()> {
        if !self.with_conn(|conn| Self::write_workdir_registry_on(conn, record, false))? {
            return Err(Error::WorkspacePermissionDenied(
                "Logical config source identity cannot be replaced by a Runtime observation".into(),
            ));
        }
        Ok(())
    }

    fn sync_worker_repository_workdir(
        &self,
        record: &WorkdirRegistryRecord,
        worker: &RuntimeWorkerRef,
        alias: &workdir::WorkdirAttachmentAlias,
        observed_connection: Option<&str>,
    ) -> Result<bool> {
        let WorkdirRegistrySource::Repository {
            runtime_id,
            repository_id,
        } = &record.source
        else {
            return Err(Error::InvalidInput(
                "Worker observation must be a repository Workdir".into(),
            ));
        };
        if runtime_id != &worker.runtime_id {
            return Err(Error::InvalidInput(
                "Worker observation must be a repository Workdir of that Runtime".into(),
            ));
        }
        self.with_immediate_transaction(|tx| {
            if let Some(connection) = observed_connection {
                // Only the generation read before calling Runtime may supply
                // attributes. Its capabilities remain owned by the ledger.
                let still_current: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM worker_workdir_links
                       WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3
                         AND workdir_id=?4 AND alias=?5 AND connection_id=?6 AND unlinked_at IS NULL)",
                    params![record.workspace_id, worker.runtime_id, worker.worker_id, record.workdir_id, alias.as_str(), connection],
                    |row| row.get(0),
                )?;
                if still_current {
                    Self::write_workdir_registry_on(tx, record, true)?;
                }
                return Ok(false);
            }

            // Import is insert-only. A retained connection, reservation or removal
            // makes this a Backend-owned decision, even if nothing is active now.
            let blocked: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_workdir_links
                   WHERE workspace_id=?1 AND workdir_id=?4
                   UNION ALL SELECT 1 FROM worker_workdir_links
                   WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND alias=?5
                   UNION ALL SELECT 1 FROM worker_workdir_attachment_reservations
                   WHERE workspace_id=?1 AND workdir_id=?4
                   UNION ALL SELECT 1 FROM workdir_removal_operations
                   WHERE workspace_id=?1 AND workdir_id=?4 AND (state='pending' OR disposition='removed')
                   UNION ALL SELECT 1 FROM external_workdir_grants
                   WHERE workspace_id=?1 AND workdir_id=?4 AND status IN ('revoked','expired'))",
                params![record.workspace_id, worker.runtime_id, worker.worker_id, record.workdir_id, alias.as_str()],
                |row| row.get(0),
            )?;
            if blocked {
                return Ok(false);
            }
            if !Self::write_workdir_registry_on(tx, record, true)? {
                // Retaining fresher attributes is not a reason to reject a first
                // link; a mismatch in the registry's owning source still is.
                let same_source: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM workdir_registry
                       WHERE workspace_id=?1 AND workdir_id=?2 AND source_kind='repository'
                         AND runtime_id=?3 AND repository_id=?4)",
                    params![record.workspace_id, record.workdir_id, runtime_id, repository_id],
                    |row| row.get(0),
                )?;
                if !same_source {
                    return Ok(false);
                }
            }
            managed_workdirs::require_managed_workdir_admission_on(
                tx, &record.workspace_id, Some(worker), &[record.workdir_id.as_str()], None,
            )?;
            tx.execute(
                "INSERT INTO worker_workdir_links (workspace_id, runtime_id, worker_id, workdir_id,
                   alias, capabilities, linked_at, connection_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![record.workspace_id, worker.runtime_id, worker.worker_id, record.workdir_id,
                    alias.as_str(), encode_workdir_link_capabilities(workdir::WorkdirSessionCapabilities::ALL)?,
                    record.updated_at, uuid::Uuid::now_v7().to_string()],
            )?;
            Ok(true)
        })
    }

    fn get_workdir_registry(
        &self,
        workspace_id: &str,
        workdir_id: &str,
    ) -> Result<Option<WorkdirRegistryRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                workdir_registry_select_sql("WHERE workspace_id = ?1 AND workdir_id = ?2").as_str(),
                params![workspace_id, workdir_id],
                read_workdir_registry_record,
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn list_workdir_registry(
        &self,
        workspace_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkdirRegistryRecord>> {
        self.with_conn(|conn| {
            let sql = workdir_registry_select_sql(
                "WHERE workspace_id = ?1 AND (source_kind != 'external_grant' OR EXISTS (
                    SELECT 1 FROM external_workdir_grants g
                    WHERE g.workspace_id = workdir_registry.workspace_id
                      AND g.grant_id = workdir_registry.external_grant_id
                      AND g.status NOT IN ('revoked', 'expired')
                )) ORDER BY updated_at DESC LIMIT ?2",
            );
            let mut stmt = conn.prepare(sql.as_str())?;
            let rows = stmt.query_map(
                params![workspace_id, limit as i64],
                read_workdir_registry_record,
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    fn workdir_catalog_page(
        &self,
        workspace_id: &str,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<WorkdirCatalogPage> {
        if limit == 0 || limit > 100 {
            return Err(Error::InvalidInput(
                "catalog page limit must be 1..=100".to_string(),
            ));
        }
        if cursor.is_some_and(|id| {
            id.trim().is_empty() || id.len() > 128 || id.chars().any(char::is_control)
        }) {
            return Err(Error::InvalidInput(
                "catalog cursor must contain 1..=128 bytes without control characters".to_string(),
            ));
        }
        self.with_conn(|conn| {
            // Also fence writers using other SQLite connections, not only this mutex.
            let tx = conn.unchecked_transaction()?;
            let sql = workdir_catalog_select_sql();
            let mut hasher = Sha256::new();
            update_public_collection_digest(&mut hasher, &("workdir-catalog:v1", workspace_id))?;
            {
                let mut stmt = tx.prepare(&format!("{sql} WHERE wr.workspace_id = ?1 ORDER BY wr.workdir_id"))?;
                let mut rows = stmt.query(params![workspace_id])?;
                while let Some(row) = rows.next()? {
                    let (entry, connection_id) = read_workdir_catalog_entry(row)?;
                    let record = &entry.record;
                    // Safe projection fields and timestamps only: no paths, provider identity,
                    // credentials, Repository UUIDs, or raw internal records.
                    update_public_collection_digest(&mut hasher, &(
                        &record.workdir_id, &record.display_name, &entry.repository_key,
                        record.source.external_grant_id(), &entry.external_grant_permissions,
                        (&record.creation_selector, &record.creation_ref, &record.creation_tree),
                        (&record.current_selector, &record.current_ref, &record.current_tree),
                        record.observed_at_epoch_seconds,
                        (&record.materialization_status, &record.cleanliness),
                        (&record.created_at, &record.updated_at),
                        &entry.occupied_by, connection_id,
                    ))?;
                }
            }
            let mut stmt = tx.prepare(&format!(
                "{sql} WHERE wr.workspace_id = ?1 AND (?2 IS NULL OR wr.workdir_id > ?2) ORDER BY wr.workdir_id ASC LIMIT ?3"
            ))?;
            let mut rows = stmt.query(params![workspace_id, cursor, limit + 1])?;
            let mut entries = Vec::new();
            while let Some(row) = rows.next()? {
                entries.push(read_workdir_catalog_entry(row)?.0);
            }
            let next_cursor = if entries.len() > limit as usize {
                entries.truncate(limit as usize);
                entries.last().map(|entry| entry.record.workdir_id.clone())
            } else {
                None
            };
            Ok(WorkdirCatalogPage {
                entries,
                next_cursor,
                catalog_digest: hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
            })
        })
    }

    fn delete_workdir_registry(&self, workspace_id: &str, workdir_id: &str) -> Result<bool> {
        if self
            .get_workdir_registry(workspace_id, workdir_id)?
            .is_some_and(|record| {
                matches!(record.source, WorkdirRegistrySource::WorkspaceConfig { .. })
            })
        {
            return Err(Error::WorkspacePermissionDenied(
                "Logical config Workdir cleanup is unsupported; revoke its grant".into(),
            ));
        }
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            managed_workdirs::require_managed_workdir_admission_on(
                &tx,
                workspace_id,
                None,
                &[workdir_id],
                None,
            )?;
            let blocked: bool = tx.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM worker_workdir_links
                    WHERE workspace_id = ?1 AND workdir_id = ?2 AND unlinked_at IS NULL
                    UNION ALL
                    SELECT 1 FROM worker_workdir_attachment_reservations
                    WHERE workspace_id = ?1 AND workdir_id = ?2
                )"#,
                params![workspace_id, workdir_id],
                |row| row.get(0),
            )?;
            if blocked {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir {workdir_id} has an active or pending Worker attachment"
                )));
            }
            let changed = tx.execute(
                "DELETE FROM workdir_registry WHERE workspace_id = ?1 AND workdir_id = ?2",
                params![workspace_id, workdir_id],
            )?;
            tx.commit()?;
            Ok(changed > 0)
        })
    }

    fn create_workspace_drive_grant(
        &self,
        grant: &server_api::DriveGrantResponse,
    ) -> Result<server_api::DriveGrantResponse> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_drive_grant_owner(&tx, &grant.workspace_id, &grant.created_by)?;
            let worker = RuntimeWorkerRef::new(&grant.runtime_id, &grant.worker_id);
            if !drive_worker_is_live(&tx, false, &grant.workspace_id, &worker)? {
                return Err(Error::WorkspacePermissionDenied("Worker is not live in this Workspace".into()));
            }
            let existing = tx.query_row(&format!("{DRIVE_GRANT_SELECT} WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND revoked=0"),
                params![grant.workspace_id, grant.runtime_id, grant.worker_id], read_drive_grant).optional()?;
            if let Some(existing) = existing {
                if existing.access != grant.access {
                    return Err(Error::WorkspaceConfigConflict("Drive grant exists; revoke it first".into()));
                }
                return Ok(existing);
            }
            let access = match grant.access { server_api::DriveAccess::ReadOnly => "read_only", server_api::DriveAccess::ReadWrite => "read_write" };
            tx.execute("INSERT INTO workspace_drive_grants(workspace_id,runtime_id,worker_id,access,revoked,created_by,created_at) VALUES(?1,?2,?3,?4,0,?5,?6)",
                params![grant.workspace_id,grant.runtime_id,grant.worker_id,access,grant.created_by,chrono::Utc::now().to_rfc3339()])?;
            let stored = tx.query_row(&format!("{DRIVE_GRANT_SELECT} WHERE workspace_id=?1 AND grant_id=?2"),params![grant.workspace_id,tx.last_insert_rowid()],read_drive_grant)?;
            tx.commit()?;
            Ok(stored)
        })
    }
    fn get_workspace_drive_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<server_api::DriveGrantResponse>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    &format!("{DRIVE_GRANT_SELECT} WHERE workspace_id=?1 AND grant_id=?2"),
                    params![workspace_id, grant_id],
                    read_drive_grant,
                )
                .optional()?)
        })
    }
    fn list_workspace_drive_grants(
        &self,
        workspace_id: &str,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Vec<server_api::DriveGrantResponse>> {
        if limit == 0 || limit > 201 {
            return Err(Error::WorkspaceConfigConflict(
                "Invalid Drive grant page limit".into(),
            ));
        }
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!("{DRIVE_GRANT_SELECT} WHERE workspace_id=?1 AND grant_id>?2 ORDER BY grant_id LIMIT ?3"))?;
            Ok(stmt.query_map(params![workspace_id,after.unwrap_or("0").parse::<i64>().map_err(|_| Error::WorkspaceConfigConflict("Invalid Drive grant cursor".into()))?,limit],read_drive_grant)?.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }
    fn revoke_workspace_drive_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
        actor: &str,
    ) -> Result<Option<server_api::DriveGrantResponse>> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_drive_grant_owner(&tx, workspace_id, actor)?;
            tx.execute("UPDATE workspace_drive_grants SET revoked=1,revoked_by=?3,revoked_at=?4 WHERE workspace_id=?1 AND grant_id=?2 AND revoked=0",
                params![workspace_id,grant_id,actor,chrono::Utc::now().to_rfc3339()])?;
            let stored = tx.query_row(&format!("{DRIVE_GRANT_SELECT} WHERE workspace_id=?1 AND grant_id=?2"),params![workspace_id,grant_id],read_drive_grant).optional()?;
            tx.commit()?;
            Ok(stored)
        })
    }

    fn create_workspace_config_grant(
        &self,
        grant: &server_api::WorkspaceConfigGrantResponse,
        actor: &str,
    ) -> Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let active: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM workspaces WHERE workspace_id=?1 AND owner_account_id=?2 AND state='active')", params![grant.workspace_id, actor], |row|row.get(0))?;
            if !active { return Err(Error::WorkspacePermissionDenied("Workspace no longer accepts new grants".into())); }
            let now = chrono::Utc::now().to_rfc3339();
            let access = match grant.access { server_api::WorkspaceConfigAccess::ReadOnly => "read_only", server_api::WorkspaceConfigAccess::ReadWrite => "read_write" };
            tx.execute("INSERT INTO workspace_config_grants (workspace_id,grant_id,runtime_id,worker_id,workdir_id,access,revoked,created_by,created_at) VALUES (?1,?2,?3,?4,?5,?6,0,?7,?8)", params![grant.workspace_id,grant.grant_id,grant.runtime_id,grant.worker_id,grant.working_directory_id,access,actor,now])?;
            tx.execute("INSERT INTO workdir_registry (workspace_id,workdir_id,display_name,source_kind,workspace_config_grant_id,materialization_status,cleanliness,created_at,updated_at) VALUES (?1,?2,'Workspace configuration','workspace_config',?3,'present','clean',?4,?4)", params![grant.workspace_id,grant.working_directory_id,grant.grant_id,now])?;
            tx.commit()?;
            Ok(())
        })
    }
    fn get_workspace_config_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<server_api::WorkspaceConfigGrantResponse>> {
        self.with_conn(|conn| conn.query_row("SELECT workspace_id,grant_id,runtime_id,worker_id,workdir_id,access,revoked FROM workspace_config_grants WHERE workspace_id=?1 AND grant_id=?2", params![workspace_id,grant_id], read_workspace_config_grant).optional().map_err(Error::from))
    }
    fn current_workspace_config_grant(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<server_api::WorkspaceConfigGrantResponse>> {
        self.with_conn(|conn| conn.query_row("SELECT workspace_id,grant_id,runtime_id,worker_id,workdir_id,access,revoked FROM workspace_config_grants WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND revoked=0", params![workspace_id,worker.runtime_id,worker.worker_id], read_workspace_config_grant).optional().map_err(Error::from))
    }
    fn revoke_workspace_config_grant(&self, workspace_id: &str, grant_id: &str) -> Result<()> {
        self.with_conn_mut(|conn| { let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?; tx.execute("UPDATE workspace_config_grants SET revoked=1 WHERE workspace_id=?1 AND grant_id=?2", params![workspace_id,grant_id])?; tx.execute("UPDATE workdir_registry SET materialization_status='not_found', updated_at=?3 WHERE workspace_id=?1 AND workspace_config_grant_id=?2", params![workspace_id,grant_id,chrono::Utc::now().to_rfc3339()])?; tx.commit()?; Ok(()) })
    }

    fn create_external_workdir_grant(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        workdir: &WorkdirRegistryRecord,
    ) -> Result<()> {
        if workdir.workspace_id != grant.workspace_id
            || workdir.workdir_id != grant.workdir_id
            || workdir.source.external_grant_id() != Some(grant.grant_id.as_str())
        {
            return Err(Error::Store(
                "External Workdir grant and registry identity do not match".to_string(),
            ));
        }
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            tx.execute(
                r#"INSERT INTO external_workdir_grants (
                    grant_id, workspace_id, workdir_id, provider_instance_id, display_name,
                    permissions, created_by, created_at, expires_at, generation, status, updated_at,
                    session_credential_digest, reconnect_deadline_at, resource_owner
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"#,
                params![
                    grant.grant_id,
                    grant.workspace_id,
                    grant.workdir_id,
                    grant.provider_instance_id,
                    grant.display_name,
                    grant.permissions,
                    grant.created_by,
                    grant.created_at,
                    grant.expires_at,
                    grant.generation as i64,
                    grant.status,
                    grant.updated_at,
                    grant.session_credential_digest,
                    grant.reconnect_deadline_at,
                    external_workdir_owner::NEVER_ATTACHED,
                ],
            )?;
            tx.execute(
                r#"INSERT INTO workdir_registry (
                    workspace_id, workdir_id, display_name, source_kind, runtime_id, repository_id,
                    external_grant_id, creation_selector, creation_ref, creation_tree,
                    current_selector, current_ref, current_tree, observed_at_epoch_seconds,
                    materialization_status, cleanliness, created_at, updated_at
                ) VALUES (?1, ?2, ?3, 'external_grant', NULL, NULL, ?4, NULL, NULL, NULL, NULL, NULL, NULL, NULL, ?5, 'unknown', ?6, ?7)"#,
                params![
                    workdir.workspace_id,
                    workdir.workdir_id,
                    workdir.display_name,
                    grant.grant_id,
                    workdir.materialization_status,
                    workdir.created_at,
                    workdir.updated_at,
                ],
            )?;
            tx.execute(
                r#"INSERT INTO audit_events (
                    workspace_id, audit_event_id, created_at, actor_kind, actor_key,
                    actor_display, actor_source_kind, actor_source_key, action,
                    target_kind, target_id, outcome, request_id, summary
                ) VALUES (?1, ?2, ?3, 'account', ?4, ?4, NULL, NULL,
                          'external_workdir_grant_created', 'external_workdir_grant',
                          ?5, 'completed', NULL, ?6)"#,
                params![
                    grant.workspace_id,
                    format!("audit-{}", Uuid::now_v7()),
                    grant.created_at,
                    grant.created_by,
                    grant.grant_id,
                    format!(
                        "workdir_id={} permission={} generation={}",
                        grant.workdir_id, grant.permissions, grant.generation
                    ),
                ],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    fn get_external_workdir_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<ExternalWorkdirGrantRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                r#"SELECT grant_id, workspace_id, workdir_id, provider_instance_id, display_name,
                          permissions, created_by, created_at, expires_at, generation, status, updated_at,
                          session_credential_digest, reconnect_deadline_at
                   FROM external_workdir_grants WHERE workspace_id = ?1 AND grant_id = ?2"#,
                params![workspace_id, grant_id],
                |row| {
                    Ok(ExternalWorkdirGrantRecord {
                        grant_id: row.get(0)?,
                        workspace_id: row.get(1)?,
                        workdir_id: row.get(2)?,
                        provider_instance_id: row.get(3)?,
                        display_name: row.get(4)?,
                        permissions: row.get(5)?,
                        created_by: row.get(6)?,
                        created_at: row.get(7)?,
                        expires_at: row.get(8)?,
                        generation: row.get::<_, i64>(9)? as u64,
                        status: row.get(10)?,
                        updated_at: row.get(11)?,
                        session_credential_digest: row.get(12)?,
                        reconnect_deadline_at: row.get(13)?,
                    })
                },
            )
            .optional()
            .map_err(Error::from)
        })
    }

    fn list_external_workdir_grants(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<ExternalWorkdirGrantRecord>> {
        self.with_conn(|conn| {
            let mut statement = conn.prepare(
                r#"SELECT grant_id, workspace_id, workdir_id, provider_instance_id, display_name,
                          permissions, created_by, created_at, expires_at, generation, status, updated_at,
                          session_credential_digest, reconnect_deadline_at
                   FROM external_workdir_grants WHERE workspace_id = ?1 ORDER BY grant_id"#,
            )?;
            statement
                .query_map(params![workspace_id], |row| {
                    Ok(ExternalWorkdirGrantRecord {
                        grant_id: row.get(0)?,
                        workspace_id: row.get(1)?,
                        workdir_id: row.get(2)?,
                        provider_instance_id: row.get(3)?,
                        display_name: row.get(4)?,
                        permissions: row.get(5)?,
                        created_by: row.get(6)?,
                        created_at: row.get(7)?,
                        expires_at: row.get(8)?,
                        generation: row.get::<_, i64>(9)? as u64,
                        status: row.get(10)?,
                        updated_at: row.get(11)?,
                        session_credential_digest: row.get(12)?,
                        reconnect_deadline_at: row.get(13)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Error::from)
        })
    }

    fn is_retired_external_workdir(&self, workspace: &str, workdir: &str) -> Result<bool> {
        self.with_conn(|conn| Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM external_workdir_cleanup_receipts WHERE workspace_id=?1 AND workdir_id=?2)", params![workspace,workdir], |row| row.get(0))?))
    }
    fn completed_external_workdir_receipt(
        &self,
        workspace: &str,
        grant: &str,
    ) -> Result<Option<(String, server_api::ExternalWorkdirGrantResponse)>> {
        self.completed_external_workdir_receipt_impl(workspace, grant)
    }
    fn retire_external_workdir_registration(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        response: &server_api::ExternalWorkdirGrantResponse,
        now: &str,
    ) -> Result<bool> {
        self.retire_external_workdir_registration_impl(expected, response, now)
    }
    fn external_workdir_cleanup_observation(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<(String, Vec<protocol::background_failure::StoredFailure>)> {
        self.with_conn(|conn| {
            let (state, raw): (String, Option<String>) = conn.query_row(
                "SELECT cleanup_state, cleanup_error FROM external_workdir_grants WHERE workspace_id = ?1 AND grant_id = ?2 UNION ALL SELECT 'completed',cleanup_document FROM external_workdir_cleanup_receipts WHERE workspace_id=?1 AND grant_id=?2",
                params![workspace_id, grant_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            // Older rows contain only a fixed category, not a structured cause.
            // Keep their cleanup state; never reconstruct evidence from that text.
            let failures = raw.as_deref()
                .map(crate::grant_cleanup_operation::diagnostic_failures)
                .unwrap_or_default();
            Ok((state, failures))
        })
    }

    fn external_workdir_cleanup_operation(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<crate::grant_cleanup_operation::LoadedCleanupOperation>> {
        self.with_conn(|conn| crate::grant_cleanup_operation::read(conn, workspace_id, grant_id))
    }
    fn external_workdir_legacy_completed(
        &self,
        workspace: &str,
        grant: &str,
    ) -> Result<Option<crate::grant_cleanup_operation::LoadedLegacyCleanup>> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::read_legacy_completed(conn, workspace, grant)
        })
    }
    fn begin_external_workdir_legacy_observation(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedLegacyCleanup,
        request: &crate::grant_cleanup_operation::CleanupRequest,
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::begin_legacy_observation(conn, expected, request, now)
        })
    }
    fn external_workdir_cleanup_intent(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Option<crate::grant_cleanup_operation::LoadedCleanupIntent>> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::read_intent(conn, workspace_id, grant_id)
        })
    }
    fn append_external_workdir_cleanup_intent_failures(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupIntent,
        failures: &[protocol::background_failure::BackgroundFailure],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupIntent> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::append_intent_failures(conn, expected, failures, now)
        })
    }
    fn external_workdir_cleanup_has_intent(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<bool> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::has_intent(conn, workspace_id, grant_id)
        })
    }
    fn begin_external_workdir_cleanup_operation(
        &self,
        request: &crate::grant_cleanup_operation::CleanupRequest,
        failures: &[protocol::background_failure::BackgroundFailure],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::CleanupAdmission> {
        self.with_conn_mut(|conn| {
            crate::grant_cleanup_operation::begin(conn, request, failures, now)
        })
    }
    fn validate_external_workdir_cleanup_release(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
    ) -> Result<()> {
        self.with_conn(|conn| crate::grant_cleanup_operation::validate_release(conn, expected))
    }
    fn confirm_external_workdir_cleanup_release(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation> {
        self.with_conn(|conn| crate::grant_cleanup_operation::confirm_release(conn, expected, now))
    }
    fn mark_external_workdir_cleanup_runtime_dispatched(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::mark_runtime_dispatched(conn, expected, now)
        })
    }
    fn record_external_workdir_cleanup_runtime_observation(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        status: crate::hosts::RuntimeOperationStatus,
        failures: &[protocol::background_failure::BackgroundFailure],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::record_runtime_observation(
                conn, expected, status, failures, now,
            )
        })
    }

    fn refresh_external_workdir_cleanup_runtime_request(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        generation: &str,
        attachments: &[worker_runtime::catalog::LogicalWorkdirAttachment],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::refresh_runtime_request(
                conn,
                expected,
                generation,
                attachments,
                now,
            )
        })
    }
    fn settle_external_workdir_cleanup_resources(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        attachments: &[worker_runtime::catalog::LogicalWorkdirAttachment],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::settle_resources(conn, expected, attachments, now)
        })
    }
    fn settle_external_workdir_cleanup_operation(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        observation: Option<&runtime_api::WorkerWorkdirAttachmentsOperationObservation>,
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::settle(conn, expected, observation, now)
        })
    }
    fn append_external_workdir_cleanup_failures(
        &self,
        expected: &crate::grant_cleanup_operation::LoadedCleanupOperation,
        failures: &[protocol::background_failure::BackgroundFailure],
        now: &str,
    ) -> Result<crate::grant_cleanup_operation::LoadedCleanupOperation> {
        self.with_conn(|conn| {
            crate::grant_cleanup_operation::append_failures(conn, expected, failures, now)
        })
    }

    fn record_external_workdir_connection_observation(
        &self,
        grant: &ExternalWorkdirGrantRecord,
        connection_generation: u64,
        reason: server_api::ExternalWorkdirConnectionClosedReason,
        failures: Option<&str>,
        now: &str,
    ) -> Result<bool> {
        self.with_conn(|conn| {
            crate::external_workdir_connection_observations::record(
                conn,
                grant,
                connection_generation,
                reason,
                failures,
                now,
            )
        })
    }

    fn external_workdir_connection_observations(
        &self,
        workspace_id: &str,
        grant_id: &str,
    ) -> Result<Vec<crate::external_workdir_connection_observations::ConnectionObservation>> {
        self.with_conn(|conn| {
            crate::external_workdir_connection_observations::read(conn, workspace_id, grant_id)
        })
    }

    fn activate_external_workdir_grant(
        &self,
        workspace_id: &str,
        grant_id: &str,
        provider_instance_id: &str,
        generation: u64,
        updated_at: &str,
    ) -> Result<bool> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute(
                r#"UPDATE external_workdir_grants
                   SET generation = ?4, status = 'online', updated_at = ?5, reconnect_deadline_at = NULL
                   WHERE workspace_id = ?1 AND grant_id = ?2 AND provider_instance_id = ?3
                     AND ((status = 'pending' AND generation = ?4)
                       OR (status = 'offline' AND generation + 1 = ?4))
                     AND session_credential_digest IS NOT NULL AND session_credential_digest != ''
                     AND julianday(reconnect_deadline_at) > julianday(?5)
                     AND (expires_at IS NULL OR julianday(expires_at) > julianday(?5))"#,
                params![
                    workspace_id,
                    grant_id,
                    provider_instance_id,
                    generation as i64,
                    updated_at,
                ],
            )?;
            if changed > 0 {
                tx.execute(
                    "UPDATE workdir_registry SET materialization_status = 'present', updated_at = ?3 WHERE workspace_id = ?1 AND external_grant_id = ?2",
                    params![workspace_id, grant_id, updated_at],
                )?;
            }
            tx.commit()?;
            Ok(changed > 0)
        })
    }

    fn update_external_workdir_grant_state(
        &self,
        workspace_id: &str,
        grant_id: &str,
        provider_instance_id: &str,
        generation: u64,
        status: &str,
        updated_at: &str,
    ) -> Result<bool> {
        if !matches!(status, "offline" | "revoked" | "expired") {
            return Err(Error::InvalidInput(
                "External Workdir state update requires offline, revoked or expired".into(),
            ));
        }
        let reconnect_deadline = if status == "offline" {
            Some(external_workdir_reconnect_deadline(updated_at)?)
        } else {
            None
        };
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let changed = tx.execute(
                r#"UPDATE external_workdir_grants
                   SET status = ?5, updated_at = ?6,
                       reconnect_deadline_at = CASE WHEN ?5 = 'offline' AND status = 'online'
                           THEN COALESCE(reconnect_deadline_at, ?7) ELSE reconnect_deadline_at END,
                       cleanup_state = CASE WHEN ?5 IN ('revoked', 'expired') THEN 'pending' ELSE cleanup_state END,
                       cleanup_error = CASE WHEN ?5 IN ('revoked', 'expired') THEN NULL ELSE cleanup_error END,
                       cleanup_updated_at = CASE WHEN ?5 IN ('revoked', 'expired') THEN ?6 ELSE cleanup_updated_at END
                   WHERE workspace_id = ?1 AND grant_id = ?2 AND provider_instance_id = ?3
                     AND generation = ?4 AND status NOT IN ('revoked', 'expired')"#,
                params![
                    workspace_id,
                    grant_id,
                    provider_instance_id,
                    generation as i64,
                    status,
                    updated_at,
                    reconnect_deadline,
                ],
            )?;
            if changed > 0 {
                if matches!(status, "revoked" | "expired") {
                    crate::grant_cleanup_operation::install_fresh_fence_intent(&tx, workspace_id, grant_id, updated_at)?;
                }
                tx.execute(
                    "UPDATE workdir_registry SET materialization_status = ?3, updated_at = ?4 WHERE workspace_id = ?1 AND external_grant_id = ?2",
                    params![
                        workspace_id,
                        grant_id,
                        "unknown",
                        updated_at,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(changed > 0)
        })
    }

    fn reconcile_external_workdir_grants_after_restart(
        &self,
        workspace_id: &str,
        now: &str,
    ) -> Result<Vec<String>> {
        let reconnect_deadline = external_workdir_reconnect_deadline(now)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let newly_expired = {
                let mut statement = tx.prepare(
                    "UPDATE external_workdir_grants
                     SET status='expired',updated_at=?2,cleanup_state='pending',cleanup_error=NULL,cleanup_updated_at=?2
                     WHERE workspace_id=?1 AND status IN ('pending','online','offline')
                       AND (session_credential_digest IS NULL OR session_credential_digest = ''
                         OR (expires_at IS NOT NULL AND julianday(expires_at)<=julianday(?2))
                         OR (reconnect_deadline_at IS NOT NULL AND julianday(reconnect_deadline_at)<=julianday(?2)))
                     RETURNING grant_id",
                )?;
                statement.query_map(params![workspace_id,now], |row| row.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for grant in newly_expired {
                crate::grant_cleanup_operation::install_fresh_fence_intent(&tx, workspace_id, &grant, now)?;
            }
            tx.execute(
                "UPDATE external_workdir_grants
                 SET status = 'offline', updated_at = ?2, reconnect_deadline_at = COALESCE(reconnect_deadline_at, ?3)
                 WHERE workspace_id = ?1 AND status = 'online'",
                params![workspace_id, now, reconnect_deadline],
            )?;
            tx.execute(
                "UPDATE workdir_registry SET materialization_status = 'unknown', updated_at = ?2
                 WHERE workspace_id = ?1 AND source_kind = 'external_grant'
                   AND external_grant_id IN (
                       SELECT grant_id FROM external_workdir_grants
                       WHERE workspace_id = ?1 AND status != 'online'
                   )",
                params![workspace_id, now],
            )?;
            let cleanup = {
                let mut statement = tx.prepare(
                    "SELECT grant.workdir_id
                     FROM external_workdir_grants grant
                     WHERE grant.workspace_id = ?1
                       AND grant.status IN ('revoked', 'expired')
                       AND grant.cleanup_state IN ('pending', 'retry_required', 'completed')
                     ORDER BY grant.workdir_id",
                )?;
                statement
                    .query_map(params![workspace_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            tx.commit()?;
            Ok(cleanup)
        })
    }

    fn update_external_workdir_cleanup_state(
        &self,
        workspace_id: &str,
        grant_id: &str,
        state: &str,
        error: Option<&str>,
        updated_at: &str,
    ) -> Result<bool> {
        if !matches!(state, "pending" | "retry_required" | "completed") {
            return Err(Error::InvalidInput(
                "invalid External Workdir cleanup state".to_string(),
            ));
        }
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let existing: Option<Option<String>> = tx.query_row(
                "SELECT cleanup_error FROM external_workdir_grants WHERE workspace_id=?1 AND grant_id=?2",
                params![workspace_id, grant_id], |row| row.get(0),
            ).optional()?;
            let Some(existing) = existing else { return Ok(false); };
            if !crate::grant_cleanup_operation::legacy_observation_only(existing.as_deref()) {
                return Err(Error::WorkdirAttachmentConflict(
                    "External cleanup operation requires conditional settlement".into(),
                ));
            }
            let changed = tx.execute(
                "UPDATE external_workdir_grants
                 SET cleanup_state = ?3, cleanup_error = ?4, cleanup_updated_at = ?5
                 WHERE workspace_id = ?1 AND grant_id = ?2
                   AND status IN ('revoked', 'expired')",
                params![workspace_id, grant_id, state, error, updated_at],
            )?;
            tx.commit()?;
            Ok(changed > 0)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn record_external_workdir_audit(
        &self,
        workspace_id: &str,
        actor_kind: &str,
        actor_key: &str,
        action: &str,
        grant_id: &str,
        operation_id: Option<&str>,
        outcome: &str,
        summary: &str,
        created_at: &str,
    ) -> Result<()> {
        if summary.len() > 500 || summary.chars().any(char::is_control) {
            return Err(Error::InvalidInput(
                "External Workdir audit summary is invalid".to_string(),
            ));
        }
        self.with_conn(|conn| {
            conn.execute(
                r#"INSERT INTO audit_events (
                    workspace_id, audit_event_id, created_at, actor_kind, actor_key,
                    actor_display, actor_source_kind, actor_source_key, action,
                    target_kind, target_id, outcome, request_id, summary
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL, NULL, ?6,
                          'external_workdir_grant', ?7, ?8, ?9, ?10)"#,
                params![
                    workspace_id,
                    format!("audit-{}", Uuid::now_v7()),
                    created_at,
                    actor_kind,
                    actor_key,
                    action,
                    grant_id,
                    outcome,
                    operation_id,
                    summary,
                ],
            )?;
            Ok(())
        })
    }

    fn require_worker_workdir_binding_admission(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        planned_workdir_ids: &[&str],
    ) -> Result<()> {
        self.with_conn(|conn| {
            managed_workdirs::require_worker_workdir_binding_admission_on(
                conn,
                workspace_id,
                worker,
                planned_workdir_ids,
            )
        })
    }

    fn list_worker_workdir_links_for_binding(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>> {
        self.with_conn(|conn| {
            managed_workdirs::list_worker_workdir_links_for_binding_on(conn, workspace_id, worker)
        })
    }

    fn reserve_worker_workdir_attachment(
        &self,
        workspace_id: &str,
        workdir_id: &str,
        reservation_id: &str,
        reserved_at: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            managed_workdirs::require_managed_workdir_admission_on(
                &tx, workspace_id, None, &[workdir_id], None,
            )?;
            let registered: bool = tx.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM workdir_registry
                    WHERE workspace_id = ?1 AND workdir_id = ?2
                )"#,
                params![workspace_id, workdir_id],
                |row| row.get(0),
            )?;
            if !registered {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir {workdir_id} is not registered in Workspace {workspace_id}"
                )));
            }
            let removal_pending: bool = tx.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM workdir_removal_operations
                    WHERE workspace_id = ?1 AND workdir_id = ?2 AND state = 'pending'
                )"#,
                params![workspace_id, workdir_id],
                |row| row.get(0),
            )?;
            if removal_pending {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir {workdir_id} has a pending durable removal operation"
                )));
            }
            let occupied: bool = tx.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM worker_workdir_links
                    WHERE workspace_id = ?1 AND workdir_id = ?2 AND unlinked_at IS NULL
                )"#,
                params![workspace_id, workdir_id],
                |row| row.get(0),
            )?;
            if occupied {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir {workdir_id} already has an active attachment"
                )));
            }
            tx.execute(
                r#"INSERT INTO worker_workdir_attachment_reservations (
                    workspace_id, workdir_id, reservation_id, reserved_at
                ) VALUES (?1, ?2, ?3, ?4)"#,
                params![workspace_id, workdir_id, reservation_id, reserved_at],
            )
            .map_err(|error| {
                if matches!(error, rusqlite::Error::SqliteFailure(ref code, _) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY || code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
                {
                    Error::WorkdirAttachmentConflict(format!(
                        "Workdir {workdir_id} already has a pending attachment reservation"
                    ))
                } else {
                    error.into()
                }
            })?;
            tx.commit()?;
            Ok(())
        })
    }

    fn release_worker_workdir_attachment_reservation(
        &self,
        workspace_id: &str,
        workdir_id: &str,
        reservation_id: &str,
    ) -> Result<()> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let owns_reservation: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_workdir_attachment_reservations
                 WHERE workspace_id=?1 AND workdir_id=?2 AND reservation_id=?3)",
                params![workspace_id, workdir_id, reservation_id],
                |row| row.get(0),
            )?;
            if !owns_reservation {
                tx.commit()?;
                return Ok(());
            }
            managed_workdirs::require_managed_workdir_admission_on(
                &tx,
                workspace_id,
                None,
                &[workdir_id],
                None,
            )?;
            tx.execute(
                r#"DELETE FROM worker_workdir_attachment_reservations
                   WHERE workspace_id = ?1 AND workdir_id = ?2 AND reservation_id = ?3"#,
                params![workspace_id, workdir_id, reservation_id],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    fn finalize_reserved_worker_workdir_attachment(
        &self,
        record: &WorkerWorkdirLinkRecord,
        reservation_id: &str,
    ) -> Result<WorkerWorkdirLinkRecord> {
        workdir::WorkdirAttachmentAlias::new(record.alias.clone()).map_err(|error| {
            Error::WorkdirAttachmentConflict(format!(
                "invalid Workdir attachment alias `{}`: {error}",
                record.alias
            ))
        })?;
        if record.unlinked_at.is_some() {
            return Err(Error::WorkdirAttachmentConflict(
                "reserved attachment finalization requires an active attachment".to_string(),
            ));
        }
        let mut record = record.clone();
        record.connection_id = uuid::Uuid::now_v7().to_string();
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            managed_workdirs::require_managed_workdir_admission_on(
                &tx,
                &record.workspace_id,
                Some(&record.worker),
                &[record.workdir_id.as_str()],
                None,
            )?;
            let owns_reservation: bool = tx.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM worker_workdir_attachment_reservations
                    WHERE workspace_id = ?1 AND workdir_id = ?2 AND reservation_id = ?3
                )"#,
                params![record.workspace_id, record.workdir_id, reservation_id],
                |row| row.get(0),
            )?;
            if !owns_reservation {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir {} attachment reservation is missing or owned by another spawn",
                    record.workdir_id
                )));
            }
            tx.execute(
                r#"INSERT INTO worker_workdir_links (
                    workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at, unlinked_at, connection_id
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)
                ON CONFLICT(workspace_id, runtime_id, worker_id, workdir_id, alias) DO UPDATE SET
                    capabilities = excluded.capabilities,
                    linked_at = excluded.linked_at,
                    connection_id = excluded.connection_id,
                    unlinked_at = NULL"#,
                params![
                    record.workspace_id,
                    record.worker.runtime_id,
                    record.worker.worker_id,
                    record.workdir_id,
                    record.alias,
                    encode_workdir_link_capabilities(record.capabilities)?,
                    record.linked_at,
                    record.connection_id,
                ],
            )
            .map_err(|error| {
                if matches!(error, rusqlite::Error::SqliteFailure(ref code, _) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
                {
                    Error::WorkdirAttachmentConflict(
                        "Worker or Workdir acquired another active attachment".to_string(),
                    )
                } else {
                    error.into()
                }
            })?;
            tx.execute(
                r#"DELETE FROM worker_workdir_attachment_reservations
                   WHERE workspace_id = ?1 AND workdir_id = ?2 AND reservation_id = ?3"#,
                params![record.workspace_id, record.workdir_id, reservation_id],
            )?;
            tx.commit()?;
            Ok(record.clone())
        })
    }

    fn attach_worker_workdir(
        &self,
        record: &WorkerWorkdirLinkRecord,
    ) -> Result<WorkerWorkdirLinkRecord> {
        workdir::WorkdirAttachmentAlias::new(record.alias.clone()).map_err(|error| {
            Error::WorkdirAttachmentConflict(format!(
                "invalid Workdir attachment alias `{}`: {error}",
                record.alias
            ))
        })?;
        if record.unlinked_at.is_some() {
            return Err(Error::WorkdirAttachmentConflict(
                "a new attachment cannot already be unlinked".to_string(),
            ));
        }
        let mut record = record.clone();
        record.connection_id = uuid::Uuid::now_v7().to_string();
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            managed_workdirs::require_managed_workdir_admission_on(
                &tx,
                &record.workspace_id,
                Some(&record.worker),
                &[record.workdir_id.as_str()],
                None,
            )?;
            let terminal: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM external_workdir_grants WHERE workspace_id=?1 AND workdir_id=?2 AND status IN ('revoked','expired'))",
                params![record.workspace_id, record.workdir_id], |row| row.get(0))?;
            if terminal {
                return Err(Error::WorkdirAttachmentConflict("External Workdir grant is terminal".into()));
            }
            let registered: bool = tx.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM workdir_registry
                    WHERE workspace_id = ?1 AND workdir_id = ?2
                )"#,
                params![record.workspace_id, record.workdir_id],
                |row| row.get(0),
            )?;
            if !registered {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir {} is not registered in Workspace {}",
                    record.workdir_id, record.workspace_id
                )));
            }
            let reserved: bool = tx.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM worker_workdir_attachment_reservations
                    WHERE workspace_id = ?1 AND workdir_id = ?2
                )"#,
                params![record.workspace_id, record.workdir_id],
                |row| row.get(0),
            )?;
            if reserved {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir {} has a pending attachment reservation",
                    record.workdir_id
                )));
            }
            // Ownership is keyed by Workdir, not by the requested local name.
            let active_for_workdir = tx
                .query_row(
                    r#"SELECT workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at, unlinked_at, connection_id
                       FROM worker_workdir_links
                       WHERE workspace_id = ?1 AND workdir_id = ?2 AND unlinked_at IS NULL"#,
                    params![record.workspace_id, record.workdir_id],
                    read_worker_workdir_link_record,
                )
                .optional()?;
            if let Some(mut active) = active_for_workdir {
                if active.worker != record.worker {
                    return Err(Error::WorkdirOccupied {
                        workdir_id: record.workdir_id.clone(),
                        runtime_id: active.worker.runtime_id,
                        worker_id: active.worker.worker_id,
                    });
                }
                let capabilities = active.capabilities.intersection(record.capabilities);
                if capabilities != active.capabilities {
                    tx.execute(
                        r#"UPDATE worker_workdir_links SET capabilities = ?1
                           WHERE workspace_id = ?2 AND runtime_id = ?3 AND worker_id = ?4
                             AND workdir_id = ?5 AND alias = ?6 AND unlinked_at IS NULL"#,
                        params![
                            encode_workdir_link_capabilities(capabilities)?,
                            active.workspace_id, active.worker.runtime_id, active.worker.worker_id,
                            active.workdir_id, active.alias,
                        ],
                    )?;
                    active.capabilities = capabilities;
                }
                tx.commit()?;
                return Ok(active);
            }
            let active_for_alias = tx
                .query_row(
                    r#"SELECT workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at, unlinked_at, connection_id
                       FROM worker_workdir_links
                       WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                         AND alias = ?4 AND unlinked_at IS NULL"#,
                    params![record.workspace_id, record.worker.runtime_id, record.worker.worker_id, record.alias],
                    read_worker_workdir_link_record,
                )
                .optional()?;
            if let Some(active) = active_for_alias {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Worker {}:{} attachment alias `{}` is already bound to Workdir {}",
                    record.worker.runtime_id, record.worker.worker_id, record.alias, active.workdir_id
                )));
            }
            // Direct attachments (including ordinary recovery/reconnection)
            // must share the same atomic removal fence as reserved attachments.
            let removal_pending: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM workdir_removal_operations WHERE workspace_id=?1 AND workdir_id=?2 AND state='pending')",
                params![record.workspace_id, record.workdir_id],
                |row| row.get(0),
            )?;
            if removal_pending {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir {} has a pending durable removal operation",
                    record.workdir_id
                )));
            }
            let write = tx.execute(
                r#"INSERT INTO worker_workdir_links (
                    workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at, unlinked_at, connection_id
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)
                ON CONFLICT(workspace_id, runtime_id, worker_id, workdir_id, alias) DO UPDATE SET
                    capabilities = excluded.capabilities,
                    linked_at = excluded.linked_at,
                    connection_id = excluded.connection_id,
                    unlinked_at = NULL"#,
                params![
                    record.workspace_id,
                    record.worker.runtime_id,
                    record.worker.worker_id,
                    record.workdir_id,
                    record.alias,
                    encode_workdir_link_capabilities(record.capabilities)?,
                    record.linked_at,
                    record.connection_id,
                ],
            );
            if let Err(error) = write {
                if matches!(error, rusqlite::Error::SqliteFailure(ref code, _) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
                {
                    return Err(Error::WorkdirAttachmentConflict(
                        "Worker or Workdir acquired another active attachment".to_string(),
                    ));
                }
                return Err(error.into());
            }
            tx.commit()?;
            Ok(record.clone())
        })
    }

    fn replace_worker_workdir_link_capabilities(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        active_links: &[WorkerWorkdirLinkRecord],
    ) -> Result<()> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            let planned_workdir_ids = active_links
                .iter()
                .map(|link| link.workdir_id.as_str())
                .collect::<Vec<_>>();
            managed_workdirs::require_managed_workdir_admission_on(
                &tx, workspace_id, Some(worker), &planned_workdir_ids, None,
            )?;
            let mut stmt = tx.prepare(
                r#"SELECT workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at, unlinked_at, connection_id
                   FROM worker_workdir_links
                   WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                     AND unlinked_at IS NULL"#,
            )?;
            let persisted = stmt
                .query_map(
                    params![workspace_id, worker.runtime_id, worker.worker_id],
                    read_worker_workdir_link_record,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);

            let mut persisted_identity = persisted
                .iter()
                .map(|link| (link.alias.as_str(), link.workdir_id.as_str(), link.connection_id.as_str()))
                .collect::<Vec<_>>();
            persisted_identity.sort_unstable();
            let mut requested_identity = active_links
                .iter()
                .map(|link| {
                    if link.workspace_id != workspace_id
                        || link.worker != *worker
                        || link.unlinked_at.is_some()
                    {
                        return Err(Error::WorkdirAttachmentConflict(
                            "Workdir capability replacement contains a foreign or inactive attachment"
                                .to_string(),
                        ));
                    }
                    workdir::WorkdirAttachmentAlias::new(link.alias.clone()).map_err(|error| {
                        Error::WorkdirAttachmentConflict(format!(
                            "invalid Workdir attachment alias `{}`: {error}",
                            link.alias
                        ))
                    })?;
                    Ok((link.alias.as_str(), link.workdir_id.as_str(), link.connection_id.as_str()))
                })
                .collect::<Result<Vec<_>>>()?;
            requested_identity.sort_unstable();
            if persisted_identity != requested_identity {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Worker {}:{} attachments changed during capability replacement",
                    worker.runtime_id, worker.worker_id
                )));
            }

            for link in active_links {
                let changed = tx.execute(
                    r#"UPDATE worker_workdir_links
                       SET capabilities = ?1
                       WHERE workspace_id = ?2 AND runtime_id = ?3 AND worker_id = ?4
                         AND workdir_id = ?5 AND alias = ?6 AND unlinked_at IS NULL"#,
                    params![
                        encode_workdir_link_capabilities(link.capabilities)?,
                        workspace_id,
                        worker.runtime_id,
                        worker.worker_id,
                        link.workdir_id,
                        link.alias,
                    ],
                )?;
                if changed != 1 {
                    return Err(Error::WorkdirAttachmentConflict(format!(
                        "Worker {}:{} attachment `{}` changed during capability replacement",
                        worker.runtime_id, worker.worker_id, link.alias
                    )));
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    fn detach_removal_workdir(
        &self,
        plan: &crate::retention::WorkerRemovalPlan,
        unlinked_at: &str,
    ) -> Result<Option<WorkerWorkdirLinkRecord>> {
        self.detach_worker_workdir_inner(
            Some(plan),
            &plan.workspace_id,
            &plan.worker,
            None,
            unlinked_at,
        )
    }

    fn detach_worker_workdir(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        expected_workdir_id: Option<&str>,
        unlinked_at: &str,
    ) -> Result<Option<WorkerWorkdirLinkRecord>> {
        self.detach_worker_workdir_inner(
            None,
            workspace_id,
            worker,
            expected_workdir_id,
            unlinked_at,
        )
    }

    fn detach_worker_workdir_connection(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        alias: &str,
        expected_connection_id: &str,
        unlinked_at: &str,
    ) -> Result<WorkerWorkdirLinkRecord> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            managed_workdirs::require_managed_workdir_admission_on(
                &tx,
                workspace_id,
                Some(worker),
                &[],
                None,
            )?;
            let active = tx
                .query_row(
                    r#"SELECT workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities,
                          linked_at, unlinked_at, connection_id
                   FROM worker_workdir_links
                   WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                     AND alias = ?4 AND connection_id = ?5 AND unlinked_at IS NULL"#,
                    params![
                        workspace_id,
                        worker.runtime_id,
                        worker.worker_id,
                        alias,
                        expected_connection_id
                    ],
                    read_worker_workdir_link_record,
                )
                .optional()?
                .ok_or_else(|| {
                    Error::WorkdirAttachmentConflict(format!(
                        "Workdir attachment `{alias}` connection changed during detach"
                    ))
                })?;
            let changed = tx.execute(
                r#"UPDATE worker_workdir_links SET unlinked_at = ?6
                   WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                     AND alias = ?4 AND connection_id = ?5 AND unlinked_at IS NULL"#,
                params![
                    workspace_id,
                    worker.runtime_id,
                    worker.worker_id,
                    alias,
                    expected_connection_id,
                    unlinked_at
                ],
            )?;
            if changed != 1 {
                return Err(Error::WorkdirAttachmentConflict(format!(
                    "Workdir attachment `{alias}` connection changed during detach"
                )));
            }
            tx.commit()?;
            Ok(WorkerWorkdirLinkRecord {
                unlinked_at: Some(unlinked_at.to_string()),
                ..active
            })
        })
    }

    fn restore_worker_workdir_connection(&self, record: &WorkerWorkdirLinkRecord) -> Result<()> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(
                conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            managed_workdirs::require_managed_workdir_admission_on(
                &tx,
                &record.workspace_id,
                Some(&record.worker),
                &[record.workdir_id.as_str()],
                None,
            )?;
            // Compensation reactivates only the same lifetime, never an intervening attach.
            let changed = tx.execute(
                r#"UPDATE worker_workdir_links SET unlinked_at = NULL
                   WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                     AND workdir_id = ?4 AND alias = ?5 AND connection_id = ?6
                     AND unlinked_at IS NOT NULL
                     AND NOT EXISTS (
                         SELECT 1 FROM worker_workdir_attachment_reservations
                         WHERE workspace_id = ?1 AND workdir_id = ?4
                     )"#,
                params![record.workspace_id, record.worker.runtime_id, record.worker.worker_id,
                        record.workdir_id, record.alias, record.connection_id],
            ).map_err(|error| {
                if matches!(error, rusqlite::Error::SqliteFailure(ref code, _) if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE) {
                    Error::WorkdirAttachmentConflict("Workdir acquired another active attachment during compensation".to_string())
                } else {
                    error.into()
                }
            })?;
            if changed != 1 {
                return Err(Error::WorkdirAttachmentConflict(
                    "Workdir attachment connection changed during compensation".to_string(),
                ));
            }
            tx.commit()?;
            Ok(())
        })
    }

    fn list_worker_workdir_links_page(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        limit: u32,
        offset: u32,
        connection_id: Option<&str>,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>> {
        self.list_worker_workdir_links_page_with_digest(
            workspace_id,
            worker,
            limit,
            offset,
            connection_id,
        )
        .map(|(links, _)| links)
    }

    fn list_worker_workdir_links_page_with_digest(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
        limit: u32,
        offset: u32,
        connection_id: Option<&str>,
    ) -> Result<(Vec<WorkerWorkdirLinkRecord>, String)> {
        validate_workdir_connection_page(limit, connection_id)?;
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut digest = WorkdirConnectionDigest::new(workspace_id, worker)?;
            {
                let mut stmt = tx.prepare(
                    "SELECT alias, connection_id, workdir_id, capabilities FROM worker_workdir_links
                     WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                       AND unlinked_at IS NULL ORDER BY alias"
                )?;
                let mut rows =
                    stmt.query(params![workspace_id, worker.runtime_id, worker.worker_id])?;
                while let Some(row) = rows.next()? {
                    let alias: String = row.get(0)?;
                    let id: String = row.get(1)?;
                    let workdir: String = row.get(2)?;
                    let capabilities =
                        decode_workdir_link_capabilities(&row.get::<_, String>(3)?, 3).map_err(
                            |_| Error::Store("invalid public connection capabilities".to_string()),
                        )?;
                    digest.add(&alias, &id, &workdir, capabilities)?;
                }
            }
            let mut stmt = tx.prepare(
                r#"SELECT workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities,
                          linked_at, unlinked_at, connection_id
                   FROM worker_workdir_links
                   WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                     AND unlinked_at IS NULL
                     AND (?6 IS NULL OR connection_id = ?6)
                   ORDER BY alias LIMIT ?4 OFFSET ?5"#,
            )?;
            let rows = stmt.query_map(
                params![
                    workspace_id,
                    worker.runtime_id,
                    worker.worker_id,
                    limit,
                    offset,
                    connection_id
                ],
                read_worker_workdir_link_record,
            )?;
            let links = rows.collect::<std::result::Result<Vec<_>, _>>()?;
            Ok((links, digest.finish()))
        })
    }

    fn worker_workdir_link_history_exists(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<bool> {
        self.with_conn(|conn| {
            let exists = conn.query_row(
                r#"SELECT EXISTS(
                    SELECT 1 FROM worker_workdir_links
                    WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3
                )"#,
                params![workspace_id, worker.runtime_id, worker.worker_id],
                |row| row.get(0),
            )?;
            Ok(exists)
        })
    }

    fn list_worker_workdir_links(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>> {
        self.with_conn(|conn| list_worker_workdir_links_on(conn, workspace_id, worker))
    }

    fn worker_workdir_projection_rows(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirProjectionRow>> {
        self.with_conn(|conn| {
            // Read only this Worker's active links and their exact Workdir rows in
            // one snapshot. A missing row is diagnostic evidence, not a detach.
            let records = workdir_registry_select_sql("WHERE workspace_id = ?1");
            let mut stmt = conn.prepare(&format!(
                "SELECT wr.*, l.alias, l.capabilities, l.linked_at
                 FROM worker_workdir_links l
                 LEFT JOIN ({records}) wr ON wr.workdir_id = l.workdir_id
                 WHERE l.workspace_id = ?1 AND l.runtime_id = ?2 AND l.worker_id = ?3
                   AND l.unlinked_at IS NULL
                 ORDER BY l.linked_at DESC"
            ))?;
            let rows = stmt.query_map(
                params![workspace_id, worker.runtime_id, worker.worker_id],
                |row| {
                    let capability_column = row.as_ref().column_index("capabilities")?;
                    let workdir = if row.get::<_, Option<String>>(0)?.is_some() {
                        Some(read_workdir_registry_record(row)?)
                    } else {
                        None
                    };
                    Ok(WorkerWorkdirProjectionRow {
                        alias: row.get("alias")?,
                        linked_at: row.get("linked_at")?,
                        capabilities: decode_workdir_link_capabilities(
                            &row.get::<_, String>(capability_column)?,
                            capability_column,
                        )?,
                        workdir,
                    })
                },
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    fn list_workdir_worker_links(
        &self,
        workspace_id: &str,
        workdir_id: &str,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                r#"SELECT workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at, unlinked_at, connection_id
                   FROM worker_workdir_links
                   WHERE workspace_id = ?1 AND workdir_id = ?2 AND unlinked_at IS NULL
                   ORDER BY linked_at DESC"#,
            )?;
            let rows = stmt.query_map(
                params![workspace_id, workdir_id],
                read_worker_workdir_link_record,
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Error::from)
        })
    }

    fn latest_workdir_worker_link(
        &self,
        workspace_id: &str,
        workdir_id: &str,
    ) -> Result<Option<WorkerWorkdirLinkRecord>> {
        self.with_conn(|conn| latest_workdir_worker_link_on(conn, workspace_id, workdir_id))
    }
}

pub(crate) fn list_worker_workdir_links_on(
    conn: &Connection,
    workspace_id: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Vec<WorkerWorkdirLinkRecord>> {
    let mut stmt = conn.prepare(
        r#"SELECT workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at, unlinked_at, connection_id
           FROM worker_workdir_links
           WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3 AND unlinked_at IS NULL
           ORDER BY linked_at DESC"#,
    )?;
    let rows = stmt.query_map(
        params![workspace_id, worker.runtime_id, worker.worker_id],
        read_worker_workdir_link_record,
    )?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Error::from)
}

pub(crate) fn latest_workdir_worker_link_on(
    conn: &Connection,
    workspace_id: &str,
    workdir_id: &str,
) -> Result<Option<WorkerWorkdirLinkRecord>> {
    conn.query_row(
        r#"SELECT workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities, linked_at, unlinked_at, connection_id
           FROM worker_workdir_links
           WHERE workspace_id = ?1 AND workdir_id = ?2
           ORDER BY linked_at DESC, rowid DESC
           LIMIT 1"#,
        params![workspace_id, workdir_id],
        read_worker_workdir_link_record,
    ).optional().map_err(Error::from)
}

fn flow_source_name(path: &str) -> Result<String> {
    let file_name = path
        .rsplit('/')
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::Store("Flow source path has no file name".to_string()))?;
    let name = file_name
        .strip_suffix(".dcdl")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::Store("Flow source path must end in .dcdl".to_string()))?;
    flow::FlowSelector::builtin(name)
        .map_err(|error| Error::Store(format!("invalid Flow source slug: {error}")))?;
    Ok(name.to_string())
}

fn read_flow_source_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<FlowSourceRecord> {
    let source_kind = match row.get::<_, String>(2)?.as_str() {
        "builtin" => FlowSourceKind::Builtin,
        "workspace" => FlowSourceKind::Workspace,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                format!("invalid Flow source kind {other:?}").into(),
            ));
        }
    };
    Ok(FlowSourceRecord {
        workspace_id: row.get(0)?,
        flow_id: row.get(1)?,
        source_kind,
        name: row.get(3)?,
        path: row.get(4)?,
        content: row.get(5)?,
        content_digest: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn read_flow_source_content_record(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<FlowSourceContentRecord> {
    let definition_json = row.get::<_, String>(4)?;
    let definition = serde_json::from_str(&definition_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(FlowSourceContentRecord {
        workspace_id: row.get(0)?,
        flow_id: row.get(1)?,
        content: row.get(2)?,
        content_digest: row.get(3)?,
        definition,
        created_at: row.get(5)?,
    })
}

fn read_workspace_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkspaceRecord> {
    Ok(WorkspaceRecord {
        workspace_id: row.get(0)?,
        owner_account_id: row.get(1)?,
        display_name: row.get(2)?,
        state: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn read_workspace_signing_identity(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<WorkspaceSigningIdentityRecord> {
    Ok(WorkspaceSigningIdentityRecord {
        workspace_id: row.get(0)?,
        key_id: row.get(1)?,
        algorithm: row.get(2)?,
        public_key: row.get(3)?,
        public_key_fingerprint: row.get(4)?,
        private_material_ref: row.get(5)?,
        state: row.get(6)?,
        created_at: row.get(7)?,
        provisioned_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn read_workspace_signing_identity_provisioning_operation(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<WorkspaceSigningIdentityProvisioningOperation> {
    Ok(WorkspaceSigningIdentityProvisioningOperation {
        operation_key: row.get(0)?,
        request_fingerprint: row.get(1)?,
        operation_kind: row.get(2)?,
        workspace_id: row.get(3)?,
        key_id: row.get(4)?,
        private_material_ref: row.get(5)?,
        actor_account_id: row.get(6)?,
        state: row.get(7)?,
        created_at: row.get(8)?,
        completed_at: row.get(9)?,
    })
}

fn repository_registration_intent_matches(
    existing: &RepositoryRecord,
    requested: &RepositoryRecord,
) -> bool {
    existing.workspace_id == requested.workspace_id
        && existing.repository_key == requested.repository_key
        && existing.kind == requested.kind
        && existing.provider == requested.provider
        && existing.source == requested.source
        && existing.default_ref == requested.default_ref
        && existing.source_fingerprint == requested.source_fingerprint
}

fn validate_repository_record_identity(record: &RepositoryRecord) -> Result<()> {
    server_api::validate_repository_key(&record.repository_key)
        .map_err(|error| Error::InvalidInput(format!("invalid Repository key: {error}")))?;
    Ok(())
}

pub(crate) fn read_repository_by_key(
    conn: &Connection,
    workspace_id: &str,
    repository_key: &str,
) -> Result<Option<RepositoryRecord>> {
    conn.query_row(
        r#"SELECT workspace_id, repository_id, repository_key, kind, provider,
                  source_kind, source_uri, default_ref,
                  source_fingerprint, observed_status, observed_at, created_at, updated_at
           FROM repositories
           WHERE workspace_id = ?1 AND repository_key = ?2"#,
        params![workspace_id, repository_key],
        read_repository_record,
    )
    .optional()
    .map_err(Error::from)
}

fn read_repository_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<RepositoryRecord> {
    let source_kind_value = row.get::<_, String>(5)?;
    let source_kind = server_api::RepositorySourceKind::parse(&source_kind_value)
        .unwrap_or(server_api::RepositorySourceKind::Invalid);
    let source_fingerprint = row.get::<_, String>(8)?;
    let mut source = RepositorySource {
        kind: source_kind,
        uri: row.get(6)?,
    };
    let observed_status_value = row.get::<_, String>(9)?;
    let mut observed_status = RepositoryObservedStatus::parse(&observed_status_value)
        .unwrap_or(RepositoryObservedStatus::Invalid);
    if crate::repository_source::repository_source_fingerprint(&source) != source_fingerprint {
        source.kind = server_api::RepositorySourceKind::Invalid;
        observed_status = RepositoryObservedStatus::Invalid;
    }
    Ok(RepositoryRecord {
        workspace_id: row.get(0)?,
        repository_id: row.get(1)?,
        repository_key: row.get(2)?,
        kind: row.get(3)?,
        provider: row.get(4)?,
        source,
        default_ref: row.get(7)?,
        source_fingerprint,
        observed_status,
        observed_at: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

fn account_select_sql(where_clause: &str) -> String {
    format!(
        "SELECT account_id, kind, handle, display_name, created_at, updated_at FROM accounts {where_clause}"
    )
}

fn read_runtime_removal_operation(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<RuntimeRemovalOperation> {
    let state_value = row.get::<_, String>(6)?;
    let state = RuntimeRemovalOperationState::parse(&state_value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            error.to_string().into(),
        )
    })?;
    let expected_binding_id = row.get(4)?;
    let config_digest = row.get(5)?;
    Ok(RuntimeRemovalOperation {
        operation_id: row.get(0)?,
        workspace_id: row.get(1)?,
        runtime_id: row.get(2)?,
        request_fingerprint: row.get(3)?,
        expected_binding_id,
        config_digest,
        state,
        failure_category: row.get(7)?,
        binding_removed: row.get::<_, i64>(8)? != 0,
        runtime_registration_removed: row.get::<_, Option<i64>>(9)?.map(|value| value != 0),
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        completed_at: row.get(12)?,
    })
}

const RUNTIME_REMOVAL_OPERATION_SELECT: &str = "SELECT operation_id, workspace_id, runtime_id, request_fingerprint, \
            expected_binding_id, config_digest, state, failure_category, \
            binding_removed, runtime_registration_removed, created_at, updated_at, completed_at \
     FROM runtime_removal_operations";

fn load_runtime_removal_operation(
    conn: &Connection,
    operation_id: &str,
) -> Result<Option<RuntimeRemovalOperation>> {
    conn.query_row(
        &format!("{RUNTIME_REMOVAL_OPERATION_SELECT} WHERE operation_id = ?1"),
        params![operation_id],
        read_runtime_removal_operation,
    )
    .optional()
    .map_err(Error::from)
}

fn runtime_removal_preflight(
    conn: &Connection,
    workspace_id: &str,
    runtime_id: &str,
    expected_binding_id: &str,
) -> Result<()> {
    let binding_id = conn
        .query_row(
            "SELECT binding_id FROM workspace_runtime_bindings \
             WHERE workspace_id = ?1 AND runtime_id = ?2",
            params![workspace_id, runtime_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let Some(binding_id) = binding_id else {
        return Err(Error::RuntimeBindingNotFound {
            runtime_id: runtime_id.to_string(),
        });
    };
    if binding_id != expected_binding_id {
        return Err(Error::RuntimeBindingIdConflict {
            expected: Some(expected_binding_id.to_owned()),
            actual: Some(binding_id),
        });
    }

    let guards = [
        (
            "other_workspace_binding",
            "SELECT EXISTS(SELECT 1 FROM workspace_runtime_bindings \
             WHERE runtime_id = ?1 AND workspace_id <> ?2 AND revoked_at IS NULL)",
        ),
        (
            "active_worker",
            "SELECT EXISTS(SELECT 1 FROM worker_registry WHERE runtime_id = ?1)",
        ),
        (
            "active_workdir",
            "SELECT EXISTS(SELECT 1 FROM workdir_registry WHERE runtime_id = ?1)",
        ),
        (
            "active_workdir_attachment",
            "SELECT EXISTS(SELECT 1 FROM worker_workdir_links \
             WHERE runtime_id = ?1 AND unlinked_at IS NULL)",
        ),
        (
            "worker_create_or_restore",
            "SELECT EXISTS(SELECT 1 FROM worker_create_reservations \
             WHERE runtime_id = ?1 AND state <> 'removed')",
        ),
        (
            "workdir_create",
            "SELECT EXISTS(SELECT 1 FROM workdir_create_operations \
             WHERE resolved_runtime_id = ?1 AND state = 'pending')",
        ),
        (
            "worker_removal",
            "SELECT EXISTS(SELECT 1 FROM worker_removal_operations \
             WHERE runtime_id = ?1 AND state IN ('planned', 'executing', 'failed'))",
        ),
        (
            "workdir_removal",
            "SELECT EXISTS(SELECT 1 FROM workdir_removal_operations \
             WHERE runtime_id = ?1 AND state IN ('pending', 'failed') AND retryable = 1)",
        ),
    ];
    for (category, sql) in guards {
        let blocked = if category == "other_workspace_binding" {
            conn.query_row(sql, params![runtime_id, workspace_id], |row| {
                row.get::<_, bool>(0)
            })?
        } else {
            conn.query_row(sql, params![runtime_id], |row| row.get::<_, bool>(0))?
        };
        if blocked {
            return Err(Error::RuntimeBindingConflict(format!(
                "runtime_removal_{category}_blocked"
            )));
        }
    }
    Ok(())
}

fn read_workspace_runtime_binding(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<WorkspaceRuntimeBinding> {
    let authentication_mode = match row.get::<_, String>(7)?.as_str() {
        "legacy_server_issuer" => WorkspaceRuntimeAuthenticationMode::LegacyServerIssuer,
        "workspace_identity" => WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
        value => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                format!("unknown Workspace Runtime authentication mode {value}").into(),
            ));
        }
    };
    Ok(WorkspaceRuntimeBinding {
        workspace_id: row.get(0)?,
        runtime_id: row.get(1)?,
        display_name: row.get(2)?,
        base_url: row.get(3)?,
        public_key: row.get(4)?,
        public_key_fingerprint: row.get(5)?,
        binding_id: row.get(6)?,
        authentication_mode,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
        revoked_at: row.get(10)?,
    })
}

pub(crate) fn validate_identifier(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() || value.trim() != value {
        return Err(Error::InvalidInput(format!(
            "{field} must be non-empty and must not contain surrounding whitespace"
        )));
    }
    Ok(())
}

pub(crate) fn validate_non_empty(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(Error::InvalidInput(format!("{field} must not be empty")));
    }
    Ok(())
}

pub(crate) fn validate_runtime_base_url(base_url: &str) -> Result<()> {
    let base_url = base_url.trim();
    if base_url.starts_with("http://")
        || base_url.starts_with("https://")
        || base_url == "in-process://embedded"
    {
        Ok(())
    } else {
        Err(Error::InvalidInput(
            "Runtime base_url must be an absolute http/https URL or the embedded Runtime endpoint"
                .to_string(),
        ))
    }
}

pub fn normalize_runtime_public_key(public_key: &str) -> Result<(String, String)> {
    let bytes = worker_runtime::auth::decode_public_key(public_key)
        .map_err(|err| Error::InvalidInput(format!("invalid Runtime public key: {err}")))?;
    let canonical = worker_runtime::auth::encode_public_key(&bytes);
    let digest = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let fingerprint = format!("sha256:{digest}");
    Ok((canonical, fingerprint))
}

pub(crate) fn normalize_workspace_runtime_binding_key(
    record: &mut WorkspaceRuntimeBinding,
) -> Result<()> {
    let (canonical, fingerprint) = normalize_runtime_public_key(&record.public_key)?;
    if !record.public_key_fingerprint.is_empty() && record.public_key_fingerprint != fingerprint {
        return Err(Error::InvalidInput(
            "Runtime public key fingerprint does not match the public key".into(),
        ));
    }
    record.public_key = canonical;
    record.public_key_fingerprint = fingerprint;
    #[cfg(not(test))]
    if record.authentication_mode == WorkspaceRuntimeAuthenticationMode::LegacyServerIssuer
        && record.runtime_id != crate::hosts::EMBEDDED_RUNTIME_ID
    {
        return Err(Error::InvalidInput(
            "legacy Server issuer authentication is reserved for the embedded Runtime".into(),
        ));
    }
    if let Some(revoked_at) = &record.revoked_at {
        validate_non_empty("revoked_at", revoked_at)?;
    }
    Ok(())
}

fn map_runtime_binding_write_error(err: rusqlite::Error) -> Error {
    if matches!(
        &err,
        rusqlite::Error::SqliteFailure(error, _)
            if error.code == rusqlite::ErrorCode::ConstraintViolation
    ) {
        Error::RuntimeBindingConflict(
            "the Runtime id or public key fingerprint is already bound in this Workspace".into(),
        )
    } else {
        Error::from(err)
    }
}

fn read_account_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<AccountRecord> {
    Ok(AccountRecord {
        account_id: row.get(0)?,
        kind: row.get(1)?,
        handle: row.get(2)?,
        display_name: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn user_select_sql(where_clause: &str) -> String {
    format!(
        "SELECT user_id, account_id, handle, display_name, created_at, updated_at FROM users {where_clause}"
    )
}

fn read_user_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserRecord> {
    Ok(UserRecord {
        user_id: row.get(0)?,
        account_id: row.get(1)?,
        handle: row.get(2)?,
        display_name: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn passkey_select_sql(where_clause: &str) -> String {
    format!(
        "SELECT credential_id, user_id, public_key_cose, transports_json, sign_count, created_at, last_used_at FROM passkey_credentials {where_clause}"
    )
}

fn read_passkey_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<server_api::PasskeySummary> {
    Ok(server_api::PasskeySummary {
        key_reference: row.get(0)?,
        created_at: row.get(1)?,
        last_used_at: row.get(2)?,
        normal_login_verified_at: row.get(3)?,
    })
}

fn read_passkey_credential_record(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<PasskeyCredentialRecord> {
    Ok(PasskeyCredentialRecord {
        credential_id: row.get(0)?,
        user_id: row.get(1)?,
        public_key_cose: row.get(2)?,
        transports_json: row.get(3)?,
        sign_count: row.get(4)?,
        created_at: row.get(5)?,
        last_used_at: row.get(6)?,
    })
}

fn auth_challenge_select_sql(where_clause: &str) -> String {
    format!(
        "SELECT challenge_id, ceremony, challenge, user_id, rp_id, origin, state_json, expires_at, created_at, consumed_at FROM auth_challenges {where_clause}"
    )
}

fn read_auth_challenge_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuthChallengeRecord> {
    Ok(AuthChallengeRecord {
        challenge_id: row.get(0)?,
        ceremony: row.get(1)?,
        challenge: row.get(2)?,
        user_id: row.get(3)?,
        rp_id: row.get(4)?,
        origin: row.get(5)?,
        state_json: row.get(6)?,
        expires_at: row.get(7)?,
        created_at: row.get(8)?,
        consumed_at: row.get(9)?,
    })
}

fn browser_session_select_sql(where_clause: &str) -> String {
    format!(
        "SELECT session_id, token_hash, user_id, created_at, expires_at, revoked_at FROM browser_sessions {where_clause}"
    )
}

fn read_browser_session_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<BrowserSessionRecord> {
    Ok(BrowserSessionRecord {
        session_id: row.get(0)?,
        token_hash: row.get(1)?,
        user_id: row.get(2)?,
        created_at: row.get(3)?,
        expires_at: row.get(4)?,
        revoked_at: row.get(5)?,
    })
}

fn api_token_select_sql(where_clause: &str) -> String {
    format!(
        "SELECT token_id, token_hash, user_id, label, created_at, expires_at, revoked_at, last_used_at FROM api_tokens {where_clause}"
    )
}

fn read_api_token_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiTokenRecord> {
    Ok(ApiTokenRecord {
        token_id: row.get(0)?,
        token_hash: row.get(1)?,
        user_id: row.get(2)?,
        label: row.get(3)?,
        created_at: row.get(4)?,
        expires_at: row.get(5)?,
        revoked_at: row.get(6)?,
        last_used_at: row.get(7)?,
    })
}

fn device_login_select_sql(where_clause: &str) -> String {
    format!(
        "SELECT device_code, user_code, verification_uri, client_name, user_id, api_token_id, issued_access_token, created_at, expires_at, approved_at, consumed_at FROM device_login_flows {where_clause}"
    )
}

fn read_device_login_flow_record(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<DeviceLoginFlowRecord> {
    Ok(DeviceLoginFlowRecord {
        device_code: row.get(0)?,
        user_code: row.get(1)?,
        verification_uri: row.get(2)?,
        client_name: row.get(3)?,
        user_id: row.get(4)?,
        api_token_id: row.get(5)?,
        issued_access_token: row.get(6)?,
        created_at: row.get(7)?,
        expires_at: row.get(8)?,
        approved_at: row.get(9)?,
        consumed_at: row.get(10)?,
    })
}

const WORKDIR_LINK_CAPABILITY_ENCODINGS: &[(workdir::WorkdirSessionCapabilities, &str)] = &[
    (workdir::WorkdirSessionCapabilities::ALL, "all"),
    (workdir::WorkdirSessionCapabilities::READ_ONLY, "read_only"),
    (
        workdir::WorkdirSessionCapabilities::READ_WRITE,
        "read_write",
    ),
    (
        workdir::WorkdirSessionCapabilities::COMMAND_ONLY,
        "command_only",
    ),
    (
        workdir::WorkdirSessionCapabilities::READ_ONLY
            .union(workdir::WorkdirSessionCapabilities::COMMAND_ONLY),
        "read_command",
    ),
];

fn encode_workdir_link_capabilities(
    capabilities: workdir::WorkdirSessionCapabilities,
) -> Result<&'static str> {
    WORKDIR_LINK_CAPABILITY_ENCODINGS
        .iter()
        .find_map(|(candidate, encoded)| (*candidate == capabilities).then_some(*encoded))
        .ok_or_else(|| {
            Error::InvalidInput(
                "Workdir attachment capabilities must be exactly all, read_only, read_write, command_only, or read_command"
                    .to_string(),
            )
        })
}

fn decode_workdir_link_capabilities(
    value: &str,
    column: usize,
) -> rusqlite::Result<workdir::WorkdirSessionCapabilities> {
    WORKDIR_LINK_CAPABILITY_ENCODINGS
        .iter()
        .find_map(|(capabilities, encoded)| (*encoded == value).then_some(*capabilities))
        .ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                format!("invalid Worker Workdir link capabilities {value:?}").into(),
            )
        })
}

fn read_worker_workdir_link_record(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<WorkerWorkdirLinkRecord> {
    let capabilities = decode_workdir_link_capabilities(&row.get::<_, String>(5)?, 5)?;
    Ok(WorkerWorkdirLinkRecord {
        workspace_id: row.get(0)?,
        worker: RuntimeWorkerRef::new(row.get::<_, String>(1)?, row.get::<_, String>(2)?),
        workdir_id: row.get(3)?,
        alias: row.get(4)?,
        capabilities,
        linked_at: row.get(6)?,
        unlinked_at: row.get(7)?,
        connection_id: row.get(8)?,
    })
}

// The receipt/disposition commit precedes physical cleanup. An error here is
// safely retried with the same expected digest/reason, not a new execution.
fn reclaim_backend_job_input_storage(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA secure_delete=ON; VACUUM;")?;
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return Err(Error::Store(
            "Backend Job input retired; SQLite body cleanup blocked by a reader, retry retirement"
                .into(),
        ));
    }
    Ok(())
}

fn backend_job_deadline(now: &str, timeout_seconds: u32) -> Result<String> {
    let now = chrono::DateTime::parse_from_rfc3339(now)
        .map_err(|error| Error::InvalidInput(format!("invalid Backend Job timestamp: {error}")))?;
    Ok((now + chrono::Duration::seconds(i64::from(timeout_seconds))).to_rfc3339())
}

fn backend_job_has_unfinished_execution(
    conn: &Connection,
    workspace_id: &str,
    job_id: &str,
) -> Result<bool> {
    for attempt in backend_job_recovery_store::history(conn, workspace_id, job_id)? {
        if !backend_job_recovery_store::execution_finished(conn, workspace_id, &attempt)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_active_backend_job_for_resource(
    conn: &Connection,
    workspace_id: &str,
    resource_key: &str,
) -> Result<Option<BackendJobRecord>> {
    // A fence row's presence alone is insufficient: validate the retained exact
    // binding through the same predicate as settlement/retry. Management removal
    // may still be pending or failed after execution has ended.
    let ids = conn
        .prepare(
            "SELECT job_id FROM backend_jobs WHERE workspace_id=?1 AND resource_key=?2
         ORDER BY created_at, job_id",
        )?
        .query_map(params![workspace_id, resource_key], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        let job = read_backend_job(conn, workspace_id, &id)?
            .ok_or_else(|| Error::Store("Backend Job resource owner disappeared".into()))?;
        if matches!(
            job.state,
            BackendJobState::Pending | BackendJobState::Finalizing
        ) || backend_job_has_unfinished_execution(conn, workspace_id, &id)?
        {
            return Ok(Some(job));
        }
    }
    Ok(None)
}

/// Purge authority comes from the immutable request and exact attempt/Worker/input
/// binding, never from a profile or purpose string.
pub(crate) fn terminal_journal_job_worker(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<bool> {
    let identity: Option<(String, String)> = conn.query_row(
        "SELECT job_id, attempt_id FROM backend_job_attempts WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",
        params![workspace, worker.runtime_id, worker.worker_id], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    let Some((job_id, attempt_id)) = identity else {
        return Ok(false);
    };
    let job = read_backend_job(conn, workspace, &job_id)?
        .ok_or_else(|| Error::Store("Journal cleanup Job missing".into()))?;
    let attempt = read_backend_job_attempt(conn, workspace, &job_id, &attempt_id)?
        .ok_or_else(|| Error::Store("Journal cleanup attempt missing".into()))?;
    job.request.validate()?;
    Ok(job.request.grants.subjektiv_journal.is_some()
        && attempt.state.terminal()
        && attempt.worker.as_ref() == Some(worker)
        && attempt.input_digest == job.input_digest)
}

fn read_backend_job(
    conn: &Connection,
    workspace_id: &str,
    job_id: &str,
) -> Result<Option<BackendJobRecord>> {
    let row = conn.query_row(
        "SELECT request_json, intent_fingerprint, state, current_attempt, result_json, result_digest, failure_category, failure_detail, created_at, updated_at, completed_at, input_digest, input_disposition, failure_cause FROM backend_jobs WHERE workspace_id = ?1 AND job_id = ?2",
        params![workspace_id, job_id],
        |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?, row.get::<_, Option<String>>(7)?, row.get::<_, String>(8)?,
            row.get::<_, String>(9)?, row.get::<_, Option<String>>(10)?, row.get::<_, String>(11)?, row.get::<_, String>(12)?, row.get::<_, Option<String>>(13)?,
        )),
    ).optional()?;
    let Some((
        request_json,
        intent_fingerprint,
        state,
        current_attempt,
        result_json,
        result_digest,
        failure_category,
        failure_detail,
        created_at,
        updated_at,
        completed_at,
        input_digest,
        input_disposition,
        failure_cause,
    )) = row
    else {
        return Ok(None);
    };
    let request_value: serde_json::Value = serde_json::from_str(&request_json)
        .map_err(|error| Error::Store(format!("invalid stored Backend Job request: {error}")))?;
    if request_value.get("input").is_none() {
        return Err(Error::Store(
            "stored Backend Job input field is missing".into(),
        ));
    }
    let request: BackendJobRequest = serde_json::from_value(request_value)
        .map_err(|error| Error::Store(format!("invalid stored Backend Job request: {error}")))?;
    let result = result_json
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(|error| Error::Store(format!("invalid stored Backend Job result: {error}")))?;
    let current_attempt = u8::try_from(current_attempt)
        .map_err(|_| Error::Store("Backend Job attempt number is out of range".to_string()))?;
    Ok(Some(BackendJobRecord {
        workspace_id: workspace_id.to_string(),
        request,
        intent_fingerprint,
        input_digest,
        input_disposition: serde_json::from_value(serde_json::Value::String(input_disposition))
            .map_err(|e| Error::Store(format!("invalid Job input disposition: {e}")))?,
        state: BackendJobState::parse(&state)?,
        current_attempt,
        result,
        result_digest,
        failure_category,
        failure_detail,
        failure_cause: failure_cause.map(crate::backend_job::StoredFailure::from_storage),
        created_at,
        updated_at,
        completed_at,
    }))
}

fn read_backend_job_attempt(
    conn: &Connection,
    workspace_id: &str,
    job_id: &str,
    attempt_id: &str,
) -> Result<Option<BackendJobAttemptRecord>> {
    let row = conn.query_row(
        "SELECT attempt, input_digest, state, runtime_id, worker_id, runtime_run_id, dispatched_at, deadline_at, result_json, result_digest, failure_category, failure_detail, worker_cleanup_state, worker_cleanup_failure_category, worker_cleanup_failure_detail, worker_cleanup_updated_at, worker_cleanup_completed_at, created_at, updated_at, completed_at, allocation_precluded_at, failure_cause, worker_cleanup_failure_cause, result_application_disposition, result_application_recorded_at FROM backend_job_attempts WHERE workspace_id = ?1 AND job_id = ?2 AND attempt_id = ?3",
        params![workspace_id, job_id, attempt_id],
        |row| Ok((
            row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?, row.get::<_, String>(7)?, row.get::<_, Option<String>>(8)?,
            row.get::<_, Option<String>>(9)?, row.get::<_, Option<String>>(10)?, row.get::<_, Option<String>>(11)?,
            row.get::<_, Option<String>>(12)?, row.get::<_, Option<String>>(13)?, row.get::<_, Option<String>>(14)?,
            row.get::<_, Option<String>>(15)?, row.get::<_, Option<String>>(16)?, row.get::<_, String>(17)?,
            row.get::<_, String>(18)?, row.get::<_, Option<String>>(19)?, row.get::<_, Option<String>>(20)?,
            row.get::<_, Option<String>>(21)?, row.get::<_, Option<String>>(22)?,
            row.get::<_, Option<String>>(23)?, row.get::<_, Option<String>>(24)?,
        )),
    ).optional()?;
    let Some((
        attempt,
        input_digest,
        state,
        runtime_id,
        worker_id,
        runtime_run_id,
        dispatched_at,
        deadline_at,
        result_json,
        result_digest,
        failure_category,
        failure_detail,
        worker_cleanup_state,
        worker_cleanup_failure_category,
        worker_cleanup_failure_detail,
        worker_cleanup_updated_at,
        worker_cleanup_completed_at,
        created_at,
        updated_at,
        completed_at,
        allocation_precluded_at,
        failure_cause,
        worker_cleanup_failure_cause,
        result_application_disposition,
        result_application_recorded_at,
    )) = row
    else {
        return Ok(None);
    };
    let worker = match (runtime_id, worker_id) {
        (Some(runtime_id), Some(worker_id)) => Some(RuntimeWorkerRef::new(runtime_id, worker_id)),
        (None, None) => None,
        _ => {
            return Err(Error::Store(
                "Backend Job attempt has a partial Worker binding".to_string(),
            ));
        }
    };
    let result = result_json
        .map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(|error| {
            Error::Store(format!(
                "invalid stored Backend Job attempt result: {error}"
            ))
        })?;
    let attempt = u8::try_from(attempt)
        .map_err(|_| Error::Store("Backend Job attempt number is out of range".to_string()))?;
    Ok(Some(BackendJobAttemptRecord {
        workspace_id: workspace_id.to_string(),
        job_id: job_id.to_string(),
        attempt_id: attempt_id.to_string(),
        attempt,
        input_digest,
        state: BackendJobAttemptState::parse(&state)?,
        worker,
        runtime_run_id,
        dispatched_at,
        allocation_precluded_at,
        deadline_at,
        result,
        result_digest,
        failure_category,
        failure_detail,
        failure_cause: failure_cause.map(crate::backend_job::StoredFailure::from_storage),
        worker_cleanup_failure_cause: worker_cleanup_failure_cause
            .map(crate::backend_job::StoredFailure::from_storage),
        result_application_disposition: result_application_disposition
            .as_deref()
            .map(JobResultApplicationDisposition::parse)
            .transpose()?,
        result_application_recorded_at,
        worker_cleanup_state: worker_cleanup_state
            .as_deref()
            .map(BackendJobWorkerCleanupState::parse)
            .transpose()?,
        worker_cleanup_failure_category,
        worker_cleanup_failure_detail,
        worker_cleanup_updated_at,
        worker_cleanup_completed_at,
        created_at,
        updated_at,
        completed_at,
    }))
}

fn worker_registry_select_sql(where_clause: &str) -> String {
    format!(
        "SELECT workspace_id, runtime_id, worker_id, display_name, profile, \
         retention_state, transcript_ref, session_ref, summary_ref, diagnostics_ref, \
         created_at, updated_at FROM worker_registry {where_clause}"
    )
}

fn read_worker_registry_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<WorkerRegistryRecord> {
    Ok(WorkerRegistryRecord {
        workspace_id: row.get(0)?,
        worker: RuntimeWorkerRef::new(row.get::<_, String>(1)?, row.get::<_, String>(2)?),
        display_name: row.get(3)?,
        profile: row.get(4)?,
        retention_state: row.get(5)?,
        transcript_ref: row.get(6)?,
        session_ref: row.get(7)?,
        summary_ref: row.get(8)?,
        diagnostics_ref: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

fn read_worker_registry_projection(
    conn: &Connection,
    workspace_id: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Option<WorkerRegistryProjectionRecord>> {
    let registry = conn
        .query_row(
            "SELECT workspace_id, runtime_id, worker_id, display_name, profile, retention_state, transcript_ref, session_ref, summary_ref, diagnostics_ref, created_at, updated_at FROM worker_registry WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
            params![workspace_id, worker.runtime_id, worker.worker_id],
            read_worker_registry_record,
        )
        .optional()?;
    let Some(registry) = registry else {
        return Ok(None);
    };
    let resource_id = worker_resource_id(worker);
    let resource_key = conn
        .query_row(
            "SELECT resource_key FROM workspace_resource_keys WHERE workspace_id = ?1 AND resource_kind = 'worker' AND resource_id = ?2",
            params![workspace_id, resource_id],
            |row| row.get(0),
        )
        .optional()?;
    let observation = conn
        .query_row(
            "SELECT availability, worker_json, observed_at FROM worker_registry_observations WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
            params![workspace_id, worker.runtime_id, worker.worker_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let observation = observation
        .map(|(availability, worker_json, observed_at)| {
            decode_worker_observation(
                &registry,
                resource_key.as_deref(),
                &availability,
                worker_json,
                observed_at,
            )
        })
        .transpose()?;
    let job = conn
        .query_row(
            "SELECT attempt.job_id, attempt.attempt_id, job.purpose \
             FROM backend_job_attempts attempt \
             JOIN backend_jobs job ON job.workspace_id = attempt.workspace_id AND job.job_id = attempt.job_id \
             WHERE attempt.workspace_id = ?1 AND attempt.runtime_id = ?2 AND attempt.worker_id = ?3",
            params![workspace_id, worker.runtime_id, worker.worker_id],
            |row| {
                Ok(BackendJobWorkerBinding {
                    job_id: row.get(0)?,
                    attempt_id: row.get(1)?,
                    purpose: row.get(2)?,
                })
            },
        )
        .optional()?;
    Ok(Some(WorkerRegistryProjectionRecord {
        registry,
        resource_key,
        observation,
        job,
    }))
}

pub(crate) fn decode_worker_observation(
    registry: &WorkerRegistryRecord,
    resource_key: Option<&str>,
    availability: &str,
    worker_json: Option<String>,
    observed_at: String,
) -> Result<WorkerRegistryObservationRecord> {
    let worker = &registry.worker;
    let workspace_id = &registry.workspace_id;
    let availability = match availability {
        "observed" => SubscriptionWorkerAvailability::Observed,
        "unavailable" => SubscriptionWorkerAvailability::Unavailable,
        other => {
            return Err(Error::InvalidInput(format!(
                "invalid Worker observation availability `{other}`"
            )));
        }
    };
    let mut observed_worker: SubscriptionWorker = if let Some(worker_json) = worker_json {
        serde_json::from_str(&worker_json).map_err(|error| {
            Error::InvalidInput(format!("invalid stored Worker observation: {error}"))
        })?
    } else {
        SubscriptionWorker {
            lifecycle: None,
            restore_observation_token: None,
            worker_id: SubscriptionWorkerId::new(worker.worker_id.to_string())
                .map_err(|error| Error::InvalidInput(error.to_string()))?,
            runtime_id: Some(worker.runtime_id.to_string()),
            resource_key: resource_key.map(str::to_owned),
            availability,
            state: protocol::subscription::SubscriptionWorkerState::Stopped,
            worker_state: None,
            has_running_internal_workers: false,
            workspace_id: Some(workspace_id.to_string()),
            display_name: Some(registry.display_name.clone()),
            profile: registry.profile.clone(),
            job: None,
            workdir_attachments: Vec::new(),
        }
    };
    observed_worker.availability = availability;
    observed_worker.resource_key = resource_key.map(str::to_owned);
    Ok(WorkerRegistryObservationRecord {
        worker: observed_worker,
        availability,
        observed_at,
    })
}

fn worker_registry_identities_for_runtime(
    conn: &Connection,
    workspace_id: &str,
    runtime_id: &str,
) -> Result<Vec<RuntimeWorkerRef>> {
    let mut statement = conn.prepare("SELECT runtime_id, worker_id FROM worker_registry WHERE workspace_id = ?1 AND runtime_id = ?2 ORDER BY worker_id")?;
    Ok(statement
        .query_map(params![workspace_id, runtime_id], |row| {
            Ok(RuntimeWorkerRef {
                runtime_id: row.get(0)?,
                worker_id: row.get(1)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?)
}

fn worker_registry_identity_exists(
    conn: &Connection,
    workspace_id: &str,
    worker: &RuntimeWorkerRef,
) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT 1 FROM worker_registry WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
        params![workspace_id, worker.runtime_id, worker.worker_id],
        |_| Ok(()),
    ).optional()?.is_some())
}

fn insert_worker_projection_orphan_diagnostic(
    conn: &Connection,
    workspace_id: &str,
    runtime_id: &str,
    worker_id: &str,
    reason: &str,
    observed_at: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO worker_registry_projection_diagnostics (workspace_id, runtime_id, worker_id, reason, observed_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![workspace_id, runtime_id, worker_id, reason, observed_at],
    )?;
    Ok(())
}

fn upsert_worker_observation(
    conn: &Connection,
    workspace_id: &str,
    runtime_id: &str,
    worker: &SubscriptionWorker,
    availability: SubscriptionWorkerAvailability,
    observed_at: &str,
) -> Result<bool> {
    let existing = conn
        .query_row(
            "SELECT availability, worker_json FROM worker_registry_observations WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
            params![workspace_id, runtime_id, worker.worker_id.as_str()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let mut persisted_worker = worker.clone();
    persisted_worker.runtime_id = Some(runtime_id.to_string());
    persisted_worker.availability = availability;
    let worker_json = serde_json::to_string(&persisted_worker).map_err(|error| {
        Error::InvalidInput(format!("failed to encode Worker observation: {error}"))
    })?;
    let availability_text = match availability {
        SubscriptionWorkerAvailability::Observed => "observed",
        SubscriptionWorkerAvailability::Unavailable => "unavailable",
    };
    let changed = existing
        .as_ref()
        .is_none_or(|(old_availability, old_json)| {
            old_availability != availability_text
                || old_json.as_deref() != Some(worker_json.as_str())
        });
    conn.execute(
        "INSERT INTO worker_registry_observations (workspace_id, runtime_id, worker_id, availability, worker_json, observed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(workspace_id, runtime_id, worker_id) DO UPDATE SET availability = excluded.availability, worker_json = excluded.worker_json, observed_at = excluded.observed_at",
        params![workspace_id, runtime_id, worker.worker_id.as_str(), availability_text, worker_json, observed_at],
    )?;
    Ok(changed)
}

fn set_worker_observation_unavailable(
    conn: &Connection,
    workspace_id: &str,
    worker: &RuntimeWorkerRef,
    observed_at: &str,
) -> Result<bool> {
    let existing = conn
        .query_row(
            "SELECT availability, worker_json FROM worker_registry_observations WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
            params![workspace_id, worker.runtime_id, worker.worker_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    if existing
        .as_ref()
        .is_some_and(|(availability, _)| availability == "unavailable")
    {
        return Ok(false);
    }
    let worker_json = existing.and_then(|item| item.1);
    conn.execute(
        "INSERT INTO worker_registry_observations (workspace_id, runtime_id, worker_id, availability, worker_json, observed_at) VALUES (?1, ?2, ?3, 'unavailable', ?4, ?5) ON CONFLICT(workspace_id, runtime_id, worker_id) DO UPDATE SET availability = 'unavailable', observed_at = excluded.observed_at",
        params![workspace_id, worker.runtime_id, worker.worker_id, worker_json, observed_at],
    )?;
    Ok(true)
}

fn worker_catalog_upsert_changes(
    conn: &Connection,
    workspace_id: &str,
    changed_workers: &[RuntimeWorkerRef],
) -> Result<Vec<WorkerCatalogChange>> {
    changed_workers
        .iter()
        .map(|worker| {
            read_worker_registry_projection(conn, workspace_id, worker)?.map_or_else(
                || {
                    Err(Error::Store(format!(
                        "committed Worker catalog row disappeared before projection payload was captured: {}:{}",
                        worker.runtime_id, worker.worker_id
                    )))
                },
                |record| Ok(WorkerCatalogChange::Upsert(record)),
            )
        })
        .collect()
}

/// Commits the durable removal fence in the same transaction as catalog deletion.
/// Existing fences are returned as replayable changes so a retry can heal a
/// process-local broadcast missed after the original DB commit.
pub(crate) fn commit_worker_catalog_removal(
    conn: &Connection,
    workspace_id: &str,
    worker: &RuntimeWorkerRef,
) -> Result<WorkerRegistryProjectionCommit> {
    conn.execute(
        "UPDATE workspace_drive_grants SET revoked=1, revoked_by='server:worker-removal',
        revoked_at=strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
        WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND revoked=0",
        params![workspace_id, worker.runtime_id, worker.worker_id],
    )?;
    let existing = conn
        .query_row(
            "SELECT 1 FROM worker_registry_projection_removals WHERE workspace_id = ?1 AND runtime_id = ?2 AND worker_id = ?3",
            params![workspace_id, worker.runtime_id, worker.worker_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !existing {
        conn.execute(
            "INSERT INTO worker_registry_projection_removals (workspace_id, runtime_id, worker_id) VALUES (?1, ?2, ?3)",
            params![workspace_id, worker.runtime_id, worker.worker_id],
        )?;
    }
    Ok(WorkerRegistryProjectionCommit {
        changes: vec![WorkerCatalogChange::Removed(worker.clone())],
    })
}

const DRIVE_GRANT_SELECT: &str = "SELECT grant_id,workspace_id,runtime_id,worker_id,access,revoked,created_by,created_at,revoked_by,revoked_at FROM workspace_drive_grants";
fn read_drive_grant(row: &rusqlite::Row<'_>) -> rusqlite::Result<server_api::DriveGrantResponse> {
    Ok(server_api::DriveGrantResponse {
        grant_id: row.get::<_, i64>(0)?.to_string(),
        workspace_id: row.get(1)?,
        runtime_id: row.get(2)?,
        worker_id: row.get(3)?,
        access: match row.get::<_, String>(4)?.as_str() {
            "read_only" => server_api::DriveAccess::ReadOnly,
            "read_write" => server_api::DriveAccess::ReadWrite,
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
        revoked: row.get(5)?,
        created_by: row.get(6)?,
        created_at: row.get(7)?,
        revoked_by: row.get(8)?,
        revoked_at: row.get(9)?,
    })
}
fn require_drive_grant_owner(conn: &Connection, workspace: &str, actor: &str) -> Result<()> {
    let allowed: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM workspaces WHERE workspace_id=?1 AND owner_account_id=?2 AND state='active')",params![workspace,actor],|r|r.get(0))?;
    if !allowed {
        return Err(Error::WorkspacePermissionDenied(
            "Drive grants require the active Workspace owner".into(),
        ));
    }
    Ok(())
}
/// The prefix is selected only by trusted Host code, never request data. Uses
/// the durable Runtime/Worker identity and removal authority, not observations.
pub(crate) fn drive_worker_is_live(
    conn: &Connection,
    attached: bool,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> rusqlite::Result<bool> {
    let a = if attached {
        "yoi_workspace_authority."
    } else {
        ""
    };
    conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {a}worker_registry wr JOIN {a}workspaces ws ON ws.workspace_id=wr.workspace_id
        WHERE wr.workspace_id=?1 AND wr.runtime_id=?2 AND wr.worker_id=?3 AND ws.state='active'
        AND (wr.runtime_id=?4 OR EXISTS(SELECT 1 FROM {a}workspace_runtime_bindings rb WHERE rb.workspace_id=?1 AND rb.runtime_id=?2 AND rb.revoked_at IS NULL))
        AND NOT EXISTS(SELECT 1 FROM {a}worker_registry_projection_removals rm WHERE rm.workspace_id=?1 AND rm.runtime_id=?2 AND rm.worker_id=?3)
        AND NOT EXISTS(SELECT 1 FROM {a}worker_tombstones wt WHERE wt.workspace_id=?1 AND wt.runtime_id=?2 AND wt.worker_id=?3)
        AND NOT EXISTS(SELECT 1 FROM {a}worker_removal_operations ro WHERE ro.workspace_id=?1 AND ro.runtime_id=?2 AND ro.worker_id=?3 AND ro.state IN ('executing','failed','succeeded')))") ,
        params![workspace,worker.runtime_id,worker.worker_id,crate::hosts::EMBEDDED_RUNTIME_ID],|r|r.get(0))
}

fn read_worker_control_grant_record(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<WorkerControlGrantRecord> {
    let permissions_json: String = row.get(8)?;
    let permissions = serde_json::from_str(&permissions_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(WorkerControlGrantRecord {
        workspace_id: row.get(0)?,
        grant_id: row.get(1)?,
        controller: RuntimeWorkerRef::new(row.get::<_, String>(2)?, row.get::<_, String>(3)?),
        subject: RuntimeWorkerRef::new(row.get::<_, String>(4)?, row.get::<_, String>(5)?),
        relation: row.get(6)?,
        origin: row.get(7)?,
        permissions,
        operation_id: row.get(9)?,
        created_at: row.get(10)?,
        revoked_at: row.get(11)?,
    })
}

fn read_worker_control_grant_by_operation(
    conn: &Connection,
    workspace_id: &str,
    controller: &RuntimeWorkerRef,
    operation_id: &str,
) -> Result<Option<WorkerControlGrantRecord>> {
    conn.query_row(
        r#"SELECT workspace_id, grant_id,
                  controller_runtime_id, controller_worker_id,
                  subject_runtime_id, subject_worker_id,
                  relation, origin, permissions_json, operation_id, created_at, revoked_at
           FROM worker_control_grants
           WHERE workspace_id = ?1
             AND controller_runtime_id = ?2 AND controller_worker_id = ?3
             AND operation_id = ?4"#,
        params![
            workspace_id,
            controller.runtime_id,
            controller.worker_id,
            operation_id,
        ],
        read_worker_control_grant_record,
    )
    .optional()
    .map_err(Error::from)
}

pub(crate) fn validate_workdir_connection_page(
    limit: u32,
    connection_id: Option<&str>,
) -> Result<()> {
    if limit == 0 || limit > 101 {
        return Err(Error::InvalidInput(
            "attachment page limit must be 1..=101".to_string(),
        ));
    }
    if connection_id.is_some_and(|id| {
        id.trim().is_empty() || id.len() > 128 || id.chars().any(char::is_control)
    }) {
        return Err(Error::InvalidInput(
            "attachment connection_id must contain 1..=128 bytes without control characters"
                .to_string(),
        ));
    }
    Ok(())
}

/// Public inventory digest: a namespace tuple followed by active links in
/// binary alias order, regardless of the selected page or connection filter.
pub(crate) struct WorkdirConnectionDigest(Sha256);

impl WorkdirConnectionDigest {
    pub(crate) fn new(workspace: &str, worker: &RuntimeWorkerRef) -> Result<Self> {
        let mut hasher = Sha256::new();
        update_public_collection_digest(
            &mut hasher,
            &(
                "workdir-connections:v1",
                workspace,
                &worker.runtime_id,
                &worker.worker_id,
            ),
        )?;
        Ok(Self(hasher))
    }

    pub(crate) fn add(
        &mut self,
        alias: &str,
        id: &str,
        workdir: &str,
        capabilities: ::workdir::WorkdirSessionCapabilities,
    ) -> Result<()> {
        update_public_collection_digest(&mut self.0, &(alias, id, workdir, capabilities))
    }

    pub(crate) fn finish(self) -> String {
        self.0
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

// Length-framed canonical JSON prevents ambiguous concatenations and never hashes raw ledgers.
fn update_public_collection_digest(hasher: &mut Sha256, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|_| Error::Store("unable to encode public collection metadata".to_string()))?;
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
    Ok(())
}

fn workdir_catalog_select_sql() -> String {
    format!(
        "SELECT wr.*, r.repository_key, g.permissions,
                l.runtime_id, l.worker_id, w.display_name, l.linked_at, l.connection_id
         FROM ({}) wr
         LEFT JOIN repositories r ON r.workspace_id = wr.workspace_id AND r.repository_id = wr.repository_id
         LEFT JOIN external_workdir_grants g ON g.workspace_id = wr.workspace_id AND g.grant_id = wr.external_grant_id
         LEFT JOIN worker_workdir_links l ON l.rowid = (
             SELECT rowid FROM worker_workdir_links
             WHERE workspace_id = wr.workspace_id AND workdir_id = wr.workdir_id AND unlinked_at IS NULL
             ORDER BY linked_at DESC, rowid DESC LIMIT 1
         )
         LEFT JOIN worker_registry w ON w.workspace_id = l.workspace_id AND w.runtime_id = l.runtime_id AND w.worker_id = l.worker_id",
        workdir_registry_select_sql("WHERE source_kind != 'external_grant' OR EXISTS (
            SELECT 1 FROM external_workdir_grants g
            WHERE g.workspace_id = workdir_registry.workspace_id
              AND g.grant_id = workdir_registry.external_grant_id
              AND g.status NOT IN ('revoked', 'expired')
        )")
    )
}

fn read_workdir_catalog_entry(
    row: &rusqlite::Row<'_>,
) -> Result<(WorkdirCatalogEntry, Option<String>)> {
    let record = read_workdir_registry_record(row)?;
    let repository_key: Option<String> = row.get(18)?;
    let external_grant_permissions = match &record.source {
        WorkdirRegistrySource::Repository { .. } => {
            if repository_key.is_none() {
                return Err(Error::Store(
                    "Workdir catalog Repository is unavailable".to_string(),
                ));
            }
            None
        }
        WorkdirRegistrySource::WorkspaceConfig { .. } => None,
        WorkdirRegistrySource::ExternalGrant { .. } => {
            let permissions: Option<String> = row.get(19)?;
            match permissions.as_deref() {
                Some("read_only") => Some(workdir::workspace::WorkdirPermissionSummary {
                    read: true,
                    write: false,
                    command: false,
                }),
                Some("read_write") => Some(workdir::workspace::WorkdirPermissionSummary {
                    read: true,
                    write: true,
                    command: false,
                }),
                Some("read_write_command") => Some(workdir::workspace::WorkdirPermissionSummary {
                    read: true,
                    write: true,
                    command: true,
                }),
                Some("command_only" | "read_command") => None,
                _ => {
                    return Err(Error::Store(
                        "Workdir catalog External grant permissions are unavailable".to_string(),
                    ));
                }
            }
        }
    };
    let runtime_id: Option<String> = row.get(20)?;
    let occupied_by = match runtime_id {
        Some(runtime_id) => Some(workdir::workspace::WorkingDirectoryOccupancy {
            runtime_id,
            worker_id: row.get(21)?,
            display_name: row.get::<_, Option<String>>(22)?.ok_or_else(|| {
                Error::Store("Workdir catalog occupant is unavailable".to_string())
            })?,
            linked_at: row.get(23)?,
        }),
        None => None,
    };
    Ok((
        WorkdirCatalogEntry {
            record,
            repository_key,
            external_grant_permissions,
            occupied_by,
        },
        row.get(24)?,
    ))
}

fn workdir_registry_select_sql(where_clause: &str) -> String {
    format!(
        "SELECT workspace_id, workdir_id, display_name, source_kind, runtime_id, repository_id, COALESCE(external_grant_id, workspace_config_grant_id) AS external_grant_id, \
         creation_selector, creation_ref, creation_tree, \
         current_selector, current_ref, current_tree, observed_at_epoch_seconds, \
         materialization_status, cleanliness, created_at, updated_at \
         FROM workdir_registry {where_clause}"
    )
}

fn read_workdir_registry_record(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<WorkdirRegistryRecord> {
    let source_kind = row.get::<_, String>(3)?;
    let runtime_id = row.get::<_, Option<String>>(4)?;
    let repository_id = row.get::<_, Option<String>>(5)?;
    let external_grant_id = row.get::<_, Option<String>>(6)?;
    let source = match source_kind.as_str() {
        "repository" => WorkdirRegistrySource::Repository {
            runtime_id: runtime_id.ok_or_else(|| {
                rusqlite::Error::InvalidColumnType(
                    4,
                    "runtime_id".to_string(),
                    rusqlite::types::Type::Null,
                )
            })?,
            repository_id: repository_id.ok_or_else(|| {
                rusqlite::Error::InvalidColumnType(
                    5,
                    "repository_id".to_string(),
                    rusqlite::types::Type::Null,
                )
            })?,
        },
        "workspace_config" => WorkdirRegistrySource::WorkspaceConfig {
            grant_id: external_grant_id.clone().ok_or_else(|| {
                rusqlite::Error::InvalidColumnType(
                    6,
                    "workspace_config_grant_id".into(),
                    rusqlite::types::Type::Null,
                )
            })?,
        },
        "external_grant" => WorkdirRegistrySource::ExternalGrant {
            grant_id: external_grant_id.ok_or_else(|| {
                rusqlite::Error::InvalidColumnType(
                    6,
                    "external_grant_id".to_string(),
                    rusqlite::types::Type::Null,
                )
            })?,
        },
        _ => {
            return Err(rusqlite::Error::InvalidColumnType(
                3,
                "source_kind".to_string(),
                rusqlite::types::Type::Text,
            ));
        }
    };
    Ok(WorkdirRegistryRecord {
        workspace_id: row.get(0)?,
        workdir_id: row.get(1)?,
        display_name: row.get(2)?,
        source,
        creation_selector: row.get(7)?,
        creation_ref: row.get(8)?,
        creation_tree: row.get(9)?,
        current_selector: row.get(10)?,
        current_ref: row.get(11)?,
        current_tree: row.get(12)?,
        observed_at_epoch_seconds: row.get::<_, Option<i64>>(13)?.map(|value| value as u64),
        materialization_status: row.get(14)?,
        cleanliness: row.get(15)?,
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
    })
}

pub(crate) fn new_runtime_binding_id() -> String {
    format!("RB-{}", Uuid::now_v7().simple())
}

fn verify_runtime_binding_connection_schema(conn: &Connection) -> Result<()> {
    let expected = [
        "workspace_id",
        "runtime_id",
        "display_name",
        "base_url",
        "public_key",
        "public_key_fingerprint",
        "binding_id",
        "authentication_mode",
        "created_at",
        "updated_at",
        "revoked_at",
    ];
    let actual = table_columns(conn, "workspace_runtime_bindings")?;
    if actual != expected || table_exists(conn, "workspace_runtime_verifications")? {
        return Err(Error::Store(
            "Runtime binding does not match connection-only schema".into(),
        ));
    }
    for table in [
        "workspace_runtime_binding_verification_archive",
        "workspace_runtime_verification_archive",
    ] {
        if !table_exists(conn, table)? {
            return Err(Error::Store(format!(
                "missing historical Runtime verification archive {table}"
            )));
        }
    }
    Ok(())
}

fn prepare_connection(conn: &Connection) -> Result<()> {
    configure_sqlite(conn)?;
    let workspace_schema_version = current_schema_version(conn)?;
    if workspace_schema_version == 0 {
        ticket::migrate_sqlite_ticket_schema(conn)
            .map_err(|error| Error::Store(format!("Ticket schema verification failed: {error}")))?;
        merge_request::migrate(conn).map_err(|error| {
            Error::Store(format!("Merge Request schema verification failed: {error}"))
        })?;
        apply_migrations(conn)
            .map_err(|error| Error::Store(format!("workspace schema migration failed: {error}")))?;
    } else {
        // Verify and migrate the owning Workspace contract before component admission;
        // retained conversions may update cross-domain tables atomically.
        apply_migrations(conn)
            .map_err(|error| Error::Store(format!("workspace schema migration failed: {error}")))?;
        ticket::migrate_sqlite_ticket_schema(conn)
            .map_err(|error| Error::Store(format!("Ticket schema verification failed: {error}")))?;
        merge_request::migrate(conn).map_err(|error| {
            Error::Store(format!("Merge Request schema verification failed: {error}"))
        })?;
    }
    validate_workspace_resource_references(conn)?;
    verify_workspace_resource_constraints(conn)
}

pub(crate) fn configure_sqlite(conn: &Connection) -> Result<()> {
    conn.busy_timeout(Duration::from_millis(5_000))?;
    conn.execute_batch(
        r#"
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA busy_timeout = 5000;
CREATE TABLE IF NOT EXISTS __yoi_schema_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);
"#,
    )?;
    Ok(())
}

fn verify_workspace_runtime_verification_schema(conn: &Connection) -> Result<()> {
    verify_runtime_binding_connection_schema(conn)
}

fn verify_workspace_signing_identity_schema(conn: &Connection) -> Result<()> {
    verify_runtime_binding_connection_schema(conn)
}

fn verify_workspace_deletion_schema(conn: &Connection) -> Result<()> {
    let columns = table_columns(conn, "workspace_deletion_operations")?
        .into_iter()
        .collect::<BTreeSet<_>>();
    let expected = [
        "operation_id",
        "request_fingerprint",
        "workspace_id",
        "workspace_display_name",
        if column_exists(
            conn,
            "workspace_deletion_operations",
            "workspace_updated_at",
        )? {
            "workspace_updated_at"
        } else {
            "workspace_revision"
        },
        "owner_account_id",
        "actor_account_id",
        "state",
        "resource_counts_json",
        "child_operation_ids_json",
        "blockers_json",
        "failure_category",
        "created_at",
        "updated_at",
        "completed_at",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<BTreeSet<_>>();
    if columns != expected {
        return Err(Error::Store(
            "workspace_deletion_operations schema does not match schema-53".to_string(),
        ));
    }
    let reservation_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'worker_create_reservations'",
        [],
        |row| row.get(0),
    )?;
    if !reservation_sql.contains("'removed'") {
        return Err(Error::Store(
            "worker_create_reservations schema lacks terminal removed state".to_string(),
        ));
    }
    Ok(())
}

fn verify_workspace_runtime_binding_schema(conn: &Connection) -> Result<()> {
    verify_runtime_binding_connection_schema(conn)
}

fn read_workspace_config_grant(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<server_api::WorkspaceConfigGrantResponse> {
    let access: String = row.get(5)?;
    Ok(server_api::WorkspaceConfigGrantResponse {
        workspace_id: row.get(0)?,
        grant_id: row.get(1)?,
        runtime_id: row.get(2)?,
        worker_id: row.get(3)?,
        working_directory_id: row.get(4)?,
        access: match access.as_str() {
            "read_only" => server_api::WorkspaceConfigAccess::ReadOnly,
            "read_write" => server_api::WorkspaceConfigAccess::ReadWrite,
            _ => {
                return Err(rusqlite::Error::InvalidColumnType(
                    5,
                    "access".into(),
                    rusqlite::types::Type::Text,
                ));
            }
        },
        revoked: row.get(6)?,
    })
}

fn verify_plugin_data_schema(conn: &Connection) -> Result<()> {
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(crate::plugin_receipt::SCHEMA_SQL)?;
    expected.execute_batch(crate::plugin_data::SCHEMA_SQL)?;
    let mut query = expected.prepare("SELECT name,sql FROM sqlite_schema WHERE sql IS NOT NULL AND (name LIKE 'plugin_data_%' OR name='plugin_effect_data_collision') ORDER BY name")?;
    for item in query.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (name, sql) = item?;
        let actual: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name=?1",
                [&name],
                |row| row.get(0),
            )
            .optional()?;
        if actual.as_deref() != Some(&sql) {
            return Err(Error::Store(format!(
                "Plugin extension-data schema has drifted: {name}"
            )));
        }
    }
    Ok(())
}

// Retain the two actually published source receipts. They are alternatives to,
// not aliases for, Startup-124 / Job-125 / Service-126.

// These observations share a new extension receipt, not either domain's result
// authority. Both DDL sets and the receipt commit together after Ticket Plan retirement.

fn verify_plugin_service_schema(conn: &Connection) -> Result<()> {
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(crate::plugin_service::SCHEMA_SQL)?;
    expected.execute_batch(crate::plugin_service::FAILURE_MIGRATION_SQL)?;
    let mut stmt = expected
        .prepare("SELECT name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name")?;
    for entry in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (name, sql) = entry?;
        let actual: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name=?1",
                [&name],
                |r| r.get(0),
            )
            .optional()?;
        if actual.as_deref() != Some(&sql) {
            return Err(Error::Store("Plugin Service schema has drifted".into()));
        }
    }
    Ok(())
}

fn install_external_workdir_session_columns(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "ALTER TABLE external_workdir_grants ADD COLUMN session_credential_digest TEXT;
         ALTER TABLE external_workdir_grants ADD COLUMN reconnect_deadline_at TEXT;",
    )?;
    Ok(())
}

fn external_workdir_reconnect_deadline(now: &str) -> Result<String> {
    let now = chrono::DateTime::parse_from_rfc3339(now).map_err(|error| {
        Error::InvalidInput(format!("invalid External Workdir timestamp: {error}"))
    })?;
    let grace =
        chrono::Duration::seconds(workdir::external::EXTERNAL_WORKDIR_RECONNECT_GRACE_SECS as i64);
    let deadline = now
        .checked_add_signed(grace)
        .ok_or_else(|| Error::InvalidInput("External Workdir deadline overflow".into()))?;
    Ok(deadline
        .with_timezone(&chrono::Utc)
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true))
}

fn create_latest_workspace_schema(conn: &Connection) -> Result<()> {
    create_workspace_schema_for_ticket(conn, true)?;
    conn.execute_batch(backend_job_result_handling::SCHEMA)?;
    backend_job_result_handling::install_notification_guard(conn)?;
    Ok(())
}

fn create_workspace_schema_for_ticket(conn: &Connection, current_ticket: bool) -> Result<()> {
    create_workspace_schema_prefix(
        conn,
        include_str!("latest_schema.sql"),
        true,
        current_ticket,
    )?;
    create_workspace_schema_extensions(conn, current_ticket)?;
    if current_ticket {
        managed_workdirs::migrate_managed_workdir_operations(conn)?;
    }
    conn.execute_batch(crate::user_notifications::SCHEMA)?;
    conn.execute_batch(objective_retirement::SCHEMA)?;
    conn.execute_batch(external_workdir_owner::SCHEMA)?;
    conn.execute_batch(external_workdir_retirement::SCHEMA)?;
    Ok(())
}

fn create_workspace_schema_extensions(conn: &Connection, current_ticket: bool) -> Result<()> {
    conn.execute_batch(content_history_store::SCHEMA)?;
    conn.execute_batch(crate::config_adoption::SCHEMA)?;
    conn.execute_batch(crate::subject_policy::SCHEMA)?;
    conn.execute_batch(crate::launch_policy::CURRENT_SCHEMA)?;
    conn.execute_batch(include_str!("core_worker_launch.sql"))?;
    conn.execute_batch(feature_worker_launch::SCHEMA)?;
    conn.execute_batch(backend_job_recovery_store::SCHEMA)?;
    conn.execute_batch(backend_job_reference_migration::SCHEMA)?;
    conn.execute_batch(include_str!("worker_create_failure_schema.sql"))?;
    conn.execute_batch(backend_job_recovery_store::CAUSE_SCHEMA)?;
    conn.execute_batch(crate::plugin_service::FAILURE_MIGRATION_SQL)?;
    conn.execute_batch(worker_input_handoff_store::SCHEMA_SQL)?;
    conn.execute_batch(subject_release_input_handoff_store::SCHEMA_SQL)?;
    conn.execute_batch(crate::config_publication::SCHEMA)?;
    conn.execute_batch(crate::external_workdir_connection_observations::SCHEMA)?;
    worker_lifecycle_notifications::install(conn)?;
    if !table_exists(conn, "ticket_worker_assignments")? {
        notification_routing::merge_requests::install(conn)?;
    }
    conn.execute_batch(backend_job_result_application::SCHEMA)?;
    conn.execute_batch(backend_job_recording_input::SCHEMA_SQL)?;
    install_external_workdir_session_columns(conn)?;
    conn.execute_batch(include_str!("passkey_addition_code_schema.sql"))?;
    conn.execute_batch(include_str!("workspace_members_schema.sql"))?;
    ticket_worker_separation::verify_ticket_boundary(conn, current_ticket)?;
    Ok(())
}

// Historical builders explicitly retain Ticket17. Do not redirect their
// component boundary to the evolving fresh baseline.

fn create_workspace_schema_prefix(
    conn: &Connection,
    schema_sql: &str,
    current_jobs: bool,
    current_ticket: bool,
) -> Result<()> {
    create_workspace_schema_structure(conn, schema_sql, current_jobs)?;
    if !current_ticket {
        conn.execute_batch(ticket_worker_separation::legacy_worker_veto_schema()?)?;
    }
    if table_exists(conn, "ticket_worker_assignments")? {
        // Only used for the frozen in-memory shape and upgrade fixtures.
        conn.execute_batch(include_str!("fixtures/retired_ticket_host.sql"))?;
    } else {
        notification_routing::install(conn)?;
        notification_routing::jobs::install_current(conn)?;
        notification_routing::install_business_events(conn)?;
    }
    subject_deletion_store::install_notification_erasure(conn, current_jobs)?;
    ticket_worker_separation::verify_ticket_boundary(conn, current_ticket)
}

// Fresh composition uses the posts contract. Retained fixtures pass frozen host
// and component DDL to the shared cross-domain constraint composition below.
fn create_workspace_schema_structure(
    conn: &Connection,
    schema_sql: &str,
    current_jobs: bool,
) -> Result<()> {
    // The pre-124 reference composition must not already contain the column
    // added by migration 124. Fresh latest creation installs it after this prefix.
    let job_schema = backend_job_finalizing::current_schema(schema_sql);
    let retained_schema = job_schema.replace(
            "            startup_failure_json TEXT CHECK (startup_failure_json IS NULL OR\n                (typeof(startup_failure_json) = 'text' AND length(CAST(startup_failure_json AS BLOB)) <= 32768)),\n",
            "",
        );
    create_workspace_schema_structure_from_sql(conn, &retained_schema, true)?;
    conn.execute_batch(include_str!("activation_schema.sql"))?;
    conn.execute_batch(include_str!("passkey_results_schema.sql"))?;
    conn.execute_batch(crate::plugin_plan::SCHEMA_SQL)?;
    conn.execute_batch(crate::plugin_receipt::SCHEMA_SQL)?;
    conn.execute_batch(crate::plugin_plan::LAUNCH_SCHEMA_SQL)?;
    conn.execute_batch(crate::plugin_data::REFERENCE_MIGRATION_SQL)?;
    conn.execute_batch(crate::plugin_data::SCHEMA_SQL)?;
    conn.execute_batch(crate::plugin_service::SCHEMA_SQL)?;
    Ok(())
}

fn create_workspace_schema_structure_from_sql(
    conn: &Connection,
    schema_sql: &str,
    ticket_posts: bool,
) -> Result<()> {
    // The composed Workspace parent FK rebuild must not discard domain-owned
    // case guards. Retain their SQL from the shared fresh Ticket schema.
    let ticket_parent_triggers = conn
        .prepare("SELECT sql FROM sqlite_schema WHERE type = 'trigger' AND tbl_name = 'typed_tickets' ORDER BY name")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    conn.execute_batch("CREATE TABLE worker_restore_intents (
        workspace_id TEXT NOT NULL, runtime_id TEXT NOT NULL, worker_id TEXT NOT NULL,
        domain_key TEXT NOT NULL, request_id TEXT NOT NULL, expected_token TEXT NOT NULL,
        settled INTEGER NOT NULL CHECK(settled IN (0,1)),
        PRIMARY KEY(workspace_id,runtime_id,worker_id,request_id),
        FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
    );
    CREATE UNIQUE INDEX worker_restore_intent_pending_domain ON worker_restore_intents(workspace_id,runtime_id,worker_id,domain_key) WHERE settled=0;")?;

    conn.execute_batch("DROP TABLE IF EXISTS typed_ticket_targets;")?;
    conn.execute_batch(
        &schema_sql
            .replace(
                "-- Plugin catalog schema is composed by store.rs.",
                include_str!("plugin_catalog_schema.sql"),
            )
            .replace(
                "-- Repository registration removal schema is composed by store.rs.",
                repository_unregistration::SCHEMA,
            )
            .replace(
                "-- Subject deletion schema is composed by store.rs.",
                include_str!("subject_deletion_schema.sql"),
            ),
    )?;
    let composed_sql = r#"
        ALTER TABLE typed_tickets RENAME TO typed_tickets_legacy_v66;
        CREATE TABLE typed_tickets (
            workspace_id TEXT NOT NULL,
            ticket_id TEXT NOT NULL,
            slug TEXT NOT NULL,
            title TEXT NOT NULL,
            status TEXT NOT NULL,
            kind TEXT NOT NULL,
            priority TEXT NOT NULL,
            body TEXT NOT NULL,
            created_at TEXT,
            updated_at TEXT,
            -- Retained assignee column
            readiness TEXT,
            workflow_state TEXT NOT NULL,
            workflow_state_explicit INTEGER NOT NULL,
            queued_by TEXT,
            queued_at TEXT,
            resolution TEXT,
            PRIMARY KEY (workspace_id, ticket_id),
            FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
        );
        DROP TABLE typed_tickets_legacy_v66;
        CREATE INDEX idx_typed_tickets_workspace_state_updated
            ON typed_tickets(workspace_id, workflow_state, updated_at DESC, ticket_id);
        CREATE INDEX idx_typed_tickets_workspace_updated
            ON typed_tickets(workspace_id, updated_at DESC, ticket_id);
        CREATE TABLE typed_ticket_targets (
            workspace_id TEXT NOT NULL,
            ticket_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            repository_key TEXT NOT NULL,
            ref_selector TEXT,
            access TEXT NOT NULL CHECK (access IN ('read_only', 'read_write')),
            PRIMARY KEY (workspace_id, ticket_id, ordinal),
            UNIQUE (workspace_id, ticket_id, repository_key),
            FOREIGN KEY (workspace_id, ticket_id)
                REFERENCES typed_tickets(workspace_id, ticket_id) ON DELETE CASCADE,
            FOREIGN KEY (workspace_id, repository_key)
                REFERENCES repositories(workspace_id, repository_key) ON DELETE RESTRICT
        );
        CREATE INDEX typed_ticket_targets_workspace_repository
            ON typed_ticket_targets(workspace_id, repository_key, ticket_id);
        ALTER TABLE worker_workdir_links ADD COLUMN connection_id TEXT NOT NULL DEFAULT '';
        ALTER TABLE worker_workdir_links
            ADD COLUMN capabilities TEXT NOT NULL
            CHECK (capabilities IN (
                'all', 'read_only', 'read_write', 'command_only', 'read_command'
            ));
        "#;
    let composed_sql = if ticket_posts {
        composed_sql.replace("body TEXT NOT NULL,", "created_by TEXT,")
    } else {
        composed_sql.to_string()
    };
    let composed_sql = composed_sql.replace(
        "-- Retained assignee column",
        if table_exists(conn, "ticket_worker_assignments")? {
            "assignee TEXT,"
        } else {
            ""
        },
    );
    conn.execute_batch(&composed_sql)?;
    for sql in ticket_parent_triggers {
        conn.execute_batch(&sql)?;
    }
    Ok(())
}

fn verify_workspace_resource_constraints(conn: &Connection) -> Result<()> {
    if current_schema_version(conn)? < 39 {
        return Ok(());
    }
    if current_schema_version(conn)? >= 95 {
        notification_routing::verify(conn)?;
    }
    if current_schema_version(conn)? >= 130 {
        notification_routing::jobs::verify(conn)?;
    }
    if current_schema_version(conn)? >= 105 {
        subject_deletion_store::verify(conn)?;
    }
    Ok(())
}

fn validate_workspace_resource_references(conn: &Connection) -> Result<()> {
    let diagnostics = workspace_resource_reference_diagnostics(conn)?;
    if diagnostics.is_empty() {
        return Ok(());
    }
    Err(Error::Store(format!(
        "Workspace resource foreign-key preflight failed:\n- {}",
        diagnostics.join("\n- ")
    )))
}

fn workspace_resource_reference_diagnostics(conn: &Connection) -> Result<Vec<String>> {
    let mut diagnostics = Vec::new();
    for (table, repository_nullable) in [
        ("workdir_registry", true),
        ("artifacts", true),
        ("typed_tickets", true),
        ("merge_requests", false),
    ] {
        if !table_exists(conn, table)? || !column_exists(conn, table, "repository_id")? {
            continue;
        }
        let null_filter = if repository_nullable {
            "child.repository_id IS NOT NULL AND"
        } else {
            ""
        };
        collect_reference_diagnostics(
            conn,
            &format!(
                "SELECT child.workspace_id || '/' || child.repository_id FROM {table} AS child \
                 WHERE {null_filter} NOT EXISTS (\
                     SELECT 1 FROM repositories AS parent \
                     WHERE parent.workspace_id = child.workspace_id \
                       AND parent.repository_id = child.repository_id\
                 ) LIMIT 100"
            ),
            &format!("{table}.repository_id"),
            &mut diagnostics,
        )?;
    }
    if table_exists(conn, "typed_ticket_targets")?
        && column_exists(conn, "typed_ticket_targets", "repository_key")?
    {
        collect_reference_diagnostics(
            conn,
            "SELECT child.workspace_id || '/' || child.repository_key
               FROM typed_ticket_targets AS child
              WHERE NOT EXISTS (
                    SELECT 1 FROM repositories AS parent
                     WHERE parent.workspace_id = child.workspace_id
                       AND parent.repository_key = child.repository_key
              ) LIMIT 100",
            "typed_ticket_targets.repository_key",
            &mut diagnostics,
        )?;
    }

    for (label, sql) in [
        (
            "typed_ticket_relations.target",
            "SELECT relation.workspace_id || '/' || relation.ticket_id || ' -> ' || relation.target \
             FROM typed_ticket_relations AS relation \
             WHERE NOT EXISTS (SELECT 1 FROM typed_tickets AS target \
                 WHERE target.workspace_id = relation.workspace_id \
                   AND target.ticket_id = relation.target) LIMIT 100",
        ),
        (
            "objective_events.objective_id",
            "SELECT child.workspace_id || '/' || child.event_id || ' -> ' || child.objective_id \
             FROM objective_events AS child \
             WHERE NOT EXISTS (SELECT 1 FROM objectives AS parent \
                 WHERE parent.workspace_id = child.workspace_id \
                   AND parent.objective_id = child.objective_id) LIMIT 100",
        ),
        (
            "objective_resources.objective_id",
            "SELECT child.workspace_id || '/' || child.resource_path || ' -> ' || child.objective_id \
             FROM objective_resources AS child \
             WHERE NOT EXISTS (SELECT 1 FROM objectives AS parent \
                 WHERE parent.workspace_id = child.workspace_id \
                   AND parent.objective_id = child.objective_id) LIMIT 100",
        ),
        (
            "objective_ticket_links.objective_id",
            "SELECT link.workspace_id || '/' || link.objective_id || ' -> ' || link.ticket_id \
             FROM objective_ticket_links AS link \
             WHERE NOT EXISTS (SELECT 1 FROM objectives AS objective \
                 WHERE objective.workspace_id = link.workspace_id \
                   AND objective.objective_id = link.objective_id) LIMIT 100",
        ),
        (
            "objective_ticket_links.ticket_id",
            "SELECT link.workspace_id || '/' || link.objective_id || ' -> ' || link.ticket_id \
             FROM objective_ticket_links AS link \
             WHERE NOT EXISTS (SELECT 1 FROM typed_tickets AS ticket \
                 WHERE ticket.workspace_id = link.workspace_id \
                   AND ticket.ticket_id = link.ticket_id) LIMIT 100",
        ),
        (
            "artifacts.ticket_id",
            "SELECT artifact.workspace_id || '/' || artifact.artifact_id || ' -> ' || artifact.ticket_id \
             FROM artifacts AS artifact WHERE artifact.ticket_id IS NOT NULL \
               AND NOT EXISTS (SELECT 1 FROM typed_tickets AS ticket \
                 WHERE ticket.workspace_id = artifact.workspace_id \
                   AND ticket.ticket_id = artifact.ticket_id) LIMIT 100",
        ),
        (
            "artifacts.worker_ref",
            "SELECT artifact.workspace_id || '/' || artifact.artifact_id \
             FROM artifacts AS artifact \
             WHERE (artifact.worker_ref_kind IS NULL) != (artifact.worker_ref_key IS NULL) LIMIT 100",
        ),
        (
            "artifacts.objective_id",
            "SELECT artifact.workspace_id || '/' || artifact.artifact_id || ' -> ' || artifact.objective_id \
             FROM artifacts AS artifact WHERE artifact.objective_id IS NOT NULL \
               AND NOT EXISTS (SELECT 1 FROM objectives AS objective \
                 WHERE objective.workspace_id = artifact.workspace_id \
                   AND objective.objective_id = artifact.objective_id) LIMIT 100",
        ),
    ] {
        if label == "artifacts.objective_id" && !table_exists(conn, "objectives")? {
            collect_reference_diagnostics(
                conn,
                "SELECT a.workspace_id || '/' || a.artifact_id FROM artifacts a WHERE a.objective_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM ticket_objective_origins o WHERE o.workspace_id=a.workspace_id AND o.objective_id=a.objective_id AND o.ticket_id=a.objective_ticket_id) LIMIT 100",
                "artifacts.objective_origin",
                &mut diagnostics,
            )?;
            continue;
        }
        let Some(table) = label.split('.').next() else {
            continue;
        };
        if !table_exists(conn, table)? {
            continue;
        }
        if sql.contains("typed_tickets") && !table_exists(conn, "typed_tickets")? {
            continue;
        }
        if sql.contains("worker.worker_id") && !column_exists(conn, "worker_registry", "worker_id")?
        {
            continue;
        }
        collect_reference_diagnostics(conn, sql, label, &mut diagnostics)?;
    }

    Ok(diagnostics)
}

fn collect_reference_diagnostics(
    conn: &Connection,
    sql: &str,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Result<()> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        diagnostics.push(format!("{label}: {}", row?));
    }
    Ok(())
}

pub(crate) fn validate_worker_singleton_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(Error::InvalidInput(
            "Worker singleton key must not be empty".to_string(),
        ));
    }
    if key.len() > 512 {
        return Err(Error::InvalidInput(
            "Worker singleton key must not exceed 512 UTF-8 bytes".to_string(),
        ));
    }
    Ok(())
}

fn subject_create_recovery_candidate(
    conn: &Connection,
    workspace: &str,
    lease: &WorkerSingletonLease,
) -> Result<Option<String>> {
    if !lease
        .key
        .starts_with(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
    {
        return Err(Error::InvalidInput("not a Subject singleton".into()));
    }
    let generation = i64::try_from(lease.generation)
        .map_err(|_| Error::InvalidInput("invalid singleton generation".into()))?;
    Ok(conn.query_row(
        "SELECT r.create_fingerprint FROM worker_create_reservations r
         JOIN worker_singleton_owners o ON o.workspace_id=r.workspace_id
           AND o.runtime_id=r.runtime_id AND o.worker_id=r.worker_id
           AND o.singleton_key=r.singleton_key AND o.generation=r.singleton_generation
         WHERE r.workspace_id=?1 AND r.runtime_id=?2 AND r.worker_id=?3
           AND r.singleton_key=?4 AND r.singleton_generation=?5 AND r.state='removed'
           AND NOT EXISTS(SELECT 1 FROM worker_registry w
             WHERE w.workspace_id=r.workspace_id AND w.runtime_id=r.runtime_id AND w.worker_id=r.worker_id)",
        params![workspace, lease.worker.runtime_id, lease.worker.worker_id, lease.key, generation],
        |row| row.get(0),
    ).optional()?)
}

fn current_worker_singleton_owner(
    conn: &Connection,
    workspace_id: &str,
    singleton_key: &str,
) -> Result<Option<(WorkerSingletonLease, Option<String>)>> {
    let owner = conn
        .query_row(
            "SELECT owner.runtime_id, owner.worker_id, owner.generation, \
                    CASE WHEN reservation.state='removed' AND EXISTS(SELECT 1 FROM subject_deletion_removals d WHERE d.workspace_id=owner.workspace_id AND d.runtime_id=owner.runtime_id AND d.worker_id=owner.worker_id AND owner.singleton_key IN ('subjektiv:'||d.subject_id,'subjektiv-consolidation:'||d.subject_id)) THEN 'created' \
                    WHEN substr(owner.singleton_key,1,10)='subjektiv:' AND reservation.state='removed' \
                      AND NOT EXISTS(SELECT 1 FROM subject_worker_releases r WHERE r.workspace_id=owner.workspace_id AND r.worker_id=owner.worker_id AND r.runtime_id=owner.runtime_id AND r.singleton_key=owner.singleton_key AND r.singleton_generation=owner.generation AND r.completed=1) \
                      AND NOT EXISTS(SELECT 1 FROM subject_create_recoveries r WHERE r.workspace_id=owner.workspace_id AND r.worker_id=owner.worker_id AND r.runtime_id=owner.runtime_id AND r.singleton_key=owner.singleton_key AND r.singleton_generation=owner.generation AND r.create_fingerprint=reservation.create_fingerprint AND r.completed=1) \
                    AND NOT EXISTS(SELECT 1 FROM worker_removal_operations r WHERE r.workspace_id=owner.workspace_id AND r.worker_id=owner.worker_id AND r.runtime_id=owner.runtime_id AND r.state='succeeded') \
                      AND NOT EXISTS(SELECT 1 FROM subject_deletion_workers d WHERE d.workspace_id=owner.workspace_id AND d.runtime_id=owner.runtime_id AND d.worker_id=owner.worker_id AND owner.singleton_key='subjektiv:'||d.subject_id AND d.originals_absent=1) \
                    THEN 'created' ELSE reservation.state END \
             FROM worker_singleton_owners owner \
             LEFT JOIN worker_create_reservations reservation \
               ON reservation.workspace_id = owner.workspace_id \
              AND reservation.worker_id = owner.worker_id \
             WHERE owner.workspace_id = ?1 AND owner.singleton_key = ?2",
            params![workspace_id, singleton_key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    owner
        .map(|(runtime_id, worker_id, generation, mut state)| {
            let worker = RuntimeWorkerRef::new(runtime_id, worker_id);
            if let Some(subject) = singleton_key.strip_prefix("subjektiv:").or_else(|| singleton_key.strip_prefix("subjektiv-consolidation:"))
                && state.as_deref() == Some("created")
                && subject_deletion_store::completed_removal_matches(conn, workspace_id, subject, &worker)?
            {
                let removed: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND state='removed')",params![workspace_id,worker.runtime_id,worker.worker_id],|r|r.get(0))?;
                if removed { state = Some("removed".into()); }
            }
            let generation = generation.try_into().map_err(|_| {
                Error::Store(format!(
                    "Worker singleton key {singleton_key:?} has an invalid generation"
                ))
            })?;
            Ok((
                WorkerSingletonLease {
                    key: singleton_key.to_string(),
                    generation,
                    worker,
                },
                state,
            ))
        })
        .transpose()
}

fn require_current_worker_singleton_lease(
    conn: &Connection,
    workspace_id: &str,
    expected: &WorkerSingletonLease,
) -> Result<()> {
    let current =
        current_worker_singleton_owner(conn, workspace_id, &expected.key)?.map(|(lease, _)| lease);
    if current.as_ref() != Some(expected) {
        let current_worker = current
            .map(|lease| {
                format!(
                    "{}:{} generation {}",
                    lease.worker.runtime_id, lease.worker.worker_id, lease.generation
                )
            })
            .unwrap_or_else(|| "no current owner".to_string());
        return Err(Error::RepositoryConflict(format!(
            "worker_singleton_fenced: Worker {}:{} generation {} no longer owns singleton key {:?}; current owner is {current_worker}",
            expected.worker.runtime_id,
            expected.worker.worker_id,
            expected.generation,
            expected.key
        )));
    }
    Ok(())
}

pub(crate) fn bound_worker_create_fingerprint(
    request_fingerprint: &str,
    workspace_id: &str,
    subjektiv_settings: Option<&manifest::SubjektivMemorySettingsSnapshot>,
    initialization_json: &str,
) -> String {
    let mut digest = Sha256::new();
    digest.update(b"workspace-worker-create-v5\0");
    digest.update(request_fingerprint.as_bytes());
    digest.update(b"\0");
    digest.update(workspace_id.as_bytes());
    digest.update(b"\0");
    digest.update(
        subjektiv_settings
            .map(|s| s.language.as_str())
            .unwrap_or("")
            .as_bytes(),
    );
    digest.update(b"\0");
    digest.update(initialization_json.as_bytes());
    let encoded = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("sha256:{encoded}")
}

/// Seals generic immutable create evidence, including any pinned Plugin plan.
pub(crate) fn refresh_worker_create_evidence(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<()> {
    let (request,create,initialization): (Option<String>,String,Option<String>) = conn.query_row(
        "SELECT request_fingerprint,create_fingerprint,feature_initialization_json FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",
        params![workspace,worker.runtime_id,worker.worker_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    let binding = match initialization {
        Some(initialization) => {
            let parsed: FeatureInitializations =
                serde_json::from_str(&initialization).map_err(|e| Error::Store(e.to_string()))?;
            let canonical =
                serde_json::to_string(&parsed).map_err(|e| Error::Store(e.to_string()))?;
            Some(memory_retirement::evidence_fingerprint(
                conn,
                workspace,
                worker,
                &request.ok_or_else(|| {
                    Error::Store("saved create request fingerprint missing".into())
                })?,
                &create,
                &canonical,
            )?)
        }
        None => None,
    };
    conn.execute("UPDATE worker_create_reservations SET initialization_binding=?4 WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",params![workspace,worker.runtime_id,worker.worker_id,binding])?;
    Ok(())
}

fn read_subjektiv_settings(
    conn: &Connection,
    workspace: &str,
) -> Result<manifest::SubjektivMemorySettingsSnapshot> {
    let language: String = conn.query_row(
        "SELECT language FROM subjektiv_memory_settings WHERE workspace_id=?1",
        [workspace],
        |r| r.get(0),
    )?;
    if !manifest::is_normalized_subjektiv_memory_language(&language) {
        return Err(Error::Store("Subjektiv Memory language is invalid".into()));
    }
    Ok(manifest::SubjektivMemorySettingsSnapshot {
        workspace_id: workspace.into(),
        language,
    })
}

fn reserved_subjektiv_settings(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Option<manifest::SubjektivMemorySettingsSnapshot>> {
    let language: Option<String> = conn.query_row("SELECT subjektiv_memory_language FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",params![workspace,worker.runtime_id,worker.worker_id],|r|r.get(0))?;
    language
        .map(|language| {
            if !manifest::is_normalized_subjektiv_memory_language(&language) {
                return Err(Error::Store(
                    "saved Subjektiv Memory language is invalid".into(),
                ));
            }
            Ok(manifest::SubjektivMemorySettingsSnapshot {
                workspace_id: workspace.into(),
                language,
            })
        })
        .transpose()
}

fn current_schema_version(conn: &Connection) -> Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM __yoi_schema_migrations",
        [],
        |row| row.get(0),
    )
    .map_err(Error::from)
}

pub(crate) fn worker_resource_id(worker: &RuntimeWorkerRef) -> String {
    fn encode(value: &str) -> String {
        value
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect()
    }
    format!(
        "{}:{}",
        encode(&worker.runtime_id),
        encode(&worker.worker_id)
    )
}

fn parse_worker_resource_id(resource_id: &str) -> Option<RuntimeWorkerRef> {
    fn decode(value: &str) -> Option<String> {
        if value.len() % 2 != 0 {
            return None;
        }
        let bytes = (0..value.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&value[index..index + 2], 16).ok())
            .collect::<Option<Vec<_>>>()?;
        String::from_utf8(bytes).ok()
    }
    let (runtime_id, worker_id) = resource_id.split_once(':')?;
    Some(RuntimeWorkerRef::new(
        decode(runtime_id)?,
        decode(worker_id)?,
    ))
}

fn allocate_resource_key(
    conn: &Connection,
    workspace_id: &str,
    kind: WorkspaceResourceKind,
    resource_id: &str,
    allocated_at: &str,
) -> Result<String> {
    if let Some(existing) = conn
        .query_row(
            "SELECT resource_key FROM workspace_resource_keys
             WHERE workspace_id = ?1 AND resource_kind = ?2 AND resource_id = ?3",
            params![workspace_id, kind.as_str(), resource_id],
            |row| row.get(0),
        )
        .optional()?
    {
        return Ok(existing);
    }
    conn.execute(
        "INSERT OR IGNORE INTO workspace_resource_key_counters
         (workspace_id, resource_kind, next_sequence) VALUES (?1, ?2, 1)",
        params![workspace_id, kind.as_str()],
    )?;
    let sequence: i64 = conn.query_row(
        "SELECT next_sequence FROM workspace_resource_key_counters
         WHERE workspace_id = ?1 AND resource_kind = ?2",
        params![workspace_id, kind.as_str()],
        |row| row.get(0),
    )?;
    conn.execute(
        "UPDATE workspace_resource_key_counters SET next_sequence = ?3
         WHERE workspace_id = ?1 AND resource_kind = ?2",
        params![workspace_id, kind.as_str(), sequence + 1],
    )?;
    let resource_key = format!("{}-{sequence}", kind.prefix());
    conn.execute(
        "INSERT INTO workspace_resource_keys
         (workspace_id, resource_kind, resource_id, sequence, resource_key, allocated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            workspace_id,
            kind.as_str(),
            resource_id,
            sequence,
            resource_key,
            allocated_at
        ],
    )?;
    Ok(resource_key)
}

fn workspace_schema_migration_history(conn: &Connection) -> Result<Vec<(i64, String)>> {
    let mut stmt =
        conn.prepare("SELECT version, name FROM __yoi_schema_migrations ORDER BY version ASC")?;
    stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?
    .collect::<rusqlite::Result<Vec<_>>>()
    .map_err(Error::from)
}

fn verify_schema_history(conn: &Connection, current: i64) -> Result<()> {
    storage_formats::verify_history(conn, current)
}

fn apply_workspace_migration_steps(
    conn: &Connection,
    steps: &[WorkspaceSchemaMigrationStep],
    implementations: &[Migration],
) -> Result<()> {
    for step in steps {
        let migration = implementations
            .iter()
            .find(|m| m.version == step.version && m.name == step.name)
            .ok_or_else(|| {
                Error::Store(format!(
                    "migration implementation for schema version {} is missing",
                    step.version
                ))
            })?;
        (migration.apply)(conn)?;
    }
    Ok(())
}

fn pending_workspace_migration_steps(
    current: i64,
    implementations: &[Migration],
) -> Vec<WorkspaceSchemaMigrationStep> {
    implementations
        .iter()
        .filter(|m| m.version > current)
        .map(|m| WorkspaceSchemaMigrationStep {
            version: m.version,
            name: m.name.to_string(),
        })
        .collect()
}

fn workspace_schema_migration_plan(conn: &Connection) -> Result<WorkspaceSchemaMigrationPlan> {
    let current = current_schema_version(conn)?;
    if current > LATEST_SCHEMA_VERSION {
        return Err(Error::Store(format!(
            "database schema version {current} is newer than this server supports ({LATEST_SCHEMA_VERSION}); refusing to serve with an older binary"
        )));
    }
    if current != 0 && current < OLDEST_SCHEMA_VERSION {
        return Err(Error::Store(format!(
            "database schema version {current} predates the oldest retained migration ({OLDEST_SCHEMA_VERSION})"
        )));
    }
    if current != 0 {
        storage_formats::verify_history(conn, current)?;
    }

    let migrations = if current == 0 {
        vec![WorkspaceSchemaMigrationStep {
            version: LATEST_SCHEMA_VERSION,
            name: SCHEMA_BASELINE_NAME.to_string(),
        }]
    } else {
        pending_workspace_migration_steps(current, MIGRATIONS)
    };
    Ok(WorkspaceSchemaMigrationPlan {
        current_schema_version: current,
        target_schema_version: LATEST_SCHEMA_VERSION,
        migrations,
    })
}

fn apply_migrations(conn: &Connection) -> Result<()> {
    let plan = workspace_schema_migration_plan(conn)?;
    if plan.current_schema_version == 0 {
        let foreign_keys_enabled =
            conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))? != 0;
        let legacy_alter_table_enabled =
            conn.query_row("PRAGMA legacy_alter_table", [], |row| row.get::<_, i64>(0))? != 0;
        if foreign_keys_enabled {
            conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
        }
        if !legacy_alter_table_enabled {
            conn.execute_batch("PRAGMA legacy_alter_table = ON;")?;
        }
        let create_result = (|| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Exclusive)?;
            create_latest_workspace_schema(&tx)?;
            tx.execute(
                "INSERT INTO __yoi_schema_migrations (version, name) VALUES (?1, ?2)",
                params![LATEST_SCHEMA_VERSION, SCHEMA_BASELINE_NAME],
            )?;
            tx.commit()?;
            Ok(())
        })();
        let restore_result = match (legacy_alter_table_enabled, foreign_keys_enabled) {
            (false, true) => {
                conn.execute_batch("PRAGMA legacy_alter_table = OFF; PRAGMA foreign_keys = ON;")
            }
            (false, false) => conn.execute_batch("PRAGMA legacy_alter_table = OFF;"),
            (true, true) => conn.execute_batch("PRAGMA foreign_keys = ON;"),
            (true, false) => Ok(()),
        }
        .map_err(Error::from);
        match (create_result, restore_result) {
            (Err(error), _) => return Err(error),
            (Ok(()), Err(error)) => return Err(error),
            (Ok(()), Ok(())) => {}
        }
    } else {
        apply_workspace_migration_steps(conn, &plan.migrations, MIGRATIONS)?;
    }

    storage_formats::verify_history(conn, current_schema_version(conn)?)?;
    crate::plugin_catalog::verify_with_data(conn)?;
    verify_plugin_data_schema(conn)?;
    verify_plugin_service_schema(conn)?;
    crate::plugin_plan::verify_plan_schema(conn)?;
    crate::plugin_host::verify_receipt_schema(conn)?;
    crate::plugin_plan::verify_launch_schema(conn)?;
    verify_workspace_runtime_binding_schema(conn)?;
    verify_workspace_runtime_verification_schema(conn)?;
    verify_workspace_deletion_schema(conn)?;
    verify_workspace_signing_identity_schema(conn)
}

fn table_exists(conn: &Connection, table_name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
        params![table_name],
        |row| row.get::<_, bool>(0),
    )
    .map_err(Error::from)
}

fn column_exists(conn: &Connection, table_name: &str, column_name: &str) -> Result<bool> {
    Ok(table_columns(conn, table_name)?
        .iter()
        .any(|column| column == column_name))
}

fn table_columns(conn: &Connection, table_name: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table_name})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Error::from)
}

#[cfg(test)]
#[path = "storage_owner_tests.rs"]
mod storage_owner_tests;

#[cfg(test)]
#[path = "worker_create_failure_store_tests.rs"]
mod worker_create_failure_store_tests;

#[cfg(test)]
#[path = "store_test_support.rs"]
mod test_support;
#[cfg(test)]
pub(crate) use test_support::FixtureCatalog;

#[cfg(test)]
pub(crate) fn prepare_retained_test_schema(path: &std::path::Path, version: i64) {
    tests::prepare_retained_schema(path, version);
}

#[cfg(test)]
mod tests {
    include!("notification_routing_tests.rs");
    include!("notification_diagnostics_tests.rs");
    include!("backend_job_result_application_tests.rs");
    include!("job_notification_tests.rs");
    include!("worker_lifecycle_notification_tests.rs");
    include!("notification_scan_regression_tests.rs");
    include!("implementation_result_tests.rs");

    #[test]
    fn reserved_authority_reader_rejects_writes_and_retains_fence_until_last_clone_drops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.db");
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let reader = store.subject_authority_reader().unwrap();
        assert!(
            reader
                .with_conn(|connection| {
                    connection.execute_batch("CREATE TABLE unauthorized_effect(value TEXT)")?;
                    Ok(())
                })
                .is_err()
        );
        assert!(reader.with_conn_mut(|_| Ok(())).is_err());
        assert!(reader.drive_authority(&path).is_err());
        assert!(reader.subject_authority_reader().is_err());
        let clone = reader.clone();
        drop(reader);
        clone
            .with_conn(|connection| {
                assert_eq!(
                    connection.query_row(
                        "SELECT count(*) FROM sqlite_master WHERE name='unauthorized_effect'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )?,
                    0
                );
                Ok(())
            })
            .unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.busy_timeout(Duration::ZERO).unwrap();
        let error = writer.execute_batch("BEGIN IMMEDIATE").unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        drop(clone);
        writer.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
        assert!(
            SqliteWorkspaceStore::in_memory_for_test()
                .unwrap()
                .subject_authority_reader()
                .is_err()
        );
    }

    fn drive_grant_fixture(store: &SqliteWorkspaceStore) -> server_api::DriveGrantResponse {
        store.with_conn(|c| {
            c.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('drive-owner','user','drive-owner','Owner','1','1');
                INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at) VALUES('drive-ws','drive-owner','Workspace','active','1','1'),('drive-other','drive-owner','Other','active','1','1');")?;
            for workspace in ["drive-ws", "drive-other"] {
                c.execute("INSERT INTO workspace_signing_identities(workspace_id,key_id,algorithm,private_material_ref,state,created_at,updated_at) VALUES(?1,?1,'ed25519',?1,'pending_provisioning','1','1')", [workspace])?;
                c.execute("INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at) VALUES(?1,?2,'worker','Worker','normal','1','1')", params![workspace, crate::hosts::EMBEDDED_RUNTIME_ID])?;
            }
            Ok(())
        }).unwrap();
        server_api::DriveGrantResponse {
            grant_id: String::new(),
            workspace_id: "drive-ws".into(),
            runtime_id: crate::hosts::EMBEDDED_RUNTIME_ID.into(),
            worker_id: "worker".into(),
            access: server_api::DriveAccess::ReadOnly,
            revoked: false,
            created_by: "drive-owner".into(),
            created_at: String::new(),
            revoked_by: None,
            revoked_at: None,
        }
    }
    #[test]
    fn drive_grants_baseline_constraints_and_worker_lifetime_fail_closed() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        let proposed = drive_grant_fixture(&store);
        let first = store.create_workspace_drive_grant(&proposed).unwrap();
        store.with_conn(|c| {
            assert_eq!(current_schema_version(c)?, LATEST_SCHEMA_VERSION);
            assert!(c.execute("INSERT INTO workspace_drive_grants(workspace_id,runtime_id,worker_id,access,created_by,created_at) VALUES('drive-ws',?1,'worker','read_write','drive-owner','now')", [crate::hosts::EMBEDDED_RUNTIME_ID]).is_err());
            assert!(c.execute("INSERT INTO workspace_drive_grants(workspace_id,runtime_id,worker_id,access,created_by,created_at) VALUES('drive-ws','r','w','command','drive-owner','now')", []).is_err());
            assert!(c.execute("UPDATE workspace_drive_grants SET revoked=1 WHERE grant_id=?1", [&first.grant_id]).is_err());
            c.execute("INSERT INTO worker_registry_projection_removals(workspace_id,runtime_id,worker_id) VALUES('drive-ws',?1,'worker')", [crate::hosts::EMBEDDED_RUNTIME_ID])?;
            assert!(!drive_worker_is_live(c, false, "drive-ws", &RuntimeWorkerRef::new(crate::hosts::EMBEDDED_RUNTIME_ID, "worker"))?);
            Ok(())
        }).unwrap();
        assert!(store.create_workspace_drive_grant(&proposed).is_err());
        store
            .with_conn(|c| {
                c.execute(
                    "DELETE FROM worker_registry WHERE workspace_id='drive-ws'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .get_workspace_drive_grant("drive-ws", &first.grant_id)
                .unwrap()
                .unwrap()
                .revoked
        );
    }
    use super::*;

    #[test]
    fn worker_workdir_link_capability_codec_round_trips_only_canonical_sets() {
        for (capabilities, encoded) in WORKDIR_LINK_CAPABILITY_ENCODINGS {
            assert_eq!(
                encode_workdir_link_capabilities(*capabilities).unwrap(),
                *encoded
            );
            assert_eq!(
                decode_workdir_link_capabilities(encoded, 0).unwrap(),
                *capabilities
            );
        }
        assert!(
            encode_workdir_link_capabilities(workdir::WorkdirSessionCapabilities::EMPTY).is_err()
        );
        assert!(
            encode_workdir_link_capabilities(workdir::WorkdirSessionCapabilities::WRITE_ONLY)
                .is_err()
        );
        assert!(decode_workdir_link_capabilities("write_only", 0).is_err());
        assert!(decode_workdir_link_capabilities("future_authority", 0).is_err());
    }

    #[tokio::test]
    async fn external_workdir_grant_persists_typed_source_and_fences_generations() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        store
            .upsert_account(&AccountRecord {
                account_id: "owner".to_string(),
                kind: "user".to_string(),
                handle: "owner".to_string(),
                display_name: "Owner".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            })
            .unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-a".to_string(),
                owner_account_id: "owner".to_string(),
                display_name: "Workspace A".to_string(),
                state: "active".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        let grant = ExternalWorkdirGrantRecord {
            grant_id: "grant-a".to_string(),
            workspace_id: "workspace-a".to_string(),
            workdir_id: "external-a".to_string(),
            provider_instance_id: "provider-a".to_string(),
            display_name: "Session logs".to_string(),
            permissions: "read_write".to_string(),
            created_by: "owner".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            expires_at: None,
            session_credential_digest: Some("sha256:fixture".into()),
            reconnect_deadline_at: Some("2026-01-01T00:02:00Z".into()),
            generation: 1,
            status: "pending".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        let workdir = WorkdirRegistryRecord {
            workspace_id: "workspace-a".to_string(),
            workdir_id: "external-a".to_string(),
            display_name: Some("Session logs".to_string()),
            source: WorkdirRegistrySource::ExternalGrant {
                grant_id: "grant-a".to_string(),
            },
            creation_selector: None,
            creation_ref: None,
            creation_tree: None,
            current_selector: None,
            current_ref: None,
            current_tree: None,
            observed_at_epoch_seconds: None,
            materialization_status: "pending".to_string(),
            cleanliness: "unknown".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        store
            .create_external_workdir_grant(&grant, &workdir)
            .unwrap();
        let persisted_grant = store
            .get_external_workdir_grant("workspace-a", "grant-a")
            .unwrap()
            .unwrap();
        assert_eq!(persisted_grant.permissions, "read_write");
        assert_eq!(persisted_grant.expires_at, None);
        store
            .record_external_workdir_audit(
                "workspace-a",
                "worker",
                "runtime-a:worker-a",
                "external_workdir_operation",
                "grant-a",
                Some("operation-a"),
                "completed",
                "workdir_id=external-a attachment_alias=sessions operation_kind=read generation=1",
                "2026-01-01T00:00:01Z",
            )
            .unwrap();
        let audit = store
            .with_conn(|conn| {
                let mut statement = conn.prepare(
                    "SELECT action, actor_kind, actor_key, request_id, summary FROM audit_events WHERE workspace_id = ?1 ORDER BY created_at, action",
                )?;
                Ok(statement
                    .query_map(params!["workspace-a"], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, String>(4)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap();
        assert_eq!(audit.len(), 2);
        assert!(
            audit
                .iter()
                .any(|entry| entry.0 == "external_workdir_grant_created")
        );
        assert!(audit.iter().any(|entry| {
            entry.0 == "external_workdir_operation"
                && entry.1 == "worker"
                && entry.2 == "runtime-a:worker-a"
                && entry.3.as_deref() == Some("operation-a")
                && !entry.4.contains("/home/")
        }));

        let persisted = store
            .get_workdir_registry("workspace-a", "external-a")
            .unwrap()
            .unwrap();
        assert_eq!(persisted.source, workdir.source);
        assert_eq!(persisted.source.runtime_id(), None);
        assert_eq!(persisted.source.repository_id(), None);
        assert!(
            store
                .activate_external_workdir_grant(
                    "workspace-a",
                    "grant-a",
                    "provider-a",
                    1,
                    "2026-01-01T00:00:01Z",
                )
                .unwrap()
        );
        assert!(
            !store
                .activate_external_workdir_grant(
                    "workspace-a",
                    "grant-a",
                    "provider-a",
                    1,
                    "2026-01-01T00:00:02Z",
                )
                .unwrap()
        );
        assert!(
            store
                .reconcile_external_workdir_grants_after_restart(
                    "workspace-a",
                    "2026-01-01T00:00:03Z",
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .get_external_workdir_grant("workspace-a", "grant-a")
                .unwrap()
                .unwrap()
                .status,
            "offline"
        );
        assert!(
            !store
                .activate_external_workdir_grant(
                    "workspace-a",
                    "grant-a",
                    "provider-a",
                    1,
                    "2026-01-01T00:00:04Z",
                )
                .unwrap()
        );
        assert!(
            store
                .activate_external_workdir_grant(
                    "workspace-a",
                    "grant-a",
                    "provider-a",
                    2,
                    "2026-01-01T00:00:05Z",
                )
                .unwrap()
        );
        assert!(
            !store
                .update_external_workdir_grant_state(
                    "workspace-a",
                    "grant-a",
                    "provider-a",
                    1,
                    "offline",
                    "2026-01-01T00:00:06Z",
                )
                .unwrap()
        );
        assert!(
            store
                .update_external_workdir_grant_state(
                    "workspace-a",
                    "grant-a",
                    "provider-a",
                    2,
                    "revoked",
                    "2026-01-01T00:00:07Z",
                )
                .unwrap()
        );
        let cleanup_after_fence = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT cleanup_state, cleanup_error FROM external_workdir_grants WHERE workspace_id = 'workspace-a' AND grant_id = 'grant-a'",
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .map_err(Error::from)
            })
            .unwrap();
        assert_eq!(cleanup_after_fence.0, "pending");
        assert!(cleanup_after_fence.1.is_some());
        let intent = store
            .external_workdir_cleanup_intent("workspace-a", "grant-a")
            .unwrap()
            .unwrap();
        assert!(intent.failures().is_empty());
        assert!(
            store
                .external_workdir_cleanup_operation("workspace-a", "grant-a")
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            store.update_external_workdir_cleanup_state(
                "workspace-a",
                "grant-a",
                "retry_required",
                Some("attachment_release_failed"),
                "2026-01-01T00:00:08Z",
            ),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        let cleanup_retry = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT cleanup_state, cleanup_error FROM external_workdir_grants WHERE workspace_id = 'workspace-a' AND grant_id = 'grant-a'",
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .map_err(Error::from)
            })
            .unwrap();
        assert_eq!(cleanup_retry, cleanup_after_fence);
        assert!(
            !store
                .activate_external_workdir_grant(
                    "workspace-a",
                    "grant-a",
                    "provider-a",
                    3,
                    "2026-01-01T00:00:08Z",
                )
                .unwrap()
        );
    }

    include!("store/external_workdir_owner_tests.rs");
    include!("store/external_workdir_retirement_tests.rs");

    // Store component coverage: real schema, grant fencing, link lifetimes and
    // transactions. SQL only seeds identity and injects competing writes/faults;
    // these tests do not claim Runtime or session-close integration coverage.
    struct CleanupStoreFixture {
        store: SqliteWorkspaceStore,
        request: crate::grant_cleanup_operation::CleanupRequest,
        link: WorkerWorkdirLinkRecord,
    }

    impl CleanupStoreFixture {
        fn new() -> Self {
            let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
            store.with_conn(|conn| {
                conn.execute_batch(
                    "INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
                     VALUES('cleanup-owner','user','cleanup-owner','Owner','1','1');
                     INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
                     VALUES('cleanup-ws','cleanup-owner','Cleanup','active','1','1');
                     INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at)
                     VALUES('cleanup-ws','runtime-a','00000000-0000-7000-8000-000000000001','Worker','normal','1','1');",
                )?;
                Ok(())
            }).unwrap();
            for (grant_id, workdir_id) in [("grant-a", "external-a"), ("grant-b", "external-b")] {
                store
                    .create_external_workdir_grant(
                        &ExternalWorkdirGrantRecord {
                            grant_id: grant_id.into(),
                            workspace_id: "cleanup-ws".into(),
                            workdir_id: workdir_id.into(),
                            provider_instance_id: "provider-a".into(),
                            display_name: "External".into(),
                            permissions: "read_write".into(),
                            created_by: "cleanup-owner".into(),
                            created_at: "1".into(),
                            expires_at: None,
                            session_credential_digest: Some("sha256:fixture".into()),
                            reconnect_deadline_at: Some("2026-01-01T00:02:00Z".into()),
                            generation: 1,
                            status: "pending".into(),
                            updated_at: "1".into(),
                        },
                        &WorkdirRegistryRecord {
                            workspace_id: "cleanup-ws".into(),
                            workdir_id: workdir_id.into(),
                            display_name: None,
                            source: WorkdirRegistrySource::ExternalGrant {
                                grant_id: grant_id.into(),
                            },
                            creation_selector: None,
                            creation_ref: None,
                            creation_tree: None,
                            current_selector: None,
                            current_ref: None,
                            current_tree: None,
                            observed_at_epoch_seconds: None,
                            materialization_status: "pending".into(),
                            cleanliness: "unknown".into(),
                            created_at: "1".into(),
                            updated_at: "1".into(),
                        },
                    )
                    .unwrap();
            }
            let link = store
                .attach_worker_workdir(&WorkerWorkdirLinkRecord {
                    workspace_id: "cleanup-ws".into(),
                    worker: RuntimeWorkerRef::new(
                        "runtime-a",
                        "00000000-0000-7000-8000-000000000001",
                    ),
                    workdir_id: "external-a".into(),
                    alias: "external".into(),
                    capabilities: workdir::WorkdirSessionCapabilities::READ_WRITE,
                    linked_at: "2".into(),
                    unlinked_at: None,
                    connection_id: String::new(),
                })
                .unwrap();
            assert!(
                store
                    .update_external_workdir_grant_state(
                        "cleanup-ws",
                        "grant-a",
                        "provider-a",
                        1,
                        "revoked",
                        "3",
                    )
                    .unwrap()
            );
            let request = crate::grant_cleanup_operation::CleanupRequest {
                operation_id: "cleanup-operation".into(),
                workspace_id: "cleanup-ws".into(),
                grant_id: "grant-a".into(),
                provider_instance_id: "provider-a".into(),
                grant_generation: 1,
                working_directory_id: "external-a".into(),
                target: Some(crate::grant_cleanup_operation::CleanupRuntimeTarget {
                    worker: link.worker.clone(),
                    connection_id: link.connection_id.clone(),
                    alias: link.alias.clone(),
                    expected_generation: Some("runtime-generation-before".into()),
                    logical_workdir_attachments: Vec::new(),
                }),
            };
            Self {
                store,
                request,
                link,
            }
        }

        fn admit(&self) -> crate::grant_cleanup_operation::LoadedCleanupOperation {
            match self
                .store
                .begin_external_workdir_cleanup_operation(&self.request, &[], "4")
                .unwrap()
            {
                crate::grant_cleanup_operation::CleanupAdmission::Admitted(owner) => owner,
                crate::grant_cleanup_operation::CleanupAdmission::Existing(_) => {
                    panic!("already admitted")
                }
            }
        }

        fn snapshot(&self) -> (String, Option<String>, Option<String>) {
            self.store.with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT cleanup_state,cleanup_error,cleanup_updated_at FROM external_workdir_grants
                     WHERE workspace_id='cleanup-ws' AND grant_id='grant-a'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?)
            }).unwrap()
        }

        fn detach(&self) {
            self.store
                .detach_worker_workdir_connection(
                    &self.link.workspace_id,
                    &self.link.worker,
                    &self.link.alias,
                    &self.link.connection_id,
                    "5",
                )
                .unwrap();
        }
    }

    mod external_workdir_sessions {
        use super::*;

        const START: &str = "2026-01-01T00:00:00Z";
        const PENDING_DEADLINE: &str = "2026-01-01T00:02:00Z";

        fn grant(store: &SqliteWorkspaceStore) -> ExternalWorkdirGrantRecord {
            store
                .get_external_workdir_grant("cleanup-ws", "grant-b")
                .unwrap()
                .unwrap()
        }

        fn activate(store: &SqliteWorkspaceStore, generation: u64, now: &str) -> bool {
            store
                .activate_external_workdir_grant(
                    "cleanup-ws",
                    "grant-b",
                    "provider-a",
                    generation,
                    now,
                )
                .unwrap()
        }

        fn cleanup_snapshot(
            store: &SqliteWorkspaceStore,
            id: &str,
        ) -> (String, Option<String>, Option<String>) {
            store.with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT cleanup_state,cleanup_error,cleanup_updated_at FROM external_workdir_grants
                     WHERE workspace_id='cleanup-ws' AND grant_id=?1",
                    [id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
                )?)
            }).unwrap()
        }

        #[test]
        fn activation_requires_credential_live_deadline_and_generation_then_disconnect_preserves_deadline()
         {
            let fixture = CleanupStoreFixture::new();
            let store = &fixture.store;
            for (digest, deadline, ttl) in [
                (None, Some(PENDING_DEADLINE), None),
                (Some(""), Some(PENDING_DEADLINE), None),
                (Some("sha256:fixture"), None, None),
                (Some("sha256:fixture"), Some(START), None),
                (Some("sha256:fixture"), Some(PENDING_DEADLINE), Some(START)),
            ] {
                store
                    .with_conn(|conn| {
                        conn.execute(
                            "UPDATE external_workdir_grants
                        SET session_credential_digest=?1,reconnect_deadline_at=?2,expires_at=?3
                        WHERE grant_id='grant-b'",
                            params![digest, deadline, ttl],
                        )?;
                        Ok(())
                    })
                    .unwrap();
                assert!(!activate(store, 1, START));
                let saved = grant(store);
                assert_eq!((saved.status.as_str(), saved.generation), ("pending", 1));
            }
            store.with_conn(|conn| {
                conn.execute("UPDATE external_workdir_grants SET session_credential_digest='sha256:fixture',
                    reconnect_deadline_at=?1,expires_at=NULL WHERE grant_id='grant-b'", [PENDING_DEADLINE])?;
                Ok(())
            }).unwrap();
            assert!(!activate(store, 2, START));
            assert!(
                !store
                    .activate_external_workdir_grant(
                        "cleanup-ws",
                        "grant-b",
                        "wrong-provider",
                        1,
                        START
                    )
                    .unwrap()
            );
            assert!(
                !store
                    .activate_external_workdir_grant(
                        "wrong-workspace",
                        "grant-b",
                        "provider-a",
                        1,
                        START
                    )
                    .unwrap()
            );
            assert!(activate(store, 1, START));
            assert_eq!(grant(store).reconnect_deadline_at, None);
            assert!(!activate(store, 1, START));
            assert!(
                store
                    .update_external_workdir_grant_state(
                        "cleanup-ws",
                        "grant-b",
                        "provider-a",
                        1,
                        "offline",
                        "2026-01-01T00:00:10Z"
                    )
                    .unwrap()
            );
            let deadline = grant(store).reconnect_deadline_at;
            assert_eq!(deadline.as_deref(), Some("2026-01-01T00:02:10.000000000Z"));
            assert!(
                store
                    .update_external_workdir_grant_state(
                        "cleanup-ws",
                        "grant-b",
                        "provider-a",
                        1,
                        "offline",
                        "2026-01-01T00:01:00Z"
                    )
                    .unwrap()
            );
            assert_eq!(grant(store).reconnect_deadline_at, deadline);
            assert!(
                store
                    .update_external_workdir_grant_state(
                        "cleanup-ws",
                        "grant-b",
                        "provider-a",
                        1,
                        "online",
                        "2026-01-01T00:01:01Z"
                    )
                    .is_err()
            );
            assert!(!activate(store, 1, "2026-01-01T00:01:01Z"));
            assert!(!activate(store, 2, "2026-01-01T00:02:10Z"));
            assert!(activate(store, 2, "2026-01-01T00:02:09Z"));
            assert!(!activate(store, 2, "2026-01-01T00:02:09Z"));
            assert_eq!(grant(store).reconnect_deadline_at, None);
            assert!(
                !store
                    .update_external_workdir_grant_state(
                        "cleanup-ws",
                        "grant-b",
                        "provider-a",
                        1,
                        "offline",
                        "2026-01-01T00:02:09Z"
                    )
                    .unwrap()
            );
            assert_eq!(grant(store).status, "online");
            assert!(
                store
                    .update_external_workdir_grant_state(
                        "cleanup-ws",
                        "grant-b",
                        "provider-a",
                        2,
                        "revoked",
                        "2026-01-01T00:02:10Z"
                    )
                    .unwrap()
            );
            assert!(!activate(store, 3, "2026-01-01T00:02:11Z"));
            assert!(
                !store
                    .update_external_workdir_grant_state(
                        "cleanup-ws",
                        "grant-b",
                        "provider-a",
                        2,
                        "offline",
                        "2026-01-01T00:02:11Z"
                    )
                    .unwrap()
            );
            store
                .with_conn(|conn| {
                    assert!(
                        crate::grant_cleanup_operation::read_intent(conn, "cleanup-ws", "grant-b")?
                            .is_some()
                    );
                    Ok(())
                })
                .unwrap();
        }

        #[test]
        fn restart_deadline_survives_database_reopen_and_expiry_preserves_existing_cleanup() {
            let fixture = CleanupStoreFixture::new();
            assert!(activate(&fixture.store, 1, START));
            let old_cleanup = cleanup_snapshot(&fixture.store, "grant-a");
            let temp = tempfile::tempdir_in(".").unwrap();
            let path = temp.path().join("external-session.db");
            fixture
                .store
                .with_conn(|conn| {
                    let mut file = Connection::open(&path)?;
                    Backup::new(conn, &mut file)?.run_to_completion(
                        128,
                        Duration::from_millis(1),
                        None,
                    )?;
                    Ok(())
                })
                .unwrap();
            drop(fixture);
            let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
            assert_eq!(
                store
                    .reconcile_external_workdir_grants_after_restart(
                        "cleanup-ws",
                        "2026-01-01T00:00:10Z"
                    )
                    .unwrap(),
                vec!["external-a"]
            );
            let offline = grant(&store);
            assert_eq!(offline.status, "offline");
            assert_eq!(
                offline.reconnect_deadline_at.as_deref(),
                Some("2026-01-01T00:02:10.000000000Z")
            );
            drop(store);
            let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
            store
                .reconcile_external_workdir_grants_after_restart(
                    "cleanup-ws",
                    "2026-01-01T00:01:10Z",
                )
                .unwrap();
            assert_eq!(
                grant(&store).reconnect_deadline_at,
                offline.reconnect_deadline_at
            );
            assert_eq!(cleanup_snapshot(&store, "grant-a"), old_cleanup);
            assert_eq!(
                store
                    .reconcile_external_workdir_grants_after_restart(
                        "cleanup-ws",
                        "2026-01-01T00:02:10Z"
                    )
                    .unwrap(),
                vec!["external-a", "external-b"]
            );
            assert_eq!(grant(&store).status, "expired");
            assert_eq!(
                grant(&store).reconnect_deadline_at,
                offline.reconnect_deadline_at
            );
            assert!(!activate(&store, 2, "2026-01-01T00:02:11Z"));
            let cleanup = cleanup_snapshot(&store, "grant-b");
            assert_eq!(cleanup.0, "pending");
            store
                .with_conn(|conn| {
                    assert!(
                        crate::grant_cleanup_operation::read_intent(conn, "cleanup-ws", "grant-b")?
                            .is_some()
                    );
                    Ok(())
                })
                .unwrap();
            store
                .reconcile_external_workdir_grants_after_restart(
                    "cleanup-ws",
                    "2026-01-01T00:03:00Z",
                )
                .unwrap();
            assert_eq!(cleanup_snapshot(&store, "grant-b"), cleanup);
            assert_eq!(cleanup_snapshot(&store, "grant-a"), old_cleanup);
        }

        #[test]
        fn restart_retains_pending_and_offline_deadlines_and_expires_deadline_or_ttl() {
            for (status, deadline, ttl, expired) in [
                ("pending", PENDING_DEADLINE, None, false),
                ("offline", PENDING_DEADLINE, None, false),
                ("pending", START, None, true),
                ("offline", START, None, true),
                ("online", START, None, true),
                ("pending", PENDING_DEADLINE, Some(START), true),
                ("offline", PENDING_DEADLINE, Some(START), true),
                ("online", PENDING_DEADLINE, Some(START), true),
            ] {
                let fixture = CleanupStoreFixture::new();
                let store = &fixture.store;
                store.with_conn(|conn| {
                    conn.execute("UPDATE external_workdir_grants SET status=?1,reconnect_deadline_at=?2,expires_at=?3
                        WHERE grant_id='grant-b'", params![status, deadline, ttl])?;
                    Ok(())
                }).unwrap();
                let cleanup = store
                    .reconcile_external_workdir_grants_after_restart("cleanup-ws", START)
                    .unwrap();
                let saved = grant(store);
                assert_eq!(saved.reconnect_deadline_at.as_deref(), Some(deadline));
                assert_eq!(saved.expires_at.as_deref(), ttl);
                assert_eq!(saved.status, if expired { "expired" } else { status });
                assert_eq!(cleanup.contains(&"external-b".to_string()), expired);
                if expired {
                    let snapshot = cleanup_snapshot(store, "grant-b");
                    assert_eq!(snapshot.0, "pending");
                    store
                        .reconcile_external_workdir_grants_after_restart(
                            "cleanup-ws",
                            "2026-01-01T00:00:01Z",
                        )
                        .unwrap();
                    assert_eq!(cleanup_snapshot(store, "grant-b"), snapshot);
                }
            }
        }

        #[test]
        fn terminal_grants_leave_normal_inventory_but_retain_registry_audit_and_unconfirmed_links()
        {
            let fixture = CleanupStoreFixture::new();
            let store = &fixture.store;
            let records = store.list_workdir_registry("cleanup-ws", 10).unwrap();
            assert_eq!(
                records
                    .iter()
                    .map(|r| r.workdir_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["external-b"]
            );
            let page = store.workdir_catalog_page("cleanup-ws", 1, None).unwrap();
            assert_eq!(page.entries.len(), 1);
            assert_eq!(page.entries[0].record.workdir_id, "external-b");
            assert!(page.next_cursor.is_none());
            assert!(
                store
                    .get_workdir_registry("cleanup-ws", "external-a")
                    .unwrap()
                    .is_some()
            );
            assert_eq!(
                store
                    .list_external_workdir_grants("cleanup-ws")
                    .unwrap()
                    .len(),
                2
            );
            assert!(
                store
                    .update_external_workdir_grant_state(
                        "cleanup-ws",
                        "grant-b",
                        "provider-a",
                        1,
                        "expired",
                        START
                    )
                    .unwrap()
            );
            assert!(
                store
                    .list_workdir_registry("cleanup-ws", 10)
                    .unwrap()
                    .is_empty()
            );
            let empty = store.workdir_catalog_page("cleanup-ws", 1, None).unwrap();
            assert!(empty.entries.is_empty());
            assert_ne!(empty.catalog_digest, page.catalog_digest);
            store.with_conn(|conn| {
                assert_eq!(conn.query_row("SELECT COUNT(*) FROM workdir_registry WHERE workspace_id='cleanup-ws'", [], |r| r.get::<_, i64>(0))?, 2);
                assert_eq!(conn.query_row("SELECT COUNT(*) FROM worker_workdir_links WHERE workspace_id='cleanup-ws' AND unlinked_at IS NULL", [], |r| r.get::<_, i64>(0))?, 1);
                assert_eq!(conn.query_row("SELECT COUNT(*) FROM audit_events WHERE workspace_id='cleanup-ws' AND action='external_workdir_grant_created'", [], |r| r.get::<_, i64>(0))?, 2);
                Ok(())
            }).unwrap();
        }
    }

    fn cleanup_store_failure(
        reason: workdir::management_failure::WorkdirManagementReason,
    ) -> protocol::background_failure::BackgroundFailure {
        use workdir::management_failure::{
            WorkdirManagementFailure, WorkdirManagementOperation, WorkdirManagementVisibility,
        };
        let facts = error_contract::FailureFacts::new(WorkdirManagementFailure {
            operation: WorkdirManagementOperation::GrantRevoke,
            reason,
        })
        .unwrap();
        let projected = error_contract::project_failure::<error_contract::Storage, _>(
            &facts,
            &WorkdirManagementVisibility {
                can_view_cause: true,
            },
        )
        .unwrap();
        protocol::background_failure::BackgroundFailure::from_projected(&projected).unwrap()
    }

    #[test]
    fn external_workdir_cleanup_intent_exact_preimage_rejects_stale_appends() {
        use protocol::background_failure::StoredFailure;
        use workdir::management_failure::WorkdirManagementReason as Reason;
        let fixture = CleanupStoreFixture::new();
        let intent = fixture
            .store
            .external_workdir_cleanup_intent("cleanup-ws", "grant-a")
            .unwrap()
            .unwrap();
        let failure = cleanup_store_failure(Reason::GrantAuditFailed);
        let saved = fixture
            .store
            .append_external_workdir_cleanup_intent_failures(
                &intent,
                std::slice::from_ref(&failure),
                "same-time",
            )
            .unwrap();
        let snapshot = fixture.snapshot();
        assert!(matches!(
            fixture
                .store
                .append_external_workdir_cleanup_intent_failures(
                    &intent,
                    std::slice::from_ref(&failure),
                    "same-time",
                ),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert_eq!(fixture.snapshot(), snapshot);
        assert_eq!(
            saved.failures(),
            vec![StoredFailure::from_storage(failure.as_storage_str().into())]
        );
        assert_eq!(
            fixture
                .store
                .external_workdir_cleanup_intent("cleanup-ws", "grant-a")
                .unwrap()
                .unwrap()
                .failures(),
            saved.failures()
        );
        assert_eq!(snapshot.0, "pending");
        assert!(
            fixture
                .store
                .external_workdir_cleanup_operation("cleanup-ws", "grant-a")
                .unwrap()
                .is_none()
        );
        let debug = format!("{saved:?}");
        assert!(!debug.contains("cleanup-ws"));
        assert!(!debug.contains(failure.as_storage_str()));

        // Semantic equality is not an exact committed preimage.
        fixture.store.with_conn(|conn| {
            conn.execute("UPDATE external_workdir_grants SET cleanup_error=cleanup_error || ' ' WHERE workspace_id='cleanup-ws' AND grant_id='grant-a'", [])?;
            Ok(())
        }).unwrap();
        let reformatted = fixture.snapshot();
        assert!(matches!(
            fixture
                .store
                .append_external_workdir_cleanup_intent_failures(&saved, &[failure], "same-time",),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert_eq!(fixture.snapshot(), reformatted);
        assert!(
            fixture
                .store
                .external_workdir_cleanup_intent("other-workspace", "grant-a")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn external_workdir_cleanup_intent_failures_survive_begin_without_dispatch_authority() {
        use protocol::background_failure::StoredFailure;
        use workdir::management_failure::WorkdirManagementReason as Reason;
        let fixture = CleanupStoreFixture::new();
        let intent = fixture
            .store
            .external_workdir_cleanup_intent("cleanup-ws", "grant-a")
            .unwrap()
            .unwrap();
        let audit = cleanup_store_failure(Reason::GrantAuditFailed);
        let generation = cleanup_store_failure(Reason::GrantAttachmentReleaseFailed);
        let intent = fixture
            .store
            .append_external_workdir_cleanup_intent_failures(
                &intent,
                std::slice::from_ref(&audit),
                "4",
            )
            .unwrap();
        let owner = match fixture
            .store
            .begin_external_workdir_cleanup_operation(
                &fixture.request,
                std::slice::from_ref(&generation),
                "4",
            )
            .unwrap()
        {
            crate::grant_cleanup_operation::CleanupAdmission::Admitted(owner) => owner,
            _ => panic!("fresh intent must admit once"),
        };
        assert_eq!(
            owner.operation().failures(),
            vec![
                StoredFailure::from_storage(audit.as_storage_str().into()),
                StoredFailure::from_storage(generation.as_storage_str().into()),
            ]
        );
        assert!(!owner.operation().release_confirmed);
        assert!(!owner.operation().runtime_dispatched);
        assert_eq!(owner.operation().runtime_status, None);
        assert!(!owner.operation().settled);
        let snapshot = fixture.snapshot();
        assert!(matches!(
            fixture
                .store
                .append_external_workdir_cleanup_intent_failures(&intent, &[audit], "4",),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert_eq!(fixture.snapshot(), snapshot);
        assert!(
            fixture
                .store
                .external_workdir_cleanup_intent("cleanup-ws", "grant-a")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fixture
                .store
                .external_workdir_cleanup_observation("cleanup-ws", "grant-a")
                .unwrap()
                .1,
            owner.operation().failures()
        );
        assert_eq!(
            fixture
                .store
                .external_workdir_cleanup_operation("cleanup-ws", "grant-a")
                .unwrap()
                .unwrap()
                .operation(),
            owner.operation()
        );
    }

    #[test]
    fn external_workdir_cleanup_intent_rejects_changed_grant_binding() {
        for change in [
            "provider_instance_id='provider-b'",
            "generation=2",
            "status='offline'",
        ] {
            let fixture = CleanupStoreFixture::new();
            let intent = fixture
                .store
                .external_workdir_cleanup_intent("cleanup-ws", "grant-a")
                .unwrap()
                .unwrap();
            fixture.store.with_conn(|conn| {
                conn.execute(&format!("UPDATE external_workdir_grants SET {change} WHERE workspace_id='cleanup-ws' AND grant_id='grant-a'"), [])?;
                Ok(())
            }).unwrap();
            let snapshot = fixture.snapshot();
            assert!(
                matches!(
                    fixture
                        .store
                        .append_external_workdir_cleanup_intent_failures(
                        &intent,
                        &[cleanup_store_failure(
                            workdir::management_failure::WorkdirManagementReason::GrantAuditFailed
                        )],
                        "4",
                    ),
                    Err(Error::WorkdirAttachmentConflict(_))
                ),
                "{change}"
            );
            assert!(
                matches!(
                    fixture
                        .store
                        .external_workdir_cleanup_intent("cleanup-ws", "grant-a"),
                    Err(Error::WorkdirAttachmentConflict(_))
                ),
                "{change}"
            );
            assert_eq!(fixture.snapshot(), snapshot);
        }
    }

    #[test]
    fn external_workdir_cleanup_release_accepts_absence_without_touching_reused_alias() {
        for change in ["detached", "reused_alias", "reconnected"] {
            let fixture = CleanupStoreFixture::new();
            let owner = fixture.admit();
            fixture.detach();
            if change != "detached" {
                let mut replacement = fixture.link.clone();
                replacement.linked_at = "6".into();
                if change == "reused_alias" {
                    replacement.workdir_id = "external-b".into();
                }
                let result = fixture.store.attach_worker_workdir(&replacement);
                if change == "reconnected" {
                    assert!(
                        matches!(result, Err(Error::WorkdirAttachmentConflict(_))),
                        "terminal grants cannot acquire a replacement connection"
                    );
                } else {
                    assert_ne!(result.unwrap().connection_id, fixture.link.connection_id);
                }
            }
            let links = fixture
                .store
                .list_worker_workdir_links("cleanup-ws", &fixture.link.worker)
                .unwrap();
            fixture
                .store
                .validate_external_workdir_cleanup_release(&owner)
                .unwrap();
            let released = fixture
                .store
                .confirm_external_workdir_cleanup_release(&owner, "7")
                .unwrap();
            assert!(released.operation().release_confirmed);
            assert_eq!(
                fixture
                    .store
                    .list_worker_workdir_links("cleanup-ws", &fixture.link.worker)
                    .unwrap(),
                links
            );
        }
    }

    #[test]
    fn external_workdir_cleanup_release_rejects_stale_preimage_and_grant_binding() {
        for change in [
            "provider_instance_id='provider-b'",
            "generation=2",
            "status='offline'",
            "diagnostic_append",
        ] {
            let fixture = CleanupStoreFixture::new();
            let owner = fixture.admit();
            if change == "diagnostic_append" {
                fixture
                    .store
                    .append_external_workdir_cleanup_failures(
                        &owner,
                        &[cleanup_store_failure(
                            workdir::management_failure::WorkdirManagementReason::GrantAuditFailed,
                        )],
                        "5",
                    )
                    .unwrap();
            } else {
                fixture.store.with_conn(|conn| {
                    conn.execute(&format!("UPDATE external_workdir_grants SET {change} WHERE workspace_id='cleanup-ws' AND grant_id='grant-a'"), [])?;
                    Ok(())
                }).unwrap();
            }
            let snapshot = fixture.snapshot();
            assert!(
                matches!(
                    fixture
                        .store
                        .validate_external_workdir_cleanup_release(&owner),
                    Err(Error::WorkdirAttachmentConflict(_))
                ),
                "{change}"
            );
            assert!(
                matches!(
                    fixture
                        .store
                        .confirm_external_workdir_cleanup_release(&owner, "6"),
                    Err(Error::WorkdirAttachmentConflict(_))
                ),
                "{change}"
            );
            assert_eq!(fixture.snapshot(), snapshot);
            assert_eq!(
                fixture
                    .store
                    .list_worker_workdir_links("cleanup-ws", &fixture.link.worker)
                    .unwrap(),
                vec![fixture.link]
            );
        }
    }

    #[test]
    fn external_workdir_cleanup_release_confirmation_rolls_back_and_rejects_zero_unlinks() {
        for trigger in [
            "CREATE TEMP TRIGGER cleanup_fail BEFORE UPDATE OF cleanup_error ON external_workdir_grants BEGIN SELECT RAISE(FAIL,'injected cleanup persistence failure'); END;",
            "CREATE TEMP TRIGGER cleanup_fail BEFORE UPDATE OF unlinked_at ON worker_workdir_links BEGIN SELECT RAISE(IGNORE); END;",
        ] {
            let fixture = CleanupStoreFixture::new();
            let owner = fixture.admit();
            fixture
                .store
                .validate_external_workdir_cleanup_release(&owner)
                .unwrap();
            let snapshot = fixture.snapshot();
            fixture
                .store
                .with_conn(|conn| {
                    conn.execute_batch(trigger)?;
                    Ok(())
                })
                .unwrap();
            assert!(
                fixture
                    .store
                    .confirm_external_workdir_cleanup_release(&owner, "5")
                    .is_err()
            );
            assert_eq!(fixture.snapshot(), snapshot);
            assert_eq!(
                fixture
                    .store
                    .list_worker_workdir_links("cleanup-ws", &fixture.link.worker)
                    .unwrap(),
                vec![fixture.link.clone()]
            );
            fixture
                .store
                .with_conn(|conn| {
                    conn.execute_batch("DROP TRIGGER cleanup_fail;")?;
                    Ok(())
                })
                .unwrap();
            let released = fixture
                .store
                .confirm_external_workdir_cleanup_release(&owner, "6")
                .unwrap();
            assert!(released.operation().release_confirmed);
            assert!(
                fixture
                    .store
                    .list_worker_workdir_links("cleanup-ws", &fixture.link.worker)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                fixture
                    .store
                    .external_workdir_cleanup_operation("cleanup-ws", "grant-a")
                    .unwrap()
                    .unwrap()
                    .operation(),
                released.operation()
            );
        }
    }

    #[test]
    fn external_workdir_cleanup_released_operation_keeps_diagnostics_replay_and_receipt_settlement()
    {
        use crate::hosts::RuntimeOperationStatus;
        let fixture = CleanupStoreFixture::new();
        let owner = fixture.admit();
        let released = fixture
            .store
            .confirm_external_workdir_cleanup_release(&owner, "5")
            .unwrap();
        assert!(
            fixture
                .store
                .validate_external_workdir_cleanup_release(&released)
                .is_err()
        );
        assert!(
            fixture
                .store
                .list_worker_workdir_links("cleanup-ws", &fixture.link.worker)
                .unwrap()
                .is_empty()
        );
        let saved = fixture
            .store
            .append_external_workdir_cleanup_failures(
                &released,
                &[cleanup_store_failure(
                    workdir::management_failure::WorkdirManagementReason::GrantAuditFailed,
                )],
                "6",
            )
            .unwrap();
        let replay = match fixture
            .store
            .begin_external_workdir_cleanup_operation(&fixture.request, &[], "7")
            .unwrap()
        {
            crate::grant_cleanup_operation::CleanupAdmission::Existing(owner) => owner,
            _ => panic!("release replay must not admit a new owner"),
        };
        assert_eq!(replay.operation(), saved.operation());
        assert!(replay.operation().release_confirmed);
        let dispatched = fixture
            .store
            .mark_external_workdir_cleanup_runtime_dispatched(&replay, "8")
            .unwrap();
        let observed = fixture
            .store
            .record_external_workdir_cleanup_runtime_observation(
                &dispatched,
                RuntimeOperationStatus::Unknown,
                &[],
                "9",
            )
            .unwrap();
        let worker_ref = runtime_api::WorkerRef {
            worker_id: fixture.link.worker.worker_id.parse().unwrap(),
        };
        let request = fixture.request.runtime_request().unwrap();
        let proof = runtime_api::WorkerWorkdirAttachmentsOperationObservation {
            worker_ref: worker_ref.clone(),
            request: request.clone(),
            result: runtime_api::WorkerWorkdirAttachmentsOperationOutcome::Receipt {
                receipt: runtime_api::WorkerWorkdirAttachmentsOperationReceipt {
                    worker_ref,
                    request,
                    resulting_generation: "runtime-generation-after".into(),
                },
            },
            current_generation: Some("runtime-generation-after".into()),
        };
        let settled = fixture
            .store
            .settle_external_workdir_cleanup_operation(&observed, Some(&proof), "10")
            .unwrap();
        assert!(settled.operation().settled);
        assert_eq!(
            settled.operation().runtime_status,
            Some(RuntimeOperationStatus::Unknown)
        );
        assert_eq!(settled.operation().failures(), saved.operation().failures());
        assert_eq!(
            fixture
                .store
                .external_workdir_cleanup_observation("cleanup-ws", "grant-a")
                .unwrap(),
            ("completed".into(), saved.operation().failures())
        );
    }

    fn runtime_removal_test_store() -> (tempfile::TempDir, SqliteWorkspaceStore) {
        let temp = tempfile::tempdir().unwrap();
        let store = SqliteWorkspaceStore::open_for_test(temp.path().join("server.db")).unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    "INSERT INTO accounts(account_id, kind, handle, display_name, created_at, updated_at) \
                     VALUES ('owner', 'user', 'owner', 'Owner', '1', '1'); \
                     INSERT INTO workspaces(workspace_id, owner_account_id, display_name, state, created_at, updated_at) \
                     VALUES ('workspace-a', 'owner', 'Workspace A', 'active', '1', '1'); \
                     INSERT INTO workspace_runtime_bindings(\
                         workspace_id, runtime_id, display_name, base_url, public_key, \
                         public_key_fingerprint, binding_id, authentication_mode, \
                         created_at, updated_at\
                     ) VALUES (\
                         'workspace-a', 'runtime-a', 'Runtime A', 'https://runtime.invalid', \
                         'key-a', 'fingerprint-a', 'binding-live', 'legacy_server_issuer', '1', '1'\
                     );",
                )?;
                Ok(())
            })
            .unwrap();
        store
            .materialize_workspace_config("workspace-a", "1")
            .unwrap();
        (temp, store)
    }

    fn assert_runtime_removal_binding_unchanged(store: &SqliteWorkspaceStore) {
        let binding = store
            .get_workspace_runtime_binding("workspace-a", "runtime-a")
            .unwrap()
            .expect("Runtime binding must remain");
        assert_eq!(binding.binding_id, "binding-live");

        assert!(binding.revoked_at.is_none());
    }

    #[test]
    fn runtime_removal_preflight_rejects_stale_binding_and_active_resources_without_revoking_trust()
    {
        let (_temp, store) = runtime_removal_test_store();
        let stale = store
            .reserve_runtime_removal(
                "workspace-a",
                "runtime-a",
                "remove-stale",
                "fingerprint-stale",
                "binding-stale",
                &store
                    .load_workspace_config("workspace-a")
                    .unwrap()
                    .unwrap()
                    .snapshot
                    .digest,
            )
            .unwrap_err();
        assert!(matches!(stale, Error::RuntimeBindingIdConflict { .. }));
        assert_runtime_removal_binding_unchanged(&store);

        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO worker_registry(\
                         workspace_id, worker_id, runtime_id, display_name, retention_state, created_at, updated_at\
                     ) VALUES ('workspace-a', 'worker-a', 'runtime-a', 'Worker A', 'normal', '1', '1')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let worker = store
            .reserve_runtime_removal(
                "workspace-a",
                "runtime-a",
                "remove-worker",
                "fingerprint-worker",
                "binding-live",
                &store
                    .load_workspace_config("workspace-a")
                    .unwrap()
                    .unwrap()
                    .snapshot
                    .digest,
            )
            .unwrap_err();
        assert!(
            worker
                .to_string()
                .contains("runtime_removal_active_worker_blocked")
        );
        assert_runtime_removal_binding_unchanged(&store);
    }

    #[test]
    fn runtime_removal_preflight_rejects_workdir_and_pending_create_without_revoking_trust() {
        let (_temp, store) = runtime_removal_test_store();
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    "INSERT INTO repositories(\
                         workspace_id, repository_id, repository_key, kind, uri, created_at, updated_at, \
                         source_kind, source_uri, source_fingerprint, observed_status\
                     ) VALUES (\
                         'workspace-a', 'repository-a', 'repository-a', 'git', '/repo', '1', '1', \
                         'local', '/repo', 'source-a', 'unverified'\
                     ); \
                     INSERT INTO workdir_registry(\
                         workspace_id, workdir_id, source_kind, runtime_id, repository_id, materialization_status, \
                         cleanliness, created_at, updated_at\
                     ) VALUES (\
                         'workspace-a', 'workdir-a', 'repository', 'runtime-a', 'repository-a', 'present', \
                         'clean', '1', '1'\
                     );",
                )?;
                Ok(())
            })
            .unwrap();
        let workdir = store
            .reserve_runtime_removal(
                "workspace-a",
                "runtime-a",
                "remove-workdir",
                "fingerprint-workdir",
                "binding-live",
                &store
                    .load_workspace_config("workspace-a")
                    .unwrap()
                    .unwrap()
                    .snapshot
                    .digest,
            )
            .unwrap_err();
        assert!(
            workdir
                .to_string()
                .contains("runtime_removal_active_workdir_blocked")
        );
        assert_runtime_removal_binding_unchanged(&store);

        store
            .with_conn(|conn| {
                conn.execute("DELETE FROM workdir_registry", [])?;
                conn.execute(
                    "INSERT INTO workdir_create_operations(\
                         workspace_id, operation_id, request_fingerprint, repository_id, \
                         resolved_runtime_id, config_projection_digest, \
                         working_directory_id, state, created_at, updated_at\
                     ) VALUES (\
                         'workspace-a', 'create-workdir', 'request-a', 'repository-a', \
                         'runtime-a', 'projection-a', 'workdir-b', 'pending', '1', '1'\
                     )",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let pending = store
            .reserve_runtime_removal(
                "workspace-a",
                "runtime-a",
                "remove-pending",
                "fingerprint-pending",
                "binding-live",
                &store
                    .load_workspace_config("workspace-a")
                    .unwrap()
                    .unwrap()
                    .snapshot
                    .digest,
            )
            .unwrap_err();
        assert!(
            pending
                .to_string()
                .contains("runtime_removal_workdir_create_blocked")
        );
        assert_runtime_removal_binding_unchanged(&store);
    }

    #[test]
    fn runtime_removal_rejects_shared_binding_and_fences_new_binding_until_cleanup() {
        let (temp, store) = runtime_removal_test_store();
        let source = server_api::RepositorySource {
            kind: server_api::RepositorySourceKind::LocalPath,
            uri: "/repo".into(),
        };
        store
            .upsert_repository(&RepositoryRecord {
                workspace_id: "workspace-a".into(),
                repository_id: "repository-a".into(),
                repository_key: "repository-a".into(),
                kind: "git".into(),
                provider: Some("git".into()),
                source_fingerprint: crate::repository_source::repository_source_fingerprint(
                    &source,
                ),
                source,
                default_ref: Some("develop".into()),
                observed_status: server_api::RepositoryObservedStatus::Unverified,
                observed_at: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    "INSERT INTO accounts(account_id, kind, handle, display_name, created_at, updated_at) \
                     VALUES ('owner-b', 'user', 'owner-b', 'Owner B', '1', '1'); \
                     INSERT INTO workspaces(workspace_id, owner_account_id, display_name, state, created_at, updated_at) \
                     VALUES ('workspace-b', 'owner-b', 'Workspace B', 'active', '1', '1'); \
                     INSERT INTO workspace_runtime_bindings(\
                         workspace_id, runtime_id, display_name, base_url, public_key, \
                         public_key_fingerprint, binding_id, authentication_mode, \
                         created_at, updated_at\
                     ) VALUES (\
                         'workspace-b', 'runtime-a', 'Runtime A', 'https://runtime.invalid', \
                         'key-a', 'fingerprint-b', 'binding-other', 'legacy_server_issuer', '1', '1'\
                     );",
                )?;
                Ok(())
            })
            .unwrap();
        let shared = store
            .reserve_runtime_removal(
                "workspace-a",
                "runtime-a",
                "remove-shared",
                "fingerprint-shared",
                "binding-live",
                &store
                    .load_workspace_config("workspace-a")
                    .unwrap()
                    .unwrap()
                    .snapshot
                    .digest,
            )
            .unwrap_err();
        assert!(
            shared
                .to_string()
                .contains("runtime_removal_other_workspace_binding_blocked")
        );
        assert_runtime_removal_binding_unchanged(&store);
        assert!(
            store
                .get_workspace_runtime_binding("workspace-b", "runtime-a")
                .unwrap()
                .is_some()
        );

        store
            .with_conn(|conn| {
                conn.execute(
                    "DELETE FROM workspace_runtime_bindings WHERE workspace_id = 'workspace-b'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        store
            .reserve_runtime_removal(
                "workspace-a",
                "runtime-a",
                "remove-fenced",
                "fingerprint-fenced",
                "binding-live",
                &store
                    .load_workspace_config("workspace-a")
                    .unwrap()
                    .unwrap()
                    .snapshot
                    .digest,
            )
            .unwrap();
        let competing_conn = Connection::open(temp.path().join("server.db")).unwrap();
        competing_conn
            .execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
            .unwrap();
        let blocked_insert = competing_conn.execute(
            "INSERT INTO workspace_runtime_bindings(\
                 workspace_id, runtime_id, display_name, base_url, public_key, \
                 public_key_fingerprint, binding_id, authentication_mode, \
                 created_at, updated_at\
             ) VALUES (\
                 'workspace-b', 'runtime-a', 'Runtime A', 'https://runtime.invalid', \
                 'key-a', 'fingerprint-b', 'binding-other', 'legacy_server_issuer', '1', '1'\
             )",
            [],
        );
        assert!(
            blocked_insert
                .unwrap_err()
                .to_string()
                .contains("runtime_removal_in_progress")
        );

        for competing_mutation in [
            "INSERT INTO worker_registry(\
                 workspace_id, worker_id, runtime_id, display_name, retention_state, created_at, updated_at\
             ) VALUES ('workspace-a', 'racing-worker', 'runtime-a', 'Racing Worker', 'normal', '2', '2')",
            "INSERT INTO worker_create_reservations(\
                 workspace_id, allocation_key, worker_id, runtime_id, create_fingerprint, state, created_at, updated_at\
             ) VALUES ('workspace-a', 'racing-allocation', 'racing-worker', 'runtime-a', 'racing-create', 'reserved', '2', '2')",
            "INSERT INTO workdir_create_operations(\
                 workspace_id, operation_id, request_fingerprint, repository_id, resolved_runtime_id, \
                 config_projection_digest, working_directory_id, state, created_at, updated_at\
             ) VALUES (\
                 'workspace-a', 'racing-workdir-create', 'racing-request', 'repository-a', 'runtime-a', \
                 'racing-projection', 'racing-workdir', 'pending', '2', '2'\
             )",
        ] {
            let error = competing_conn.execute(competing_mutation, []).unwrap_err();
            assert!(
                error.to_string().contains("runtime_removal_in_progress"),
                "competing Runtime resource mutation was not fenced: {error}"
            );
        }
        assert_runtime_removal_binding_unchanged(&store);
    }

    #[test]
    fn runtime_removal_checkpoint_replays_and_recovers_after_reopen() {
        let (temp, store) = runtime_removal_test_store();
        let reserved = store
            .reserve_runtime_removal(
                "workspace-a",
                "runtime-a",
                "remove-runtime-a",
                "fingerprint-a",
                "binding-live",
                &store
                    .load_workspace_config("workspace-a")
                    .unwrap()
                    .unwrap()
                    .snapshot
                    .digest,
            )
            .unwrap();
        assert!(!reserved.replay);
        let failed = store
            .mark_runtime_removal_failed("remove-runtime-a", "injected_cleanup_failure")
            .unwrap();
        assert_eq!(failed.state, RuntimeRemovalOperationState::Failed);
        assert_runtime_removal_binding_unchanged(&store);
        let retried = store
            .reserve_runtime_removal(
                "workspace-a",
                "runtime-a",
                "remove-runtime-a",
                "fingerprint-a",
                "binding-live",
                &store
                    .load_workspace_config("workspace-a")
                    .unwrap()
                    .unwrap()
                    .snapshot
                    .digest,
            )
            .unwrap();
        assert!(retried.replay);
        let checkpoint = store
            .commit_runtime_binding_removal("remove-runtime-a")
            .unwrap();
        assert_eq!(
            checkpoint.state,
            RuntimeRemovalOperationState::CleanupPending
        );
        assert!(checkpoint.binding_removed);
        drop(store);

        let reopened = Connection::open(temp.path().join("server.db")).unwrap();
        let (state, binding_removed): (String, i64) = reopened
            .query_row(
                "SELECT state, binding_removed FROM runtime_removal_operations \
                 WHERE operation_id = 'remove-runtime-a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "cleanup_pending");
        assert_eq!(binding_removed, 1);
        reopened
            .execute(
                "UPDATE runtime_removal_operations \
                 SET state = 'succeeded', runtime_registration_removed = 1, completed_at = '2', updated_at = '2' \
                 WHERE operation_id = 'remove-runtime-a' AND state = 'cleanup_pending'",
                [],
            )
            .unwrap();
        let completed: (String, i64) = reopened
            .query_row(
                "SELECT state, runtime_registration_removed FROM runtime_removal_operations \
                 WHERE operation_id = 'remove-runtime-a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(completed, ("succeeded".to_string(), 1));
    }

    #[test]
    fn current_history_accepts_all_canonical_provenance_without_rewriting_receipts() {
        // Enumerate receipt provenance locally; retained startup and data
        // conversion are covered by retained_server_inputs and Objective tests.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("provenance.db");
        prepare_retained_schema(&path, LATEST_SCHEMA_VERSION);
        let conn = Connection::open(&path).unwrap();
        for baseline_version in 50..=LATEST_SCHEMA_VERSION {
            // Only fixture seeding is batched; verify committed receipts outside the transaction.
            assert!(conn.is_autocommit());
            let tx = conn.unchecked_transaction().unwrap();
            tx.execute("DELETE FROM __yoi_schema_migrations", [])
                .unwrap();
            tx.execute("INSERT INTO __yoi_schema_migrations(version,name,applied_at) VALUES(?1,?2,'original')", params![baseline_version,SCHEMA_BASELINE_NAME]).unwrap();
            let mut names = HISTORICAL_MIGRATION_NAMES.to_vec();
            names.extend([
                (
                    119,
                    "Published schema tail convergence and canonical config source history",
                ),
                (
                    120,
                    "Worker removal original Subject release validation checkpoints",
                ),
                (121, "Backend cleanup complete invocation history origins"),
                (146, worker_management::MIGRATION_NAME),
                (147, objective_retirement::MIGRATION_NAME),
                (148, schema_convergence::MIGRATION_NAME),
                (149, external_workdir_owner::MIGRATION_NAME),
                (150, runtime_enrollment_store::MIGRATION_NAME),
                (151, ticket_worker_separation::MIGRATION_NAME),
                (152, external_workdir_retirement::MIGRATION_NAME),
                (153, ticket_comment_inputs::MIGRATION_NAME),
                (154, backend_job_result_handling::CONVERGENCE_NAME),
                (155, job_repository_convergence::MIGRATION_NAME),
                (156, crate::user_notifications::MIGRATION_NAME),
                (157, retire_ticket_assignments::MIGRATION_NAME),
            ]);
            names.sort_by_key(|(v, _)| *v);
            for (version, name) in names.into_iter().filter(|(v, _)| *v > baseline_version) {
                tx.execute("INSERT INTO __yoi_schema_migrations(version,name,applied_at) VALUES(?1,?2,'original')",params![version,name]).unwrap();
            }
            tx.commit().unwrap();
            assert!(conn.is_autocommit());
            assert_schema_receipts_preserved(&conn, |conn| {
                verify_schema_history(conn, LATEST_SCHEMA_VERSION).unwrap();
            });
        }
    }

    fn assert_schema_receipts_preserved(conn: &Connection, verify: impl FnOnce(&Connection)) {
        let before = fixture_query_rows(
            conn,
            "SELECT * FROM __yoi_schema_migrations ORDER BY version",
        );
        assert!(conn.is_autocommit());
        verify(conn);
        assert!(conn.is_autocommit());
        assert_eq!(
            fixture_query_rows(
                conn,
                "SELECT * FROM __yoi_schema_migrations ORDER BY version"
            ),
            before
        );
    }

    #[test]
    fn receipt_preservation_oracle_detects_name_and_timestamp_rewrites() {
        for column in ["name", "applied_at"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("provenance.db");
            prepare_retained_schema(&path, LATEST_SCHEMA_VERSION);
            let conn = Connection::open(&path).unwrap();
            let rewritten = std::cell::Cell::new(false);
            let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_schema_receipts_preserved(&conn, |conn| {
                    verify_schema_history(conn, LATEST_SCHEMA_VERSION).unwrap();
                    conn.execute(
                        &format!("UPDATE __yoi_schema_migrations SET {column} = 'rewritten'"),
                        [],
                    )
                    .unwrap();
                    rewritten.set(true);
                });
            }));
            assert!(rewritten.get(), "mutation did not reach {column}");
            assert!(rejected.is_err(), "oracle accepted a rewritten {column}");
        }
    }

    #[test]
    fn fresh_database_uses_only_the_canonical_workspace_baseline() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("server.db");
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store
            .with_conn(|conn| {
                let migrations = conn
                    .prepare("SELECT version, name FROM __yoi_schema_migrations ORDER BY version")?
                    .query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                assert_eq!(
                    migrations,
                    vec![(
                        LATEST_SCHEMA_VERSION,
                        "workspace schema baseline".to_string()
                    )]
                );
                ticket::verify_sqlite_ticket_schema(conn)?;
                assert!(table_exists(conn, "typed_ticket_targets")?);
                assert!(!column_exists(conn, "typed_tickets", "repository_id")?);
                assert!(!column_exists(conn, "typed_tickets", "ref_selector")?);
                assert!(column_exists(conn, "worker_workdir_links", "capabilities")?);
                merge_request::migrate(conn)?;
                let foreign_key_failures: i64 =
                    conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                        row.get(0)
                    })?;
                assert_eq!(foreign_key_failures, 0);
                Ok(())
            })
            .unwrap();
    }

    fn hosting_user(handle: &str) -> UserRecord {
        UserRecord {
            user_id: format!("user-{handle}"),
            account_id: format!("account-{handle}"),
            handle: handle.into(),
            display_name: handle.into(),
            created_at: "1".into(),
            updated_at: "1".into(),
        }
    }

    fn hosting_seed_user(store: &SqliteWorkspaceStore, handle: &str) -> UserRecord {
        let user = hosting_user(handle);
        store
            .upsert_account(&AccountRecord {
                account_id: user.account_id.clone(),
                kind: "user".into(),
                handle: user.handle.clone(),
                display_name: user.display_name.clone(),
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .unwrap();
        store.upsert_user(&user).unwrap();
        user
    }

    fn hosting_actor(user: &UserRecord) -> server_api::RequestActor {
        server_api::RequestActor {
            user_id: user.user_id.clone(),
            account_id: user.account_id.clone(),
            handle: user.handle.clone(),
            display_name: user.display_name.clone(),
            auth_method: server_api::ActorAuthMethod::ApiToken,
        }
    }

    fn hosting_credential(user: &UserRecord, id: &str) -> PasskeyCredentialRecord {
        PasskeyCredentialRecord {
            credential_id: id.into(),
            user_id: user.user_id.clone(),
            public_key_cose: "verified-key".into(),
            transports_json: None,
            sign_count: 0,
            created_at: "1".into(),
            last_used_at: None,
        }
    }

    #[tokio::test]
    async fn hosting_policy_requires_explicit_live_admin_and_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.db");
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let owner = hosting_seed_user(&store, "owner");
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace".into(),
                owner_account_id: owner.account_id.clone(),
                display_name: "Workspace".into(),
                state: "active".into(),
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .await
            .unwrap();
        assert!(!store.is_hosting_admin(&owner.user_id).unwrap());
        assert!(matches!(
            store.set_hosting_self_registration_enabled(&hosting_actor(&owner), true),
            Err(Error::WorkspacePermissionDenied(_))
        ));
        assert!(!store.hosting_self_registration_enabled().unwrap());
        let setup = store.setup_hosting_admin("owner", false).unwrap();
        assert!(setup.initial_bearer.is_none());
        let mut forged = hosting_actor(&owner);
        forged.account_id = "another-account".into();
        assert!(matches!(
            store.set_hosting_self_registration_enabled(&forged, true),
            Err(Error::WorkspacePermissionDenied(_))
        ));
        store
            .set_hosting_self_registration_enabled(&hosting_actor(&owner), true)
            .unwrap();
        drop(store);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert!(store.hosting_self_registration_enabled().unwrap());
        store
            .with_conn(|conn| {
                conn.execute("DELETE FROM hosting_administrators", [])?;
                Ok(())
            })
            .unwrap();
        assert!(matches!(
            store.set_hosting_self_registration_enabled(&hosting_actor(&owner), false),
            Err(Error::WorkspacePermissionDenied(_))
        ));
        assert!(store.hosting_self_registration_enabled().unwrap());
    }

    #[test]
    fn hosting_setup_creates_finite_bearer_once_and_existing_selection_mints_nothing() {
        let store = SqliteWorkspaceStore::in_memory_for_test().unwrap();
        assert!(!store.hosting_self_registration_enabled().unwrap());
        assert!(store.setup_hosting_admin("unknown", false).is_err());
        let setup = store.setup_hosting_admin("new-admin", true).unwrap();
        assert!(store.is_hosting_admin(&setup.user.user_id).unwrap());
        let bearer = setup.initial_bearer.unwrap();
        let token = store
            .resolve_api_token(&crate::auth::token_hash(&bearer.access_token))
            .unwrap()
            .unwrap();
        assert_eq!(token.user_id, setup.user.user_id);
        assert_eq!(
            token.expires_at.as_deref(),
            Some(bearer.expires_at.as_str())
        );
        let lifetime = chrono::DateTime::parse_from_rfc3339(&bearer.expires_at).unwrap()
            - chrono::DateTime::parse_from_rfc3339(&token.created_at).unwrap();
        assert_eq!(lifetime.num_seconds(), 15 * 60);
        assert!(store.setup_hosting_admin("new-admin", true).is_err());
        assert!(
            store
                .setup_hosting_admin("new-admin", false)
                .unwrap()
                .initial_bearer
                .is_none()
        );
        let existing = hosting_seed_user(&store, "existing");
        assert!(!store.is_hosting_admin(&existing.user_id).unwrap());
        assert!(
            store
                .setup_hosting_admin("existing", false)
                .unwrap()
                .initial_bearer
                .is_none()
        );
        store
            .with_conn(|conn| {
                assert_eq!(
                    conn.query_row("SELECT count(*) FROM api_tokens", [], |r| r
                        .get::<_, i64>(0))?,
                    1
                );
                conn.execute("DELETE FROM users WHERE user_id=?1", [&setup.user.user_id])?;
                Ok(())
            })
            .unwrap();
        assert!(!store.is_hosting_admin(&setup.user.user_id).unwrap());
        assert!(matches!(
            store.set_hosting_self_registration_enabled(&hosting_actor(&setup.user), true),
            Err(Error::WorkspacePermissionDenied(_))
        ));
        assert!(!store.hosting_self_registration_enabled().unwrap());
    }

    #[test]
    fn hosting_setup_failure_rolls_back_account_user_token_and_grant() {
        let store = SqliteWorkspaceStore::in_memory_for_test().unwrap();
        store.with_conn(|conn| { conn.execute_batch("CREATE TRIGGER reject_admin BEFORE INSERT ON hosting_administrators BEGIN SELECT RAISE(ABORT,'injected grant failure'); END;")?; Ok(()) }).unwrap();
        assert!(store.setup_hosting_admin("admin", true).is_err());
        store
            .with_conn(|conn| {
                for table in ["accounts", "users", "api_tokens", "hosting_administrators"] {
                    assert_eq!(
                        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                            .get::<_, i64>(0))?,
                        0
                    );
                }
                Ok(())
            })
            .unwrap();
        assert!(!store.hosting_self_registration_enabled().unwrap());
    }

    #[test]
    fn hosting_registration_rechecks_policy_but_allows_authenticated_addition() {
        let store = SqliteWorkspaceStore::in_memory_for_test().unwrap();
        let admin = store.setup_hosting_admin("admin", true).unwrap();
        let new_user = hosting_user("visitor");
        let target = PasskeyRegistrationTarget::NewAccount {
            user: new_user.clone(),
        };
        let credential = hosting_credential(&new_user, "visitor-key");
        let assert_denied = || {
            let error = store
                .register_verified_passkey(&target, &credential)
                .unwrap_err();
            assert!(
                matches!(error, Error::WorkspacePermissionDenied(ref message) if message.contains("self_registration_disabled"))
            );
            assert!(store.get_user(&new_user.user_id).unwrap().is_none());
            assert!(store.get_account(&new_user.account_id).unwrap().is_none());
            assert!(
                store
                    .get_passkey_credential("visitor-key")
                    .unwrap()
                    .is_none()
            );
        };
        assert_denied();
        store
            .set_hosting_self_registration_enabled(&hosting_actor(&admin.user), true)
            .unwrap();
        // Simulate an enrollment allocated while enabled, then stopped before completion.
        store
            .set_hosting_self_registration_enabled(&hosting_actor(&admin.user), false)
            .unwrap();
        assert_denied();
        let token_hash = crate::auth::token_hash(&admin.initial_bearer.unwrap().access_token);
        let addition = PasskeyRegistrationTarget::Addition {
            user: admin.user.clone(),
            authentication: PasskeyAuthenticationBinding::ApiToken(token_hash.clone()),
        };
        store
            .register_verified_passkey(&addition, &hosting_credential(&admin.user, "admin-key"))
            .unwrap();
        assert!(store.get_passkey_credential("admin-key").unwrap().is_some());
        store
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE api_tokens SET revoked_at=?1 WHERE token_hash=?2",
                    params![crate::auth::now_rfc3339(), token_hash],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .register_verified_passkey(
                    &addition,
                    &hosting_credential(&admin.user, "revoked-key")
                )
                .is_err()
        );
        store
            .set_hosting_self_registration_enabled(&hosting_actor(&admin.user), true)
            .unwrap();
        store
            .register_verified_passkey(&target, &credential)
            .unwrap();
        assert_eq!(
            store.get_user(&new_user.user_id).unwrap(),
            Some(new_user.clone())
        );
        assert!(!store.is_hosting_admin(&new_user.user_id).unwrap());
        // A duplicate credential fails after account/user insertion and must roll both back.
        let failed_user = hosting_user("failed");
        assert!(
            store
                .register_verified_passkey(
                    &PasskeyRegistrationTarget::NewAccount {
                        user: failed_user.clone()
                    },
                    &hosting_credential(&failed_user, "visitor-key")
                )
                .is_err()
        );
        assert!(store.get_user(&failed_user.user_id).unwrap().is_none());
        assert!(
            store
                .get_account(&failed_user.account_id)
                .unwrap()
                .is_none()
        );
    }

    include!("activation_tests.rs");
    include!("passkey_addition_code_store_tests.rs");
    include!("workspace_members_store_tests.rs");
    fn assert_open_applied_migration_plan(conn: &Connection, plan: &WorkspaceSchemaMigrationPlan) {
        assert_eq!(
            current_schema_version(conn).unwrap(),
            plan.target_schema_version
        );
        let appended = workspace_schema_migration_history(conn)
            .unwrap()
            .into_iter()
            .filter(|(version, _)| *version > plan.current_schema_version)
            .map(|(version, name)| WorkspaceSchemaMigrationStep { version, name })
            .collect::<Vec<_>>();
        assert_eq!(
            appended, plan.migrations,
            "open did not apply the previewed plan"
        );
    }

    include!("store/objective_retirement_tests.rs");
    include!("store/feature_initialization_tests.rs");
    include!("migration_entrypoint_tests.rs");
    include!("store/schema_convergence_tests.rs");

    pub(super) fn prepare_retained_schema(path: &Path, version: i64) {
        assert!((OLDEST_SCHEMA_VERSION..=LATEST_SCHEMA_VERSION).contains(&version));
        if version == LATEST_SCHEMA_VERSION {
            drop(SqliteWorkspaceStore::open_for_test(path).unwrap());
            return;
        }
        let conn = Connection::open(path).unwrap();
        configure_sqlite(&conn).unwrap();
        {
            let tx = conn.unchecked_transaction().unwrap();
            ticket::migrate_historical_sqlite_ticket_schema_in_transaction(
                &tx,
                ticket::HistoricalTicketSchemaTarget::PlanRetired17,
            )
            .unwrap();
            tx.commit().unwrap();
        }
        merge_request::migrate(&conn).unwrap();
        // Freeze the supported management generation without retaining its
        // retired upgrade. Unchanged components share production composition.
        conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA legacy_alter_table=ON;")
            .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        create_workspace_schema_prefix(
            &tx,
            include_str!("fixtures/retained_server146.sql"),
            true,
            false,
        )
        .unwrap();
        create_workspace_schema_extensions(&tx, false).unwrap();
        tx.execute("INSERT INTO __yoi_schema_migrations(version,name,applied_at) VALUES(146,?1,'retained-baseline-time')", [SCHEMA_BASELINE_NAME]).unwrap();
        tx.commit().unwrap();
        conn.execute_batch("PRAGMA legacy_alter_table=OFF; PRAGMA foreign_keys=ON;")
            .unwrap();
        if version >= 147 {
            objective_retirement::migrate(&conn).unwrap();
        }
        if version >= 148 {
            schema_convergence::migrate(&conn).unwrap();
        }
        if version >= 149 {
            external_workdir_owner::migrate(&conn).unwrap();
        }
        if version >= 150 {
            runtime_enrollment_store::migrate(&conn).unwrap();
        }
        if version >= 151 {
            ticket_worker_separation::migrate(&conn).unwrap();
        }
        if version >= 152 {
            external_workdir_retirement::migrate(&conn).unwrap();
        }
        if version >= 153 {
            ticket_comment_inputs::migrate(&conn).unwrap();
        }
        if version >= 154 {
            backend_job_result_handling::converge(&conn).unwrap();
        }
        if version >= 155 {
            job_repository_convergence::migrate(&conn).unwrap();
        }
        if version >= 156 {
            crate::user_notifications::migrate(&conn).unwrap();
        }
        storage_formats::verify_history(&conn, version).unwrap();
    }

    #[test]
    fn runtime_binding_identity_and_trust_uniqueness_are_workspace_scoped() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("server.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    r#"
                    INSERT INTO accounts(account_id, kind, handle, display_name, created_at, updated_at)
                    VALUES ('owner', 'user', 'owner', 'Owner', '1', '1');
                    INSERT INTO workspaces(workspace_id, owner_account_id, display_name, state, created_at, updated_at)
                    VALUES
                        ('workspace-a', 'owner', 'Workspace A', 'active', '1', '1'),
                        ('workspace-b', 'owner', 'Workspace B', 'active', '1', '1');
                    INSERT INTO workspace_signing_identities(
                        workspace_id, key_id, algorithm, public_key, public_key_fingerprint,
                        private_material_ref, state, created_at, provisioned_at, updated_at
                    ) VALUES
                        ('workspace-a', 'WK-a', 'ed25519', NULL, NULL, 'workspace-signing/workspace-a/ed25519-v1', 'pending_provisioning', '1', NULL, '1'),
                        ('workspace-b', 'WK-b', 'ed25519', NULL, NULL, 'workspace-signing/workspace-b/ed25519-v1', 'pending_provisioning', '1', NULL, '1');
                    "#,
                )?;
                Ok(())
            })
            .unwrap();
        let identity = worker_runtime::auth::RuntimeIdentityMaterial::generate("shared").unwrap();
        let binding = |workspace_id: &str, runtime_id: &str| WorkspaceRuntimeBinding {
            workspace_id: workspace_id.to_string(),
            runtime_id: runtime_id.to_string(),
            display_name: runtime_id.to_string(),
            base_url: format!("https://{workspace_id}.runtime.test"),
            public_key: identity.public_key.clone(),
            public_key_fingerprint: String::new(),
            binding_id: String::new(),
            authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
            revoked_at: None,
        };
        assert_eq!(
            store
                .upsert_workspace_runtime_binding(binding("workspace-a", "shared"), false)
                .unwrap(),
            WorkspaceRuntimeBindingUpsert::Created
        );
        assert_eq!(
            store
                .upsert_workspace_runtime_binding(binding("workspace-b", "shared"), false)
                .unwrap(),
            WorkspaceRuntimeBindingUpsert::Created
        );
        assert_eq!(
            store
                .upsert_workspace_runtime_binding(binding("workspace-a", "shared"), false)
                .unwrap(),
            WorkspaceRuntimeBindingUpsert::Unchanged
        );
        let conflict = store
            .upsert_workspace_runtime_binding(binding("workspace-a", "other"), false)
            .unwrap_err();
        assert!(matches!(conflict, Error::RuntimeBindingConflict(_)));
        assert_eq!(
            store
                .list_workspace_runtime_bindings("workspace-a", false)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .list_workspace_runtime_bindings("workspace-b", false)
                .unwrap()
                .len(),
            1
        );
        let expected_workspace_a = store
            .get_workspace_runtime_binding("workspace-a", "shared")
            .unwrap()
            .unwrap();
        assert!(
            store
                .workspace_runtime_binding_matches(&expected_workspace_a)
                .unwrap()
        );
        let mut replaced_workspace_a = expected_workspace_a.clone();
        replaced_workspace_a.base_url = "https://replacement.runtime.test".to_string();
        replaced_workspace_a.updated_at = "2".to_string();
        assert_eq!(
            store
                .upsert_workspace_runtime_binding(replaced_workspace_a, true)
                .unwrap(),
            WorkspaceRuntimeBindingUpsert::Replaced
        );
        assert!(
            !store
                .workspace_runtime_binding_matches(&expected_workspace_a)
                .unwrap()
        );
        assert!(
            store
                .revoke_workspace_runtime_binding("workspace-a", "shared", "3")
                .unwrap()
        );
        drop(store);

        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert!(
            reopened
                .list_workspace_runtime_bindings("workspace-a", false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reopened
                .list_workspace_runtime_bindings("workspace-b", false)
                .unwrap()
                .len(),
            1
        );
        assert!(
            reopened
                .get_workspace_runtime_binding("workspace-a", "shared")
                .unwrap()
                .unwrap()
                .revoked_at
                .is_some()
        );
        assert!(
            reopened
                .has_other_active_workspace_runtime_binding("workspace-a", "shared")
                .unwrap()
        );
        assert!(
            reopened
                .delete_workspace_runtime_binding("workspace-a", "shared")
                .unwrap()
        );
        assert!(
            reopened
                .get_workspace_runtime_binding("workspace-a", "shared")
                .unwrap()
                .is_none()
        );
        assert!(
            reopened
                .get_workspace_runtime_binding("workspace-b", "shared")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn workspace_runtime_connection_persists_without_authentication_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("server.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    r#"
                    INSERT INTO accounts(account_id, kind, handle, display_name, created_at, updated_at)
                    VALUES ('owner', 'user', 'owner', 'Owner', '1', '1');
                    INSERT INTO workspaces(workspace_id, owner_account_id, display_name, state, created_at, updated_at)
                    VALUES ('workspace-a', 'owner', 'Workspace A', 'active', '1', '1');
                    INSERT INTO workspace_signing_identities(
                        workspace_id, key_id, algorithm, public_key, public_key_fingerprint,
                        private_material_ref, state, created_at, provisioned_at, updated_at
                    ) VALUES ('workspace-a', 'WK-a', 'ed25519', 'key', 'sha256:key',
                              'workspace-signing/workspace-a/ed25519-v1', 'active', '1', '1', '1');
                    "#,
                )?;
                Ok(())
            })
            .unwrap();
        let runtime_identity =
            worker_runtime::auth::RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        store
            .upsert_workspace_runtime_binding(
                WorkspaceRuntimeBinding {
                    workspace_id: "workspace-a".to_string(),
                    runtime_id: "runtime-a".to_string(),
                    display_name: "runtime-a".to_string(),
                    base_url: "https://runtime.test".to_string(),
                    public_key: runtime_identity.public_key,
                    public_key_fingerprint: String::new(),
                    binding_id: String::new(),
                    authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
                    created_at: "1".to_string(),
                    updated_at: "1".to_string(),
                    revoked_at: None,
                },
                false,
            )
            .unwrap();
        let persisted = store
            .get_workspace_runtime_binding("workspace-a", "runtime-a")
            .unwrap()
            .unwrap();
        assert!(store.workspace_runtime_binding_matches(&persisted).unwrap());
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert_eq!(
            reopened
                .get_workspace_runtime_binding("workspace-a", "runtime-a")
                .unwrap(),
            Some(persisted)
        );
    }

    #[test]
    fn runtime_binding_key_mutations_are_identity_guarded_idempotent_and_audited() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    r#"
                    INSERT INTO accounts(account_id, kind, handle, display_name, created_at, updated_at)
                    VALUES ('owner', 'user', 'owner', 'Owner', '1', '1');
                    INSERT INTO workspaces(workspace_id, owner_account_id, display_name, state, created_at, updated_at)
                    VALUES ('workspace-a', 'owner', 'Workspace A', 'active', '1', '1');
                    "#,
                )?;
                Ok(())
            })
            .unwrap();
        let first = worker_runtime::auth::RuntimeIdentityMaterial::generate("first").unwrap();
        let second = worker_runtime::auth::RuntimeIdentityMaterial::generate("second").unwrap();
        let binding = |public_key: String, at: &str| WorkspaceRuntimeBinding {
            workspace_id: "workspace-a".to_string(),
            runtime_id: "runtime-a".to_string(),
            display_name: "Runtime A".to_string(),
            base_url: "https://runtime.test".to_string(),
            public_key,
            public_key_fingerprint: String::new(),
            binding_id: String::new(),
            authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
            created_at: at.to_string(),
            updated_at: at.to_string(),
            revoked_at: None,
        };

        let (created, created_binding) = store
            .put_workspace_runtime_binding_key(
                binding(first.public_key.clone(), "1"),
                None,
                "owner",
            )
            .unwrap();
        assert_eq!(created, WorkspaceRuntimeBindingMutation::Created);
        assert!(!created_binding.binding_id.is_empty());
        assert!(created_binding.revoked_at.is_none());
        assert_eq!(
            created_binding.authentication_mode,
            WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity
        );
        let (replayed, replayed_binding) = store
            .put_workspace_runtime_binding_key(binding(first.public_key, "2"), None, "owner")
            .unwrap();
        assert_eq!(replayed, WorkspaceRuntimeBindingMutation::Unchanged);
        assert_eq!(replayed_binding.binding_id, created_binding.binding_id);
        let mut mismatched_replay = binding(replayed_binding.public_key.clone(), "2");
        mismatched_replay.base_url = "https://different.runtime.test".to_string();
        assert!(matches!(
            store.put_workspace_runtime_binding_key(mismatched_replay, None, "owner"),
            Err(Error::RuntimeBindingIdConflict {
                expected: None,
                actual: Some(_)
            })
        ));

        let stale = store
            .put_workspace_runtime_binding_key(
                binding(second.public_key.clone(), "3"),
                Some("binding-stale"),
                "owner",
            )
            .unwrap_err();
        assert!(matches!(
            stale,
            Error::RuntimeBindingIdConflict {
                expected: Some(_),
                actual: Some(_)
            }
        ));
        let (replaced, replaced_binding) = store
            .put_workspace_runtime_binding_key(
                binding(second.public_key.clone(), "3"),
                Some(&created_binding.binding_id),
                "owner",
            )
            .unwrap();
        assert_eq!(replaced, WorkspaceRuntimeBindingMutation::Replaced);
        assert_ne!(replaced_binding.binding_id, created_binding.binding_id);
        let (revoked, revoked_binding) = store
            .revoke_workspace_runtime_binding_key(
                "workspace-a",
                "runtime-a",
                &replaced_binding.binding_id,
                "owner",
                "4",
            )
            .unwrap();
        assert_eq!(revoked, WorkspaceRuntimeBindingMutation::Revoked);
        assert_ne!(revoked_binding.binding_id, replaced_binding.binding_id);
        assert_eq!(revoked_binding.revoked_at.as_deref(), Some("4"));
        assert!(
            !store
                .workspace_runtime_binding_matches(&replaced_binding)
                .unwrap()
        );
        assert!(
            !store
                .workspace_runtime_binding_matches(&revoked_binding)
                .unwrap()
        );
        let (reactivated, reactivated_binding) = store
            .put_workspace_runtime_binding_key(
                binding(second.public_key.clone(), "5"),
                Some(&revoked_binding.binding_id),
                "owner",
            )
            .unwrap();
        assert_eq!(reactivated, WorkspaceRuntimeBindingMutation::Reactivated);
        assert_ne!(reactivated_binding.binding_id, revoked_binding.binding_id);
        assert!(reactivated_binding.revoked_at.is_none());

        let mut duplicate = binding(second.public_key, "6");
        duplicate.runtime_id = "runtime-b".to_string();
        let duplicate_error = store
            .put_workspace_runtime_binding_key(duplicate, None, "owner")
            .unwrap_err();
        assert!(matches!(
            duplicate_error,
            Error::RuntimeBindingFingerprintConflict { .. }
        ));

        let audit = store
            .list_workspace_runtime_binding_audit("workspace-a", "runtime-a", 50)
            .unwrap();
        assert_eq!(audit.len(), 4);
        assert_eq!(audit[0].action, "reactivated");
        assert_eq!(audit[0].binding_id, reactivated_binding.binding_id);
        assert_eq!(audit[1].action, "revoked");
        assert_eq!(audit[2].action, "replaced");
        assert_eq!(audit[3].action, "created");
    }

    #[test]
    fn embedded_runtime_binding_can_explicitly_rotate_restart_identity() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    r#"
                    INSERT INTO accounts(account_id, kind, handle, display_name, created_at, updated_at)
                    VALUES ('owner', 'user', 'owner', 'Owner', '1', '1');
                    INSERT INTO workspaces(workspace_id, owner_account_id, display_name, state, created_at, updated_at)
                    VALUES ('workspace-a', 'owner', 'Workspace A', 'active', '1', '1');
                    "#,
                )?;
                Ok(())
            })
            .unwrap();
        let first =
            worker_runtime::auth::RuntimeIdentityMaterial::generate("embedded-first").unwrap();
        let second =
            worker_runtime::auth::RuntimeIdentityMaterial::generate("embedded-second").unwrap();
        let binding = |public_key: String| WorkspaceRuntimeBinding {
            workspace_id: "workspace-a".to_string(),
            runtime_id: crate::hosts::EMBEDDED_RUNTIME_ID.to_string(),
            display_name: "Embedded Runtime".to_string(),
            base_url: "in-process://embedded".to_string(),
            public_key,
            public_key_fingerprint: String::new(),
            binding_id: String::new(),
            authentication_mode: WorkspaceRuntimeAuthenticationMode::LegacyServerIssuer,
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
            revoked_at: None,
        };
        store
            .upsert_workspace_runtime_binding(binding(first.public_key.clone()), false)
            .unwrap();
        assert!(matches!(
            store.upsert_workspace_runtime_binding(binding(second.public_key.clone()), false),
            Err(Error::RuntimeBindingConflict(_))
        ));
        assert_eq!(
            store
                .upsert_workspace_runtime_binding(binding(second.public_key.clone()), true)
                .unwrap(),
            WorkspaceRuntimeBindingUpsert::Replaced
        );
        let persisted = store
            .get_workspace_runtime_binding("workspace-a", crate::hosts::EMBEDDED_RUNTIME_ID)
            .unwrap()
            .unwrap();
        assert_eq!(persisted.public_key, second.public_key);
    }

    #[test]
    fn startup_rejects_noncanonical_retained_workspace_history() {
        let conn = Connection::open_in_memory().unwrap();
        configure_sqlite(&conn).unwrap();
        conn.execute(
            "INSERT INTO __yoi_schema_migrations (version, name) VALUES (50, 'legacy')",
            [],
        )
        .unwrap();
        let error = apply_migrations(&conn).unwrap_err();
        assert!(
            matches!(&error, Error::Store(message) if message.contains(&format!("predates the oldest retained migration ({OLDEST_SCHEMA_VERSION})"))),
            "{error:?}"
        );
    }

    #[test]
    fn startup_rejects_noncanonical_history_at_the_baseline_version() {
        let conn = Connection::open_in_memory().unwrap();
        prepare_connection(&conn).unwrap();
        conn.execute(
            "INSERT INTO __yoi_schema_migrations (version, name) VALUES (1, 'legacy')",
            [],
        )
        .unwrap();
        let history = workspace_schema_migration_history(&conn).unwrap();
        let schema = fixture_query_rows(
            &conn,
            "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY type,name",
        );
        let writes: i64 = conn
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .unwrap();
        let error = apply_migrations(&conn).unwrap_err();
        assert!(
            matches!(&error, Error::Store(message) if message == "Server storage format: unrecognized baseline receipt"),
            "{error:?}"
        );
        assert_eq!(workspace_schema_migration_history(&conn).unwrap(), history);
        assert_eq!(
            fixture_query_rows(
                &conn,
                "SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY type,name"
            ),
            schema
        );
        assert_eq!(
            conn.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            writes
        );
    }

    #[test]
    fn startup_fails_closed_when_current_ticket_schema_has_drifted() {
        let conn = Connection::open_in_memory().unwrap();
        configure_sqlite(&conn).unwrap();
        ticket::migrate_sqlite_ticket_schema(&conn).unwrap();
        merge_request::migrate(&conn).unwrap();
        apply_migrations(&conn).unwrap();
        conn.execute_batch("DROP TABLE typed_ticket_artifacts")
            .unwrap();

        let result = SqliteWorkspaceStore::from_connection_for_test(conn);
        let error = match result {
            Ok(_) => panic!("schema drift unexpectedly passed startup verification"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("typed_ticket_artifacts"));
    }

    #[tokio::test]
    async fn workspace_schema_rejects_cross_workspace_ticket_repository_reference_at_write_time() {
        let dir = tempfile::tempdir().unwrap();
        let database_path = dir.path().join("workspace.sqlite");
        let store = SqliteWorkspaceStore::open_api_fixture(&database_path).unwrap();
        for workspace_id in ["workspace-a", "workspace-b"] {
            store
                .upsert_workspace(&WorkspaceRecord {
                    workspace_id: workspace_id.to_string(),
                    owner_account_id: "owner-account".to_string(),
                    display_name: workspace_id.to_string(),
                    state: "active".to_string(),
                    created_at: "1".to_string(),
                    updated_at: "1".to_string(),
                })
                .await
                .unwrap();
        }
        store
            .upsert_repository(&RepositoryRecord {
                workspace_id: "workspace-a".to_string(),
                repository_id: "main".to_string(),
                repository_key: "main".to_string(),
                kind: "git".to_string(),
                provider: Some("git".to_string()),
                source: RepositorySource {
                    kind: server_api::RepositorySourceKind::LocalPath,
                    uri: "/repo-a".to_string(),
                },
                default_ref: Some("HEAD".to_string()),

                source_fingerprint: "sha256:test".to_string(),
                observed_status: RepositoryObservedStatus::Unverified,
                observed_at: None,
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .unwrap();
        drop(store);

        let backend = ticket::SqliteTicketBackend::open_verified(
            database_path.clone(),
            "workspace-b".to_string(),
        )
        .unwrap();
        let mut input = ticket::NewTicket::new("Foreign repository");
        input.targets = vec![ticket::TicketTarget {
            repository_key: "main".to_string(),
            ref_selector: None,
            access: ticket::TicketTargetAccess::ReadWrite,
        }];
        let error = ticket::TicketBackend::create(&backend, input).unwrap_err();
        assert!(
            error.to_string().contains("FOREIGN KEY constraint failed"),
            "{error}"
        );
        drop(backend);

        SqliteWorkspaceStore::open_for_test(&database_path).unwrap();
    }

    #[tokio::test]
    async fn migrates_sqlite_and_preserves_workspace_record() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("control-plane.sqlite");
        let store = SqliteWorkspaceStore::open_for_test(&db).unwrap();

        assert_eq!(store.schema_version().await.unwrap(), LATEST_SCHEMA_VERSION);
        assert!(
            !store
                .with_conn(|conn| table_exists(conn, "worker_workspace_credentials"))
                .unwrap()
        );
        let record = WorkspaceRecord {
            workspace_id: "local-dev".to_string(),
            owner_account_id: "owner-account".to_string(),
            display_name: "Yoi Dev".to_string(),
            state: "active".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        store.upsert_workspace(&record).await.unwrap();

        let reopened = SqliteWorkspaceStore::open_for_test(&db).unwrap();
        assert_eq!(
            reopened.schema_version().await.unwrap(),
            LATEST_SCHEMA_VERSION
        );
        assert_eq!(
            reopened.get_workspace("local-dev").await.unwrap(),
            Some(record)
        );
    }

    #[tokio::test]
    async fn workspace_display_name_update_is_timestamp_guarded_and_preserves_identity() {
        let dir = tempfile::tempdir().unwrap();
        let database_path = dir.path().join("server.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&database_path).unwrap();
        let record = WorkspaceRecord {
            workspace_id: "workspace-a".to_string(),
            owner_account_id: "owner-account".to_string(),
            display_name: "Before".to_string(),
            state: "active".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        store.upsert_workspace(&record).await.unwrap();

        let updated = store
            .update_workspace_display_name(&record.workspace_id, &record.updated_at, "After")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.workspace_id, record.workspace_id);
        assert_eq!(updated.owner_account_id, record.owner_account_id);
        assert_eq!(updated.created_at, record.created_at);
        assert_eq!(updated.state, record.state);
        assert_eq!(updated.display_name, "After");
        assert_ne!(updated.updated_at, record.updated_at);

        assert!(
            store
                .update_workspace_display_name(&record.workspace_id, &record.updated_at, "Stale",)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .get_workspace(&record.workspace_id)
                .await
                .unwrap()
                .unwrap(),
            updated
        );
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(database_path).unwrap();
        assert_eq!(
            reopened
                .get_workspace(&record.workspace_id)
                .await
                .unwrap()
                .unwrap(),
            updated
        );
    }

    #[tokio::test]
    async fn worker_create_reservation_allocates_uuid_before_runtime_and_replays_exact_input() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteWorkspaceStore::open_api_fixture(dir.path().join("server.db")).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-a".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Workspace A".to_string(),
                state: "active".to_string(),
                created_at: "2026-08-06T00:00:00Z".to_string(),
                updated_at: "2026-08-06T00:00:00Z".to_string(),
            })
            .await
            .unwrap();

        let reserved = store
            .reserve_worker_create("workspace-a", "arcadia", "operation-1", "sha256:one", None)
            .unwrap();
        assert_eq!(
            reserved.worker_id.as_uuid().get_version(),
            Some(uuid::Version::SortRand)
        );
        let reserved_worker = RuntimeWorkerRef::new("arcadia", reserved.worker_id.to_string());
        assert!(
            store
                .has_active_worker_create_reservation("workspace-a", &reserved_worker)
                .unwrap()
        );
        assert_eq!(
            store
                .reserve_worker_create("workspace-a", "arcadia", "operation-1", "sha256:one", None,)
                .unwrap(),
            reserved
        );
        assert!(
            store
                .reserve_worker_create(
                    "workspace-a",
                    "arcadia",
                    "operation-1",
                    "sha256:different",
                    None,
                )
                .is_err()
        );
        assert_eq!(
            store
                .worker_resource_key("workspace-a", &reserved_worker)
                .unwrap()
                .as_deref(),
            Some("W-1")
        );
        assert_eq!(
            store
                .resolve_worker_resource_reference("workspace-a", "W-1")
                .unwrap(),
            Some(reserved_worker.clone())
        );
        let second = store
            .reserve_worker_create("workspace-a", "arcadia", "operation-2", "sha256:two", None)
            .unwrap();
        assert_eq!(
            store
                .worker_resource_key(
                    "workspace-a",
                    &RuntimeWorkerRef::new("arcadia", second.worker_id.to_string()),
                )
                .unwrap()
                .as_deref(),
            Some("W-2")
        );
        store
            .fail_worker_create_reservation(
                "workspace-a",
                "arcadia",
                second.worker_id,
                &second.create_fingerprint,
            )
            .unwrap();
        store
            .fail_worker_create_reservation(
                "workspace-a",
                "arcadia",
                second.worker_id,
                &second.create_fingerprint,
            )
            .unwrap();
        assert!(
            !store
                .has_active_worker_create_reservation(
                    "workspace-a",
                    &RuntimeWorkerRef::new("arcadia", second.worker_id.to_string())
                )
                .unwrap()
        );
        assert_eq!(
            store
                .worker_resource_key(
                    "workspace-a",
                    &RuntimeWorkerRef::new("arcadia", second.worker_id.to_string()),
                )
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .resolve_worker_resource_reference("workspace-a", "W-2")
                .unwrap(),
            None
        );
        let failed_state: String = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT state FROM worker_create_reservations \
                     WHERE workspace_id = 'workspace-a' AND worker_id = ?1",
                    [second.worker_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(Error::from)
            })
            .unwrap();
        assert_eq!(failed_state, "removed");
        store
            .complete_worker_create_reservation("workspace-a", reserved.worker_id)
            .unwrap();
        assert!(
            !store
                .has_active_worker_create_reservation("workspace-a", &reserved_worker)
                .unwrap()
        );
        let state: String = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT state FROM worker_create_reservations \
                     WHERE workspace_id = 'workspace-a' AND worker_id = ?1",
                    [reserved.worker_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(Error::from)
            })
            .unwrap();
        assert_eq!(state, "created");
        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO worker_registry (
                        workspace_id, runtime_id, worker_id, display_name,
                        created_at, updated_at, retention_state
                     ) VALUES ('workspace-a', 'arcadia', ?1, 'Worker', '1', '1', 'normal')",
                    [reserved.worker_id.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            store
                .fail_worker_create_reservation(
                    "workspace-a",
                    "arcadia",
                    reserved.worker_id,
                    &reserved.create_fingerprint,
                )
                .is_err()
        );
        assert!(
            !store
                .delete_worker_registry("workspace-a", &reserved_worker)
                .unwrap()
                .changes
                .is_empty()
        );
        let removed_state: String = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT state FROM worker_create_reservations
                     WHERE workspace_id = 'workspace-a' AND worker_id = ?1",
                    [reserved.worker_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(Error::from)
            })
            .unwrap();
        assert_eq!(removed_state, "removed");
        assert!(
            store
                .release_removed_worker_resource_key("workspace-a", reserved.worker_id)
                .unwrap()
        );
        store
            .fail_worker_create_reservation(
                "workspace-a",
                "arcadia",
                reserved.worker_id,
                &reserved.create_fingerprint,
            )
            .unwrap();
        assert_eq!(
            store
                .worker_resource_key("workspace-a", &reserved_worker)
                .unwrap(),
            None
        );
        assert!(
            store
                .reserve_worker_create("workspace-a", "arcadia", "operation-1", "sha256:one", None,)
                .is_err()
        );
    }

    #[tokio::test]
    async fn worker_singleton_restart_retry_replays_exact_workdir_intent_and_rejects_changes() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("server.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&database).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-a".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Workspace A".to_string(),
                state: "active".to_string(),
                created_at: "2026-10-01T00:00:00Z".to_string(),
                updated_at: "2026-10-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();

        let request = |relative_cwd: Option<&str>| crate::hosts::WorkerSpawnRequest {
            requested_worker_name: Some("Subject Worker".to_string()),
            singleton_key: Some("subjektiv:restart-retry".to_string()),
            intent: crate::hosts::WorkerSpawnIntent::WorkspaceCompanion,
            acceptance: crate::hosts::WorkerSpawnAcceptanceRequirement::RunAccepted {
                expected_segments: 0,
            },
            profile: worker_runtime::catalog::ProfileSelector::Builtin(
                "builtin:companion".to_string(),
            ),
            initial_submit: Vec::new(),
            workdir_attachment_requests: Vec::new(),
            resolved_workdir_attachment_requests: Vec::new(),
            resolved_workdir_attachments: vec![
                worker_runtime::catalog::WorkingDirectoryAttachmentClaim {
                    provider: Default::default(),
                    alias: workdir::WorkdirAttachmentAlias::new("checkout").unwrap(),
                    working_directory_id: "workdir-a".to_string(),
                    relative_cwd: relative_cwd.map(ToOwned::to_owned),
                    capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
                },
            ],
            resolved_config_bundle: None,
            resolved_subjektiv_memory_settings: None,
            resolved_worker_observation_enabled: false,
            resolved_worker_observation_grants: Vec::new(),
            resolved_control_operation: None,
            resolved_execution_grant: None,
            authorization: None,
            resolved_core_execution_grant: None,
            resolved_workspace_api: None,
            feature_connections: Default::default(),
            resolved_feature_initialization: Default::default(),
        };
        let stable_fingerprint =
            crate::hosts::worker_spawn_create_fingerprint(&request(Some("src"))).unwrap();
        let changed_workdir_fingerprint =
            crate::hosts::worker_spawn_create_fingerprint(&request(Some("tests"))).unwrap();
        assert_ne!(stable_fingerprint, changed_workdir_fingerprint);
        let reserved = store
            .reserve_worker_create(
                "workspace-a",
                "runtime-a",
                "manual:lost-before-dispatch",
                &stable_fingerprint,
                Some("subjektiv:restart-retry"),
            )
            .unwrap();
        drop(store);

        let reopened = SqliteWorkspaceStore::open_for_test(&database).unwrap();
        let retried = reopened
            .reserve_worker_create(
                "workspace-a",
                "runtime-a",
                "manual:new-after-restart",
                &stable_fingerprint,
                Some("subjektiv:restart-retry"),
            )
            .unwrap();
        assert_eq!(retried, reserved);
        let reservation_count: i64 = reopened
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM worker_create_reservations \
                     WHERE workspace_id = 'workspace-a' AND singleton_key = 'subjektiv:restart-retry'",
                    [],
                    |row| row.get(0),
                )
                .map_err(Error::from)
            })
            .unwrap();
        assert_eq!(reservation_count, 1);
        let conflict = reopened
            .reserve_worker_create(
                "workspace-a",
                "runtime-a",
                "manual:different-request",
                &changed_workdir_fingerprint,
                Some("subjektiv:restart-retry"),
            )
            .unwrap_err();
        assert!(matches!(
            conflict,
            Error::RepositoryConflict(message) if message.contains("worker_singleton_owned")
        ));

        reopened
            .fail_worker_create_reservation(
                "workspace-a",
                "runtime-a",
                reserved.worker_id,
                &reserved.create_fingerprint,
            )
            .unwrap();
        drop(reopened);
        let reopened = SqliteWorkspaceStore::open_for_test(&database).unwrap();
        let conflict = reopened
            .reserve_worker_create(
                "workspace-a",
                "runtime-a",
                "manual:retry-after-terminal-failure",
                &stable_fingerprint,
                Some("subjektiv:restart-retry"),
            )
            .unwrap_err();
        assert!(matches!(conflict, Error::RepositoryConflict(message)
            if message.contains("worker_singleton_release_required")));
        let worker = RuntimeWorkerRef::new("runtime-a", reserved.worker_id.to_string());
        assert!(
            !reopened
                .has_active_worker_create_reservation("workspace-a", &worker)
                .unwrap()
        );
        assert!(
            reopened
                .worker_resource_key("workspace-a", &worker)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            reopened
                .current_worker_singleton_owner("workspace-a", "subjektiv:restart-retry")
                .unwrap(),
            reserved.singleton
        );
    }

    #[tokio::test]
    async fn worker_singleton_ownership_is_workspace_scoped_durable_and_fences_old_generations() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("server.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&database).unwrap();
        for workspace_id in ["workspace-a", "workspace-b"] {
            store
                .upsert_workspace(&WorkspaceRecord {
                    workspace_id: workspace_id.to_string(),
                    owner_account_id: "owner-account".to_string(),
                    display_name: workspace_id.to_string(),
                    state: "active".to_string(),
                    created_at: "2026-10-01T00:00:00Z".to_string(),
                    updated_at: "2026-10-01T00:00:00Z".to_string(),
                })
                .await
                .unwrap();
        }
        // Generic singleton lifecycle; Subject-prefixed keys have a separate explicit release contract.
        let key = "fixture:主体 id/?!";

        let first = store
            .reserve_worker_create(
                "workspace-a",
                "runtime-a",
                "operation-a1",
                "sha256:a1",
                Some(key),
            )
            .unwrap();
        let first_lease = first.singleton.clone().unwrap();
        assert_eq!(first_lease.key, key);
        assert_eq!(first_lease.generation, 1);
        assert_eq!(
            store
                .reserve_worker_create(
                    "workspace-a",
                    "runtime-a",
                    "operation-a1",
                    "sha256:a1",
                    Some(key),
                )
                .unwrap(),
            first
        );
        let conflict = store
            .reserve_worker_create(
                "workspace-a",
                "runtime-b",
                "operation-a2",
                "sha256:a2",
                Some(key),
            )
            .unwrap_err();
        assert!(
            matches!(conflict, Error::RepositoryConflict(message) if message.contains("worker_singleton_owned"))
        );

        // The same opaque key is independent in another Workspace.

        let other_workspace = store
            .reserve_worker_create(
                "workspace-b",
                "runtime-b",
                "operation-b1",
                "sha256:b1",
                Some(key),
            )
            .unwrap();
        assert_eq!(other_workspace.singleton.unwrap().generation, 1);

        // A failed launch keeps the key pointing at the failed generation until Runtime absence is
        // confirmed and the reservation becomes terminal. A fresh operation can then replace it.
        store
            .fail_worker_create_reservation(
                "workspace-a",
                "runtime-a",
                first.worker_id,
                &first.create_fingerprint,
            )
            .unwrap();
        assert!(
            store
                .current_worker_singleton_owner("workspace-a", key)
                .unwrap()
                .is_none()
        );
        let replacement = store
            .reserve_worker_create(
                "workspace-a",
                "runtime-b",
                "operation-a3",
                "sha256:a3",
                Some(key),
            )
            .unwrap();
        let replacement_lease = replacement.singleton.clone().unwrap();
        assert_eq!(replacement_lease.generation, 2);
        assert!(
            store
                .require_current_worker_singleton_owner("workspace-a", &first_lease.worker)
                .unwrap_err()
                .to_string()
                .contains("worker_singleton_fenced")
        );
        assert_eq!(
            store
                .require_current_worker_singleton_owner("workspace-a", &replacement_lease.worker,)
                .unwrap(),
            Some(replacement_lease.clone())
        );
        drop(store);

        let reopened = SqliteWorkspaceStore::open_for_test(database).unwrap();
        assert_eq!(
            reopened
                .current_worker_singleton_owner("workspace-a", key)
                .unwrap(),
            Some(replacement_lease)
        );
    }

    #[tokio::test]
    async fn subject_create_recovery_is_durable_exact_and_cannot_release_a_new_generation() {
        for baseline in [None, Some(146), Some(147)] {
            let dir = tempfile::tempdir().unwrap();
            let database = dir.path().join("server.db");
            if let Some(baseline) = baseline {
                prepare_retained_schema(&database, baseline);
            }
            let store = SqliteWorkspaceStore::open_api_fixture(&database).unwrap();
            store
                .upsert_workspace(&WorkspaceRecord {
                    workspace_id: "workspace-a".into(),
                    owner_account_id: "owner-account".into(),
                    display_name: "Workspace A".into(),
                    state: "active".into(),
                    created_at: "2026-10-01T00:00:00Z".into(),
                    updated_at: "2026-10-01T00:00:00Z".into(),
                })
                .await
                .unwrap();

            let key = "subjektiv:failed-create";
            let first = store
                .reserve_worker_create(
                    "workspace-a",
                    "runtime-a",
                    "manual:first",
                    "sha256:first",
                    Some(key),
                )
                .unwrap();
            let lease = first.singleton.unwrap();
            let fingerprint = first.create_fingerprint;
            assert_eq!(
                store
                    .subject_create_recovery_candidate("workspace-a", &lease)
                    .unwrap(),
                None
            );
            assert!(
                store
                    .prepare_subject_create_recovery("workspace-a", &lease, "recover-first")
                    .is_err()
            );
            store
                .fail_worker_create_reservation(
                    "workspace-a",
                    "runtime-a",
                    first.worker_id,
                    &fingerprint,
                )
                .unwrap();
            assert_eq!(
                store
                    .subject_create_recovery_candidate("workspace-a", &lease)
                    .unwrap(),
                Some(fingerprint.clone())
            );
            assert!(
                store
                    .prepare_subject_create_recovery("workspace-b", &lease, "recover-first")
                    .is_err()
            );
            for wrong in [
                WorkerSingletonLease {
                    generation: lease.generation + 1,
                    ..lease.clone()
                },
                WorkerSingletonLease {
                    key: "subjektiv:other".into(),
                    ..lease.clone()
                },
                WorkerSingletonLease {
                    worker: RuntimeWorkerRef::new("runtime-b", &lease.worker.worker_id),
                    ..lease.clone()
                },
                WorkerSingletonLease {
                    worker: RuntimeWorkerRef::new("runtime-a", "other-worker"),
                    ..lease.clone()
                },
            ] {
                assert_eq!(
                    store
                        .subject_create_recovery_candidate("workspace-a", &wrong)
                        .unwrap(),
                    None
                );
                assert!(
                    store
                        .prepare_subject_create_recovery("workspace-a", &wrong, "recover-first")
                        .is_err()
                );
            }
            assert!(
                store
                    .complete_subject_create_recovery(
                        "workspace-a",
                        &lease,
                        "recover-first",
                        &fingerprint
                    )
                    .is_err()
            );
            assert_eq!(
                store
                    .prepare_subject_create_recovery("workspace-a", &lease, "recover-first")
                    .unwrap(),
                fingerprint
            );
            assert!(
                store
                    .subject_release_pending("workspace-a", &lease.worker)
                    .unwrap()
            );
            assert_eq!(
                store
                    .current_worker_singleton_owner("workspace-a", key)
                    .unwrap(),
                Some(lease.clone())
            );
            assert!(
                store
                    .reserve_worker_create(
                        "workspace-a",
                        "runtime-a",
                        "manual:retry",
                        "sha256:first",
                        Some(key),
                    )
                    .is_err()
            );
            drop(store);
            let store = SqliteWorkspaceStore::open_for_test(&database).unwrap();
            assert_eq!(
                store
                    .prepare_subject_create_recovery("workspace-a", &lease, "recover-first")
                    .unwrap(),
                fingerprint
            );
            assert!(
                store
                    .prepare_subject_create_recovery("workspace-a", &lease, "different-operation")
                    .is_err()
            );
            assert!(
                store
                    .complete_subject_create_recovery(
                        "workspace-a",
                        &lease,
                        "recover-first",
                        "different-fingerprint"
                    )
                    .is_err()
            );
            assert!(
                store
                    .complete_subject_create_recovery(
                        "workspace-a",
                        &lease,
                        "different-operation",
                        &fingerprint
                    )
                    .is_err()
            );
            assert!(
                store
                    .complete_subject_create_recovery(
                        "workspace-b",
                        &lease,
                        "recover-first",
                        &fingerprint
                    )
                    .is_err()
            );
            // A registry row appearing after prepare must block both replay and completion.
            store.with_conn(|c| {
                c.execute("INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at) VALUES('workspace-a',?1,?2,'body','normal','now','now')", params![lease.worker.runtime_id, lease.worker.worker_id])?;
                Ok(())
            }).unwrap();
            assert_eq!(
                store
                    .subject_create_recovery_candidate("workspace-a", &lease)
                    .unwrap(),
                None
            );
            assert!(
                store
                    .prepare_subject_create_recovery("workspace-a", &lease, "recover-first")
                    .is_err()
            );
            assert!(
                store
                    .complete_subject_create_recovery(
                        "workspace-a",
                        &lease,
                        "recover-first",
                        &fingerprint
                    )
                    .is_err()
            );
            store.with_conn(|c| {
                c.execute("DELETE FROM worker_registry WHERE workspace_id='workspace-a' AND runtime_id=?1 AND worker_id=?2", params![lease.worker.runtime_id, lease.worker.worker_id])?;
                // Exercise a current-generation change while the operation is incomplete.
                c.execute("UPDATE worker_singleton_owners SET generation=generation+1 WHERE workspace_id='workspace-a' AND singleton_key=?1", [key])?;
                Ok(())
            }).unwrap();
            assert!(
                store
                    .complete_subject_create_recovery(
                        "workspace-a",
                        &lease,
                        "recover-first",
                        &fingerprint
                    )
                    .is_err()
            );
            assert!(
                store
                    .subject_release_pending("workspace-a", &lease.worker)
                    .unwrap()
            );
            store.with_conn(|c| {
                c.execute("UPDATE worker_singleton_owners SET generation=?2 WHERE workspace_id='workspace-a' AND singleton_key=?1", params![key, lease.generation as i64])?;
                Ok(())
            }).unwrap();
            store
                .complete_subject_create_recovery(
                    "workspace-a",
                    &lease,
                    "recover-first",
                    &fingerprint,
                )
                .unwrap();
            drop(store);
            let store = SqliteWorkspaceStore::open_for_test(&database).unwrap();
            store
                .complete_subject_create_recovery(
                    "workspace-a",
                    &lease,
                    "recover-first",
                    &fingerprint,
                )
                .unwrap();
            assert!(
                !store
                    .subject_release_pending("workspace-a", &lease.worker)
                    .unwrap()
            );
            assert_eq!(
                store
                    .current_worker_singleton_owner("workspace-a", key)
                    .unwrap(),
                None
            );
            let next = store
                .reserve_worker_create(
                    "workspace-a",
                    "runtime-b",
                    "manual:next",
                    "sha256:next",
                    Some(key),
                )
                .unwrap();
            let next_lease = next.singleton.unwrap();
            assert_eq!(next_lease.generation, lease.generation + 1);
            store
                .complete_subject_create_recovery(
                    "workspace-a",
                    &lease,
                    "recover-first",
                    &fingerprint,
                )
                .unwrap();
            assert!(
                store
                    .prepare_subject_create_recovery("workspace-a", &lease, "recover-first")
                    .is_err()
            );
            assert!(
                store
                    .complete_subject_create_recovery(
                        "workspace-a",
                        &next_lease,
                        "recover-first",
                        &fingerprint
                    )
                    .is_err()
            );
            assert_eq!(
                store
                    .current_worker_singleton_owner("workspace-a", key)
                    .unwrap(),
                Some(next_lease.clone())
            );
            // The old completed proof cannot release the next removed generation.
            store
                .fail_worker_create_reservation(
                    "workspace-a",
                    "runtime-b",
                    next.worker_id,
                    &next.create_fingerprint,
                )
                .unwrap();
            assert_eq!(
                store
                    .current_worker_singleton_owner("workspace-a", key)
                    .unwrap(),
                Some(next_lease.clone())
            );
            assert!(
                store
                    .prepare_subject_create_recovery("workspace-a", &next_lease, "recover-first")
                    .is_err()
            );
            assert_eq!(
                store
                    .prepare_subject_create_recovery("workspace-a", &next_lease, "recover-next")
                    .unwrap(),
                next.create_fingerprint
            );
            store.with_conn(|c| {
                assert_eq!(c.query_row("SELECT count(*) FROM subject_worker_releases", [], |r| r.get::<_, i64>(0))?, 0);
                assert_eq!(c.query_row("SELECT state FROM worker_create_reservations WHERE workspace_id='workspace-a' AND worker_id=?1", [&lease.worker.worker_id], |r| r.get::<_, String>(0))?, "removed");
                assert!(c.execute("UPDATE subject_create_recoveries SET completed=2", []).is_err());
                assert!(c.execute("UPDATE subject_create_recoveries SET singleton_generation=0", []).is_err());
                assert_eq!(c.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, i64>(0))?, 0);
                Ok(())
            }).unwrap();
        }
    }

    #[tokio::test]
    async fn subject_generic_removal_retains_occupancy_until_exact_explicit_release_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("server.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&database).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-a".into(),
                owner_account_id: "owner-account".into(),
                display_name: "Workspace A".into(),
                state: "active".into(),
                created_at: "2026-10-01T00:00:00Z".into(),
                updated_at: "2026-10-01T00:00:00Z".into(),
            })
            .await
            .unwrap();

        let key = "subjektiv:subject-a";
        let first = store
            .reserve_worker_create(
                "workspace-a",
                "runtime-a",
                "first",
                "sha256:first",
                Some(key),
            )
            .unwrap();
        let lease = first.singleton.unwrap();
        store
            .fail_worker_create_reservation(
                "workspace-a",
                "runtime-a",
                first.worker_id,
                &first.create_fingerprint,
            )
            .unwrap();
        assert_eq!(
            store
                .current_worker_singleton_owner("workspace-a", key)
                .unwrap(),
            Some(lease.clone())
        );
        assert!(
            store
                .reserve_worker_create(
                    "workspace-a",
                    "runtime-b",
                    "early",
                    "sha256:early",
                    Some(key),
                )
                .is_err()
        );
        store
            .reserve_subject_release("workspace-a", &lease, "binding-a", "cancelled-first")
            .unwrap();
        assert!(
            store
                .subject_release_pending("workspace-a", &lease.worker)
                .unwrap()
        );
        store
            .cancel_subject_release("workspace-a", &lease, "binding-a", "cancelled-first")
            .unwrap();
        assert!(
            !store
                .subject_release_pending("workspace-a", &lease.worker)
                .unwrap()
        );
        assert!(
            store
                .reserve_subject_release("workspace-a", &lease, "binding-a", "cancelled-first")
                .is_err()
        );
        store
            .reserve_subject_release("workspace-a", &lease, "binding-a", "release-a")
            .unwrap();
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&database).unwrap();
        assert_eq!(
            reopened
                .current_worker_singleton_owner("workspace-a", key)
                .unwrap(),
            Some(lease.clone())
        );
        assert!(
            reopened
                .reserve_subject_release("workspace-a", &lease, "binding-later", "release-a")
                .is_err()
        );
        // SQL component boundary: the Host's actual Controller and durable writer-revoke proof
        // are tested at their integration boundaries, not certified by this private SQL helper.
        assert!(
            reopened
                .release_subject_singleton("workspace-a", &lease, "binding-a", "release-a")
                .is_err()
        );
        reopened
            .confirm_subject_release_proof("workspace-a", &lease, "binding-a", "release-a", false)
            .unwrap();
        reopened
            .release_subject_singleton("workspace-a", &lease, "binding-a", "release-a")
            .unwrap();
        assert!(
            reopened
                .current_worker_singleton_owner("workspace-a", key)
                .unwrap()
                .is_none()
        );
        let replacement = reopened
            .reserve_worker_create("workspace-a", "runtime-b", "next", "sha256:next", Some(key))
            .unwrap();
        assert_eq!(
            replacement.singleton.unwrap().generation,
            lease.generation + 1
        );
        reopened
            .release_subject_singleton("workspace-a", &lease, "binding-a", "release-a")
            .unwrap();
        assert!(
            reopened
                .release_subject_singleton(
                    "workspace-a",
                    &lease,
                    "binding-a",
                    "different-operation"
                )
                .is_err()
        );
        assert!(
            reopened
                .require_current_worker_singleton_owner("workspace-a", &lease.worker)
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_worker_singleton_reservations_have_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("server.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&database).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-a".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Workspace A".to_string(),
                state: "active".to_string(),
                created_at: "2026-10-01T00:00:00Z".to_string(),
                updated_at: "2026-10-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        drop(store);

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles = (0..2)
            .map(|index| {
                let database = database.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let store = SqliteWorkspaceStore::open_for_test(database).unwrap();

                    barrier.wait();
                    store.reserve_worker_create(
                        "workspace-a",
                        if index == 0 { "runtime-a" } else { "runtime-b" },
                        &format!("operation-{index}"),
                        &format!("sha256:{index}"),
                        Some("shared-key"),
                    )
                })
            })
            .collect::<Vec<_>>();
        let results = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
        let store = SqliteWorkspaceStore::open_for_test(database).unwrap();
        let owner = store
            .current_worker_singleton_owner("workspace-a", "shared-key")
            .unwrap()
            .unwrap();
        assert!(
            results
                .into_iter()
                .flatten()
                .any(|reservation| { reservation.worker_id.to_string() == owner.worker.worker_id })
        );
    }

    #[tokio::test]
    async fn workspace_flow_sources_pin_content_and_builtins_stay_resources() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteWorkspaceStore::open_api_fixture(dir.path().join("server.db")).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-a".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Workspace A".to_string(),
                state: "active".to_string(),
                created_at: "2026-08-06T00:00:00Z".to_string(),
                updated_at: "2026-08-06T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        let workspace_source = r#"{
            schema_version = 1;
            name = "coder-review";
            initial = "work";
            states = {
                work = {
                    instructions = "Workspace initial content.";
                    transitions = { done = { target = "done"; condition = "Done."; }; };
                };
                done = { instructions = ""; terminal = true; };
            };
        }"#;
        let workspace = store
            .put_flow_source_for_kind(
                "workspace-a",
                FlowSourceKind::Workspace,
                "flows/coder-review.dcdl",
                workspace_source,
                "2026-08-06T00:00:01Z",
            )
            .unwrap();
        let builtin = flow::builtin_flow_source("coder-review").unwrap();
        assert_eq!(builtin.slug, workspace.name);
        assert!(
            store
                .put_flow_source_for_kind(
                    "workspace-a",
                    FlowSourceKind::Builtin,
                    builtin.path,
                    builtin.content,
                    "2026-08-06T00:00:02Z",
                )
                .is_err()
        );
        assert_eq!(
            store.list_flow_sources("workspace-a").unwrap(),
            vec![workspace.clone()]
        );

        let changed_content =
            workspace_source.replace("Workspace initial content.", "Workspace changed content.");
        let updated = store
            .put_flow_source_for_kind(
                "workspace-a",
                FlowSourceKind::Workspace,
                "flows/coder-review.dcdl",
                &changed_content,
                "2026-08-06T00:00:03Z",
            )
            .unwrap();
        assert_eq!(updated.flow_id, workspace.flow_id);
        assert_ne!(updated.content_digest, workspace.content_digest);
        let pinned = store
            .get_flow_source_content("workspace-a", &workspace.flow_id, &workspace.content_digest)
            .unwrap()
            .unwrap();
        assert_eq!(pinned.content, workspace_source);
        assert_eq!(pinned.definition.name, "coder-review");
        let restored = store
            .put_flow_source_for_kind(
                "workspace-a",
                FlowSourceKind::Workspace,
                "flows/coder-review.dcdl",
                workspace_source,
                "2026-08-06T00:00:04Z",
            )
            .unwrap();
        assert_eq!(restored.content_digest, workspace.content_digest);
        let count: i64 = store
            .with_conn(|conn| {
                Ok(conn.query_row(
            "SELECT COUNT(*) FROM flow_source_contents WHERE workspace_id=?1 AND flow_id=?2",
            params!["workspace-a", workspace.flow_id], |row| row.get(0),
        )?)
            })
            .unwrap();
        assert_eq!(
            count, 2,
            "returning to earlier content must reuse the immutable content"
        );
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(dir.path().join("server.db")).unwrap();
        assert_eq!(
            reopened
                .get_flow_source_content(
                    "workspace-a",
                    &workspace.flow_id,
                    &workspace.content_digest
                )
                .unwrap()
                .unwrap()
                .content,
            workspace_source
        );
    }

    // SQLite boundary: genuine retained Workspace-89 or -90 / Ticket-7,
    // including the real authentication cutover, not a lowered version marker.

    fn stored_fixture_rows(conn: &Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
        fixture_query_rows(conn, &format!("SELECT * FROM {table} ORDER BY rowid"))
    }

    fn fixture_query_rows(conn: &Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
        let mut stmt = conn.prepare(sql).unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn server_refuses_a_database_from_a_newer_schema_generation() {
        let conn = Connection::open_in_memory().unwrap();
        configure_sqlite(&conn).unwrap();
        let future_version = LATEST_SCHEMA_VERSION + 1;
        conn.execute(
            "INSERT INTO __yoi_schema_migrations (version, name) VALUES (?1, 'future')",
            params![future_version],
        )
        .unwrap();

        let history = workspace_schema_migration_history(&conn).unwrap();
        let schema = fixture_query_rows(
            &conn,
            "SELECT type,name,sql FROM sqlite_schema ORDER BY type,name",
        );
        let error = apply_migrations(&conn).unwrap_err().to_string();
        assert!(
            error.contains(&format!(
                "is newer than this server supports ({LATEST_SCHEMA_VERSION})"
            )) && error.contains(&future_version.to_string()),
            "{error}"
        );

        assert_eq!(workspace_schema_migration_history(&conn).unwrap(), history);
        assert_eq!(current_schema_version(&conn).unwrap(), future_version);
        assert_eq!(
            fixture_query_rows(
                &conn,
                "SELECT type,name,sql FROM sqlite_schema ORDER BY type,name",
            ),
            schema
        );
    }

    #[tokio::test]
    async fn workspace_bootstrap_validates_key_and_rejects_duplicate_workspace() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        store
            .upsert_account(&AccountRecord {
                account_id: "owner-account".to_string(),
                kind: "user".to_string(),
                handle: "owner".to_string(),
                display_name: "Owner".to_string(),
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .unwrap();
        let workspace = WorkspaceRecord {
            workspace_id: "workspace-invalid-key".to_string(),
            owner_account_id: "owner-account".to_string(),
            display_name: "Invalid key".to_string(),
            state: "active".to_string(),
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
        };
        let repository = RepositoryRecord {
            workspace_id: workspace.workspace_id.clone(),
            repository_id: Uuid::now_v7().to_string(),
            repository_key: "Invalid_Key".to_string(),
            kind: "git".to_string(),
            provider: Some("git".to_string()),
            source: server_api::RepositorySource {
                kind: server_api::RepositorySourceKind::LocalPath,
                uri: "/repo".to_string(),
            },
            default_ref: Some("develop".to_string()),

            source_fingerprint: "sha256:test".to_string(),
            observed_status: RepositoryObservedStatus::Unverified,
            observed_at: None,
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
        };

        let signing_identity = WorkspaceSigningIdentityActivation {
            workspace_id: workspace.workspace_id.clone(),
            key_id: "WK-store-test".to_string(),
            public_key: "test-public-key".to_string(),
            public_key_fingerprint: "sha256:test-public-key".to_string(),
            private_material_ref: "workspace-signing/store-test/ed25519-v1".to_string(),

            provisioned_at: "1".to_string(),
        };
        let error = store
            .create_workspace_bootstrap(
                &WorkspaceBootstrapRecord {
                    operation_key: "invalid-key".to_string(),
                    request_fingerprint: "sha256:invalid-key".to_string(),
                    workspace: workspace.clone(),
                    repository: Some(repository),
                },
                &signing_identity,
                "identity-store-test",
            )
            .unwrap_err()
            .to_string();

        assert!(error.contains("invalid Repository key"), "{error}");
        assert!(
            store
                .get_workspace(&workspace.workspace_id)
                .await
                .unwrap()
                .is_none()
        );

        let valid_repository = RepositoryRecord {
            workspace_id: workspace.workspace_id.clone(),
            repository_id: Uuid::now_v7().to_string(),
            repository_key: "main".to_string(),
            kind: "git".to_string(),
            provider: Some("git".to_string()),
            source: server_api::RepositorySource {
                kind: server_api::RepositorySourceKind::LocalPath,
                uri: "/repo".to_string(),
            },
            default_ref: Some("develop".to_string()),

            source_fingerprint: "sha256:test".to_string(),
            observed_status: RepositoryObservedStatus::Unverified,
            observed_at: None,
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
        };
        let first = WorkspaceBootstrapRecord {
            operation_key: "create-workspace".to_string(),
            request_fingerprint: "sha256:create-workspace".to_string(),
            workspace,
            repository: Some(valid_repository),
        };
        store
            .reserve_workspace_signing_identity_provisioning(
                &WorkspaceSigningIdentityProvisioningOperation {
                    operation_key: "identity-store-test".to_string(),
                    request_fingerprint: "sha256:create-workspace".to_string(),
                    operation_kind: "workspace_create".to_string(),
                    workspace_id: first.workspace.workspace_id.clone(),
                    key_id: signing_identity.key_id.clone(),
                    private_material_ref: signing_identity.private_material_ref.clone(),

                    actor_account_id: first.workspace.owner_account_id.clone(),
                    state: "pending".to_string(),
                    created_at: "1".to_string(),
                    completed_at: None,
                },
            )
            .unwrap();
        assert!(
            !store
                .create_workspace_bootstrap(&first, &signing_identity, "identity-store-test")
                .unwrap()
                .replayed
        );
        let mut duplicate = first;
        duplicate.operation_key = "duplicate-workspace".to_string();
        duplicate.repository.as_mut().unwrap().repository_id = Uuid::now_v7().to_string();
        let error = store
            .create_workspace_bootstrap(&duplicate, &signing_identity, "identity-store-test")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("Workspace identity already exists"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn repository_records_round_trip() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        assert_eq!(store.schema_version().await.unwrap(), LATEST_SCHEMA_VERSION);
        let workspace = WorkspaceRecord {
            workspace_id: "local-dev".to_string(),
            owner_account_id: "owner-account".to_string(),
            display_name: "Local Dev".to_string(),
            state: "active".to_string(),
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
        };
        store.upsert_workspace(&workspace).await.unwrap();

        let repository = RepositoryRecord {
            workspace_id: "local-dev".to_string(),
            repository_id: "main".to_string(),
            repository_key: "yoi".to_string(),
            kind: "git".to_string(),
            provider: Some("git".to_string()),
            source: RepositorySource {
                kind: server_api::RepositorySourceKind::LocalPath,
                uri: "/repo".to_string(),
            },
            default_ref: Some("HEAD".to_string()),

            source_fingerprint: crate::repository_source::repository_source_fingerprint(
                &RepositorySource {
                    kind: server_api::RepositorySourceKind::LocalPath,
                    uri: "/repo".to_string(),
                },
            ),
            observed_status: RepositoryObservedStatus::Unverified,
            observed_at: None,
            created_at: "2".to_string(),
            updated_at: "2".to_string(),
        };
        store.upsert_repository(&repository).unwrap();
        assert_eq!(
            store.get_repository("local-dev", "main").unwrap(),
            Some(repository.clone())
        );
        assert_eq!(
            store.list_repositories("local-dev").unwrap(),
            vec![repository.clone()]
        );
        assert_eq!(
            store.list_repositories("other-workspace").unwrap(),
            Vec::new()
        );

        let other_workspace = WorkspaceRecord {
            workspace_id: "other-workspace".to_string(),
            owner_account_id: "owner-account".to_string(),
            display_name: "Other Workspace".to_string(),
            state: "active".to_string(),
            created_at: "3".to_string(),
            updated_at: "3".to_string(),
        };
        store.upsert_workspace(&other_workspace).await.unwrap();
        let mut other_repository = repository.clone();
        other_repository.workspace_id = other_workspace.workspace_id.clone();
        other_repository.repository_id = "other-main".to_string();
        other_repository.repository_key = "other-yoi".to_string();
        other_repository.source.uri = "/other/yoi".to_string();
        other_repository.source_fingerprint =
            crate::repository_source::repository_source_fingerprint(&other_repository.source);
        store.upsert_repository(&other_repository).unwrap();

        assert_eq!(
            store.get_repository("local-dev", "main").unwrap(),
            Some(repository)
        );
        assert_eq!(
            store
                .get_repository("other-workspace", "other-main")
                .unwrap(),
            Some(other_repository)
        );
    }

    #[tokio::test]
    async fn worker_workdir_registry_round_trips_and_preserves_pinned_retention() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("workspace.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&db).unwrap();
        let workspace = WorkspaceRecord {
            workspace_id: "local-dev".to_string(),
            owner_account_id: "owner-account".to_string(),
            display_name: "Local Dev".to_string(),
            state: "active".to_string(),
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
        };
        store.upsert_workspace(&workspace).await.unwrap();
        store
            .upsert_repository(&RepositoryRecord {
                workspace_id: workspace.workspace_id.clone(),
                repository_id: "repo".to_string(),
                repository_key: "repository".to_string(),
                kind: "git".to_string(),
                provider: Some("git".to_string()),
                source: RepositorySource {
                    kind: server_api::RepositorySourceKind::LocalPath,
                    uri: "/repo".to_string(),
                },
                default_ref: Some("HEAD".to_string()),

                source_fingerprint: "sha256:test".to_string(),
                observed_status: RepositoryObservedStatus::Unverified,
                observed_at: None,
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .unwrap();

        let worker = WorkerRegistryRecord {
            workspace_id: "local-dev".to_string(),
            worker: RuntimeWorkerRef::new("embedded", "1"),
            display_name: "Browser 1".to_string(),
            profile: Some("builtin:companion".to_string()),
            retention_state: "pinned".to_string(),
            transcript_ref: Some("runtime://embedded/workers/00000001/transcript".to_string()),
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: "2".to_string(),
            updated_at: "2".to_string(),
        };
        store.upsert_worker_registry(&worker).unwrap();
        let mut runtime_sync_worker = worker.clone();
        runtime_sync_worker.retention_state = "normal".to_string();
        runtime_sync_worker.updated_at = "5".to_string();
        store.upsert_worker_registry(&runtime_sync_worker).unwrap();
        assert_eq!(
            store
                .worker_resource_key("local-dev", &worker.worker)
                .unwrap()
                .as_deref(),
            Some("W-1")
        );
        let mut expected_worker = worker.clone();
        expected_worker.updated_at = "5".to_string();

        let workdir = WorkdirRegistryRecord {
            workspace_id: "local-dev".to_string(),
            workdir_id: "0000019a00000000001".to_string(),
            display_name: Some("Checkout".to_string()),
            source: WorkdirRegistrySource::Repository {
                runtime_id: "embedded".to_string(),
                repository_id: "repo".to_string(),
            },
            creation_selector: Some("develop".to_string()),
            creation_ref: Some("abcdef".to_string()),
            creation_tree: Some("tree-creation".to_string()),
            current_selector: None,
            current_ref: Some("abcdef".to_string()),
            current_tree: Some("tree-current".to_string()),
            observed_at_epoch_seconds: Some(1_777_777_777),
            materialization_status: "not_found".to_string(),
            cleanliness: "clean".to_string(),
            created_at: "2".to_string(),
            updated_at: "3".to_string(),
        };
        store.upsert_workdir_registry(&workdir).unwrap();
        let unmanaged_workdir = WorkdirRegistryRecord {
            workspace_id: "local-dev".to_string(),
            workdir_id: "runtime-direct".to_string(),
            display_name: None,
            source: WorkdirRegistrySource::Repository {
                runtime_id: "embedded".to_string(),
                repository_id: "repo".to_string(),
            },
            creation_selector: Some("feature".to_string()),
            creation_ref: Some("123456".to_string()),
            creation_tree: None,
            current_selector: Some("feature".to_string()),
            current_ref: Some("123456".to_string()),
            current_tree: None,
            observed_at_epoch_seconds: None,
            materialization_status: "present".to_string(),
            cleanliness: "unknown".to_string(),
            created_at: "3".to_string(),
            updated_at: "4".to_string(),
        };
        store.upsert_workdir_registry(&unmanaged_workdir).unwrap();

        let link = WorkerWorkdirLinkRecord {
            connection_id: String::new(),
            workspace_id: "local-dev".to_string(),
            worker: worker.worker.clone(),
            workdir_id: workdir.workdir_id.clone(),
            alias: "checkout".to_string(),
            capabilities: workdir::WorkdirSessionCapabilities::ALL,
            linked_at: "4".to_string(),
            unlinked_at: None,
        };
        store
            .reserve_worker_workdir_attachment("local-dev", &workdir.workdir_id, "spawn-1", "4")
            .unwrap();
        assert!(matches!(
            store.reserve_worker_workdir_attachment(
                "local-dev",
                &workdir.workdir_id,
                "spawn-2",
                "4"
            ),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert!(matches!(
            store.delete_workdir_registry("local-dev", &workdir.workdir_id),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert!(matches!(
            store.attach_worker_workdir(&link),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        let link = store
            .finalize_reserved_worker_workdir_attachment(&link, "spawn-1")
            .unwrap();
        assert!(!link.connection_id.is_empty());
        assert_eq!(store.attach_worker_workdir(&link).unwrap(), link);
        let downgraded_link = WorkerWorkdirLinkRecord {
            capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            ..link.clone()
        };
        assert_eq!(
            store.attach_worker_workdir(&downgraded_link).unwrap(),
            downgraded_link
        );
        assert_eq!(
            store.attach_worker_workdir(&link).unwrap(),
            downgraded_link,
            "reattaching an existing link cannot expand its persisted capability ceiling"
        );

        assert_eq!(
            store
                .get_worker_registry("local-dev", &worker.worker)
                .unwrap(),
            Some(expected_worker.clone())
        );
        assert_eq!(
            store
                .get_workdir_registry("local-dev", "0000019a00000000001")
                .unwrap(),
            Some(workdir.clone())
        );
        assert_eq!(
            store.list_workdir_registry("local-dev", 10).unwrap(),
            vec![unmanaged_workdir.clone(), workdir.clone()]
        );
        assert_eq!(
            store
                .list_worker_workdir_links("local-dev", &worker.worker)
                .unwrap(),
            vec![downgraded_link.clone()]
        );

        let worker_conflict = WorkerWorkdirLinkRecord {
            workdir_id: unmanaged_workdir.workdir_id.clone(),
            linked_at: "5".to_string(),
            ..link.clone()
        };
        assert!(matches!(
            store.attach_worker_workdir(&worker_conflict),
            Err(Error::WorkdirAttachmentConflict(_))
        ));

        let invalid_alias = WorkerWorkdirLinkRecord {
            alias: "invalid/alias".to_string(),
            ..worker_conflict.clone()
        };
        assert!(matches!(
            store.attach_worker_workdir(&invalid_alias),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        let second_attachment = WorkerWorkdirLinkRecord {
            alias: "docs".to_string(),
            capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            ..worker_conflict
        };
        let invalid_capabilities = WorkerWorkdirLinkRecord {
            capabilities: workdir::WorkdirSessionCapabilities::EMPTY,
            ..second_attachment.clone()
        };
        assert!(matches!(
            store.attach_worker_workdir(&invalid_capabilities),
            Err(Error::InvalidInput(_))
        ));
        let second_attachment = store.attach_worker_workdir(&second_attachment).unwrap();
        assert_eq!(
            store
                .list_worker_workdir_links("local-dev", &worker.worker)
                .unwrap()
                .len(),
            2
        );

        for alias in ["another-name", "docs"] {
            let requested = WorkerWorkdirLinkRecord {
                alias: alias.into(),
                ..link.clone()
            };
            assert_eq!(
                store.attach_worker_workdir(&requested).unwrap(),
                downgraded_link
            );
            assert_eq!(
                store
                    .list_worker_workdir_links("local-dev", &worker.worker)
                    .unwrap()
                    .len(),
                2
            );
        }

        let second_worker = WorkerRegistryRecord {
            worker: RuntimeWorkerRef::new("embedded", "2"),
            display_name: "Browser 2".to_string(),
            created_at: "5".to_string(),
            updated_at: "5".to_string(),
            ..worker.clone()
        };
        store.upsert_worker_registry(&second_worker).unwrap();
        let workdir_conflict = WorkerWorkdirLinkRecord {
            worker: second_worker.worker.clone(),
            linked_at: "5".to_string(),
            ..link.clone()
        };
        assert!(matches!(
            store.attach_worker_workdir(&workdir_conflict),
            Err(Error::WorkdirOccupied { .. })
        ));
        assert!(matches!(
            store.detach_worker_workdir("local-dev", &worker.worker, Some("wrong-workdir"), "6",),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        let old_connection = downgraded_link.connection_id.clone();
        let removed = store
            .detach_worker_workdir_connection(
                "local-dev",
                &worker.worker,
                "checkout",
                &old_connection,
                "5",
            )
            .unwrap();
        store.restore_worker_workdir_connection(&removed).unwrap();
        assert_eq!(
            store
                .list_worker_workdir_links_page("local-dev", &worker.worker, 1, 0, None)
                .unwrap()[0],
            downgraded_link
        );
        store
            .detach_worker_workdir_connection(
                "local-dev",
                &worker.worker,
                "checkout",
                &old_connection,
                "5",
            )
            .unwrap();
        // Reusing the exact record, including alias, Workdir ID and timestamp, starts a fresh lifetime.
        let replacement = store.attach_worker_workdir(&downgraded_link).unwrap();
        assert_ne!(replacement.connection_id, old_connection);
        assert!(matches!(
            store.detach_worker_workdir_connection(
                "local-dev",
                &worker.worker,
                "checkout",
                &old_connection,
                "6",
            ),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert!(matches!(
            store.restore_worker_workdir_connection(&removed),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert!(matches!(
            store.replace_worker_workdir_link_capabilities(
                "local-dev",
                &worker.worker,
                &[downgraded_link.clone(), second_attachment.clone()],
            ),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert_eq!(store.attach_worker_workdir(&link).unwrap(), replacement);
        assert_eq!(
            store
                .list_worker_workdir_links_page("local-dev", &worker.worker, 1, 0, None)
                .unwrap(),
            vec![replacement.clone()]
        );
        assert_eq!(
            store
                .list_worker_workdir_links_page("local-dev", &worker.worker, 1, 1, None)
                .unwrap(),
            vec![second_attachment.clone()]
        );
        assert!(
            store
                .list_worker_workdir_links_page("local-dev", &worker.worker, 1, 2, None)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .list_worker_workdir_links_page("foreign", &worker.worker, 1, 0, None)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .list_worker_workdir_links_page(
                    "local-dev",
                    &RuntimeWorkerRef::new("foreign", worker.worker.worker_id.clone()),
                    1,
                    0,
                    None
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .list_worker_workdir_links_page(
                    "local-dev",
                    &worker.worker,
                    1,
                    0,
                    Some(&second_attachment.connection_id)
                )
                .unwrap(),
            vec![second_attachment.clone()],
            "connection filtering must precede paging"
        );
        for (workspace_id, identity, connection_id) in [
            (
                "foreign",
                worker.worker.clone(),
                second_attachment.connection_id.as_str(),
            ),
            (
                "local-dev",
                second_worker.worker.clone(),
                second_attachment.connection_id.as_str(),
            ),
            (
                "local-dev",
                RuntimeWorkerRef::new("foreign", worker.worker.worker_id.clone()),
                second_attachment.connection_id.as_str(),
            ),
            ("local-dev", worker.worker.clone(), old_connection.as_str()),
            ("local-dev", worker.worker.clone(), "nonexistent"),
        ] {
            assert!(
                store
                    .list_worker_workdir_links_page(
                        workspace_id,
                        &identity,
                        1,
                        0,
                        Some(connection_id)
                    )
                    .unwrap()
                    .is_empty()
            );
        }
        drop(store);
        let store = SqliteWorkspaceStore::open_for_test(&db).unwrap();
        assert_eq!(
            store
                .list_worker_workdir_links_page("local-dev", &worker.worker, 1, 0, None)
                .unwrap(),
            vec![replacement]
        );
        assert!(matches!(
            store.detach_worker_workdir_connection(
                "local-dev",
                &worker.worker,
                "checkout",
                &old_connection,
                "6",
            ),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        let detached = store
            .detach_worker_workdir("local-dev", &worker.worker, Some(&workdir.workdir_id), "6")
            .unwrap()
            .unwrap();
        assert_eq!(detached.unlinked_at.as_deref(), Some("6"));
        assert!(
            store
                .worker_workdir_link_history_exists("local-dev", &worker.worker)
                .unwrap()
        );
        let workdir_conflict = store.attach_worker_workdir(&workdir_conflict).unwrap();

        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&db).unwrap();
        assert_eq!(
            reopened
                .list_worker_workdir_links("local-dev", &worker.worker)
                .unwrap(),
            vec![second_attachment]
        );
        assert_eq!(
            reopened
                .list_worker_workdir_links("local-dev", &second_worker.worker)
                .unwrap(),
            vec![workdir_conflict]
        );
    }

    #[tokio::test]
    async fn worker_projection_preserves_equal_local_ids_from_distinct_runtimes() {
        let temp = tempfile::tempdir().unwrap();
        let store =
            SqliteWorkspaceStore::open_api_fixture(temp.path().join("workspace.db")).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "local-dev".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Local Dev".to_string(),
                state: "active".to_string(),
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .await
            .unwrap();
        let record = |runtime_id: &str, display_name: &str| WorkerRegistryRecord {
            workspace_id: "local-dev".to_string(),
            worker: RuntimeWorkerRef::new(runtime_id, "shared-local-id"),
            display_name: display_name.to_string(),
            profile: None,
            retention_state: "normal".to_string(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
        };
        let runtime_a = record("runtime-a", "Runtime A Worker");
        let runtime_b = record("runtime-b", "Runtime B Worker");
        store.upsert_worker_registry(&runtime_a).unwrap();
        store.upsert_worker_registry(&runtime_b).unwrap();

        for record in [&runtime_a, &runtime_b] {
            let observed = SubscriptionWorker {
                lifecycle: Some(protocol::WorkerLifecycleState::Active),
                restore_observation_token: None,
                worker_id: SubscriptionWorkerId::new("shared-local-id").unwrap(),
                runtime_id: Some(record.worker.runtime_id.clone()),
                resource_key: None,
                availability: SubscriptionWorkerAvailability::Observed,
                worker_state: None,
                state: protocol::subscription::SubscriptionWorkerState::Running,
                has_running_internal_workers: false,
                workspace_id: Some("local-dev".to_string()),
                display_name: Some(record.display_name.clone()),
                profile: None,
                job: None,
                workdir_attachments: Vec::new(),
            };
            store
                .apply_worker_registry_observation(
                    "local-dev",
                    record.worker.runtime_id.as_str(),
                    &observed,
                    "2",
                )
                .unwrap();
        }

        let snapshot = store
            .worker_registry_projection_snapshot("local-dev", 10)
            .unwrap();
        assert_eq!(snapshot.len(), 2);
        assert!(
            snapshot
                .iter()
                .any(|row| row.registry.worker == runtime_a.worker)
        );
        assert!(
            snapshot
                .iter()
                .any(|row| row.registry.worker == runtime_b.worker)
        );
        let runtime_a_key = store
            .worker_resource_key("local-dev", &runtime_a.worker)
            .unwrap()
            .unwrap();
        let runtime_b_key = store
            .worker_resource_key("local-dev", &runtime_b.worker)
            .unwrap()
            .unwrap();
        assert_ne!(runtime_a_key, runtime_b_key);
        assert_eq!(
            store
                .resolve_worker_resource_reference("local-dev", runtime_a_key.as_str())
                .unwrap(),
            Some(runtime_a.worker.clone())
        );
        assert_eq!(
            store
                .resolve_worker_resource_reference("local-dev", runtime_b_key.as_str())
                .unwrap(),
            Some(runtime_b.worker.clone())
        );
        assert!(
            store
                .resolve_worker_resource_reference("local-dev", "shared-local-id")
                .unwrap()
                .is_none(),
            "a bare local Worker ID must not resolve across multiple Runtimes"
        );
        let projected_keys = snapshot
            .iter()
            .map(|row| row.resource_key.as_deref().unwrap())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(projected_keys.len(), 2);

        store
            .delete_worker_registry("local-dev", &runtime_a.worker)
            .unwrap();
        assert!(
            store
                .get_worker_registry("local-dev", &runtime_a.worker)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .get_worker_registry("local-dev", &runtime_b.worker)
                .unwrap()
                .unwrap()
                .display_name,
            "Runtime B Worker"
        );
    }

    #[tokio::test]
    async fn worker_projection_reconciles_snapshots_and_preserves_unavailable_lifecycle() {
        let temp = tempfile::tempdir().unwrap();
        let store =
            SqliteWorkspaceStore::open_api_fixture(temp.path().join("workspace.db")).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "local-dev".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Local Dev".to_string(),
                state: "active".to_string(),
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .await
            .unwrap();
        let catalog = WorkerRegistryRecord {
            workspace_id: "local-dev".to_string(),
            worker: RuntimeWorkerRef::new("embedded", "known"),
            display_name: "Known Worker".to_string(),
            profile: None,
            retention_state: "normal".to_string(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: "1".to_string(),
            updated_at: "1".to_string(),
        };
        store.upsert_worker_registry(&catalog).unwrap();
        assert_eq!(
            store
                .worker_resource_key("local-dev", &catalog.worker)
                .unwrap()
                .as_deref(),
            Some("W-1")
        );
        assert_eq!(
            store
                .worker_registry_projection("local-dev", &catalog.worker)
                .unwrap()
                .unwrap()
                .resource_key
                .as_deref(),
            Some("W-1")
        );
        let observed = SubscriptionWorker {
            lifecycle: Some(protocol::WorkerLifecycleState::Active),
            restore_observation_token: None,
            worker_id: SubscriptionWorkerId::new("known").unwrap(),
            runtime_id: Some("embedded".to_string()),
            resource_key: None,
            availability: SubscriptionWorkerAvailability::Observed,
            worker_state: None,
            state: protocol::subscription::SubscriptionWorkerState::Running,
            has_running_internal_workers: true,
            workspace_id: Some("local-dev".to_string()),
            display_name: Some("Known Worker".to_string()),
            profile: None,
            job: None,
            workdir_attachments: Vec::new(),
        };
        let other_catalog = WorkerRegistryRecord {
            worker: RuntimeWorkerRef::new("runtime-other", "other"),
            display_name: "Other Runtime Worker".to_string(),
            ..catalog.clone()
        };
        store.upsert_worker_registry(&other_catalog).unwrap();
        let other_observed = SubscriptionWorker {
            lifecycle: Some(protocol::WorkerLifecycleState::Active),
            restore_observation_token: None,
            worker_id: SubscriptionWorkerId::new("other").unwrap(),
            runtime_id: Some("runtime-other".to_string()),
            display_name: Some("Other Runtime Worker".to_string()),
            ..observed.clone()
        };
        store
            .apply_worker_registry_observation("local-dev", "runtime-other", &other_observed, "2")
            .unwrap();
        let orphan = SubscriptionWorker {
            lifecycle: Some(protocol::WorkerLifecycleState::Active),
            restore_observation_token: None,
            worker_id: SubscriptionWorkerId::new("orphan").unwrap(),
            ..observed.clone()
        };
        let first = store
            .reconcile_worker_registry_snapshot(
                "local-dev",
                "embedded",
                &[observed.clone(), orphan],
                "2",
            )
            .unwrap();
        assert!(matches!(
            first.changes.as_slice(),
            [WorkerCatalogChange::Upsert(record)] if record.registry.worker == catalog.worker
        ));
        let records = store
            .worker_registry_projection_snapshot("local-dev", 10)
            .unwrap();
        assert_eq!(
            records.len(),
            2,
            "orphan Runtime rows must not create catalog rows"
        );
        let observation = records
            .iter()
            .find(|record| record.registry.worker == catalog.worker)
            .and_then(|record| record.observation.as_ref())
            .unwrap();
        assert_eq!(
            observation.availability,
            SubscriptionWorkerAvailability::Observed
        );
        assert_eq!(
            observation.worker.state,
            protocol::subscription::SubscriptionWorkerState::Running
        );

        let unavailable = store
            .reconcile_worker_registry_snapshot("local-dev", "embedded", &[], "3")
            .unwrap();
        assert!(matches!(
            unavailable.changes.as_slice(),
            [WorkerCatalogChange::Upsert(record)] if record.registry.worker == catalog.worker
        ));
        let projection = store
            .worker_registry_projection("local-dev", &catalog.worker)
            .unwrap()
            .unwrap();
        let observation = projection.observation.unwrap();
        assert_eq!(
            observation.availability,
            SubscriptionWorkerAvailability::Unavailable
        );
        assert_eq!(
            observation.worker.state,
            protocol::subscription::SubscriptionWorkerState::Running,
            "unavailable must retain the last lifecycle observation rather than becoming stopped"
        );
        assert_eq!(
            store
                .worker_registry_projection("local-dev", &other_catalog.worker)
                .unwrap()
                .unwrap()
                .observation
                .unwrap()
                .availability,
            SubscriptionWorkerAvailability::Observed,
            "reconciling one Runtime must not alter another Runtime's observations"
        );

        let duplicate = store
            .reconcile_worker_registry_snapshot("local-dev", "embedded", &[], "4")
            .unwrap();
        assert!(duplicate.changes.is_empty());

        let reconnected = store
            .reconcile_worker_registry_snapshot("local-dev", "embedded", &[observed.clone()], "5")
            .unwrap();
        assert!(matches!(
            reconnected.changes.as_slice(),
            [WorkerCatalogChange::Upsert(record)] if record.registry.worker == catalog.worker
        ));
        let projection = store
            .worker_registry_projection("local-dev", &catalog.worker)
            .unwrap()
            .unwrap();
        assert_eq!(
            projection.observation.unwrap().availability,
            SubscriptionWorkerAvailability::Observed,
            "a reconnect snapshot must restore availability"
        );
        let duplicate_reconnect = store
            .reconcile_worker_registry_snapshot("local-dev", "embedded", &[observed], "6")
            .unwrap();
        assert!(duplicate_reconnect.changes.is_empty());
    }

    #[tokio::test]
    async fn late_runtime_event_does_not_recreate_retention_deleted_catalog_worker() {
        let temp = tempfile::tempdir().unwrap();
        let store =
            SqliteWorkspaceStore::open_api_fixture(temp.path().join("workspace.db")).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "local-dev".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Local Dev".to_string(),
                state: "active".to_string(),
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .await
            .unwrap();
        let worker_ref = RuntimeWorkerRef::new("embedded", "removed");
        store
            .upsert_worker_registry(&WorkerRegistryRecord {
                workspace_id: "local-dev".to_string(),
                worker: worker_ref.clone(),
                display_name: "Removed Worker".to_string(),
                profile: None,
                retention_state: "normal".to_string(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
            })
            .unwrap();
        let first_removal = store
            .delete_worker_registry("local-dev", &worker_ref)
            .unwrap();
        assert!(matches!(
            first_removal.changes.as_slice(),
            [WorkerCatalogChange::Removed(worker)] if worker == &worker_ref
        ));
        let duplicate_removal = store
            .delete_worker_registry("local-dev", &worker_ref)
            .unwrap();
        assert!(matches!(
            duplicate_removal.changes.as_slice(),
            [WorkerCatalogChange::Removed(worker)] if worker == &worker_ref
        ));
        let stale_upsert = store
            .upsert_worker_registry(&WorkerRegistryRecord {
                workspace_id: "local-dev".to_string(),
                worker: worker_ref.clone(),
                display_name: "Stale Removed Worker".to_string(),
                profile: None,
                retention_state: "normal".to_string(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: "1".to_string(),
                updated_at: "stale-after-removal".to_string(),
            })
            .unwrap();
        assert!(stale_upsert.changes.is_empty());
        assert!(
            store
                .get_worker_registry("local-dev", &worker_ref)
                .unwrap()
                .is_none()
        );
        let event = SubscriptionWorker {
            lifecycle: Some(protocol::WorkerLifecycleState::Active),
            restore_observation_token: None,
            worker_id: SubscriptionWorkerId::new("removed").unwrap(),
            runtime_id: Some("embedded".to_string()),
            resource_key: None,
            availability: SubscriptionWorkerAvailability::Observed,
            worker_state: None,
            state: protocol::subscription::SubscriptionWorkerState::Running,
            has_running_internal_workers: false,
            workspace_id: Some("local-dev".to_string()),
            display_name: None,
            profile: None,
            job: None,
            workdir_attachments: Vec::new(),
        };
        let commit = store
            .apply_worker_registry_observation("local-dev", "embedded", &event, "2")
            .unwrap();
        assert!(commit.changes.is_empty());
        assert!(
            store
                .worker_registry_projection("local-dev", &worker_ref)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn worker_control_grants_are_idempotent_scoped_and_support_internal_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("control-grants.db");
        let store = SqliteWorkspaceStore::open_api_fixture(&database).unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-control".to_string(),
                owner_account_id: "owner-account".to_string(),
                display_name: "Control grants".to_string(),
                state: "active".to_string(),
                created_at: "2026-07-27T00:00:00Z".to_string(),
                updated_at: "2026-07-27T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        let worker_record = |worker_id: &str, display_name: &str| WorkerRegistryRecord {
            workspace_id: "workspace-control".to_string(),
            worker: RuntimeWorkerRef::new("runtime-a", worker_id),
            display_name: display_name.to_string(),
            profile: None,
            retention_state: "normal".to_string(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: "2026-07-27T00:00:00Z".to_string(),
            updated_at: "2026-07-27T00:00:00Z".to_string(),
        };
        let controller_record = worker_record("1", "Controller");
        let subject_record = worker_record("2", "Subject");
        store.upsert_worker_registry(&controller_record).unwrap();
        store.upsert_worker_registry(&subject_record).unwrap();

        let grant = WorkerControlGrantRecord {
            workspace_id: "workspace-control".to_string(),
            grant_id: "grant-1".to_string(),
            controller: controller_record.worker.clone(),
            subject: subject_record.worker.clone(),
            relation: "spawned".to_string(),
            origin: "worker_spawn".to_string(),
            permissions: vec![
                "observe".to_string(),
                "send_input".to_string(),
                "stop".to_string(),
            ],
            operation_id: "spawn-op-1".to_string(),
            created_at: "2026-07-27T00:00:01Z".to_string(),
            revoked_at: None,
        };
        assert_eq!(store.create_worker_control_grant(&grant).unwrap(), grant);
        assert_eq!(store.create_worker_control_grant(&grant).unwrap(), grant);
        assert_eq!(
            store
                .list_active_worker_control_grants(
                    "workspace-control",
                    &controller_record.worker,
                    10,
                )
                .unwrap(),
            vec![grant.clone()]
        );
        assert_eq!(
            store
                .get_active_worker_control_grant(
                    "workspace-control",
                    &controller_record.worker,
                    &subject_record.worker,
                )
                .unwrap(),
            Some(grant.clone())
        );

        drop(store);
        let store = SqliteWorkspaceStore::open_for_test(&database).unwrap();
        assert_eq!(
            store
                .list_active_worker_control_grants(
                    "workspace-control",
                    &controller_record.worker,
                    10,
                )
                .unwrap(),
            vec![grant.clone()],
            "known Runtime Worker grants survive Backend restart"
        );

        let conflicting_replay = WorkerControlGrantRecord {
            subject: controller_record.worker.clone(),
            ..grant.clone()
        };
        assert!(matches!(
            store.create_worker_control_grant(&conflicting_replay),
            Err(Error::InvalidInput(_))
        ));
        assert!(
            store
                .revoke_worker_control_grant(
                    "workspace-control",
                    &grant.grant_id,
                    "2026-07-27T00:00:02Z",
                )
                .unwrap()
        );
        assert!(
            store
                .list_active_worker_control_grants(
                    "workspace-control",
                    &controller_record.worker,
                    10,
                )
                .unwrap()
                .is_empty()
        );
        assert!(
            !store
                .delete_worker_registry("workspace-control", &subject_record.worker)
                .unwrap()
                .changes
                .is_empty()
        );
        assert!(
            store
                .get_worker_control_grant("workspace-control", &grant.grant_id)
                .unwrap()
                .is_none(),
            "deleting a subject Worker cascades its durable control grants"
        );
    }

    #[tokio::test]
    async fn account_and_login_records_round_trip() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        assert_eq!(store.schema_version().await.unwrap(), LATEST_SCHEMA_VERSION);
        let now = "2026-07-22T00:00:00Z".to_string();
        let account = AccountRecord {
            account_id: "acct-user-alice".to_string(),
            kind: "user".to_string(),
            handle: "alice".to_string(),
            display_name: "Alice".to_string(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        store.upsert_account(&account).unwrap();
        let user = UserRecord {
            user_id: "user-alice".to_string(),
            account_id: account.account_id.clone(),
            handle: account.handle.clone(),
            display_name: account.display_name.clone(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        store.upsert_user(&user).unwrap();
        assert_eq!(
            store.get_account_by_handle("user", "alice").unwrap(),
            Some(account.clone())
        );
        assert_eq!(
            store.get_user_by_handle("alice").unwrap(),
            Some(user.clone())
        );

        let workspace = WorkspaceRecord {
            workspace_id: "workspace".to_string(),
            owner_account_id: account.account_id.clone(),
            display_name: "Workspace".to_string(),
            state: "active".to_string(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        store.upsert_workspace(&workspace).await.unwrap();
        assert_eq!(
            store.get_workspace("workspace").await.unwrap(),
            Some(workspace)
        );

        let passkey = PasskeyCredentialRecord {
            credential_id: "cred-1".to_string(),
            user_id: user.user_id.clone(),
            public_key_cose: "public-key".to_string(),
            transports_json: Some("[\\\"internal\\\"]".to_string()),
            sign_count: 0,
            created_at: now.clone(),
            last_used_at: None,
        };
        store.upsert_passkey_credential(&passkey).unwrap();
        assert_eq!(
            store.get_passkey_credential("cred-1").unwrap(),
            Some(passkey.clone())
        );
        assert_eq!(
            store
                .list_passkey_credentials_for_user(&user.user_id)
                .unwrap(),
            vec![passkey]
        );

        let challenge = AuthChallengeRecord {
            challenge_id: "challenge-id".to_string(),
            ceremony: "passkey_login".to_string(),
            challenge: "challenge".to_string(),
            user_id: Some(user.user_id.clone()),
            rp_id: "127.0.0.1".to_string(),
            origin: "http://127.0.0.1:8787".to_string(),
            state_json: None,
            expires_at: "2026-07-22T00:05:00Z".to_string(),
            created_at: now.clone(),
            consumed_at: None,
        };
        store.put_auth_challenge(&challenge).unwrap();
        assert_eq!(
            store
                .consume_auth_challenge("challenge", "passkey_login", "2026-07-22T00:01:00Z")
                .unwrap(),
            Some(challenge)
        );
        assert_eq!(
            store
                .consume_auth_challenge("challenge", "passkey_login", "2026-07-22T00:01:00Z")
                .unwrap(),
            None
        );

        let browser_session = BrowserSessionRecord {
            session_id: "session-id".to_string(),
            token_hash: "session-hash".to_string(),
            user_id: user.user_id.clone(),
            created_at: now.clone(),
            expires_at: "2026-07-22T12:00:00Z".to_string(),
            revoked_at: None,
        };
        store.create_browser_session(&browser_session).unwrap();
        assert_eq!(
            store.resolve_browser_session("session-hash").unwrap(),
            Some(browser_session)
        );
        assert!(
            store
                .revoke_browser_session("session-hash", "2026-07-22T00:02:00Z")
                .unwrap()
        );
        assert_eq!(store.resolve_browser_session("session-hash").unwrap(), None);
        assert!(
            !store
                .revoke_browser_session("session-hash", "2026-07-22T00:03:00Z")
                .unwrap()
        );

        let api_token = ApiTokenRecord {
            token_id: "token-id".to_string(),
            token_hash: "hash".to_string(),
            user_id: user.user_id.clone(),
            label: "cli".to_string(),
            created_at: now.clone(),
            expires_at: None,
            revoked_at: None,
            last_used_at: None,
        };
        store.create_api_token(&api_token).unwrap();
        assert_eq!(
            store.resolve_api_token("hash").unwrap(),
            Some(api_token.clone())
        );
        store
            .mark_api_token_used("hash", "2026-07-22T00:02:00Z")
            .unwrap();
        assert_eq!(
            store
                .resolve_api_token("hash")
                .unwrap()
                .unwrap()
                .last_used_at,
            Some("2026-07-22T00:02:00Z".to_string())
        );

        let flow = DeviceLoginFlowRecord {
            device_code: "device".to_string(),
            user_code: "USER-CODE".to_string(),
            verification_uri: "http://127.0.0.1:8787/login/device".to_string(),
            client_name: Some("yoi".to_string()),
            user_id: None,
            api_token_id: None,
            issued_access_token: None,
            created_at: now.clone(),
            expires_at: "2026-07-22T00:10:00Z".to_string(),
            approved_at: None,
            consumed_at: None,
        };
        assert!(store.try_create_device_login_flow(&flow).unwrap());
        let conflicting_flow = DeviceLoginFlowRecord {
            device_code: "device-2".into(),
            user_code: flow.user_code.clone(),
            verification_uri: flow.verification_uri.clone(),
            client_name: Some("other-cli".into()),
            user_id: None,
            api_token_id: None,
            issued_access_token: None,
            created_at: "2026-08-22T00:00:01Z".into(),
            expires_at: "2026-08-22T00:10:01Z".into(),
            approved_at: None,
            consumed_at: None,
        };
        assert!(
            !store
                .try_create_device_login_flow(&conflicting_flow)
                .expect("user code collision")
        );
        assert!(
            store
                .get_device_login_flow_by_device_code("device-2")
                .expect("read conflicting flow")
                .is_none()
        );
        let fresh_flow = DeviceLoginFlowRecord {
            device_code: "device-3".into(),
            user_code: "DCBA-5678".into(),
            verification_uri: flow.verification_uri.clone(),
            client_name: Some("retry-cli".into()),
            user_id: None,
            api_token_id: None,
            issued_access_token: None,
            created_at: "2026-08-22T00:00:02Z".into(),
            expires_at: "2026-08-22T00:10:02Z".into(),
            approved_at: None,
            consumed_at: None,
        };
        assert!(
            store
                .try_create_device_login_flow(&fresh_flow)
                .expect("fresh user code")
        );
        let device_code_conflict = DeviceLoginFlowRecord {
            device_code: flow.device_code.clone(),
            user_code: "ABCD-9999".into(),
            verification_uri: flow.verification_uri.clone(),
            client_name: Some("invalid-cli".into()),
            user_id: None,
            api_token_id: None,
            issued_access_token: None,
            created_at: "2026-08-22T00:00:03Z".into(),
            expires_at: "2026-08-22T00:10:03Z".into(),
            approved_at: None,
            consumed_at: None,
        };
        assert!(
            store
                .try_create_device_login_flow(&device_code_conflict)
                .is_err()
        );
        store
            .approve_device_login_flow(
                "device",
                &user.user_id,
                "token-id",
                "access",
                "2026-07-22T00:03:00Z",
            )
            .unwrap();
        let approved = store
            .consume_device_login_token("device", "2026-07-22T00:04:00Z")
            .unwrap()
            .unwrap();
        assert_eq!(approved.issued_access_token, Some("access".to_string()));
        assert_eq!(
            store
                .consume_device_login_token("device", "2026-07-22T00:05:00Z")
                .unwrap(),
            None
        );
    }

    const RESOURCE_JOB_NOW: &str = "2026-09-01T00:00:00Z";

    async fn seed_resource_job_workspace(store: &SqliteWorkspaceStore) {
        store
            .upsert_account(&AccountRecord {
                account_id: "resource-owner".into(),
                kind: "user".into(),
                handle: "resource-owner".into(),
                display_name: "Resource Owner".into(),
                created_at: RESOURCE_JOB_NOW.into(),
                updated_at: RESOURCE_JOB_NOW.into(),
            })
            .unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "resource-workspace".into(),
                owner_account_id: "resource-owner".into(),
                display_name: "Resource Workspace".into(),
                state: "active".into(),
                created_at: RESOURCE_JOB_NOW.into(),
                updated_at: RESOURCE_JOB_NOW.into(),
            })
            .await
            .unwrap();
    }

    fn resource_job_request(id: &str, subject: &str, candidate: &str) -> BackendJobRequest {
        BackendJobRequest {
            job_id: id.into(),
            purpose: "subjektiv_consolidation".into(),
            input_ref: format!("subject://{subject}/{candidate}"),
            input: serde_json::json!({"candidate": candidate}),
            instruction: "Consolidate this immutable candidate snapshot.".into(),
            profile: "project:custom-consolidation".into(),
            grants: crate::backend_job::BackendJobGrants {
                subjektiv_consolidation: Some(crate::backend_job::SubjektivConsolidationGrant {
                    subject_id: subject.into(),
                    candidate_ids: vec![candidate.into()],
                }),
                ..Default::default()
            },
            serialization_key: None,
            source_worker: None,
            notification_target: None,
            limits: Default::default(),
        }
    }

    fn bind_resource_job_worker(
        store: &SqliteWorkspaceStore,
        reservation: &BackendJobReservation,
        id: &str,
    ) -> RuntimeWorkerRef {
        let worker =
            RuntimeWorkerRef::new("embedded-worker-runtime", WorkerId::now_v7().to_string());
        store
            .upsert_worker_registry(&WorkerRegistryRecord {
                workspace_id: "resource-workspace".into(),
                worker: worker.clone(),
                display_name: id.into(),
                profile: Some(reservation.job.request.profile.clone()),
                retention_state: "normal".into(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: RESOURCE_JOB_NOW.into(),
                updated_at: RESOURCE_JOB_NOW.into(),
            })
            .unwrap();
        let (_, claimed) = store
            .claim_backend_job_attempt_dispatch(
                "resource-workspace",
                &reservation.job.request.job_id,
                &reservation.attempt.attempt_id,
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        assert!(claimed);
        store
            .bind_backend_job_attempt_worker(
                "resource-workspace",
                &reservation.job.request.job_id,
                &reservation.attempt.attempt_id,
                &worker,
                Some("resource-run"),
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        worker
    }

    fn finish_resource_job_cleanup(
        store: &SqliteWorkspaceStore,
        reservation: &BackendJobReservation,
    ) {
        let (executing, claimed) = store
            .claim_backend_job_worker_cleanup(
                "resource-workspace",
                &reservation.job.request.job_id,
                &reservation.attempt.attempt_id,
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        assert!(claimed);
        backend_job_finalizing::record_fixture_fence(store, "resource-workspace", &executing);
        let cleaned = store
            .finish_backend_job_worker_cleanup(
                "resource-workspace",
                &reservation.job.request.job_id,
                &reservation.attempt.attempt_id,
                BackendJobWorkerCleanupState::Completed,
                None,
                None,
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        if !store
            .with_conn(|conn| {
                backend_job_has_unfinished_execution(conn, "resource-workspace", &cleaned.job_id)
            })
            .unwrap()
        {
            store
                .finalize_backend_job("resource-workspace", &cleaned.job_id, RESOURCE_JOB_NOW)
                .unwrap();
        }
    }

    fn stored_job_cause() -> crate::backend_job::BackgroundFailure {
        use protocol::session_failure::{
            SessionPrincipal, SessionRegistrationCause, session_registration_attachment,
        };
        let retained = runtime_api::WorkerStartupFailure {
            primary: session_registration_attachment(SessionRegistrationCause::denied(
                SessionPrincipal::Subject,
            ))
            .unwrap(),
            secondary: Vec::new(),
            resources: None,
            persistence: None,
            io_kind: None,
        };
        crate::backend_job::background_failure_from_startup(&retained).unwrap()
    }

    #[tokio::test]
    async fn backend_job_cause_reconciliation_and_terminal_save_rollback_reopen() {
        use crate::backend_job::StoredFailure;
        use error_contract::{DecodeFailure, compatibility::StoredFailureRead};
        use protocol::session_failure::{SessionFailureVisibility, SessionRegistrationCause};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("causes.sqlite");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed_resource_job_workspace(&store).await;
        let request = resource_job_request("cause-save", "cause-subject", "candidate");
        let original = store
            .reserve_backend_job("resource-workspace", &request, RESOURCE_JOB_NOW)
            .unwrap();
        assert!(matches!(
            StoredFailure::read_optional::<SessionRegistrationCause>(
                original.job.failure_cause.as_ref()
            ),
            StoredFailureRead::LegacyWithoutFacts
        ));
        let cause = stored_job_cause();
        // Abort the second row update, after reconciliation and attempt writes.
        // Neither state nor cause may be reported saved when the transaction fails.
        store.with_conn(|conn| {
            conn.execute_batch("CREATE TRIGGER inject_job_cause_save BEFORE UPDATE ON backend_jobs BEGIN SELECT RAISE(ABORT,'injected cause save failure'); END;")?;
            Ok(())
        }).unwrap();
        assert!(
            store
                .record_backend_job_reconciliation_with_cause(
                    "resource-workspace",
                    &original.attempt,
                    "input_observation",
                    "legacy diagnostic wording is not authority",
                    "reconcile_same_identity",
                    Some(&cause),
                    RESOURCE_JOB_NOW
                )
                .is_err()
        );
        assert_eq!(
            store
                .get_backend_job("resource-workspace", &request.job_id)
                .unwrap()
                .unwrap(),
            original.job
        );
        assert_eq!(
            store
                .get_backend_job_attempt(
                    "resource-workspace",
                    &request.job_id,
                    &original.attempt.attempt_id
                )
                .unwrap()
                .unwrap(),
            original.attempt
        );
        assert!(
            store
                .get_backend_job_reconciliation(
                    "resource-workspace",
                    &request.job_id,
                    &original.attempt.attempt_id
                )
                .unwrap()
                .is_none()
        );
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER inject_job_cause_save")?;
                Ok(())
            })
            .unwrap();
        let observed = store
            .record_backend_job_reconciliation_with_cause(
                "resource-workspace",
                &original.attempt,
                "input_observation",
                "different prose",
                "reconcile_same_identity",
                Some(&cause),
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        assert_eq!(observed.state, original.attempt.state);
        assert!(matches!(
            observed
                .failure_cause
                .as_ref()
                .unwrap()
                .decode::<SessionRegistrationCause>(),
            DecodeFailure::Known(_)
        ));
        assert!(
            observed
                .failure_cause
                .as_ref()
                .unwrap()
                .project_for::<error_contract::Browser, SessionRegistrationCause>(
                    &SessionFailureVisibility {
                        can_view_cause: false
                    }
                )
                .is_err()
        );
        // Terminal state and typed evidence must also commit together.
        store.with_conn(|conn| { conn.execute_batch("CREATE TRIGGER inject_terminal_save BEFORE UPDATE ON backend_jobs WHEN NEW.state='failed' BEGIN SELECT RAISE(ABORT,'injected terminal save failure'); END;")?; Ok(()) }).unwrap();
        assert!(
            store
                .finish_backend_job_attempt_with_cause(
                    "resource-workspace",
                    &request.job_id,
                    &observed.attempt_id,
                    BackendJobAttemptState::Failed,
                    "dispatch_refused",
                    "wording",
                    Some(&cause),
                    RESOURCE_JOB_NOW
                )
                .is_err()
        );
        assert_eq!(
            store
                .get_backend_job_attempt(
                    "resource-workspace",
                    &request.job_id,
                    &observed.attempt_id
                )
                .unwrap()
                .unwrap(),
            observed
        );
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER inject_terminal_save")?;
                Ok(())
            })
            .unwrap();
        let finished = store
            .finish_backend_job_attempt_with_cause(
                "resource-workspace",
                &request.job_id,
                &observed.attempt_id,
                BackendJobAttemptState::Failed,
                "dispatch_refused",
                "wording",
                Some(&cause),
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let saved = reopened
            .get_backend_job("resource-workspace", &request.job_id)
            .unwrap()
            .unwrap();
        assert_eq!(saved.state, BackendJobState::Failed);
        assert_eq!(saved.failure_cause, finished.failure_cause);
        assert_eq!(saved.input_digest, original.job.input_digest);
        assert_eq!(saved.intent_fingerprint, original.job.intent_fingerprint);
        assert_eq!(
            reopened
                .get_backend_job_attempt(
                    "resource-workspace",
                    &request.job_id,
                    &finished.attempt_id
                )
                .unwrap()
                .unwrap(),
            finished
        );
        // No stored bytes are accidentally serialized by the existing public DTO.
        assert!(
            serde_json::to_value(saved)
                .unwrap()
                .get("failure_cause")
                .is_none()
        );
    }

    #[tokio::test]
    async fn backend_job_cause_success_is_immutable_across_later_cleanup_failure_and_save_error() {
        use crate::backend_job::BackgroundJobCause;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cleanup-causes.sqlite");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed_resource_job_workspace(&store).await;
        let request = resource_job_request("cause-success", "success-subject", "candidate");
        let reserved = store
            .reserve_backend_job("resource-workspace", &request, RESOURCE_JOB_NOW)
            .unwrap();
        let worker = bind_resource_job_worker(&store, &reserved, "cause-worker");
        let current = store
            .get_backend_job_attempt(
                "resource-workspace",
                &request.job_id,
                &reserved.attempt.attempt_id,
            )
            .unwrap()
            .unwrap();
        let cause = BackgroundJobCause::ReconciliationRequired
            .storage()
            .unwrap();
        store
            .record_backend_job_reconciliation_with_cause(
                "resource-workspace",
                &current,
                "receipt_observation",
                "not a final failure",
                "reconcile_same_run",
                Some(&cause),
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        let submission = BackendJobResultSubmission {
            job_id: request.job_id.clone(),
            attempt_id: current.attempt_id.clone(),
            input_digest: request.input_digest().unwrap(),
            result: serde_json::json!({"recorded":true}),
        };
        let accepted = store
            .accept_backend_job_result("resource-workspace", &worker, &submission, RESOURCE_JOB_NOW)
            .unwrap();
        assert!(accepted.job.failure_cause.is_none());
        assert!(accepted.attempt.failure_cause.is_none());
        let history = store
            .list_backend_job_attempts("resource-workspace", &request.job_id)
            .unwrap();
        let (claimed, owned) = store
            .claim_backend_job_worker_cleanup_owned(
                "resource-workspace",
                &history,
                &accepted.attempt,
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        assert!(owned);
        let history = store
            .list_backend_job_attempts("resource-workspace", &request.job_id)
            .unwrap();
        let cleanup = BackgroundJobCause::CleanupFailed.storage().unwrap();
        store.with_conn(|conn| { conn.execute_batch("CREATE TRIGGER inject_cleanup_save BEFORE UPDATE OF worker_cleanup_failure_cause ON backend_job_attempts BEGIN SELECT RAISE(ABORT,'injected cleanup save failure'); END;")?; Ok(()) }).unwrap();
        assert!(
            store
                .finish_backend_job_worker_cleanup_owned_with_cause(
                    "resource-workspace",
                    &history,
                    &claimed,
                    BackendJobWorkerCleanupState::Failed,
                    Some("cleanup_failed"),
                    Some("cleanup only"),
                    Some(&cleanup),
                    RESOURCE_JOB_NOW
                )
                .is_err()
        );
        assert_eq!(
            store
                .get_backend_job_attempt("resource-workspace", &request.job_id, &current.attempt_id)
                .unwrap()
                .unwrap(),
            claimed
        );
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER inject_cleanup_save")?;
                Ok(())
            })
            .unwrap();
        let failed_cleanup = store
            .finish_backend_job_worker_cleanup_owned_with_cause(
                "resource-workspace",
                &history,
                &claimed,
                BackendJobWorkerCleanupState::Failed,
                Some("cleanup_failed"),
                Some("cleanup only"),
                Some(&cleanup),
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        assert_eq!(failed_cleanup.state, BackendJobAttemptState::Completed);
        assert_eq!(failed_cleanup.result, accepted.attempt.result);
        assert!(failed_cleanup.failure_cause.is_none());
        assert!(matches!(
            failed_cleanup
                .worker_cleanup_failure_cause
                .as_ref()
                .unwrap()
                .decode::<BackgroundJobCause>(),
            error_contract::DecodeFailure::Known(_)
        ));
        assert!(
            store
                .finish_backend_job_attempt_with_cause(
                    "resource-workspace",
                    &request.job_id,
                    &current.attempt_id,
                    BackendJobAttemptState::Failed,
                    "late_failure",
                    "must not replace success",
                    Some(&cause),
                    RESOURCE_JOB_NOW
                )
                .is_err()
        );
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert_eq!(
            reopened
                .get_backend_job("resource-workspace", &request.job_id)
                .unwrap()
                .unwrap(),
            accepted.job
        );
        assert_eq!(
            reopened
                .get_backend_job_attempt("resource-workspace", &request.job_id, &current.attempt_id)
                .unwrap()
                .unwrap(),
            failed_cleanup
        );
    }

    #[tokio::test]
    async fn backend_job_cause_reader_keeps_future_corrupt_and_legacy_rows_readable() {
        use crate::backend_job::{BackgroundJobCause, StoredFailure};
        use error_contract::{DecodeFailure, compatibility::StoredFailureRead};
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed_resource_job_workspace(&store).await;
        let request = resource_job_request("cause-reader", "reader-subject", "candidate");
        let original = store
            .reserve_backend_job("resource-workspace", &request, RESOURCE_JOB_NOW)
            .unwrap();
        let future = BackgroundJobCause::InputFailed
            .storage()
            .unwrap()
            .as_storage_str()
            .replace("\"version\":1", "\"version\":999");
        for raw in [
            None,
            Some(future.as_str()),
            Some("{TEST_ONLY_SECRET /private/path"),
        ] {
            store
                .with_conn(|conn| {
                    conn.execute(
                        "UPDATE backend_jobs SET failure_cause=?1 WHERE job_id=?2",
                        params![raw, request.job_id],
                    )?;
                    conn.execute(
                        "UPDATE backend_job_attempts SET failure_cause=?1 WHERE job_id=?2",
                        params![raw, request.job_id],
                    )?;
                    Ok(())
                })
                .unwrap();
            let job = store
                .get_backend_job("resource-workspace", &request.job_id)
                .unwrap()
                .unwrap();
            assert_eq!(job.state, original.job.state);
            let attempt = store
                .get_backend_job_attempt(
                    "resource-workspace",
                    &request.job_id,
                    &original.attempt.attempt_id,
                )
                .unwrap()
                .unwrap();
            assert_eq!(job.failure_cause, attempt.failure_cause);
            match (
                raw,
                StoredFailure::read_optional::<BackgroundJobCause>(job.failure_cause.as_ref()),
            ) {
                (None, StoredFailureRead::LegacyWithoutFacts) => {}
                (Some(value), StoredFailureRead::Structured(DecodeFailure::Unsupported(_)))
                    if value == future => {}
                (Some(_), StoredFailureRead::Structured(DecodeFailure::Corrupt(_))) => {}
                _ => panic!("incorrect retained evidence classification"),
            }
        }
        assert!(
            store
                .with_conn(|conn| {
                    conn.execute(
                        "UPDATE backend_jobs SET failure_cause=?1 WHERE job_id=?2",
                        params!["é".repeat(16385), request.job_id],
                    )?;
                    Ok(())
                })
                .is_err()
        );
    }

    // Storage component tests: seed already-saved result/cleanup receipts, without
    // constructing an execution Worker or claiming a model/dispatch integration.
    fn seed_completed_job_receipts(store: &SqliteWorkspaceStore, id: &str, cleanup: &str) {
        let result = serde_json::json!({"stored":true});
        let (digest, json) = result_digest(&result, job::ABSOLUTE_MAX_RESULT_BYTES).unwrap();
        store.with_conn(|conn| {
            conn.execute("UPDATE backend_job_attempts SET state='completed',result_json=?2,result_digest=?3,worker_cleanup_state=?4,worker_cleanup_completed_at=?5 WHERE job_id=?1", params![id,json,digest,cleanup,RESOURCE_JOB_NOW])?;
            conn.execute("UPDATE backend_jobs SET state='completed',result_json=?2,result_digest=?3,completed_at=?4 WHERE job_id=?1", params![id,json,digest,RESOURCE_JOB_NOW])?;
            Ok(())
        }).unwrap();
    }

    #[tokio::test]
    async fn backend_job_input_reclaim_preserves_receipts_reopen_and_exact_replay() {
        use crate::backend_job::{JobInputDisposition, JobInputRetirementReason};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.sqlite");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed_resource_job_workspace(&store).await;
        let original = resource_job_request("reclaim", "subject-a", "candidate");
        let reservation = store
            .reserve_backend_job("resource-workspace", &original, RESOURCE_JOB_NOW)
            .unwrap();
        assert!(
            store
                .reclaim_backend_job_input(
                    "resource-workspace",
                    "reclaim",
                    &reservation.job.input_digest,
                    JobInputRetirementReason::Completed
                )
                .is_err()
        );
        seed_completed_job_receipts(&store, "reclaim", "pending");
        assert!(
            store
                .reclaim_backend_job_input(
                    "resource-workspace",
                    "reclaim",
                    &reservation.job.input_digest,
                    JobInputRetirementReason::Completed
                )
                .is_err()
        );
        store.with_conn(|conn| { conn.execute("UPDATE backend_job_attempts SET worker_cleanup_state='completed' WHERE job_id='reclaim'",[])?; Ok(()) }).unwrap();
        let before = store
            .get_backend_job("resource-workspace", "reclaim")
            .unwrap()
            .unwrap();
        let attempt = store
            .get_backend_job_attempt(
                "resource-workspace",
                "reclaim",
                &reservation.attempt.attempt_id,
            )
            .unwrap()
            .unwrap();
        assert!(
            store
                .reclaim_backend_job_input(
                    "resource-workspace",
                    "reclaim",
                    "wrong",
                    JobInputRetirementReason::Completed
                )
                .is_err()
        );
        let retired = store
            .reclaim_backend_job_input(
                "resource-workspace",
                "reclaim",
                &before.input_digest,
                JobInputRetirementReason::Completed,
            )
            .unwrap();
        assert_eq!(retired.input_disposition, JobInputDisposition::Reclaimed);
        assert!(retired.request.input.is_null());
        assert!(retired.load_executable_request().is_err());
        assert_eq!(retired.input_digest, original.input_digest().unwrap());
        assert_eq!(retired.intent_fingerprint, before.intent_fingerprint);
        assert_eq!(retired.request.grants, original.grants);
        assert_eq!(retired.result, before.result);
        assert_eq!(
            store
                .get_backend_job_attempt("resource-workspace", "reclaim", &attempt.attempt_id)
                .unwrap()
                .unwrap(),
            attempt
        );
        drop(store);
        let reopened = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let replay = reopened
            .reserve_backend_job("resource-workspace", &original, RESOURCE_JOB_NOW)
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.job, retired);
        assert_eq!(
            replay.outcome().input_digest,
            original.input_digest().unwrap()
        );
        let mut changed = original.clone();
        changed.input = serde_json::json!({"changed":true});
        assert!(
            reopened
                .reserve_backend_job("resource-workspace", &changed, RESOURCE_JOB_NOW)
                .is_err()
        );
        assert!(
            reopened
                .reserve_backend_job_retry("resource-workspace", "reclaim", RESOURCE_JOB_NOW)
                .is_err()
        );
        assert!(
            reopened
                .claim_backend_job_attempt_dispatch(
                    "resource-workspace",
                    "reclaim",
                    &attempt.attempt_id,
                    RESOURCE_JOB_NOW
                )
                .is_err()
        );
        assert!(reopened.with_conn(|conn| { conn.execute("UPDATE backend_jobs SET input_disposition='available',request_json=?1 WHERE job_id='reclaim'", [serde_json::to_string(&original).unwrap()])?; Ok(()) }).is_err());
        let erased = reopened
            .reclaim_backend_job_input(
                "resource-workspace",
                "reclaim",
                &retired.input_digest,
                JobInputRetirementReason::ExplicitErasure,
            )
            .unwrap();
        assert_eq!(erased.input_disposition, JobInputDisposition::Erased);
        assert_eq!(erased.state, BackendJobState::Completed);
        assert_eq!(erased.result, before.result);
    }

    #[tokio::test]
    async fn backend_job_input_pending_retention_and_explicit_erasure_do_not_reinterpret_outcome() {
        use crate::backend_job::{JobInputDisposition, JobInputRetirementReason};
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed_resource_job_workspace(&store).await;
        for (id, state) in [
            ("unfinished", None),
            ("reconciling-input", None),
            ("failed-input", Some(BackendJobAttemptState::Failed)),
        ] {
            let original = resource_job_request(id, id, "candidate");
            let reservation = store
                .reserve_backend_job("resource-workspace", &original, RESOURCE_JOB_NOW)
                .unwrap();
            if id == "reconciling-input" {
                store
                    .record_backend_job_reconciliation(
                        "resource-workspace",
                        &reservation.attempt,
                        "receipt_missing",
                        "acceptance lookup temporarily unavailable",
                        "reconcile_saved_acceptance",
                        RESOURCE_JOB_NOW,
                    )
                    .unwrap();
            }
            if let Some(state) = state {
                store
                    .finish_backend_job_attempt(
                        "resource-workspace",
                        id,
                        &reservation.attempt.attempt_id,
                        state,
                        "fixture",
                        "known stored outcome",
                        RESOURCE_JOB_NOW,
                    )
                    .unwrap();
            }
            let before = store
                .get_backend_job("resource-workspace", id)
                .unwrap()
                .unwrap();
            assert!(
                store
                    .reclaim_backend_job_input(
                        "resource-workspace",
                        id,
                        &before.input_digest,
                        JobInputRetirementReason::Completed
                    )
                    .is_err()
            );
            assert_eq!(before.load_executable_request().unwrap(), &original);
            assert_eq!(
                store
                    .get_backend_job("resource-workspace", id)
                    .unwrap()
                    .unwrap(),
                before
            );
            let retired = store
                .reclaim_backend_job_input(
                    "resource-workspace",
                    id,
                    &before.input_digest,
                    JobInputRetirementReason::ExplicitErasure,
                )
                .unwrap();
            assert_eq!(retired.input_disposition, JobInputDisposition::Erased);
            assert_eq!(retired.state, before.state);
            assert_eq!(retired.failure_category, before.failure_category);
            assert_eq!(retired.completed_at, before.completed_at);
            assert!(retired.load_executable_request().is_err());
            assert!(
                store
                    .reserve_backend_job_retry("resource-workspace", id, RESOURCE_JOB_NOW)
                    .is_err()
            );
            assert!(
                store
                    .claim_backend_job_attempt_dispatch(
                        "resource-workspace",
                        id,
                        &reservation.attempt.attempt_id,
                        RESOURCE_JOB_NOW
                    )
                    .is_err()
            );
            assert_eq!(
                store
                    .reserve_backend_job("resource-workspace", &original, RESOURCE_JOB_NOW)
                    .unwrap()
                    .job,
                retired
            );
        }
    }

    #[tokio::test]
    async fn backend_job_input_available_loader_and_dispatch_refuse_missing_tampered_or_changed_intent()
     {
        for mutation in [
            "json_set(request_json,'$.input',json('{\"tampered\":true}'))",
            "json_remove(request_json,'$.input')",
            "json_set(request_json,'$.instruction','changed')",
        ] {
            let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
            seed_resource_job_workspace(&store).await;
            let original = resource_job_request("tamper", "subject", "candidate");
            let reservation = store
                .reserve_backend_job("resource-workspace", &original, RESOURCE_JOB_NOW)
                .unwrap();
            store
                .with_conn(|conn| {
                    conn.execute_batch("DROP TRIGGER backend_job_input_retirement")?;
                    conn.execute_batch(&format!(
                        "UPDATE backend_jobs SET request_json={mutation}"
                    ))?;
                    Ok(())
                })
                .unwrap();
            if let Ok(Some(job)) = store.get_backend_job("resource-workspace", "tamper") {
                assert!(job.load_executable_request().is_err());
            }
            assert!(
                store
                    .claim_backend_job_attempt_dispatch(
                        "resource-workspace",
                        "tamper",
                        &reservation.attempt.attempt_id,
                        RESOURCE_JOB_NOW
                    )
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn backend_job_resource_reserve_converges_across_connections_without_changing_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resource-jobs.sqlite");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed_resource_job_workspace(&store).await;
        let other = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let requests = [
            resource_job_request("first", "subject-a", "candidate-1"),
            resource_job_request("followup", "subject-a", "candidate-2"),
        ];
        let barrier = std::sync::Barrier::new(2);
        let reservations = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                store
                    .reserve_backend_job("resource-workspace", &requests[0], RESOURCE_JOB_NOW)
                    .unwrap()
            });
            let b = scope.spawn(|| {
                barrier.wait();
                other
                    .reserve_backend_job("resource-workspace", &requests[1], RESOURCE_JOB_NOW)
                    .unwrap()
            });
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(reservations.iter().filter(|r| r.resource_reused).count(), 1);
        assert!(reservations.iter().all(|r| !r.replayed));
        assert_eq!(reservations[0].job.request, reservations[1].job.request);
        let original = &reservations[0];
        let deferred = requests
            .iter()
            .find(|r| r.job_id != original.job.request.job_id)
            .unwrap();
        assert!(
            store
                .get_backend_job("resource-workspace", &deferred.job_id)
                .unwrap()
                .is_none()
        );
        let replay = other
            .reserve_backend_job(
                "resource-workspace",
                &original.job.request,
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        assert!(replay.replayed && !replay.resource_reused);
        let mut changed = original.job.request.clone();
        changed.input = serde_json::json!({"changed": true});
        assert!(
            other
                .reserve_backend_job("resource-workspace", &changed, RESOURCE_JOB_NOW)
                .is_err()
        );
        assert_eq!(
            store
                .find_active_backend_job_for_resource(
                    "resource-workspace",
                    &original.job.request.resource_key().unwrap()
                )
                .unwrap()
                .unwrap()
                .request,
            original.job.request
        );
        // A separate subject does not collide.
        assert!(
            !store
                .reserve_backend_job(
                    "resource-workspace",
                    &resource_job_request("other", "subject-b", "candidate-3"),
                    RESOURCE_JOB_NOW
                )
                .unwrap()
                .resource_reused
        );
        store
            .finish_backend_job_attempt(
                "resource-workspace",
                &original.job.request.job_id,
                &original.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "not_started",
                "no Worker allocated",
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        let followup = other
            .reserve_backend_job("resource-workspace", deferred, RESOURCE_JOB_NOW)
            .unwrap();
        assert!(!followup.replayed && !followup.resource_reused);
        assert_eq!(&followup.job.request, deferred);
        assert_ne!(
            followup.job.intent_fingerprint,
            original.job.intent_fingerprint
        );
        assert_eq!(
            store
                .get_backend_job("resource-workspace", &original.job.request.job_id)
                .unwrap()
                .unwrap()
                .request,
            original.job.request
        );
        assert!(
            store
                .reserve_backend_job_retry(
                    "resource-workspace",
                    &original.job.request.job_id,
                    RESOURCE_JOB_NOW
                )
                .is_err(),
            "retry cannot displace a followup that reserved the same resource"
        );
    }

    #[tokio::test]
    async fn backend_job_resource_retry_and_unknown_are_fenced_by_durable_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cleanup-jobs.sqlite");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed_resource_job_workspace(&store).await;
        let request = resource_job_request("failed", "subject-a", "candidate-1");
        let first = store
            .reserve_backend_job("resource-workspace", &request, RESOURCE_JOB_NOW)
            .unwrap();
        let worker = bind_resource_job_worker(&store, &first, "failed-worker");
        assert_eq!(
            store
                .get_active_backend_job_for_worker("resource-workspace", &worker)
                .unwrap()
                .unwrap()
                .request
                .grants,
            request.grants
        );
        assert!(
            store
                .get_active_backend_job_for_worker("other-workspace", &worker)
                .unwrap()
                .is_none()
        );
        store
            .finish_backend_job_attempt(
                "resource-workspace",
                &request.job_id,
                &first.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "definite_failure",
                "known failed",
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        assert!(
            store
                .get_active_backend_job_for_worker("resource-workspace", &worker)
                .unwrap()
                .is_none()
        );
        let deferred = resource_job_request("later", "subject-a", "candidate-2");
        for cleanup_state in [
            BackendJobWorkerCleanupState::Pending,
            BackendJobWorkerCleanupState::Executing,
            BackendJobWorkerCleanupState::Failed,
        ] {
            assert!(
                store
                    .reserve_backend_job_retry(
                        "resource-workspace",
                        &request.job_id,
                        RESOURCE_JOB_NOW
                    )
                    .is_err()
            );
            let reused = store
                .reserve_backend_job("resource-workspace", &deferred, RESOURCE_JOB_NOW)
                .unwrap();
            assert!(reused.resource_reused && !reused.replayed);
            assert_eq!(reused.job.request, request);
            match cleanup_state {
                BackendJobWorkerCleanupState::Pending => {
                    store
                        .claim_backend_job_worker_cleanup(
                            "resource-workspace",
                            &request.job_id,
                            &first.attempt.attempt_id,
                            RESOURCE_JOB_NOW,
                        )
                        .unwrap();
                }
                BackendJobWorkerCleanupState::Executing => {
                    store
                        .finish_backend_job_worker_cleanup(
                            "resource-workspace",
                            &request.job_id,
                            &first.attempt.attempt_id,
                            BackendJobWorkerCleanupState::Failed,
                            Some("cleanup_failed"),
                            Some("Worker still exists"),
                            RESOURCE_JOB_NOW,
                        )
                        .unwrap();
                }
                _ => {}
            }
        }
        finish_resource_job_cleanup(&store, &first);
        let second = store
            .reserve_backend_job_retry("resource-workspace", &request.job_id, RESOURCE_JOB_NOW)
            .unwrap();
        assert_eq!(second.job.request, request);
        assert_eq!(second.attempt.attempt, 2);
        bind_resource_job_worker(&store, &second, "unknown-worker");
        let expected = store
            .get_backend_job_attempt(
                "resource-workspace",
                &request.job_id,
                &second.attempt.attempt_id,
            )
            .unwrap()
            .unwrap();
        let pending = store
            .record_backend_job_reconciliation(
                "resource-workspace",
                &expected,
                "receipt_unavailable",
                "domain completion must be reconciled",
                "read_saved_domain_completion",
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        let history = store
            .list_backend_job_attempts("resource-workspace", &request.job_id)
            .unwrap();
        let (executing, claimed) = store
            .claim_backend_job_worker_cleanup_owned(
                "resource-workspace",
                &history,
                &pending,
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        assert!(claimed);
        let history = store
            .list_backend_job_attempts("resource-workspace", &request.job_id)
            .unwrap();
        backend_job_finalizing::record_fixture_fence(&store, "resource-workspace", &executing);
        store
            .finish_backend_job_worker_cleanup_owned(
                "resource-workspace",
                &history,
                &executing,
                BackendJobWorkerCleanupState::Completed,
                None,
                None,
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        drop(store);
        let restarted = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let active = restarted
            .find_active_backend_job_for_resource(
                "resource-workspace",
                &request.resource_key().unwrap(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(active.state, BackendJobState::Pending);
        assert_eq!(active.request, request);
        assert!(
            restarted
                .reserve_backend_job("resource-workspace", &deferred, RESOURCE_JOB_NOW)
                .unwrap()
                .resource_reused,
            "Worker removal must not resolve unknown domain effects"
        );
        assert!(
            restarted
                .reserve_backend_job_retry("resource-workspace", &request.job_id, RESOURCE_JOB_NOW)
                .is_err()
        );
    }

    #[tokio::test]
    async fn backend_job_resource_retry_races_new_intent_atomically_and_remains_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("retry-race.sqlite");
        let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
        seed_resource_job_workspace(&store).await;
        // Generic resources use the same common reservation API without domain grants.
        let mut request = resource_job_request("generic", "subject-a", "candidate-1");
        request.grants = Default::default();
        request.serialization_key = Some("custom-resource".into());
        let first = store
            .reserve_backend_job("resource-workspace", &request, RESOURCE_JOB_NOW)
            .unwrap();
        store
            .finish_backend_job_attempt(
                "resource-workspace",
                &request.job_id,
                &first.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "not_started",
                "no Worker allocated",
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        let mut followup = request.clone();
        followup.job_id = "generic-followup".into();
        followup.input = serde_json::json!({"candidate": "new"});
        let other = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (retry, reserve) = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                barrier.wait();
                store.reserve_backend_job_retry(
                    "resource-workspace",
                    &request.job_id,
                    RESOURCE_JOB_NOW,
                )
            });
            let b = scope.spawn(|| {
                barrier.wait();
                other
                    .reserve_backend_job("resource-workspace", &followup, RESOURCE_JOB_NOW)
                    .unwrap()
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        match retry {
            Ok(retried) => {
                assert!(reserve.resource_reused);
                assert_eq!(reserve.job.request, request);
                assert_eq!(retried.attempt.attempt, 2);
                store
                    .finish_backend_job_attempt(
                        "resource-workspace",
                        &request.job_id,
                        &retried.attempt.attempt_id,
                        BackendJobAttemptState::Failed,
                        "not_started",
                        "no Worker allocated",
                        RESOURCE_JOB_NOW,
                    )
                    .unwrap();
            }
            Err(_) => {
                assert!(!reserve.resource_reused);
                assert_eq!(reserve.job.request, followup);
                store
                    .finish_backend_job_attempt(
                        "resource-workspace",
                        &followup.job_id,
                        &reserve.attempt.attempt_id,
                        BackendJobAttemptState::Failed,
                        "not_started",
                        "no Worker allocated",
                        RESOURCE_JOB_NOW,
                    )
                    .unwrap();
                let retried = store
                    .reserve_backend_job_retry(
                        "resource-workspace",
                        &request.job_id,
                        RESOURCE_JOB_NOW,
                    )
                    .unwrap();
                store
                    .finish_backend_job_attempt(
                        "resource-workspace",
                        &request.job_id,
                        &retried.attempt.attempt_id,
                        BackendJobAttemptState::Failed,
                        "not_started",
                        "no Worker allocated",
                        RESOURCE_JOB_NOW,
                    )
                    .unwrap();
            }
        }
        assert!(
            store
                .reserve_backend_job_retry("resource-workspace", &request.job_id, RESOURCE_JOB_NOW)
                .is_err(),
            "retry limit cannot be reset by new candidates"
        );
        assert!(
            store
                .find_active_backend_job_for_resource("resource-workspace", "custom-resource")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn backend_job_unfinished_older_execution_fences_retry_and_resource_release() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed_resource_job_workspace(&store).await;
        let mut request = resource_job_request("legacy-overlap", "subject-a", "candidate-1");
        request.limits.max_attempts = 3;
        let first = store
            .reserve_backend_job("resource-workspace", &request, RESOURCE_JOB_NOW)
            .unwrap();
        bind_resource_job_worker(&store, &first, "old-worker");
        store
            .finish_backend_job_attempt(
                "resource-workspace",
                &request.job_id,
                &first.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "partial_apply",
                "some candidate effects durably applied",
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        // Model a pre-fence durable journal: the old runner permitted attempt 2
        // before attempt 1's Worker cleanup. Current reservation must fail closed
        // on this inherited state, even after the current attempt is cleaned.
        let second_id = attempt_id(&request.job_id, 2);
        store.with_conn(|conn| {
            conn.execute("UPDATE backend_jobs SET state = 'pending', current_attempt = 2, completed_at = NULL WHERE workspace_id = 'resource-workspace' AND job_id = ?1", params![request.job_id])?;
            conn.execute("INSERT INTO backend_job_attempts (workspace_id, job_id, attempt_id, attempt, input_digest, state, deadline_at, created_at, updated_at) VALUES ('resource-workspace', ?1, ?2, 2, ?3, 'reserved', ?4, ?4, ?4)",
                params![request.job_id, second_id, request.input_digest().unwrap(), RESOURCE_JOB_NOW])?;
            Ok(())
        }).unwrap();
        let second = store
            .reserve_backend_job("resource-workspace", &request, RESOURCE_JOB_NOW)
            .unwrap();
        assert_eq!(second.attempt.attempt, 2);
        bind_resource_job_worker(&store, &second, "current-worker");
        store
            .finish_backend_job_attempt(
                "resource-workspace",
                &request.job_id,
                &second.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "partial_apply",
                "remaining candidate effects not yet applied",
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        finish_resource_job_cleanup(&store, &second);
        let followup = resource_job_request("new-batch", "subject-a", "candidate-2");
        assert!(
            store
                .reserve_backend_job_retry("resource-workspace", &request.job_id, RESOURCE_JOB_NOW)
                .is_err(),
            "completed current cleanup must not hide incomplete attempt 1"
        );
        assert!(
            store
                .reserve_backend_job("resource-workspace", &followup, RESOURCE_JOB_NOW)
                .unwrap()
                .resource_reused
        );
        assert_eq!(
            store
                .find_active_backend_job_for_resource(
                    "resource-workspace",
                    &request.resource_key().unwrap()
                )
                .unwrap()
                .unwrap()
                .current_attempt,
            2
        );
        finish_resource_job_cleanup(&store, &first);
        let third = store
            .reserve_backend_job_retry("resource-workspace", &request.job_id, RESOURCE_JOB_NOW)
            .unwrap();
        assert_eq!(
            third.job.request, request,
            "partial apply retry keeps its original snapshot and grants"
        );
        assert_eq!(third.attempt.attempt, 3);
        let worker = bind_resource_job_worker(&store, &third, "converged-worker");
        let submission = BackendJobResultSubmission {
            job_id: request.job_id.clone(),
            attempt_id: third.attempt.attempt_id.clone(),
            input_digest: request.input_digest().unwrap(),
            result: serde_json::json!({"converged": true}),
        };
        store
            .accept_backend_job_result("resource-workspace", &worker, &submission, RESOURCE_JOB_NOW)
            .unwrap();
        finish_resource_job_cleanup(&store, &third);
        // Failed management cleanup does not undo an exact older execution fence.
        store.with_conn(|conn| {
            conn.execute("UPDATE backend_job_attempts SET worker_cleanup_state = 'failed', worker_cleanup_completed_at = NULL WHERE workspace_id = 'resource-workspace' AND attempt_id = ?1", params![first.attempt.attempt_id])?;
            Ok(())
        }).unwrap();
        assert!(
            !store
                .reserve_backend_job("resource-workspace", &followup, RESOURCE_JOB_NOW)
                .unwrap()
                .resource_reused,
            "completed execution must not wait for older management removal"
        );
        finish_resource_job_cleanup(&store, &first);
        assert!(
            !store
                .reserve_backend_job("resource-workspace", &followup, RESOURCE_JOB_NOW)
                .unwrap()
                .resource_reused
        );
        let replay = store
            .accept_backend_job_result("resource-workspace", &worker, &submission, RESOURCE_JOB_NOW)
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.job.result, Some(submission.result));
        assert!(
            store
                .reserve_backend_job_retry("resource-workspace", &request.job_id, RESOURCE_JOB_NOW)
                .is_err(),
            "converged intent cannot be reopened or exceed its bounded attempts"
        );
    }

    #[tokio::test]
    async fn backend_job_empty_batch_surface_refresh_locks_subject_and_defers_candidates() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed_resource_job_workspace(&store).await;
        for surface_state in ["ungenerated", "stale", "failed"] {
            let subject = format!("subject-{surface_state}");
            let mut refresh = resource_job_request(
                &format!("surface-{surface_state}"),
                &subject,
                "surface-generation",
            );
            refresh
                .grants
                .subjektiv_consolidation
                .as_mut()
                .unwrap()
                .candidate_ids
                .clear();
            refresh.input = serde_json::json!({"subject_id": subject, "candidate_ids": [], "surface_state": surface_state});
            refresh.instruction =
                "Regenerate only the Subject surface; this batch grants no candidate access."
                    .into();
            let first = store
                .reserve_backend_job("resource-workspace", &refresh, RESOURCE_JOB_NOW)
                .unwrap();
            assert_eq!(first.job.request, refresh);
            assert!(
                store
                    .reserve_backend_job("resource-workspace", &refresh, RESOURCE_JOB_NOW)
                    .unwrap()
                    .replayed
            );
            let worker = bind_resource_job_worker(
                &store,
                &first,
                &format!("surface-worker-{surface_state}"),
            );
            let active = store
                .get_active_backend_job_for_worker("resource-workspace", &worker)
                .unwrap()
                .unwrap();
            let grant = active
                .request
                .grants
                .subjektiv_consolidation
                .as_ref()
                .unwrap();
            assert_eq!(grant.subject_id, subject);
            assert!(
                grant.candidate_ids.is_empty(),
                "surface-only Job grants no candidate capability"
            );
            assert!(
                active
                    .request
                    .worker_input(&first.attempt.attempt_id)
                    .unwrap()
                    .contains("Regenerate only the Subject surface")
            );
            assert_eq!(
                store
                    .find_active_backend_job_for_resource(
                        "resource-workspace",
                        &refresh.resource_key().unwrap()
                    )
                    .unwrap()
                    .unwrap()
                    .request,
                refresh
            );
            let followup = resource_job_request(
                &format!("candidates-{surface_state}"),
                &subject,
                "new-candidate",
            );
            let reused = store
                .reserve_backend_job("resource-workspace", &followup, RESOURCE_JOB_NOW)
                .unwrap();
            assert!(reused.resource_reused && !reused.replayed);
            assert_eq!(
                reused.job.request, refresh,
                "later candidates must not expand surface-only authority"
            );
            store
                .accept_backend_job_result(
                    "resource-workspace",
                    &worker,
                    &BackendJobResultSubmission {
                        job_id: refresh.job_id.clone(),
                        attempt_id: first.attempt.attempt_id.clone(),
                        input_digest: refresh.input_digest().unwrap(),
                        result: serde_json::json!({"surface": {"availability": "available"}}),
                    },
                    RESOURCE_JOB_NOW,
                )
                .unwrap();
            assert!(
                store
                    .reserve_backend_job("resource-workspace", &followup, RESOURCE_JOB_NOW)
                    .unwrap()
                    .resource_reused,
                "completed surface refresh still fences the subject until Worker cleanup"
            );
            finish_resource_job_cleanup(&store, &first);
            let next = store
                .reserve_backend_job("resource-workspace", &followup, RESOURCE_JOB_NOW)
                .unwrap();
            assert!(!next.resource_reused);
            assert_eq!(next.job.request, followup);
            assert_eq!(
                store
                    .get_backend_job("resource-workspace", &refresh.job_id)
                    .unwrap()
                    .unwrap()
                    .request,
                refresh
            );
        }
    }

    #[tokio::test]
    async fn backend_job_completed_resource_releases_only_after_worker_cleanup() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        seed_resource_job_workspace(&store).await;
        let request = resource_job_request("completed", "subject-a", "candidate-1");
        let first = store
            .reserve_backend_job("resource-workspace", &request, RESOURCE_JOB_NOW)
            .unwrap();
        let worker = bind_resource_job_worker(&store, &first, "completed-worker");
        store
            .accept_backend_job_result(
                "resource-workspace",
                &worker,
                &BackendJobResultSubmission {
                    job_id: request.job_id.clone(),
                    attempt_id: first.attempt.attempt_id.clone(),
                    input_digest: request.input_digest().unwrap(),
                    result: serde_json::json!({"done": true}),
                },
                RESOURCE_JOB_NOW,
            )
            .unwrap();
        let followup = resource_job_request("new-candidates", "subject-a", "candidate-2");
        assert!(
            store
                .reserve_backend_job("resource-workspace", &followup, RESOURCE_JOB_NOW)
                .unwrap()
                .resource_reused
        );
        finish_resource_job_cleanup(&store, &first);
        assert!(
            store
                .find_active_backend_job_for_resource(
                    "resource-workspace",
                    &request.resource_key().unwrap()
                )
                .unwrap()
                .is_none()
        );
        let next = store
            .reserve_backend_job("resource-workspace", &followup, RESOURCE_JOB_NOW)
            .unwrap();
        assert!(!next.resource_reused);
        assert_eq!(next.job.request, followup);
        assert_eq!(
            store
                .get_backend_job("resource-workspace", &request.job_id)
                .unwrap()
                .unwrap()
                .request,
            request
        );
    }

    #[tokio::test]
    async fn backend_jobs_fence_results_project_ownership_and_bound_retries() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        let workspace_id = "workspace-job";
        store
            .upsert_account(&AccountRecord {
                account_id: "owner-job".to_string(),
                kind: "user".to_string(),
                handle: "job-owner".to_string(),
                display_name: "Job Owner".to_string(),
                created_at: "2026-09-01T00:00:00Z".to_string(),
                updated_at: "2026-09-01T00:00:00Z".to_string(),
            })
            .unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: workspace_id.to_string(),
                owner_account_id: "owner-job".to_string(),
                display_name: "Job Workspace".to_string(),
                state: "active".to_string(),
                created_at: "2026-09-01T00:00:00Z".to_string(),
                updated_at: "2026-09-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        let source = RuntimeWorkerRef::new("embedded-worker-runtime", "source");
        let worker = RuntimeWorkerRef::new("embedded-worker-runtime", "job-worker");
        let retry_worker =
            RuntimeWorkerRef::new("embedded-worker-runtime", WorkerId::now_v7().to_string());
        let worker_record = |worker: RuntimeWorkerRef, display_name: &str| WorkerRegistryRecord {
            workspace_id: workspace_id.to_string(),
            worker,
            display_name: display_name.to_string(),
            profile: Some("builtin:backend-job".to_string()),
            retention_state: "normal".to_string(),
            transcript_ref: None,
            session_ref: None,
            summary_ref: None,
            diagnostics_ref: None,
            created_at: "2026-09-01T00:00:00Z".to_string(),
            updated_at: "2026-09-01T00:00:00Z".to_string(),
        };
        store
            .upsert_worker_registry(&worker_record(source.clone(), "Source Worker"))
            .unwrap();
        store
            .upsert_worker_registry(&worker_record(worker.clone(), "Job Worker"))
            .unwrap();
        store
            .upsert_worker_registry(&worker_record(retry_worker.clone(), "Retry Worker"))
            .unwrap();
        store
            .upsert_account(&AccountRecord {
                account_id: "owner-other".to_string(),
                kind: "user".to_string(),
                handle: "other-owner".to_string(),
                display_name: "Other Owner".to_string(),
                created_at: "2026-09-01T00:00:00Z".to_string(),
                updated_at: "2026-09-01T00:00:00Z".to_string(),
            })
            .unwrap();
        store
            .upsert_workspace(&WorkspaceRecord {
                workspace_id: "workspace-other".to_string(),
                owner_account_id: "owner-other".to_string(),
                display_name: "Other Workspace".to_string(),
                state: "active".to_string(),
                created_at: "2026-09-01T00:00:00Z".to_string(),
                updated_at: "2026-09-01T00:00:00Z".to_string(),
            })
            .await
            .unwrap();
        let cross_workspace_target =
            RuntimeWorkerRef::new("embedded-worker-runtime", "cross-workspace-target");
        let mut cross_workspace_record =
            worker_record(cross_workspace_target.clone(), "Cross Workspace Target");
        cross_workspace_record.workspace_id = "workspace-other".to_string();
        store
            .upsert_worker_registry(&cross_workspace_record)
            .unwrap();
        let request = BackendJobRequest {
            job_id: "check:T-1:r1".to_string(),
            purpose: "ticket_item_check".to_string(),
            input_ref: "ticket://T-1/contents/content-1".to_string(),
            input: serde_json::json!({"title": "check"}),
            instruction: "Check the immutable input.".to_string(),
            profile: "builtin:backend-job".to_string(),
            grants: Default::default(),
            serialization_key: None,
            source_worker: Some(source.clone()),
            notification_target: Some(source.clone()),
            limits: crate::backend_job::BackendJobLimits {
                max_attempts: 2,
                ..Default::default()
            },
        };

        let mut cross_workspace_notification = request.clone();
        cross_workspace_notification.job_id = "cross-workspace-notification".to_string();
        cross_workspace_notification.notification_target = Some(cross_workspace_target);
        assert!(
            store
                .reserve_backend_job(
                    workspace_id,
                    &cross_workspace_notification,
                    "2026-09-01T00:00:00Z",
                )
                .is_err(),
            "notification intent must not target a Worker from another Workspace"
        );
        assert!(
            store
                .accept_backend_job_result(
                    "workspace-other",
                    &worker,
                    &BackendJobResultSubmission {
                        job_id: request.job_id.clone(),
                        attempt_id: attempt_id(&request.job_id, 1),
                        input_digest: request.input_digest().unwrap(),
                        result: serde_json::json!({"cross_workspace": true}),
                    },
                    "2026-09-01T00:00:00Z",
                )
                .is_err(),
            "result acceptance must be scoped to the Job Workspace"
        );

        let first = store
            .reserve_backend_job(workspace_id, &request, "2026-09-01T00:00:00Z")
            .unwrap();
        let replay = store
            .reserve_backend_job(workspace_id, &request, "2026-09-01T00:00:01Z")
            .unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.attempt.attempt_id, first.attempt.attempt_id);
        let (_, claimed) = store
            .claim_backend_job_attempt_dispatch(
                workspace_id,
                &request.job_id,
                &first.attempt.attempt_id,
                "2026-09-01T00:00:02Z",
            )
            .unwrap();
        assert!(claimed);
        store
            .bind_backend_job_attempt_worker(
                workspace_id,
                &request.job_id,
                &first.attempt.attempt_id,
                &worker,
                None,
                "2026-09-01T00:00:02Z",
            )
            .unwrap();
        let submission = BackendJobResultSubmission {
            job_id: request.job_id.clone(),
            attempt_id: first.attempt.attempt_id.clone(),
            input_digest: request.input_digest().unwrap(),
            result: serde_json::json!({"valid": true}),
        };
        assert!(
            store
                .accept_backend_job_result(
                    workspace_id,
                    &worker,
                    &submission,
                    "2026-09-01T00:00:02Z",
                )
                .is_err(),
            "Worker identity without Runtime run evidence must not accept a result"
        );
        store
            .bind_backend_job_attempt_runtime_run(
                workspace_id,
                &request.job_id,
                &first.attempt.attempt_id,
                &worker,
                "runtime-run-1",
                "2026-09-01T00:00:02Z",
            )
            .unwrap();
        assert!(
            store
                .bind_backend_job_attempt_runtime_run(
                    workspace_id,
                    &request.job_id,
                    &first.attempt.attempt_id,
                    &worker,
                    "runtime-run-2",
                    "2026-09-01T00:00:02Z",
                )
                .is_err()
        );
        assert_eq!(
            store
                .worker_registry_projection(workspace_id, &worker)
                .unwrap()
                .unwrap()
                .job,
            Some(BackendJobWorkerBinding {
                job_id: request.job_id.clone(),
                attempt_id: first.attempt.attempt_id.clone(),
                purpose: request.purpose.clone(),
            })
        );
        assert!(
            store
                .accept_backend_job_result(
                    workspace_id,
                    &RuntimeWorkerRef::new("embedded-worker-runtime", "wrong"),
                    &submission,
                    "2026-09-01T00:00:03Z",
                )
                .is_err()
        );
        let accepted = store
            .accept_backend_job_result(workspace_id, &worker, &submission, "2026-09-01T00:00:03Z")
            .unwrap();
        assert_eq!(accepted.job.state, BackendJobState::Finalizing);
        assert!(
            store
                .accept_backend_job_result(
                    workspace_id,
                    &worker,
                    &submission,
                    "2026-09-01T00:00:04Z",
                )
                .unwrap()
                .replayed
        );
        assert!(
            store
                .accept_backend_job_result(
                    workspace_id,
                    &worker,
                    &BackendJobResultSubmission {
                        result: serde_json::json!({"valid": false}),
                        ..submission.clone()
                    },
                    "2026-09-01T00:00:04Z",
                )
                .is_err()
        );

        // Notification replay and transport recovery use the common ledger;
        // see job_notification_current_result_replay_and_delivery_need_no_legacy_tables.
        assert_eq!(
            store
                .get_backend_job(workspace_id, &request.job_id)
                .unwrap()
                .unwrap()
                .state,
            BackendJobState::Finalizing
        );
        assert!(
            !store
                .delete_worker_registry(workspace_id, &worker)
                .unwrap()
                .changes
                .is_empty(),
            "Job result retention must not prevent canonical Worker removal"
        );
        assert_eq!(
            store
                .get_backend_job(workspace_id, &request.job_id)
                .unwrap()
                .unwrap()
                .result,
            Some(serde_json::json!({"valid": true})),
            "Worker removal must not discard the durable Job result"
        );

        // Dispatch admission is a transactional claim: concurrent claimers may
        // leave durable work queued, but they cannot exceed the configured cap.
        let queued = (0..6)
            .map(|index| {
                let mut queued_request = request.clone();
                queued_request.job_id = format!("concurrent-claim-{index}");
                queued_request.source_worker = None;
                queued_request.notification_target = None;
                queued_request.limits.max_concurrent_jobs = 4;
                store
                    .reserve_backend_job(
                        workspace_id,
                        &queued_request,
                        &format!("2026-09-01T00:00:{:02}Z", 20 + index),
                    )
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let barrier = Arc::new(std::sync::Barrier::new(queued.len()));
        let claims = std::thread::scope(|scope| {
            let handles = queued
                .iter()
                .map(|reservation| {
                    let store = store.clone();
                    let job_id = reservation.job.request.job_id.clone();
                    let attempt_id = reservation.attempt.attempt_id.clone();
                    let barrier = barrier.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        store
                            .claim_backend_job_attempt_dispatch(
                                workspace_id,
                                &job_id,
                                &attempt_id,
                                "2026-09-01T00:00:30Z",
                            )
                            .unwrap()
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(claims.iter().filter(|(_, claimed)| *claimed).count(), 4);
        assert_eq!(
            claims
                .iter()
                .filter(|(reservation, _)| {
                    reservation.attempt.state == BackendJobAttemptState::Dispatching
                })
                .count(),
            4
        );
        assert_eq!(
            store
                .list_reserved_backend_job_attempts(workspace_id, 10)
                .unwrap()
                .len(),
            2
        );
        for reservation in claims
            .iter()
            .filter(|(_, claimed)| *claimed)
            .map(|(reservation, _)| reservation)
        {
            store
                .finish_backend_job_attempt(
                    workspace_id,
                    &reservation.job.request.job_id,
                    &reservation.attempt.attempt_id,
                    BackendJobAttemptState::Failed,
                    "test_cleanup",
                    "release test dispatch slot",
                    "2026-09-01T00:00:31Z",
                )
                .unwrap();
        }

        let mut retry_request = request;
        retry_request.job_id = "bounded-retry".to_string();
        retry_request.notification_target = None;
        let failed = store
            .reserve_backend_job(workspace_id, &retry_request, "2026-09-01T00:01:00Z")
            .unwrap();
        let (_, claimed) = store
            .claim_backend_job_attempt_dispatch(
                workspace_id,
                &retry_request.job_id,
                &failed.attempt.attempt_id,
                "2026-09-01T00:01:01Z",
            )
            .unwrap();
        assert!(claimed);
        store
            .bind_backend_job_attempt_worker(
                workspace_id,
                &retry_request.job_id,
                &failed.attempt.attempt_id,
                &retry_worker,
                Some("retry-run"),
                "2026-09-01T00:01:01Z",
            )
            .unwrap();
        store
            .finish_backend_job_attempt(
                workspace_id,
                &retry_request.job_id,
                &failed.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "timeout",
                "deadline exceeded",
                "2026-09-01T00:01:02Z",
            )
            .unwrap();
        assert!(
            store
                .accept_backend_job_result(
                    workspace_id,
                    &retry_worker,
                    &BackendJobResultSubmission {
                        job_id: retry_request.job_id.clone(),
                        attempt_id: failed.attempt.attempt_id.clone(),
                        input_digest: retry_request.input_digest().unwrap(),
                        result: serde_json::json!({"late": true}),
                    },
                    "2026-09-01T00:01:03Z",
                )
                .is_err()
        );
        assert!(
            store
                .reserve_backend_job_retry(
                    workspace_id,
                    &retry_request.job_id,
                    "2026-09-01T00:01:04Z"
                )
                .is_err(),
            "failed attempt cannot retry before canonical Worker cleanup"
        );
        let (executing, claimed) = store
            .claim_backend_job_worker_cleanup(
                workspace_id,
                &retry_request.job_id,
                &failed.attempt.attempt_id,
                "2026-09-01T00:01:04Z",
            )
            .unwrap();
        assert!(claimed);
        backend_job_finalizing::record_fixture_fence(&store, workspace_id, &executing);
        store
            .finish_backend_job_worker_cleanup(
                workspace_id,
                &retry_request.job_id,
                &failed.attempt.attempt_id,
                BackendJobWorkerCleanupState::Completed,
                None,
                None,
                "2026-09-01T00:01:04Z",
            )
            .unwrap();
        store
            .finalize_backend_job(workspace_id, &retry_request.job_id, "2026-09-01T00:01:04Z")
            .unwrap();
        let second = store
            .reserve_backend_job_retry(workspace_id, &retry_request.job_id, "2026-09-01T00:01:04Z")
            .unwrap();
        assert_eq!(second.attempt.attempt, 2);
        store
            .record_backend_job_reconciliation(
                workspace_id,
                &second.attempt,
                "worker_unavailable",
                "worker acceptance must be reconciled",
                "reconcile_saved_acceptance",
                "2026-09-01T00:01:05Z",
            )
            .unwrap();
        assert!(
            store
                .reserve_backend_job_retry(
                    workspace_id,
                    &retry_request.job_id,
                    "2026-09-01T00:01:06Z",
                )
                .is_err()
        );
    }
}

#[cfg(test)]
mod recording_discard_tests {
    // Production SQLite admission paths; removal approval is a persisted-row
    // fixture. Runtime effects and native Feature admission are outside this suite.
    use super::*;
    use session_store::capture::RecordingPosition;

    const NOW: &str = "2026-11-04T00:00:00Z";

    fn setup(path: &std::path::Path) -> SqliteWorkspaceStore {
        let store = SqliteWorkspaceStore::open_for_test(path).unwrap();
        store.with_conn(|connection| {
            connection.execute_batch(
                "INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at)
                 VALUES('owner','user','owner','Owner','t','t');
                 INSERT INTO workspaces(workspace_id,owner_account_id,display_name,state,created_at,updated_at)
                 VALUES('w','owner','Workspace','active','t','t');",
            )?;
            connection.execute(
                "INSERT INTO worker_removal_operations(operation_id,plan_id,input_fingerprint,
                 workspace_id,runtime_id,worker_id,worker_updated_at,policy_id,policy_digest,
                 session_disposition,metadata_disposition,archive_retention_kind,diagnostics_disposition,
                 blockers_json,state,reason,created_at,updated_at,journal_removal_json)
                 VALUES('op','plan','fp','w','r','body','observed','policy','digest',
                 'archive','tombstone','forever','purge','[]','executing','cleanup','t','t',?1)",
                [serde_json::json!({
                    "binding": {"subject_id":"subject", "writer_session_id":"session",
                        "writer_binding_id":"binding", "database":{
                            "scope":"workspace", "feature":"subjektiv", "physical":"physical"}},
                    "phase":"recording", "cause":null, "members":[], "retained_recording":null
                }).to_string()],
            )?;
            Ok(())
        }).unwrap();
        store
    }

    fn approve(store: &SqliteWorkspaceStore) {
        store.with_conn(|connection| {
            connection.execute(
                "UPDATE worker_removal_operations SET journal_removal_json=
                 json_set(journal_removal_json,'$.discard_unrecorded',json('true')) WHERE operation_id='op'",
                [],
            )?;
            Ok(())
        }).unwrap();
    }

    fn scope() -> BackendJobRecordingScope {
        BackendJobRecordingScope {
            subject_id: "subject".into(),
            session_id: "session".into(),
            worker: RuntimeWorkerRef::new("r", "body"),
            binding_id: "binding".into(),
            database: feature_storage::DatabaseIdentity {
                scope: "workspace".into(),
                feature: "subjektiv".into(),
                physical: "physical".into(),
            },
            start: RecordingPosition::default(),
            end: RecordingPosition::default(),
        }
    }

    fn request(id: &str) -> BackendJobRequest {
        serde_json::from_value(serde_json::json!({
            "job_id":id,"purpose":"recording","input_ref":"saved:recording",
            "input":{},"instruction":"Record saved input","profile":"builtin:backend-job"
        }))
        .unwrap()
    }

    fn finite(
        store: &SqliteWorkspaceStore,
        id: &str,
        scope: &BackendJobRecordingScope,
    ) -> Result<backend_job_recording_input::BackendJobRecordingReservation> {
        let mut request = request(id);
        request.input = scope.request_input(&[])?;
        store.reserve_backend_job_recording_input("w", &request, scope, &[], NOW)
    }

    fn assert_fenced<T>(result: Result<T>) {
        match result {
            Err(Error::WorkspacePermissionDenied(message)) => {
                assert!(message.starts_with("recording_discard_approved:"));
            }
            _ => panic!("expected the persisted recording discard fence"),
        }
    }

    fn journal(id: &str) -> BackendJobRequest {
        let mut request = request(id);
        request.source_worker = Some(RuntimeWorkerRef::new("r", "body"));
        request.grants = serde_json::from_value(serde_json::json!({"subjektiv_journal":{
            "binding_id":"binding","subject_id":"subject","session_id":"session","journal_id":"journal",
            "selected_ranges":[{"source":{"session_id":"session","pointer":{
                "segment_id":"019a4ea8-0000-7000-8000-000000000001","entry_ref":"E1"},
                "order":0,"content_sha256":"2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
                "total_bytes":5},"bytes":{"start":0,"end":5}}]
        }})).unwrap();
        request.serialization_key = Some(crate::backend_job::journal_serialization_key("journal"));
        request
    }

    #[test]
    fn discard_approval_is_exact_body_scoped_after_release_completion_and_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("approval.db");
        let store = setup(&path);
        let worker = RuntimeWorkerRef::new("r", "body");
        let approved = |store: &SqliteWorkspaceStore,
                        workspace,
                        subject,
                        worker: &RuntimeWorkerRef,
                        binding| {
            store
                .with_conn(|connection| {
                    recording_body_discard_approved(connection, workspace, subject, worker, binding)
                })
                .unwrap()
        };
        assert!(!approved(&store, "w", "subject", &worker, "binding"));
        approve(&store);
        for (state, phase) in [
            ("executing", "recording"),
            ("failed", "released"),
            ("succeeded", "completed"),
        ] {
            store
                .with_conn(|connection| {
                    connection.execute(
                        "UPDATE worker_removal_operations SET state=?1,journal_removal_json=
                     json_set(journal_removal_json,'$.phase',?2) WHERE operation_id='op'",
                        params![state, phase],
                    )?;
                    Ok(())
                })
                .unwrap();
            assert!(approved(&store, "w", "subject", &worker, "binding"));
        }
        drop(store);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert!(approved(&store, "w", "subject", &worker, "binding"));
        for (workspace, subject, worker, binding) in [
            ("other", "subject", worker.clone(), "binding"),
            ("w", "other", worker.clone(), "binding"),
            (
                "w",
                "subject",
                RuntimeWorkerRef::new("other", "body"),
                "binding",
            ),
            (
                "w",
                "subject",
                RuntimeWorkerRef::new("r", "successor"),
                "binding",
            ),
            ("w", "subject", worker, "successor-binding"),
        ] {
            assert!(!approved(&store, workspace, subject, &worker, binding));
        }
    }

    #[test]
    fn approved_body_cannot_admit_finite_input_retry_or_dispatch_but_can_settle() {
        let temp = tempfile::tempdir().unwrap();
        let store = setup(&temp.path().join("admission.db"));
        finite(&store, "host", &scope()).unwrap();
        let failed = store
            .reserve_backend_job("w", &journal("failed"), NOW)
            .unwrap();
        store
            .finish_backend_job_attempt(
                "w",
                "failed",
                &failed.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "fixture_rejected",
                "No Worker allocated",
                NOW,
            )
            .unwrap();
        let original_failure = store.get_backend_job("w", "failed").unwrap().unwrap();
        let reserved = store
            .reserve_backend_job("w", &journal("reserved"), NOW)
            .unwrap();
        approve(&store);
        assert_fenced(finite(&store, "host", &scope()));
        assert_fenced(finite(&store, "new-host", &scope()));
        let mut other_session = scope();
        other_session.session_id = "other-session".into();
        assert_fenced(finite(&store, "other-session-host", &other_session));
        assert_fenced(store.get_backend_job_recording_chunks("w", "host", 0, 1));
        assert_fenced(store.set_backend_job_recording_child("w", "host", None, None));
        assert_fenced(store.reserve_backend_job("w", &journal("new-child"), NOW));
        assert_fenced(store.reserve_backend_job_retry("w", "failed", NOW));
        assert_fenced(store.claim_backend_job_attempt_dispatch(
            "w",
            "reserved",
            &reserved.attempt.attempt_id,
            NOW,
        ));
        assert_eq!(
            store.get_backend_job("w", "failed").unwrap().unwrap(),
            original_failure
        );
        assert_eq!(
            store
                .get_backend_job_attempt("w", "reserved", &reserved.attempt.attempt_id)
                .unwrap()
                .unwrap(),
            reserved.attempt
        );
        // Allocation-precluded failure and the Host's terminal failure remain
        // writable after approval; neither fabricates recording completion.
        store
            .finish_backend_job_attempt(
                "w",
                "reserved",
                &reserved.attempt.attempt_id,
                BackendJobAttemptState::Failed,
                "discard_approved",
                "No Worker allocated",
                NOW,
            )
            .unwrap();
        store
            .finish_backend_job_recording(
                "w",
                "host",
                &BackendJobRecordingOutcome::Failed {
                    category: "recording_discard_approved".into(),
                    detail: "Original input retained".into(),
                },
                NOW,
            )
            .unwrap();
        let mut successor = scope();
        successor.worker.worker_id = "successor".into();
        successor.binding_id = "successor-binding".into();
        finite(&store, "successor-host", &successor).unwrap();
    }
}

/// Discard approval fences the producer lifetime permanently, including after
/// removal completion. Session, Job and removal progress are not admission keys.
/// Callers admitting effects must retain this connection's writer reservation.
pub(crate) fn recording_body_discard_approved(
    connection: &Connection,
    workspace: &str,
    subject: &str,
    source_worker: &RuntimeWorkerRef,
    binding: &str,
) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM worker_removal_operations
         WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3
           AND json_extract(journal_removal_json,'$.binding.subject_id')=?4
           AND json_extract(journal_removal_json,'$.binding.writer_binding_id')=?5
           AND json_type(journal_removal_json,'$.discard_unrecorded')='true')",
        params![
            workspace,
            source_worker.runtime_id,
            source_worker.worker_id,
            subject,
            binding
        ],
        |row| row.get(0),
    )?)
}

pub(crate) fn require_recording_body_admission(
    connection: &Connection,
    workspace: &str,
    subject: &str,
    source_worker: &RuntimeWorkerRef,
    binding: &str,
) -> Result<()> {
    if recording_body_discard_approved(connection, workspace, subject, source_worker, binding)? {
        return Err(Error::WorkspacePermissionDenied(
            "recording_discard_approved: source body recording admission permanently fenced".into(),
        ));
    }
    Ok(())
}

pub(crate) fn require_journal_job_recording_admission(
    connection: &Connection,
    workspace: &str,
    request: &BackendJobRequest,
) -> Result<()> {
    if let Some(grant) = &request.grants.subjektiv_journal {
        let worker = request.source_worker.as_ref().ok_or_else(|| {
            Error::WorkspacePermissionDenied("Journal Job source provenance is missing".into())
        })?;
        require_recording_body_admission(
            connection,
            workspace,
            &grant.subject_id,
            worker,
            &grant.binding_id,
        )?;
    }
    Ok(())
}

pub(crate) fn reserve_backend_job_in_transaction(
    tx: &Connection,
    workspace_id: &str,
    request: &BackendJobRequest,
    now: &str,
) -> Result<BackendJobReservation> {
    request.validate()?;
    let fingerprint = request.fingerprint()?;
    let request_json = serde_json::to_string(request)
        .map_err(|error| Error::InvalidInput(format!("serialize Backend Job request: {error}")))?;
    let deadline = backend_job_deadline(now, request.limits.timeout_seconds)?;
    require_journal_job_recording_admission(tx, workspace_id, request)?;
    subject_deletion_store::require_job_admission(&tx, workspace_id, request)?;
    if let Some(job) = read_backend_job(&tx, workspace_id, &request.job_id)? {
        if job.intent_fingerprint != fingerprint {
            return Err(Error::InvalidInput(format!(
                "Backend Job id `{}` was reused with different intent",
                request.job_id
            )));
        }
        let attempt_id = attempt_id(&request.job_id, job.current_attempt);
        let attempt = read_backend_job_attempt(&tx, workspace_id, &request.job_id, &attempt_id)?
            .ok_or_else(|| Error::Store("Backend Job current attempt is missing".to_string()))?;
        return Ok(BackendJobReservation {
            job,
            attempt,
            replayed: true,
            resource_reused: false,
        });
    }
    if let Some(key) = request.resource_key()
        && let Some(job) = read_active_backend_job_for_resource(&tx, workspace_id, &key)?
    {
        let id = attempt_id(&job.request.job_id, job.current_attempt);
        require_journal_job_recording_admission(tx, workspace_id, &job.request)?;
        let attempt = read_backend_job_attempt(&tx, workspace_id, &job.request.job_id, &id)?
            .ok_or_else(|| Error::Store("active Backend Job current attempt is missing".into()))?;
        return Ok(BackendJobReservation {
            job,
            attempt,
            replayed: false,
            resource_reused: true,
        });
    }
    for (role, worker) in [
        ("source", request.source_worker.as_ref()),
        ("notification target", request.notification_target.as_ref()),
    ] {
        if let Some(worker) = worker
            && !worker_registry_identity_exists(&tx, workspace_id, worker)?
        {
            let retained_source = if role == "source" {
                if let Some(grant) = &request.grants.subjektiv_journal {
                    tx.query_row(
                                "SELECT EXISTS(SELECT 1 FROM backend_job_recording_inputs i JOIN backend_jobs j USING(workspace_id,job_id)
                                 WHERE i.workspace_id=?1 AND j.state='pending' AND j.input_disposition='available'
                                   AND json_extract(i.scope_json,'$.worker.runtime_id')=?2
                                   AND json_extract(i.scope_json,'$.worker.worker_id')=?3
                                   AND json_extract(i.scope_json,'$.subject_id')=?4
                                   AND json_extract(i.scope_json,'$.session_id')=?5
                                   AND json_extract(i.scope_json,'$.binding_id')=?6)",
                                params![workspace_id,worker.runtime_id,worker.worker_id,grant.subject_id,grant.session_id,grant.binding_id],
                                |row| row.get::<_,bool>(0),
                            )?
                } else {
                    false
                }
            } else {
                false
            };
            if !retained_source {
                return Err(Error::InvalidInput(format!(
                    "Backend Job {role} Worker does not belong to this Workspace"
                )));
            }
        }
    }
    let current_attempt = 1_u8;
    let attempt_id = attempt_id(&request.job_id, current_attempt);
    tx.execute(
                "INSERT INTO backend_jobs (workspace_id, job_id, purpose, input_digest, input_ref, request_json, intent_fingerprint, state, current_attempt, created_at, updated_at, resource_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9, ?9, ?10)",
                params![workspace_id, request.job_id, request.purpose, request.input_digest()?, request.input_ref, request_json, fingerprint, current_attempt as i64, now, request.resource_key()],
            )?;
    tx.execute(
                "INSERT INTO backend_job_attempts (workspace_id, job_id, attempt_id, attempt, input_digest, state, deadline_at, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, 'reserved', ?6, ?7, ?7)",
                params![workspace_id, request.job_id, attempt_id, current_attempt as i64, request.input_digest()?, deadline, now],
            )?;
    let job = read_backend_job(&tx, workspace_id, &request.job_id)?
        .ok_or_else(|| Error::Store("reserved Backend Job is missing".to_string()))?;
    let attempt = read_backend_job_attempt(&tx, workspace_id, &request.job_id, &attempt_id)?
        .ok_or_else(|| Error::Store("reserved Backend Job attempt is missing".to_string()))?;
    Ok(BackendJobReservation {
        job,
        attempt,
        replayed: false,
        resource_reused: false,
    })
}
