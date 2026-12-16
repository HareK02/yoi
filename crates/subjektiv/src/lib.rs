#![doc = include_str!("../README.md")]

pub mod api;
pub mod chat;
pub mod deletion;
pub mod effect_admission;
pub mod job;
pub use deletion::{DeletionSubjectJob, SubjectDeletion};
mod job_migration;
pub mod journal;
pub mod permissions;
pub use permissions::{CanonicalPermissionSource, DatabaseIdentity};
mod schema;
mod subject_creation;
mod surface_failure;

use std::collections::HashSet;

use chrono::{SecondsFormat, Utc};
use memory::extract::{CandidateKind, STAGING_SCHEMA_VERSION, StagingEvidence, StagingRecord};
use memory::schema::{SourceEvidenceRef, SourceRef};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use feature_storage::{
    FeatureDatabase, FeatureMigration, FeatureRegistration, FeatureStorageError, RegisteredFeature,
    ScopedFeatureStorage,
};

pub const SUBJEKTIV_SCHEMA_VERSION: u32 = 1;
pub const SUBJEKTIV_FEATURE_ID: &str = "subjektiv";
pub const SUBJECT_WORKER_SINGLETON_PREFIX: &str = "subjektiv:";
pub const MAX_STAGING_ANCHORS: usize = 10;
/// Maximum UTF-8 size of the user-managed Subject behavior document.
pub const MAX_SUBJECT_BEHAVIOR_BYTES: usize = server_api::SUBJEKTIV_MAX_BEHAVIOR_BYTES;
/// Deterministic surface-generation policy. Input estimates use the repository's
/// provider-independent UTF-8 byte estimate (`ceil(bytes / 4)`). The material
/// payload is capped below the whole-input budget to reserve room for the fixed
/// prompt and JSON framing.
pub const SURFACE_BODY_TOKEN_BUDGET: usize = 1_024;
pub const SURFACE_INPUT_TOKEN_BUDGET: usize = 12_000;
pub const SURFACE_MATERIAL_TOKEN_BUDGET: usize = 10_000;
pub const SURFACE_PER_KIND_LIMIT: usize = 8;
pub const SURFACE_TOTAL_MATERIAL_LIMIT: usize = 24;

pub type Result<T> = std::result::Result<T, SubjektivError>;

#[derive(Debug, thiserror::Error)]
pub enum SubjektivError {
    #[error(transparent)]
    Storage(#[from] FeatureStorageError),
    #[error("invalid subjektiv record: {0}")]
    InvalidRecord(String),
    #[error("subject `{0}` was not found in this Workspace")]
    SubjectNotFound(String),
    #[error("Subject creation request `{0}` was reused with different input")]
    SubjectCreationConflict(String),
    #[error("Subject deletion request `{0}` conflicts with a saved deletion")]
    SubjectDeletionConflict(String),
    #[error("subject `{0}` is legacy-retired")]
    SubjectRetired(String),
    #[error("the selected Worker Profile does not enable subjektiv")]
    ProfileDisabled,
    #[error("staging candidate `{0}` was not found for this subject")]
    CandidateNotFound(String),
    #[error("staging candidate `{0}` already exists with different content")]
    CandidateConflict(String),
    #[error("staging candidate `{0}` is already resolved")]
    CandidateResolved(String),
    #[error("candidate decision request `{0}` was already used with different input")]
    DecisionRequestConflict(String),
    #[error(
        "session `{session_id}` is already attributed to subject `{existing_subject_id}` and cannot be attributed to `{requested_subject_id}`"
    )]
    SessionSubjectConflict {
        session_id: String,
        existing_subject_id: String,
        requested_subject_id: String,
    },
    #[error("session `{0}` already has different historical attribution")]
    SessionAttributionConflict(String),
    #[error("memory `{0}` was not found for this subject")]
    MemoryNotFound(String),
    #[error("memory `{memory_id}` change_id conflict: expected {expected}, current {actual}")]
    MemoryChangeConflict {
        memory_id: String,
        expected: String,
        actual: String,
    },
    #[error("subject `{subject_id}` behavior content changed")]
    SubjectBehaviorConflict { subject_id: String },
    #[error("subject `{0}` permission source changed")]
    SubjectPermissionsConflict(String),
    #[error("permission operation `{0}` was reused with different input")]
    PermissionOperationConflict(String),
    #[error("permission authority belongs to a different identity")]
    PermissionAuthorityConflict,
    #[error("authorization denied: {0}")]
    AuthorizationDenied(String),
    #[error("Worker execution grant binding conflicts for `{0}`")]
    WorkerExecutionGrantConflict(String),
    #[error("Subject `{subject_id}` has more than {limit} retained Worker execution grants")]
    WorkerExecutionGrantListOverflow { subject_id: String, limit: usize },
    #[error("surface generation conflict: {0}")]
    SurfaceGenerationConflict(String),
    #[error("memory `{memory_id}` cannot transition from {from:?} to {to:?}")]
    InvalidStateTransition {
        memory_id: String,
        from: MemoryState,
        to: MemoryState,
    },
    #[error("reference `{reference}` does not belong to subject `{subject_id}`")]
    SubjectScopeMismatch {
        subject_id: String,
        reference: String,
    },
    #[error("subjektiv JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl From<rusqlite::Error> for SubjektivError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(FeatureStorageError::from(error))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct SubjectRole(String);

impl SubjectRole {
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        validate_label("subject role", &value)?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for SubjectRole {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        SubjectRole::new(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectState {
    Active,
    /// Saved pre-deletion lifecycle state. The old `retired` spelling remains readable
    /// and serializable solely to preserve existing data; no retirement operation exists.
    #[serde(rename = "retired")]
    LegacyRetired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubjectRecord {
    pub schema_version: u32,
    pub id: String,
    pub role: SubjectRole,
    /// User-managed, host-injected behavior document. This is not Memory and
    /// Memory lifecycle operations must preserve it byte-for-byte.
    #[serde(default)]
    pub behavior_md: String,
    pub state: SubjectState,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectPage {
    pub items: Vec<SubjectRecord>,
    pub has_more: bool,
}

/// Backend-authorized launch material for one active subject. The singleton key
/// is derived by subjektiv and then acquired through Yoi's generic singleton path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedSubjectWorkerAttachment {
    pub singleton_key: String,
}

pub fn subject_worker_singleton_key(subject_id: &str) -> Result<String> {
    validate_label("subject id", subject_id)?;
    if subject_id.trim() != subject_id {
        return Err(SubjektivError::InvalidRecord(
            "subject id must not contain surrounding whitespace".to_string(),
        ));
    }
    Ok(format!("{SUBJECT_WORKER_SINGLETON_PREFIX}{subject_id}"))
}

/// Immutable historical attribution of a Session to its Subject/Worker, recorded by the Host.
/// Not a current Worker link or execution ownership. Never infer or repair attribution from candidate presence or bodies.
/// Session content stays in Session storage; this store saves only attribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubjectSessionAttribution {
    pub schema_version: u32,
    pub subject_id: String,
    pub runtime_id: String,
    pub worker_id: String,
    pub session_id: String,
    pub attributed_at: String,
}

impl SubjectSessionAttribution {
    pub fn new(
        subject_id: impl Into<String>,
        runtime_id: impl Into<String>,
        worker_id: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Result<Self> {
        let record = Self {
            schema_version: SUBJEKTIV_SCHEMA_VERSION,
            subject_id: subject_id.into(),
            runtime_id: runtime_id.into(),
            worker_id: worker_id.into(),
            session_id: session_id.into(),
            attributed_at: now(),
        };
        validate_session_attribution(&record)?;
        Ok(record)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectSessionAttributionPage {
    pub items: Vec<SubjectSessionAttribution>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeProposalIntent {
    Revise,
    Resolve,
    Retract,
    Reopen,
}

/// Host-owned metadata specifying how a staging candidate proposes to change existing Memory.
/// Checked against current scoped Memory at staging; registering the candidate does not itself change Memory.
/// Application rechecks the same Memory ID, expected change ID, intent, and reason,
/// never retargeting an old proposal to the latest change or inferring the target from claim text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeProposal {
    pub intent: ChangeProposalIntent,
    pub memory_id: String,
    pub expected_change_id: String,
    pub change_reason: String,
}

impl ChangeProposal {
    pub fn new(
        intent: ChangeProposalIntent,
        memory_id: impl Into<String>,
        expected_change_id: String,
        change_reason: impl Into<String>,
    ) -> Result<Self> {
        let proposal = Self {
            intent,
            memory_id: memory_id.into(),
            expected_change_id,
            change_reason: change_reason.into(),
        };
        validate_change_proposal_metadata(&proposal)?;
        Ok(proposal)
    }
}

impl<'de> Deserialize<'de> for ChangeProposal {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireProposal {
            intent: ChangeProposalIntent,
            memory_id: String,
            expected_change_id: String,
            change_reason: String,
        }

        let proposal = WireProposal::deserialize(deserializer)?;
        ChangeProposal::new(
            proposal.intent,
            proposal.memory_id,
            proposal.expected_change_id,
            proposal.change_reason,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// The existing extraction schema with only host-owned subject scope,
/// persistence time, and optional change proposal metadata added. Model input
/// still contains none of those fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubjectStagingRecord {
    pub schema_version: u32,
    pub id: String,
    pub subject_id: String,
    pub extract_run_id: String,
    pub source: SourceRef,
    pub kind: CandidateKind,
    pub claim: String,
    pub why_useful: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<StagingEvidence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<SourceEvidenceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_proposal: Option<ChangeProposal>,
    pub created_at: String,
}

impl SubjectStagingRecord {
    /// Attaches host-resolved subject scope and time to an existing v2 staging
    /// record without changing its taxonomy, evidence, or source anchors.
    pub fn attach(subject_id: impl Into<String>, record: StagingRecord) -> Self {
        Self::attach_at(subject_id, record, now())
    }

    fn attach_at(subject_id: impl Into<String>, record: StagingRecord, created_at: String) -> Self {
        Self {
            schema_version: record.schema_version,
            id: record.id,
            subject_id: subject_id.into(),
            extract_run_id: record.extract_run_id,
            source: record.source,
            kind: record.kind,
            claim: record.claim,
            why_useful: record.why_useful,
            staleness: record.staleness,
            evidence: record.evidence,
            source_refs: record.source_refs,
            change_proposal: None,
            created_at,
        }
    }

    /// Attaches host-owned change proposal metadata to this candidate.
    pub fn with_change_proposal(mut self, proposal: ChangeProposal) -> Result<Self> {
        validate_change_proposal_metadata(&proposal)?;
        self.change_proposal = Some(proposal);
        Ok(self)
    }

    /// Mutably attaches host-owned change proposal metadata to this candidate.
    pub fn attach_change_proposal(&mut self, proposal: ChangeProposal) -> Result<()> {
        validate_change_proposal_metadata(&proposal)?;
        self.change_proposal = Some(proposal);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Memory recall eligibility, not proof of truth or execution authority.
/// New Memory starts Active; Retracted is terminal.
pub enum MemoryState {
    /// Currently eligible for ordinary recall.
    Active,
    /// The question, condition, or applicability period has ended. A later change can restore Active.
    Resolved,
    /// Invalidated. A distinct experience after correction creates new Memory and may reference the old change through derivation.
    Retracted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryChangeRef {
    pub memory_id: String,
    pub change_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Immutable change record appended for each update to the same Memory.
/// Opaque change IDs and previous change IDs link history; neither ID magnitude nor timestamps imply order.
/// The current projection points to the history head. Candidate/derivation references also pin individual changes.
pub struct MemoryRecord {
    pub schema_version: u32,
    pub id: String,
    pub subject_id: String,
    pub change_id: String,
    pub previous_change_id: Option<String>,
    pub kind: CandidateKind,
    pub state: MemoryState,
    pub claim: String,
    pub body_md: String,
    pub why_useful: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staleness: Option<String>,
    #[serde(default)]
    pub source_candidate_ids: Vec<String>,
    #[serde(default)]
    pub derived_from: Vec<MemoryChangeRef>,
    pub change_reason: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryDraft {
    pub kind: CandidateKind,
    pub state: MemoryState,
    pub claim: String,
    pub body_md: String,
    pub why_useful: String,
    pub staleness: Option<String>,
    pub source_candidate_ids: Vec<String>,
    pub derived_from: Vec<MemoryChangeRef>,
    pub change_reason: String,
}

impl MemoryDraft {
    pub fn active(
        kind: CandidateKind,
        claim: impl Into<String>,
        body_md: impl Into<String>,
        why_useful: impl Into<String>,
        change_reason: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            state: MemoryState::Active,
            claim: claim.into(),
            body_md: body_md.into(),
            why_useful: why_useful.into(),
            staleness: None,
            source_candidate_ids: Vec::new(),
            derived_from: Vec::new(),
            change_reason: change_reason.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StagingResolutionAction {
    Applied,
    Discarded,
    Invalid,
    Duplicate,
    AlreadyCovered,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagingResolution {
    pub schema_version: u32,
    pub id: String,
    pub subject_id: String,
    pub candidate_id: String,
    pub action: StagingResolutionAction,
    pub reason: String,
    #[serde(default)]
    pub affected_memory: Vec<MemoryChangeRef>,
    /// Immutable copy of the candidate as it was staged. The database also
    /// retains the exact serialized bytes independently of this projection.
    pub candidate: SubjectStagingRecord,
    pub resolved_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Immutable startup context derived from committed Memory, not another authoritative copy of Memory.
/// Pins the body, exact change references, and source fingerprint; never used as current context after Memory changes.
pub struct SurfaceSnapshot {
    pub schema_version: u32,
    pub id: String,
    pub subject_id: String,
    pub body_md: String,
    #[serde(default)]
    pub memory_refs: Vec<MemoryChangeRef>,
    pub built_from_memory_fingerprint: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceMaterial {
    pub memory_id: String,
    pub change_id: String,
    pub kind: CandidateKind,
    pub body_md: String,
    pub why_useful: String,
    pub staleness: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceGeneration {
    pub id: String,
    pub subject_id: String,
    pub memory_fingerprint: String,
    pub active_memory_count: usize,
    pub materials: Vec<SurfaceMaterial>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfacePoint {
    pub body_md: String,
    pub memory_refs: Vec<MemoryChangeRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceAvailability {
    Ungenerated,
    Stale,
    Failed,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidentSurface {
    pub availability: SurfaceAvailability,
    pub snapshot: Option<SurfaceSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectResidentContext {
    pub subject: SubjectRecord,
    pub surface: ResidentSurface,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemoryChangeTarget {
    Create,
    Revise {
        memory_id: String,
        expected_change_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryDecisionOperation {
    Create,
    Revise,
    Reference,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CandidateDecision {
    Apply {
        target: MemoryChangeTarget,
        draft: MemoryDraft,
    },
    Close {
        action: StagingResolutionAction,
        #[serde(default)]
        affected_memory: Vec<MemoryChangeRef>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateDecisionRequest {
    pub request_id: String,
    pub candidate_id: String,
    pub reason: String,
    pub decision: CandidateDecision,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateDecisionReceipt {
    pub request_id: String,
    pub candidate_id: String,
    pub resolution: StagingResolution,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<MemoryDecisionOperation>,
    pub memory_fingerprint: String,
    pub surface_dirty: bool,
}

static MIGRATIONS: &[FeatureMigration] = &[FeatureMigration::new(
    21,
    surface_failure::MIGRATION_NAME,
    surface_failure::migrate,
)];

fn create_current_schema(tx: &Transaction<'_>) -> feature_storage::Result<()> {
    schema::create(tx)?;
    surface_failure::migrate(tx)
}

mod storage_formats;

pub const REGISTRATION: FeatureRegistration =
    FeatureRegistration::new(SUBJEKTIV_FEATURE_ID, MIGRATIONS)
        .with_history_validation(storage_formats::validate)
        .with_baseline(21, surface_failure::MIGRATION_NAME, create_current_schema);

/// Subject Memory repository restricted to a Host storage scope.
/// Owns schemas, validation, queries, and domain transactions; delegates physical layout
/// and connection lifecycle to [`feature_storage`]. Synchronous API; async Hosts use a blocking executor.
///
/// Scope and subject IDs select storage boundaries; the Host authenticates before calls.
/// This store saves no current Worker links; the Host manages execution ownership.
#[derive(Clone)]
pub struct SubjektivStore {
    database: FeatureDatabase,
    canonical_permission_source: Option<std::sync::Arc<dyn permissions::CanonicalPermissionSource>>,
    effect_authority: Option<std::sync::Arc<dyn effect_admission::SubjectEffectAuthority>>,
}

impl SubjektivStore {
    /// Registers the schema with neutral Host storage.
    /// Registration is separate from opening the DB and is reusable across scopes in the same manager.
    pub fn register(storage: &ScopedFeatureStorage) -> Result<RegisteredFeature> {
        storage.register(REGISTRATION).map_err(Into::into)
    }

    pub fn open(storage: &ScopedFeatureStorage, registration: &RegisteredFeature) -> Result<Self> {
        if registration.feature_id() != SUBJEKTIV_FEATURE_ID {
            return Err(SubjektivError::InvalidRecord(format!(
                "registration is for Feature `{}` rather than `{SUBJEKTIV_FEATURE_ID}`",
                registration.feature_id()
            )));
        }
        Self::from_database(storage.open(registration)?)
    }

    /// Validates the managed DB's Feature ID and stored scope match.
    /// `store_scope.workspace_id` is a compatibility SQL name denoting the physical storage scope.
    /// Backends use Workspace IDs; local Hosts use persistent independent scopes.
    /// Subjects have separate identities within a scope; a local scope creates no Workspace.
    pub fn from_database(database: FeatureDatabase) -> Result<Self> {
        if database.feature_id() != SUBJEKTIV_FEATURE_ID {
            return Err(SubjektivError::InvalidRecord(
                "not a subjektiv database".into(),
            ));
        }
        let workspace_id = database.scope_id().to_string();
        database.try_transaction::<_, SubjektivError>(|transaction| {
            let stored = transaction
                .query_row(
                    "SELECT workspace_id FROM store_scope WHERE singleton = 1",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            match stored {
                Some(stored) if stored != workspace_id => {
                    Err(SubjektivError::SubjectScopeMismatch {
                        subject_id: "<store>".to_string(),
                        reference: format!(
                            "database is bound to Workspace `{stored}`, not `{workspace_id}`"
                        ),
                    })
                }
                Some(_) => Ok(()),
                None => {
                    transaction.execute(
                        "INSERT INTO store_scope (singleton, workspace_id) VALUES (1, ?1)",
                        [&workspace_id],
                    )?;
                    Ok(())
                }
            }
        })?;
        Ok(Self {
            database,
            canonical_permission_source: None,
            effect_authority: None,
        })
    }

    pub fn scope_id(&self) -> &str {
        self.database.scope_id()
    }

    /// Backend compatibility alias; see [`Self::from_database`] for scope semantics.
    pub fn workspace_id(&self) -> &str {
        self.scope_id()
    }

    /// Issues a random host-owned subject id. It is never derived from Worker,
    /// Profile, Session, or Memory content.
    pub fn create_subject(&self, role: SubjectRole) -> Result<SubjectRecord> {
        self.create_subject_with_behavior(role, String::new())
    }

    /// Creates a Subject with its optional user-managed behavior document.
    pub fn create_subject_with_behavior(
        &self,
        role: SubjectRole,
        behavior_md: String,
    ) -> Result<SubjectRecord> {
        self.create_subject_request(role, behavior_md, None)
    }

    /// Replays the original creation without reissuing permissions or changing the Subject.
    /// The Host authenticates the administrator before calling. Keep the same operation ID
    /// and full input after an unknown outcome; different input is a conflict.
    pub fn create_subject_idempotent(
        &self,
        role: SubjectRole,
        behavior_md: String,
        operation_id: &str,
    ) -> Result<SubjectRecord> {
        server_api::authorization::validate_authorization_identifier(operation_id)
            .map_err(SubjektivError::InvalidRecord)?;
        self.create_subject_request(role, behavior_md, Some(operation_id))
    }

    pub fn subject(&self, subject_id: &str) -> Result<Option<SubjectRecord>> {
        self.database.try_with_connection(|connection| {
            if deletion::is_deleting(connection, subject_id)? {
                return Ok(None);
            }
            let raw = connection
                .query_row(
                    "SELECT record_json FROM subjects WHERE subject_id = ?1",
                    [subject_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            raw.map(|raw| parse_subject(&raw)).transpose()
        })
    }

    /// Updates only when the observed behavior body matches byte-for-byte.
    /// Behavior is a document independent of Memory, excluded from Memory-change and surface-freshness comparison conditions.
    pub fn update_subject_behavior(
        &self,
        subject_id: &str,
        expected_behavior_md: &str,
        behavior_md: String,
    ) -> Result<SubjectRecord> {
        validate_subject_behavior(&behavior_md)?;
        self.database.try_transaction(|tx| {
            let mut subject = require_subject(tx, subject_id)?;
            if subject.behavior_md != expected_behavior_md {
                return Err(SubjektivError::SubjectBehaviorConflict { subject_id: subject_id.into() });
            }
            if subject.behavior_md == behavior_md { return Ok(subject); }
            subject.behavior_md = behavior_md;
            subject.updated_at = now();
            tx.execute("UPDATE subjects SET behavior_md = ?2, record_json = ?3, updated_at = ?4 WHERE subject_id = ?1",
                params![subject.id, subject.behavior_md, serde_json::to_string(&subject)?, subject.updated_at])?;
            Ok(subject)
        })
    }

    /// SHA-256 hashes the sorted, length-delimited current `(memory_id, change_id)` set across all states.
    /// Content/state/provenance changes issue new change IDs, preventing equality even in ABA returns to prior content.
    /// Saves no redundant Subject counter; staging alone does not change this fingerprint.
    pub fn memory_fingerprint(&self, subject_id: &str) -> Result<String> {
        self.memory_transaction(|tx| {
            require_subject(tx, subject_id)?;
            memory_fingerprint_in_connection(tx, subject_id)
        })
    }

    /// Validates an explicit product launch connection against this Workspace's
    /// subject store and the already-resolved Profile policy. Subject knowledge
    /// alone is insufficient: only an active local record produces host launch material.
    pub fn authorize_worker_attachment(
        &self,
        subject_id: &str,
        profile: &manifest::WorkerManifest,
    ) -> Result<AuthorizedSubjectWorkerAttachment> {
        if !profile.feature.subjektiv.profile.enabled {
            return Err(SubjektivError::ProfileDisabled);
        }
        let subject = self
            .subject(subject_id)?
            .ok_or_else(|| SubjektivError::SubjectNotFound(subject_id.to_string()))?;
        if subject.state != SubjectState::Active {
            return Err(SubjektivError::SubjectRetired(subject_id.to_string()));
        }
        Ok(AuthorizedSubjectWorkerAttachment {
            singleton_key: subject_worker_singleton_key(&subject.id)?,
        })
    }

    // Directory reads must not fetch behavior, permission policy, or deleted identities.
    // Apply the filter before the keyset limit, including the caller's lookahead row.
    pub fn search_active_subjects(
        &self,
        query: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, String)>> {
        if !(1..=100).contains(&limit) {
            return Err(SubjektivError::InvalidRecord(
                "invalid subject directory limit".into(),
            ));
        }
        self.database.try_with_connection(|connection| {
            let mut statement = connection.prepare(
                "SELECT subject_id, role FROM subjects
                 WHERE state='active' AND NOT EXISTS (
                    SELECT 1 FROM subject_deletions d WHERE d.subject_id=subjects.subject_id)
                   AND subject_id > ?1
                   AND (instr(lower(role),lower(?2)) OR instr(lower(subject_id),lower(?2)))
                 ORDER BY subject_id LIMIT ?3",
            )?;
            Ok(statement
                .query_map(params![after.unwrap_or_default(), query, limit], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    /// Lists the first deterministic bounded page of subjects. Ordering uses
    /// immutable creation time with the host-issued subject id as a total-order
    /// tie breaker.
    pub fn list_subjects(&self, limit: usize) -> Result<SubjectPage> {
        self.list_subjects_after(limit, None)
    }

    /// Lists a deterministic bounded keyset page after an exact `(created_at,
    /// subject_id)` cursor. The cursor fields are wrapped by the public API in
    /// an opaque Workspace-bound token.
    pub fn list_subjects_after(
        &self,
        limit: usize,
        after: Option<(&str, &str)>,
    ) -> Result<SubjectPage> {
        if !(1..=100).contains(&limit) {
            return Err(SubjektivError::InvalidRecord(
                "subject list limit must be between 1 and 100".to_string(),
            ));
        }
        let query_limit = limit.saturating_add(1);
        self.database.try_with_connection(|connection| {
            let sql = if after.is_some() {
                "SELECT record_json FROM subjects
                 WHERE NOT EXISTS (SELECT 1 FROM subject_deletions d WHERE d.subject_id=subjects.subject_id)
                   AND (created_at > ?1 OR (created_at = ?1 AND subject_id > ?2))
                 ORDER BY created_at ASC, subject_id ASC
                 LIMIT ?3"
            } else {
                "SELECT record_json FROM subjects
                 WHERE NOT EXISTS (SELECT 1 FROM subject_deletions d WHERE d.subject_id=subjects.subject_id)
                 ORDER BY created_at ASC, subject_id ASC
                 LIMIT ?1"
            };
            let mut statement = connection.prepare(sql)?;
            let mut items = Vec::new();
            if let Some((created_at, subject_id)) = after {
                let rows = statement.query_map(
                    params![created_at, subject_id, to_i64(query_limit as u64)?],
                    |row| row.get::<_, String>(0),
                )?;
                for row in rows {
                    items.push(parse_subject(&row?)?);
                }
            } else {
                let rows = statement
                    .query_map([to_i64(query_limit as u64)?], |row| row.get::<_, String>(0))?;
                for row in rows {
                    items.push(parse_subject(&row?)?);
                }
            }
            let has_more = items.len() > limit;
            if has_more {
                items.truncate(limit);
            }
            Ok(SubjectPage { items, has_more })
        })
    }

    /// Saves an immutable candidate without changing committed Memory.
    /// Replay with the same candidate identity and payload returns the original record; different content conflicts.
    /// Extraction failure after saving never revokes the candidate. The Host commits the extraction pointer separately.
    pub fn stage_candidate(&self, record: SubjectStagingRecord) -> Result<SubjectStagingRecord> {
        validate_staging_record(self.workspace_id(), &record)?;
        validate_staging_admission(&record)?;
        let raw = serde_json::to_string(&record)?;
        self.memory_transaction(|transaction| {
            require_active_subject(transaction, &record.subject_id)?;
            write_staging_candidate(transaction, self.workspace_id(), record, raw)
        })
    }

    /// Validates immutable Host attribution already recorded by the Session lifecycle and saves the candidate in the same transaction.
    /// Candidate registration never creates or repairs Session attribution.
    pub fn stage_candidate_with_attribution(
        &self,
        mut record: SubjectStagingRecord,
        attribution: SubjectSessionAttribution,
    ) -> Result<(SubjectStagingRecord, SubjectSessionAttribution)> {
        validate_session_attribution(&attribution)?;
        if record.subject_id != attribution.subject_id {
            return Err(SubjektivError::SubjectScopeMismatch {
                subject_id: record.subject_id,
                reference: format!(
                    "session {} is attributed to subject {}",
                    attribution.session_id, attribution.subject_id
                ),
            });
        }
        attach_session_to_candidate(&mut record, &attribution.session_id)?;
        validate_staging_record(self.workspace_id(), &record)?;
        validate_staging_admission(&record)?;
        let candidate_raw = serde_json::to_string(&record)?;

        self.memory_transaction(|transaction| {
            require_active_subject(transaction, &record.subject_id)?;
            let existing_raw = transaction
                .query_row(
                    "SELECT record_json FROM subject_session_attributions WHERE session_id = ?1",
                    [&attribution.session_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .ok_or_else(|| {
                    SubjektivError::InvalidRecord(format!(
                        "Session {} has not completed Host attribution",
                        attribution.session_id
                    ))
                })?;
            let existing = parse_session_attribution(&existing_raw)?;
            if existing.subject_id != attribution.subject_id {
                return Err(SubjektivError::SessionSubjectConflict {
                    session_id: attribution.session_id,
                    existing_subject_id: existing.subject_id,
                    requested_subject_id: attribution.subject_id,
                });
            }
            if !equivalent_session_attribution(&existing, &attribution) {
                return Err(SubjektivError::SessionAttributionConflict(
                    attribution.session_id,
                ));
            }
            let candidate =
                write_staging_candidate(transaction, self.workspace_id(), record, candidate_raw)?;
            Ok((candidate, existing))
        })
    }

    pub fn record_session_attribution(
        &self,
        attribution: SubjectSessionAttribution,
    ) -> Result<SubjectSessionAttribution> {
        validate_session_attribution(&attribution)?;
        let raw = serde_json::to_string(&attribution)?;
        self.memory_transaction(|transaction| {
            require_active_subject(transaction, &attribution.subject_id)?;
            write_session_attribution(transaction, attribution, raw)
        })
    }

    pub fn session_attribution(
        &self,
        session_id: &str,
    ) -> Result<Option<SubjectSessionAttribution>> {
        validate_label("session id", session_id)?;
        self.database.try_with_connection(|connection| {
            if let Some(subject) = deletion::deleted_session_subject(connection, session_id)? {
                return Err(SubjektivError::SubjectNotFound(subject));
            }

            let raw = connection
                .query_row(
                    "SELECT record_json FROM subject_session_attributions
                     WHERE session_id = ?1",
                    [session_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            raw.map(|raw| {
                let record = parse_session_attribution(&raw)?;
                deletion::require_not_deleting(connection, &record.subject_id)?;
                Ok(record)
            })
            .transpose()
        })
    }

    // A malformed row outside the standalone binding must look just like a miss.
    // Filter before decoding; the caller still checks the decoded owner and Worker.
    pub fn local_session_attribution(
        &self,
        subject_id: &str,
        session_id: &str,
    ) -> Result<Option<SubjectSessionAttribution>> {
        validate_label("subject id", subject_id)?;
        validate_label("session id", session_id)?;
        self.database.try_with_connection(|connection| {
            // Keep the deletion fence in the same statement: short-circuiting on
            // a tombstone would reveal it when the attribution table is unavailable.
            let raw = connection
                .query_row(
                    "SELECT record_json FROM subject_session_attributions
                 WHERE session_id = ?1 AND subject_id = ?2 AND runtime_id = ?3
                   AND NOT EXISTS (SELECT 1 FROM subject_deleted_sessions WHERE session_id = ?1)",
                    params![session_id, subject_id, self.scope_id()],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let Some(raw) = raw else { return Ok(None) };
            let record = parse_session_attribution(&raw)?;
            deletion::require_not_deleting(connection, &record.subject_id)?;
            Ok(Some(record))
        })
    }

    pub fn subject_session_attributions(
        &self,
        subject_id: &str,
    ) -> Result<Vec<SubjectSessionAttribution>> {
        validate_label("subject id", subject_id)?;
        self.database.try_with_connection(|connection| {
            require_subject_in_connection(connection, subject_id)?;
            let mut statement = connection.prepare(
                "SELECT record_json FROM subject_session_attributions
                 WHERE subject_id = ?1
                 ORDER BY attributed_at ASC, session_id ASC",
            )?;
            let rows = statement.query_map([subject_id], |row| row.get::<_, String>(0))?;
            let mut records = Vec::new();
            for row in rows {
                records.push(parse_session_attribution(&row?)?);
            }
            Ok(records)
        })
    }

    /// Reads one bounded immutable attribution page without materializing the
    /// subject's complete history. `snapshot_at` fixes the initial discovery
    /// boundary; later Host attributions require a fresh traversal.
    pub fn subject_session_attribution_page(
        &self,
        subject_id: &str,
        session_id: Option<&str>,
        snapshot_at: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<SubjectSessionAttributionPage> {
        self.attribution_page(subject_id, session_id, snapshot_at, after, limit, None)
    }

    // In standalone storage the local scope is also the attribution runtime.
    // Exclude foreign rows even from the lookahead before decoding any JSON.
    pub fn local_session_attribution_page(
        &self,
        subject_id: &str,
        session_id: Option<&str>,
        snapshot_at: &str,
        after: Option<(&str, &str)>,
        limit: usize,
    ) -> Result<SubjectSessionAttributionPage> {
        self.attribution_page(
            subject_id,
            session_id,
            snapshot_at,
            after,
            limit,
            Some(self.scope_id()),
        )
    }

    fn attribution_page(
        &self,
        subject_id: &str,
        session_id: Option<&str>,
        snapshot_at: &str,
        after: Option<(&str, &str)>,
        limit: usize,
        runtime: Option<&str>,
    ) -> Result<SubjectSessionAttributionPage> {
        validate_label("subject id", subject_id)?;
        validate_label("attribution snapshot", snapshot_at)?;
        if let Some(session_id) = session_id {
            validate_label("session id", session_id)?;
        }
        if let Some((attributed_at, session_id)) = after {
            validate_label("attribution cursor timestamp", attributed_at)?;
            validate_label("attribution cursor session id", session_id)?;
        }
        if !(1..=100).contains(&limit) {
            return Err(SubjektivError::InvalidRecord(
                "subject Session attribution page limit must be between 1 and 100".to_string(),
            ));
        }
        let query_limit = limit.saturating_add(1);
        self.database.try_with_connection(|connection| {
            require_subject_in_connection(connection, subject_id)?;
            let raw = match (session_id, after) {
                (Some(session_id), _) => {
                    let mut statement = connection.prepare(
                        "SELECT record_json FROM subject_session_attributions
                         WHERE subject_id = ?1 AND session_id = ?2 AND attributed_at <= ?3
                           AND (?4 IS NULL OR runtime_id = ?4)
                         ORDER BY attributed_at DESC, session_id ASC
                         LIMIT ?5",
                    )?;
                    let rows = statement.query_map(
                        params![
                            subject_id,
                            session_id,
                            snapshot_at,
                            runtime,
                            query_limit as i64
                        ],
                        |row| row.get::<_, String>(0),
                    )?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                }
                (None, Some((after_at, after_session_id))) => {
                    let mut statement = connection.prepare(
                        "SELECT record_json FROM subject_session_attributions
                         WHERE subject_id = ?1 AND attributed_at <= ?2
                           AND (attributed_at < ?3 OR (attributed_at = ?3 AND session_id > ?4))
                           AND (?5 IS NULL OR runtime_id = ?5)
                         ORDER BY attributed_at DESC, session_id ASC
                         LIMIT ?6",
                    )?;
                    let rows = statement.query_map(
                        params![
                            subject_id,
                            snapshot_at,
                            after_at,
                            after_session_id,
                            runtime,
                            query_limit as i64
                        ],
                        |row| row.get::<_, String>(0),
                    )?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                }
                (None, None) => {
                    let mut statement = connection.prepare(
                        "SELECT record_json FROM subject_session_attributions
                         WHERE subject_id = ?1 AND attributed_at <= ?2
                           AND (?3 IS NULL OR runtime_id = ?3)
                         ORDER BY attributed_at DESC, session_id ASC
                         LIMIT ?4",
                    )?;
                    let rows = statement.query_map(
                        params![subject_id, snapshot_at, runtime, query_limit as i64],
                        |row| row.get::<_, String>(0),
                    )?;
                    rows.collect::<std::result::Result<Vec<_>, _>>()?
                }
            };
            let mut items = raw
                .into_iter()
                .map(|raw| parse_session_attribution(&raw))
                .collect::<Result<Vec<_>>>()?;
            let has_more = items.len() > limit;
            if has_more {
                items.truncate(limit);
            }
            Ok(SubjectSessionAttributionPage { items, has_more })
        })
    }

    pub fn staging_candidate(
        &self,
        subject_id: &str,
        candidate_id: &str,
    ) -> Result<Option<SubjectStagingRecord>> {
        self.memory_connection(|connection| {
            deletion::require_not_deleting(connection, subject_id)?;
            let raw = connection
                .query_row(
                    "SELECT record_json FROM staging_records
                     WHERE subject_id = ?1 AND candidate_id = ?2",
                    params![subject_id, candidate_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            raw.map(|raw| parse_staging(self.workspace_id(), &raw))
                .transpose()
        })
    }

    pub fn pending_staging_candidates(
        &self,
        subject_id: &str,
        limit: usize,
    ) -> Result<Vec<SubjectStagingRecord>> {
        self.memory_connection(|connection| {
            require_subject_in_connection(connection, subject_id)?;
            let mut statement = connection.prepare(
                "SELECT s.record_json
                 FROM staging_records s
                 LEFT JOIN staging_resolutions r
                   ON r.subject_id = s.subject_id AND r.candidate_id = s.candidate_id
                 WHERE s.subject_id = ?1 AND r.candidate_id IS NULL
                 ORDER BY s.created_at ASC, s.candidate_id ASC
                 LIMIT ?2",
            )?;
            let rows = statement.query_map(params![subject_id, to_i64(limit as u64)?], |row| {
                row.get::<_, String>(0)
            })?;
            let mut records = Vec::new();
            for row in rows {
                records.push(parse_staging(self.workspace_id(), &row?)?);
            }
            Ok(records)
        })
    }

    pub fn pending_staging_backlog(&self, subject_id: &str) -> Result<(usize, u64)> {
        self.memory_connection(|connection| {
            require_subject_in_connection(connection, subject_id)?;
            let (count, bytes) = connection.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(s.record_json)), 0)
                 FROM staging_records s
                 LEFT JOIN staging_resolutions r
                   ON r.subject_id = s.subject_id AND r.candidate_id = s.candidate_id
                 WHERE s.subject_id = ?1 AND r.candidate_id IS NULL",
                [subject_id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )?;
            Ok((
                usize::try_from(count).map_err(|_| {
                    SubjektivError::InvalidRecord("pending candidate count exceeds usize".into())
                })?,
                u64::try_from(bytes).map_err(|_| {
                    SubjektivError::InvalidRecord("pending candidate bytes are negative".into())
                })?,
            ))
        })
    }

    pub fn create_memory(&self, subject_id: &str, draft: MemoryDraft) -> Result<MemoryRecord> {
        validate_direct_memory_draft(&draft)?;
        if draft.state != MemoryState::Active {
            return Err(SubjektivError::InvalidRecord(
                "a new Memory must start in active state".to_string(),
            ));
        }
        let memory_id = issued_id("memory");
        self.database.try_transaction(|transaction| {
            write_memory_change(transaction, subject_id, &memory_id, None, draft)
        })
    }

    /// Appends an immutable change only when the observed expected change ID matches the current head.
    /// Comparison, history append, and current projection update share a transaction, preventing late stale decisions from overwriting.
    /// This direct update cannot add candidate provenance; use [`Self::apply_candidates`].
    pub fn revise_memory(
        &self,
        subject_id: &str,
        memory_id: &str,
        expected_change_id: String,
        draft: MemoryDraft,
    ) -> Result<MemoryRecord> {
        validate_direct_memory_draft(&draft)?;
        self.database.try_transaction(|transaction| {
            write_memory_change(
                transaction,
                subject_id,
                memory_id,
                Some(expected_change_id),
                draft,
            )
        })
    }

    /// Saves a Memory change and one candidate's immutable disposition together.
    /// Conflicts or invalid references roll back both.
    pub fn apply_candidate(
        &self,
        subject_id: &str,
        candidate_id: &str,
        target: MemoryChangeTarget,
        draft: MemoryDraft,
        reason: impl Into<String>,
    ) -> Result<(MemoryRecord, StagingResolution)> {
        let candidate_ids = vec![candidate_id.to_string()];
        let (memory, mut resolutions) =
            self.apply_candidates(subject_id, &candidate_ids, target, draft, reason)?;
        Ok((memory, resolutions.remove(0)))
    }

    /// Atomically applies unresolved candidates from the same Subject to one new Memory change.
    /// Derives provenance from the candidate set, committing the change, reference edges, current projection,
    /// surface staleness, and each immutable disposition in one transaction. Standalone close cannot record Applied.
    /// Mismatched comparison conditions or proposal intents roll back everything, leaving candidates unresolved.
    /// Atomicity covers only this Feature DB, not the Host DB or subsequent surface generation.
    pub fn apply_candidates(
        &self,
        subject_id: &str,
        candidate_ids: &[String],
        target: MemoryChangeTarget,
        draft: MemoryDraft,
        reason: impl Into<String>,
    ) -> Result<(MemoryRecord, Vec<StagingResolution>)> {
        if candidate_ids.is_empty() {
            return Err(SubjektivError::InvalidRecord(
                "candidate application requires at least one candidate".into(),
            ));
        }
        reject_duplicates("applied candidate", candidate_ids)?;
        for candidate_id in candidate_ids {
            validate_label("candidate id", candidate_id)?;
        }
        let reason = reason.into();
        validate_nonempty("resolution reason", &reason)?;
        self.database.try_transaction(|transaction| {
            apply_candidates_in_transaction(
                transaction,
                subject_id,
                candidate_ids,
                &target,
                draft,
                &reason,
            )
        })
    }

    /// Saves candidate decisions with stable request IDs and immutable receipts.
    /// Exact replay returns the committed receipt; ID reuse with different input is rejected.
    /// Applied Memory is never revoked by subsequent model-execution or surface-generation failure.
    /// Failures/empty responses are not themselves candidate dispositions; only explicit decisions are saved.
    pub fn decide_candidate(
        &self,
        subject_id: &str,
        request: CandidateDecisionRequest,
    ) -> Result<CandidateDecisionReceipt> {
        validate_label("candidate decision request id", &request.request_id)?;
        validate_label("candidate id", &request.candidate_id)?;
        validate_nonempty("resolution reason", &request.reason)?;
        let request_raw = serde_json::to_string(&request)?;
        self.memory_transaction(|transaction| {
            deletion::require_not_deleting(transaction, subject_id)?;
            if let Some((stored_request, stored_receipt)) = transaction
                .query_row(
                    "SELECT request_json, receipt_json
                     FROM candidate_decision_receipts
                     WHERE subject_id = ?1 AND request_id = ?2",
                    params![subject_id, request.request_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?
            {
                if stored_request == request_raw {
                    return serde_json::from_str(&stored_receipt).map_err(Into::into);
                }
                return Err(SubjektivError::DecisionRequestConflict(
                    request.request_id.clone(),
                ));
            }
            if transaction
                .query_row(
                    "SELECT 1 FROM candidate_decision_receipts
                     WHERE subject_id = ?1 AND candidate_id = ?2",
                    params![subject_id, request.candidate_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some()
            {
                return Err(SubjektivError::CandidateResolved(
                    request.candidate_id.clone(),
                ));
            }

            let (memory, operation, resolution) = match request.decision.clone() {
                CandidateDecision::Apply { target, draft } => {
                    let operation = match &target {
                        MemoryChangeTarget::Create => MemoryDecisionOperation::Create,
                        MemoryChangeTarget::Revise { .. } => MemoryDecisionOperation::Revise,
                    };
                    let candidate_ids = [request.candidate_id.clone()];
                    let (memory, mut resolutions) = apply_candidates_in_transaction(
                        transaction,
                        subject_id,
                        &candidate_ids,
                        &target,
                        draft,
                        &request.reason,
                    )?;
                    (Some(memory), Some(operation), resolutions.remove(0))
                }
                CandidateDecision::Close {
                    action,
                    affected_memory,
                } => {
                    if action == StagingResolutionAction::Applied {
                        return Err(SubjektivError::InvalidRecord(
                            "applied candidates require an apply decision".into(),
                        ));
                    }
                    let resolution = insert_resolution(
                        transaction,
                        subject_id,
                        &request.candidate_id,
                        action,
                        &request.reason,
                        &affected_memory,
                    )?;
                    let operation =
                        (!affected_memory.is_empty()).then_some(MemoryDecisionOperation::Reference);
                    (None, operation, resolution)
                }
            };
            let memory_fingerprint = memory_fingerprint_in_connection(transaction, subject_id)?;
            let receipt = CandidateDecisionReceipt {
                request_id: request.request_id.clone(),
                candidate_id: request.candidate_id.clone(),
                surface_dirty: memory.is_some(),
                memory,
                operation,
                resolution,
                memory_fingerprint,
            };
            let receipt_raw = serde_json::to_string(&receipt)?;
            transaction.execute(
                "INSERT INTO candidate_decision_receipts (
                    subject_id, request_id, candidate_id, request_json,
                    receipt_json, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    subject_id,
                    request.request_id,
                    request.candidate_id,
                    request_raw,
                    receipt_raw,
                    now()
                ],
            )?;
            Ok(receipt)
        })
    }

    pub fn resolve_candidate(
        &self,
        subject_id: &str,
        candidate_id: &str,
        action: StagingResolutionAction,
        reason: impl Into<String>,
        affected_memory: Vec<MemoryChangeRef>,
    ) -> Result<StagingResolution> {
        let reason = reason.into();
        validate_nonempty("resolution reason", &reason)?;
        if action == StagingResolutionAction::Applied {
            return Err(SubjektivError::InvalidRecord(
                "applied candidates must use apply_candidate(s) so Memory and provenance commit atomically"
                    .to_string(),
            ));
        }
        self.database.try_transaction(|transaction| {
            insert_resolution(
                transaction,
                subject_id,
                candidate_id,
                action,
                &reason,
                &affected_memory,
            )
        })
    }

    pub fn staging_resolution(
        &self,
        subject_id: &str,
        candidate_id: &str,
    ) -> Result<Option<StagingResolution>> {
        self.memory_connection(|connection| {
            deletion::require_not_deleting(connection, subject_id)?;
            let raw = connection
                .query_row(
                    "SELECT resolution_json FROM staging_resolutions
                     WHERE subject_id = ?1 AND candidate_id = ?2",
                    params![subject_id, candidate_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            raw.map(|raw| parse_resolution(&raw)).transpose()
        })
    }

    pub fn memory(&self, subject_id: &str, memory_id: &str) -> Result<Option<MemoryRecord>> {
        self.memory_connection(|connection| {
            deletion::require_not_deleting(connection, subject_id)?;
            let raw = connection
                .query_row(
                    "SELECT record_json FROM memory_records
                     WHERE subject_id = ?1 AND memory_id = ?2",
                    params![subject_id, memory_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            raw.map(|raw| parse_memory(&raw)).transpose()
        })
    }

    pub fn memory_change(
        &self,
        subject_id: &str,
        memory_id: &str,
        change_id: String,
    ) -> Result<Option<MemoryRecord>> {
        self.memory_connection(|connection| {
            deletion::require_not_deleting(connection, subject_id)?;
            let raw = connection
                .query_row(
                    "SELECT record_json FROM memory_changes
                     WHERE subject_id = ?1 AND memory_id = ?2 AND change_id = ?3",
                    params![subject_id, memory_id, change_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            raw.map(|raw| parse_memory(&raw)).transpose()
        })
    }

    /// Reads one current Memory while distinguishing an absent target from a
    /// Memory id owned by another subject.
    pub fn scoped_memory(&self, subject_id: &str, memory_id: &str) -> Result<MemoryRecord> {
        validate_label("subject id", subject_id)?;
        validate_label("Memory id", memory_id)?;
        self.memory_connection(|connection| {
            require_subject_in_connection(connection, subject_id)?;
            scoped_memory_in_connection(connection, subject_id, memory_id)
        })
    }

    /// Reads one immutable change_id after verifying that the Memory belongs to
    /// the requested subject. A missing change_id of a valid scoped Memory is
    /// returned as `None`.
    pub fn scoped_memory_change(
        &self,
        subject_id: &str,
        memory_id: &str,
        change_id: String,
    ) -> Result<Option<MemoryRecord>> {
        validate_label("subject id", subject_id)?;
        validate_label("Memory id", memory_id)?;
        if change_id.is_empty() {
            return Err(SubjektivError::InvalidRecord(
                "Memory change must be a nonempty change identity".into(),
            ));
        }
        self.memory_connection(|connection| {
            require_subject_in_connection(connection, subject_id)?;
            scoped_memory_in_connection(connection, subject_id, memory_id)?;
            let raw = connection
                .query_row(
                    "SELECT record_json FROM memory_changes
                     WHERE subject_id = ?1 AND memory_id = ?2 AND change_id = ?3",
                    params![subject_id, memory_id, change_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            raw.map(|raw| parse_memory(&raw)).transpose()
        })
    }

    /// Lists current Memory records for one existing subject in deterministic
    /// most-recently-updated order.
    pub fn list_memories(&self, subject_id: &str) -> Result<Vec<MemoryRecord>> {
        validate_label("subject id", subject_id)?;
        self.memory_connection(|connection| {
            require_subject_in_connection(connection, subject_id)?;
            let mut statement = connection.prepare(
                "SELECT record_json FROM memory_records
                 WHERE subject_id = ?1
                 ORDER BY updated_at DESC, memory_id ASC",
            )?;
            let rows = statement.query_map([subject_id], |row| row.get::<_, String>(0))?;
            let mut records = Vec::new();
            for row in rows {
                records.push(parse_memory(&row?)?);
            }
            Ok(records)
        })
    }

    /// Walks the immutable predecessor chain, newest first. Identity is opaque;
    /// clock time and UUID lexical order do not determine ancestry.
    pub fn list_memory_changes(
        &self,
        subject_id: &str,
        memory_id: &str,
    ) -> Result<Vec<MemoryRecord>> {
        self.memory_transaction(|tx| {
            require_subject(tx, subject_id)?;
            let mut record = scoped_memory_in_connection(tx, subject_id, memory_id)?;
            let mut seen = HashSet::new();
            let mut records = Vec::new();
            loop {
                if !seen.insert(record.change_id.clone()) {
                    return Err(SubjektivError::InvalidRecord("cyclic Memory history".into()));
                }
                let previous = record.previous_change_id.clone();
                records.push(record);
                let Some(previous) = previous else { break; };
                let raw: String = tx.query_row(
                    "SELECT record_json FROM memory_changes WHERE subject_id = ?1 AND memory_id = ?2 AND change_id = ?3",
                    params![subject_id, memory_id, previous], |row| row.get(0))?;
                record = parse_memory(&raw)?;
            }
            Ok(records)
        })
    }

    /// Selects generation materials only from current active Memory, with fixed ordering and limits.
    /// Uses round-robin across kinds; within each kind, descending update time then ascending Memory ID.
    /// Reserves equal budgets for nonempty kinds before redistributing surplus, preventing large kinds from dominating.
    /// Uses neither staging, Session history, nor old surfaces. The material budget leaves room for fixed prompts, etc.;
    /// the caller checks the complete editor-request budget.
    pub fn prepare_surface_generation(&self, subject_id: &str) -> Result<SurfaceGeneration> {
        self.prepare_job_surface_generation(subject_id, None)
    }

    pub fn prepare_job_surface_generation(
        &self,
        subject_id: &str,
        job_attempt: Option<(&str, &str)>,
    ) -> Result<SurfaceGeneration> {
        self.memory_transaction(|transaction| {
            require_active_subject(transaction, subject_id)?;
            let memory_fingerprint = memory_fingerprint_in_connection(transaction, subject_id)?;
            let (active_memory_count, materials) =
                select_surface_materials(transaction, subject_id)?;
            let generation = SurfaceGeneration {
                id: issued_id("surface-generation"),
                subject_id: subject_id.to_string(),
                memory_fingerprint,
                active_memory_count,
                materials,
                created_at: now(),
            };
            transaction.execute(
                "INSERT INTO surface_generation_runs (
                    subject_id, generation_id, memory_fingerprint, active_memory_count,
                    materials_json, created_at, job_id, attempt_id
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    subject_id,
                    generation.id,
                    generation.memory_fingerprint,
                    to_i64(generation.active_memory_count as u64)?,
                    serde_json::to_string(&generation.materials)?,
                    generation.created_at,
                    job_attempt.map(|(job_id, _)| job_id),
                    job_attempt.map(|(_, attempt_id)| attempt_id),
                ],
            )?;
            Ok(generation)
        })
    }

    /// Checks a structured Job surface result against generation started by the same attempt and the stored terminal outcome.
    /// Rejects mismatches in the current Memory fingerprint or ready/failed content.
    /// Creates no new receipt and never rolls back committed Memory.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_job_surface_outcome(
        &self,
        subject_id: &str,
        generation_id: &str,
        memory_fingerprint: String,
        availability: &str,
        snapshot_id: Option<&str>,
        reason_code: Option<&str>,
        job_id: &str,
        attempt_id: &str,
    ) -> Result<()> {
        self.memory_connection(|connection| {
            require_subject_in_connection(connection, subject_id)?;
            let current_fingerprint = memory_fingerprint_in_connection(connection, subject_id)?;
            let generation_change = require_job_generation(connection, subject_id, generation_id, job_id, attempt_id)?;
            if generation_change != memory_fingerprint || current_fingerprint != memory_fingerprint {
                return Err(SubjektivError::InvalidRecord("surface generation is stale".into()));
            }
            let state = connection.query_row(
                "SELECT memory_fingerprint, status, snapshot_id, reason_code FROM surface_generation_state WHERE subject_id = ?1",
                [subject_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, Option<String>>(3)?)),
            ).optional()?.ok_or_else(|| SubjektivError::InvalidRecord("surface generation has no terminal outcome".into()))?;
            if availability == "failed" {
                let saved_reason: Option<String> = connection.query_row(
                    "SELECT reason_code FROM surface_generation_failures WHERE subject_id=?1 AND generation_id=?2",
                    params![subject_id, generation_id], |row| row.get(0),
                ).optional()?;
                if saved_reason.is_none() || saved_reason.as_deref() != reason_code {
                    return Err(SubjektivError::InvalidRecord("surface failure has no matching generation receipt".into()));
                }
            }
            if state.0 != memory_fingerprint || state.1 != availability
                || !matches!(availability, "ready" | "failed")
                || state.2.as_deref() != snapshot_id
                || (availability == "ready" && state.3.as_deref() != reason_code) {
                return Err(SubjektivError::InvalidRecord("surface claim differs from the persisted outcome".into()));
            }
            Ok(())
        })
    }

    pub fn require_job_surface_generation(
        &self,
        subject_id: &str,
        generation_id: &str,
        job_id: &str,
        attempt_id: &str,
    ) -> Result<()> {
        self.memory_connection(|connection| {
            require_job_generation(connection, subject_id, generation_id, job_id, attempt_id)?;
            Ok(())
        })
    }

    /// Checks editor output shape, budget, and exact material references, publishing in a transaction where the source fingerprint matches current input.
    /// Reference validation checks existence/freshness, not semantic correctness of generated text.
    /// Replay with the same fingerprint/output returns the same snapshot; different concurrent output never replaces the first committed result.
    /// If active Memory exists but no material fits, fails rather than publishes a false empty result.
    pub fn publish_surface_generation(
        &self,
        subject_id: &str,
        generation_id: &str,
        points: Vec<SurfacePoint>,
    ) -> Result<SurfaceSnapshot> {
        validate_label("surface generation id", generation_id)?;
        self.memory_transaction(|transaction| {
            require_active_subject(transaction, subject_id)?;
            let current_fingerprint = memory_fingerprint_in_connection(transaction, subject_id)?;
            let (memory_fingerprint, active_memory_count, materials_json) = transaction
                .query_row(
                    "SELECT memory_fingerprint, active_memory_count, materials_json
                     FROM surface_generation_runs
                     WHERE subject_id = ?1 AND generation_id = ?2",
                    params![subject_id, generation_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(|| {
                    SubjektivError::SurfaceGenerationConflict(format!(
                        "unknown generation `{generation_id}` for subject `{subject_id}`"
                    ))
                })?;
            // Before publication, compare the generation's frozen Memory input
            // with live input in this same IMMEDIATE transaction. An older job
            // can finish after Memory changes; first/last arrival and timestamps
            // cannot make its summary describe the newer input.
            if current_fingerprint != memory_fingerprint {
                return Err(SubjektivError::SurfaceGenerationConflict(format!(
                    "generation input {memory_fingerprint} is stale; current Memory input fingerprint is {}",
                    current_fingerprint
                )));
            }
            let materials: Vec<SurfaceMaterial> = serde_json::from_str(&materials_json)?;
            if active_memory_count > 0 && materials.is_empty() {
                return Err(SubjektivError::InvalidRecord(
                    "active Memory exists but no record fits the surface input budget".into(),
                ));
            }
            let (body_md, memory_refs) = validate_surface_points(&materials, &points)?;
            if let Some(existing) =
                ready_surface_snapshot_for_fingerprint(transaction, subject_id, &memory_fingerprint)?
            {
                if existing.body_md == body_md && existing.memory_refs == memory_refs {
                    return Ok(existing);
                }
                return Err(SubjektivError::SurfaceGenerationConflict(format!(
                    "Memory input fingerprint {memory_fingerprint} already has a different published surface"
                )));
            }
            insert_surface_snapshot(
                transaction,
                subject_id,
                body_md,
                memory_refs,
                memory_fingerprint,
            )
        })
    }

    /// Saves a bounded failure reason without changing committed Memory.
    /// Late failures never replace a ready surface or the state of newer Memory input.
    /// Separate from candidate application, so generation failure never revokes committed decisions.
    pub fn fail_surface_generation(
        &self,
        subject_id: &str,
        generation_id: &str,
        reason_code: &str,
    ) -> Result<String> {
        self.fail_surface_generation_with_detail(subject_id, generation_id, reason_code, None)
    }

    /// Retains a bounded diagnostic against the exact generation, independently of
    /// the current resident projection. It is never supplied as resident context.
    pub fn fail_surface_generation_with_detail(
        &self,
        subject_id: &str,
        generation_id: &str,
        reason_code: &str,
        detail: Option<&str>,
    ) -> Result<String> {
        validate_label("surface generation id", generation_id)?;
        validate_label("surface failure reason", reason_code)?;
        self.memory_transaction(|transaction| {
            require_active_subject(transaction, subject_id)?;
            let memory_fingerprint = memory_fingerprint_in_connection(transaction, subject_id)?;
            let generation_change = transaction
                .query_row(
                    "SELECT memory_fingerprint FROM surface_generation_runs
                     WHERE subject_id = ?1 AND generation_id = ?2",
                    params![subject_id, generation_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .ok_or_else(|| {
                    SubjektivError::SurfaceGenerationConflict(format!(
                        "unknown generation `{generation_id}` for subject `{subject_id}`"
                    ))
                })?;
            surface_failure::record(transaction, subject_id, generation_id, reason_code, detail)?;
            if generation_change == memory_fingerprint {
                let ready = transaction
                    .query_row(
                        "SELECT status FROM surface_generation_state WHERE subject_id = ?1",
                        [subject_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .is_some_and(|status| status == "ready");
                if !ready {
                    transaction.execute(
                        "INSERT INTO surface_generation_state (
                            subject_id, memory_fingerprint, status, snapshot_id, reason_code, updated_at
                         ) VALUES (?1, ?2, 'failed', NULL, ?3, ?4)
                         ON CONFLICT(subject_id) DO UPDATE SET
                            memory_fingerprint = excluded.memory_fingerprint,
                            status = 'failed', snapshot_id = NULL,
                            reason_code = excluded.reason_code,
                            updated_at = excluded.updated_at",
                        params![subject_id, generation_change, reason_code, now()],
                    )?;
                }
            }
            Ok(memory_fingerprint)
        })
    }

    /// Returns only ready snapshots matching the current fingerprint for resident injection.
    /// Ready with an empty body is a normal empty result, distinct from ungenerated/stale/failed.
    /// Returns availability separately so an absent injected body implies neither absent committed Memory nor successful generation.
    pub fn resident_surface(&self, subject_id: &str) -> Result<ResidentSurface> {
        self.memory_connection(|connection| {
            let subject = require_subject_in_connection(connection, subject_id)?;
            resident_surface_in_connection(connection, &subject)
        })
    }

    /// Returns independent behavior and the generated Memory surface as observations from the same SQLite transaction.
    pub fn resident_context(&self, subject_id: &str) -> Result<SubjectResidentContext> {
        self.memory_transaction(|transaction| {
            let subject = require_subject(transaction, subject_id)?;
            let surface = resident_surface_in_connection(transaction, &subject)?;
            Ok(SubjectResidentContext { subject, surface })
        })
    }

    pub fn create_surface_snapshot(
        &self,
        subject_id: &str,
        body_md: impl Into<String>,
        memory_refs: Vec<MemoryChangeRef>,
        built_from_memory_fingerprint: String,
    ) -> Result<SurfaceSnapshot> {
        reject_duplicate_refs("surface snapshot", &memory_refs)?;
        reject_duplicate_memory_ids("surface snapshot", &memory_refs)?;
        let body_md = body_md.into();
        self.database.try_transaction(|transaction| {
            require_active_subject(transaction, subject_id)?;
            let memory_fingerprint = memory_fingerprint_in_connection(transaction, subject_id)?;
            if memory_fingerprint != built_from_memory_fingerprint {
                return Err(SubjektivError::InvalidRecord(format!(
                    "surface snapshot generation {built_from_memory_fingerprint} does not match current subject Memory input fingerprint {}",
                    memory_fingerprint
                )));
            }
            validate_memory_refs(transaction, subject_id, &memory_refs)?;
            if estimated_tokens(&body_md) > SURFACE_BODY_TOKEN_BUDGET {
                return Err(SubjektivError::InvalidRecord(format!(
                    "surface snapshot body exceeds {SURFACE_BODY_TOKEN_BUDGET} token estimate"
                )));
            }
            if let Some(existing) = surface_snapshot_for_fingerprint(
                transaction,
                subject_id,
                &built_from_memory_fingerprint,
            )? {
                if existing.body_md == body_md && existing.memory_refs == memory_refs {
                    return Ok(existing);
                }
                return Err(SubjektivError::SurfaceGenerationConflict(format!(
                    "Memory input fingerprint {built_from_memory_fingerprint} already has a different published surface"
                )));
            }
            insert_surface_snapshot(
                transaction,
                subject_id,
                body_md,
                memory_refs,
                built_from_memory_fingerprint,
            )
        })
    }

    pub fn surface_snapshot(
        &self,
        subject_id: &str,
        snapshot_id: &str,
    ) -> Result<Option<SurfaceSnapshot>> {
        self.memory_connection(|connection| {
            deletion::require_not_deleting(connection, subject_id)?;
            let raw = connection
                .query_row(
                    "SELECT snapshot_json FROM surface_snapshots
                     WHERE subject_id = ?1 AND snapshot_id = ?2",
                    params![subject_id, snapshot_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            raw.map(|raw| parse_surface_snapshot(&raw)).transpose()
        })
    }
}

fn select_surface_materials(
    transaction: &Transaction<'_>,
    subject_id: &str,
) -> Result<(usize, Vec<SurfaceMaterial>)> {
    let mut statement = transaction.prepare(
        "SELECT record_json FROM memory_records
         WHERE subject_id = ?1 AND state = 'active'
         ORDER BY updated_at DESC, memory_id ASC",
    )?;
    let rows = statement.query_map([subject_id], |row| row.get::<_, String>(0))?;
    let mut buckets: [Vec<SurfaceMaterial>; 6] = std::array::from_fn(|_| Vec::new());
    let mut active_memory_count = 0usize;
    for row in rows {
        let memory = parse_memory(&row?)?;
        active_memory_count = active_memory_count.saturating_add(1);
        let bucket = surface_kind_index(&memory.kind);
        if buckets[bucket].len() < SURFACE_PER_KIND_LIMIT {
            buckets[bucket].push(SurfaceMaterial {
                memory_id: memory.id,
                change_id: memory.change_id.clone(),
                kind: memory.kind,
                body_md: memory.body_md,
                why_useful: memory.why_useful,
                staleness: memory.staleness,
            });
        }
    }

    let populated_kind_count = buckets.iter().filter(|bucket| !bucket.is_empty()).count();
    let per_kind_token_budget = SURFACE_MATERIAL_TOKEN_BUDGET / populated_kind_count.max(1);
    let mut ordered = Vec::new();
    for offset in 0..SURFACE_PER_KIND_LIMIT {
        for (bucket_index, bucket) in buckets.iter().enumerate() {
            if let Some(material) = bucket.get(offset) {
                ordered.push((bucket_index, material.clone()));
            }
        }
    }

    let mut accepted = vec![false; ordered.len()];
    let mut selected_count = 0usize;
    let mut deferred = Vec::new();
    for (index, (bucket_index, material)) in ordered.iter().enumerate() {
        if selected_count == SURFACE_TOTAL_MATERIAL_LIMIT {
            break;
        }
        let kind_materials = ordered
            .iter()
            .zip(&accepted)
            .filter(|((selected_bucket, _), accepted)| {
                **accepted && selected_bucket == bucket_index
            })
            .map(|((_, material), _)| material)
            .chain(std::iter::once(material));
        let all_materials = ordered
            .iter()
            .zip(&accepted)
            .filter(|(_, accepted)| **accepted)
            .map(|((_, material), _)| material)
            .chain(std::iter::once(material));
        if serialized_material_tokens(kind_materials)? <= per_kind_token_budget
            && serialized_material_tokens(all_materials)? <= SURFACE_MATERIAL_TOKEN_BUDGET
        {
            accepted[index] = true;
            selected_count += 1;
        } else {
            deferred.push(index);
        }
    }

    // Category shares are fairness reservations, not hard ceilings. Reclaim
    // unused shares in the same canonical order after every populated category
    // had its first opportunity.
    for index in deferred {
        if selected_count == SURFACE_TOTAL_MATERIAL_LIMIT {
            break;
        }
        let material = &ordered[index].1;
        let all_materials = ordered
            .iter()
            .zip(&accepted)
            .filter(|(_, accepted)| **accepted)
            .map(|((_, material), _)| material)
            .chain(std::iter::once(material));
        if serialized_material_tokens(all_materials)? <= SURFACE_MATERIAL_TOKEN_BUDGET {
            accepted[index] = true;
            selected_count += 1;
        }
    }

    let selected = ordered
        .into_iter()
        .zip(accepted)
        .filter_map(|((_, material), accepted)| accepted.then_some(material))
        .collect();
    Ok((active_memory_count, selected))
}

fn serialized_material_tokens<'a>(
    materials: impl IntoIterator<Item = &'a SurfaceMaterial>,
) -> Result<usize> {
    let materials = materials.into_iter().collect::<Vec<_>>();
    Ok(estimated_tokens_for_bytes(
        serde_json::to_vec(&materials)?.len(),
    ))
}

fn surface_kind_index(kind: &CandidateKind) -> usize {
    match kind {
        CandidateKind::Preference => 0,
        CandidateKind::Constraint => 1,
        CandidateKind::Decision => 2,
        CandidateKind::WorkingAssumption => 3,
        CandidateKind::OpenQuestion => 4,
        CandidateKind::Lesson => 5,
    }
}

fn validate_surface_points(
    materials: &[SurfaceMaterial],
    points: &[SurfacePoint],
) -> Result<(String, Vec<MemoryChangeRef>)> {
    if materials.is_empty() {
        if points.is_empty() {
            return Ok((String::new(), Vec::new()));
        }
        return Err(SubjektivError::InvalidRecord(
            "an empty material set requires an empty surface".into(),
        ));
    }
    if points.is_empty() {
        return Err(SubjektivError::InvalidRecord(
            "non-empty surface materials require at least one grounded point".into(),
        ));
    }
    if points.len() > SURFACE_TOTAL_MATERIAL_LIMIT {
        return Err(SubjektivError::InvalidRecord(format!(
            "surface output exceeds {SURFACE_TOTAL_MATERIAL_LIMIT} points"
        )));
    }
    let allowed = materials
        .iter()
        .map(|material| (material.memory_id.as_str(), material.change_id.as_str()))
        .collect::<HashSet<_>>();
    let mut bodies = Vec::with_capacity(points.len());
    let mut seen = HashSet::new();
    let mut refs = Vec::new();
    for point in points {
        let body = point.body_md.trim();
        validate_nonempty("surface point body", body)?;
        if point.memory_refs.is_empty() {
            return Err(SubjektivError::InvalidRecord(
                "every surface point requires at least one Memory reference".into(),
            ));
        }
        reject_duplicate_refs("surface point", &point.memory_refs)?;
        for reference in &point.memory_refs {
            if !allowed.contains(&(reference.memory_id.as_str(), reference.change_id.as_str())) {
                return Err(SubjektivError::SubjectScopeMismatch {
                    subject_id: "surface generation materials".into(),
                    reference: format!("{}@{}", reference.memory_id, reference.change_id),
                });
            }
            if seen.insert((reference.memory_id.clone(), reference.change_id.clone())) {
                refs.push(reference.clone());
            }
        }
        bodies.push(body.to_string());
    }
    let body_md = bodies.join("\n\n");
    if estimated_tokens(&body_md) > SURFACE_BODY_TOKEN_BUDGET {
        return Err(SubjektivError::InvalidRecord(format!(
            "surface body exceeds {SURFACE_BODY_TOKEN_BUDGET} token estimate"
        )));
    }
    Ok((body_md, refs))
}

fn ready_surface_snapshot_for_fingerprint(
    transaction: &Transaction<'_>,
    subject_id: &str,
    memory_fingerprint: &str,
) -> Result<Option<SurfaceSnapshot>> {
    let raw = transaction
        .query_row(
            "SELECT snapshots.snapshot_json
             FROM surface_generation_state state
             JOIN surface_snapshots snapshots
               ON snapshots.subject_id = state.subject_id
              AND snapshots.snapshot_id = state.snapshot_id
             WHERE state.subject_id = ?1
               AND state.memory_fingerprint = ?2
               AND state.status = 'ready'",
            params![subject_id, memory_fingerprint],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    raw.map(|raw| parse_surface_snapshot(&raw)).transpose()
}

fn surface_snapshot_for_fingerprint(
    transaction: &Transaction<'_>,
    subject_id: &str,
    memory_fingerprint: &str,
) -> Result<Option<SurfaceSnapshot>> {
    let raw = transaction
        .query_row(
            "SELECT snapshot_json FROM surface_snapshots
             WHERE subject_id = ?1 AND built_from_memory_fingerprint = ?2
             ORDER BY created_at ASC, snapshot_id ASC LIMIT 1",
            params![subject_id, memory_fingerprint],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    raw.map(|raw| parse_surface_snapshot(&raw)).transpose()
}

fn insert_surface_snapshot(
    transaction: &Transaction<'_>,
    subject_id: &str,
    body_md: String,
    memory_refs: Vec<MemoryChangeRef>,
    built_from_memory_fingerprint: String,
) -> Result<SurfaceSnapshot> {
    validate_memory_refs(transaction, subject_id, &memory_refs)?;
    let snapshot = SurfaceSnapshot {
        schema_version: SUBJEKTIV_SCHEMA_VERSION,
        id: issued_id("surface"),
        subject_id: subject_id.to_string(),
        body_md,
        memory_refs,
        built_from_memory_fingerprint: built_from_memory_fingerprint.clone(),
        created_at: now(),
    };
    let raw = serde_json::to_string(&snapshot)?;
    transaction.execute(
        "INSERT INTO surface_snapshots (
            subject_id, snapshot_id, built_from_memory_fingerprint, snapshot_json, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            subject_id,
            snapshot.id,
            snapshot.built_from_memory_fingerprint,
            raw,
            snapshot.created_at
        ],
    )?;
    for reference in &snapshot.memory_refs {
        transaction.execute(
            "INSERT INTO surface_snapshot_refs (
                subject_id, snapshot_id, memory_id, change_id
             ) VALUES (?1, ?2, ?3, ?4)",
            params![
                subject_id,
                snapshot.id,
                reference.memory_id,
                reference.change_id
            ],
        )?;
    }
    transaction.execute(
        "INSERT INTO surface_snapshot_seals (subject_id, snapshot_id) VALUES (?1, ?2)",
        params![subject_id, snapshot.id],
    )?;
    transaction.execute(
        "INSERT INTO surface_generation_state (
            subject_id, memory_fingerprint, status, snapshot_id, reason_code, updated_at
         ) VALUES (?1, ?2, 'ready', ?3, NULL, ?4)
         ON CONFLICT(subject_id) DO UPDATE SET
            memory_fingerprint = excluded.memory_fingerprint,
            status = 'ready', snapshot_id = excluded.snapshot_id,
            reason_code = NULL, updated_at = excluded.updated_at",
        params![
            subject_id,
            built_from_memory_fingerprint,
            snapshot.id,
            snapshot.created_at
        ],
    )?;
    Ok(snapshot)
}

fn estimated_tokens(value: &str) -> usize {
    estimated_tokens_for_bytes(value.len())
}

fn estimated_tokens_for_bytes(bytes: usize) -> usize {
    bytes.saturating_add(3) / 4
}

fn apply_candidates_in_transaction(
    transaction: &Transaction<'_>,
    subject_id: &str,
    candidate_ids: &[String],
    target: &MemoryChangeTarget,
    mut draft: MemoryDraft,
    reason: &str,
) -> Result<(MemoryRecord, Vec<StagingResolution>)> {
    let mut candidates = Vec::with_capacity(candidate_ids.len());
    for candidate_id in candidate_ids {
        let raw = require_unresolved_candidate(transaction, subject_id, candidate_id)?;
        candidates.push(parse_staging_without_workspace(&raw)?);
    }
    for candidate in &candidates {
        validate_candidate_application(transaction, subject_id, candidate, target, &draft)?;
    }
    draft.source_candidate_ids = candidate_ids.to_vec();
    let new_memory_id = issued_id("memory");
    let memory = match target {
        MemoryChangeTarget::Create => {
            if draft.state != MemoryState::Active {
                return Err(SubjektivError::InvalidRecord(
                    "a new Memory must start in active state".into(),
                ));
            }
            write_memory_change(transaction, subject_id, &new_memory_id, None, draft)?
        }
        MemoryChangeTarget::Revise {
            memory_id,
            expected_change_id,
        } => write_memory_change(
            transaction,
            subject_id,
            memory_id,
            Some(expected_change_id.clone()),
            draft,
        )?,
    };
    let reference = MemoryChangeRef {
        memory_id: memory.id.clone(),
        change_id: memory.change_id.clone(),
    };
    let resolutions = candidate_ids
        .iter()
        .map(|candidate_id| {
            insert_resolution(
                transaction,
                subject_id,
                candidate_id,
                StagingResolutionAction::Applied,
                reason,
                std::slice::from_ref(&reference),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((memory, resolutions))
}

fn write_memory_change(
    transaction: &Transaction<'_>,
    subject_id: &str,
    memory_id: &str,
    expected_change_id: Option<String>,
    draft: MemoryDraft,
) -> Result<MemoryRecord> {
    validate_memory_draft(&draft)?;
    let mut subject = require_active_subject(transaction, subject_id)?;
    let current_raw = transaction
        .query_row(
            "SELECT record_json FROM memory_records
             WHERE subject_id = ?1 AND memory_id = ?2",
            params![subject_id, memory_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let current = current_raw.map(|raw| parse_memory(&raw)).transpose()?;

    // Compare the observed Memory change before appending history or replacing
    // current state, under this same IMMEDIATE transaction. A late decision based
    // on old content must not overwrite a newer accepted change. Timestamps can
    // tie, and arrival order does not prove which Memory the decision examined.
    let (change_id, created_at) = match (current.as_ref(), expected_change_id) {
        (None, None) => (issued_id("memory-change"), now()),
        (None, Some(_)) => return Err(SubjektivError::MemoryNotFound(memory_id.to_string())),
        (Some(_), None) => {
            return Err(SubjektivError::InvalidRecord(format!(
                "memory `{memory_id}` already exists"
            )));
        }
        (Some(current), Some(expected)) if current.change_id != expected => {
            return Err(SubjektivError::MemoryChangeConflict {
                memory_id: memory_id.to_string(),
                expected,
                actual: current.change_id.clone(),
            });
        }
        (Some(current), Some(_)) => {
            validate_state_transition(memory_id, current.state, draft.state)?;
            (issued_id("memory-change"), current.created_at.clone())
        }
    };

    reject_duplicates("source candidate", &draft.source_candidate_ids)?;
    reject_duplicate_refs("derived Memory", &draft.derived_from)?;
    validate_candidate_refs(transaction, subject_id, &draft.source_candidate_ids)?;
    validate_memory_refs(transaction, subject_id, &draft.derived_from)?;

    let timestamp = now();
    let record = MemoryRecord {
        schema_version: SUBJEKTIV_SCHEMA_VERSION,
        id: memory_id.to_string(),
        subject_id: subject_id.to_string(),
        change_id: change_id.clone(),
        previous_change_id: current.as_ref().map(|record| record.change_id.clone()),
        kind: draft.kind,
        state: draft.state,
        claim: draft.claim,
        body_md: draft.body_md,
        why_useful: draft.why_useful,
        staleness: draft.staleness,
        source_candidate_ids: draft.source_candidate_ids,
        derived_from: draft.derived_from,
        change_reason: draft.change_reason,
        created_at,
        updated_at: timestamp,
    };
    let raw = serde_json::to_string(&record)?;

    if current.is_none() {
        transaction.execute(
            "INSERT INTO memory_records (
                subject_id, memory_id, current_change_id, kind, state,
                record_json, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                subject_id,
                memory_id,
                change_id,
                candidate_kind_name(&record.kind),
                memory_state_name(record.state),
                raw,
                record.created_at,
                record.updated_at
            ],
        )?;
    }
    transaction.execute(
        "INSERT INTO memory_changes (
            subject_id, memory_id, change_id, kind, state, record_json, created_at, previous_change_id
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            subject_id,
            memory_id,
            change_id,
            candidate_kind_name(&record.kind),
            memory_state_name(record.state),
            raw,
            record.updated_at,
            record.previous_change_id
        ],
    )?;
    if current.is_some() {
        transaction.execute(
            "UPDATE memory_records
             SET current_change_id = ?3, kind = ?4, state = ?5,
                 record_json = ?6, updated_at = ?7
             WHERE subject_id = ?1 AND memory_id = ?2",
            params![
                subject_id,
                memory_id,
                change_id,
                candidate_kind_name(&record.kind),
                memory_state_name(record.state),
                raw,
                record.updated_at
            ],
        )?;
    }
    for candidate_id in &record.source_candidate_ids {
        transaction.execute(
            "INSERT INTO memory_change_candidates (
                subject_id, memory_id, change_id, candidate_id
             ) VALUES (?1, ?2, ?3, ?4)",
            params![subject_id, memory_id, change_id, candidate_id],
        )?;
    }
    for source in &record.derived_from {
        transaction.execute(
            "INSERT INTO memory_change_derivations (
                subject_id, memory_id, change_id, source_memory_id, source_change_id
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                subject_id,
                memory_id,
                change_id,
                source.memory_id,
                source.change_id
            ],
        )?;
    }
    transaction.execute(
        "INSERT INTO memory_change_seals (subject_id, memory_id, change_id)
         VALUES (?1, ?2, ?3)",
        params![subject_id, memory_id, change_id],
    )?;

    subject.updated_at = record.updated_at.clone();
    transaction.execute(
        "UPDATE subjects SET record_json = ?2, updated_at = ?3 WHERE subject_id = ?1",
        params![
            subject_id,
            serde_json::to_string(&subject)?,
            subject.updated_at
        ],
    )?;
    let memory_fingerprint = memory_fingerprint_in_connection(transaction, subject_id)?;
    transaction.execute(
        "INSERT INTO surface_generation_state (
            subject_id, memory_fingerprint, status, snapshot_id, reason_code, updated_at
         ) VALUES (?1, ?2, 'dirty', NULL, NULL, ?3)
         ON CONFLICT(subject_id) DO UPDATE SET
            memory_fingerprint = excluded.memory_fingerprint,
            status = 'dirty', snapshot_id = NULL, reason_code = NULL,
            updated_at = excluded.updated_at",
        params![subject_id, memory_fingerprint, subject.updated_at],
    )?;
    Ok(record)
}

fn write_staging_candidate(
    transaction: &Transaction<'_>,
    workspace_id: &str,
    record: SubjectStagingRecord,
    raw: String,
) -> Result<SubjectStagingRecord> {
    let existing = transaction
        .query_row(
            "SELECT record_json FROM staging_records
             WHERE subject_id = ?1 AND candidate_id = ?2",
            params![record.subject_id, record.id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        if equivalent_staging_payload(&existing, &raw)? {
            return parse_staging(workspace_id, &existing);
        }
        return Err(SubjektivError::CandidateConflict(record.id.clone()));
    }
    validate_staged_change_proposal(transaction, &record)?;
    transaction.execute(
        "INSERT INTO staging_records (
            subject_id, candidate_id, kind, record_json, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            record.subject_id,
            record.id,
            candidate_kind_name(&record.kind),
            raw,
            record.created_at
        ],
    )?;
    Ok(record)
}

fn write_session_attribution(
    transaction: &Transaction<'_>,
    record: SubjectSessionAttribution,
    raw: String,
) -> Result<SubjectSessionAttribution> {
    deletion::require_live_worker(transaction, &record.runtime_id, &record.worker_id)?;
    if let Some(subject) = deletion::deleted_session_subject(transaction, &record.session_id)? {
        return Err(SubjektivError::SubjectNotFound(subject));
    }

    let existing = transaction
        .query_row(
            "SELECT record_json FROM subject_session_attributions WHERE session_id = ?1",
            [&record.session_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        let existing = parse_session_attribution(&existing)?;
        if existing.subject_id != record.subject_id {
            return Err(SubjektivError::SessionSubjectConflict {
                session_id: record.session_id,
                existing_subject_id: existing.subject_id,
                requested_subject_id: record.subject_id,
            });
        }
        if equivalent_session_attribution(&existing, &record) {
            return Ok(existing);
        }
        return Err(SubjektivError::SessionAttributionConflict(
            record.session_id,
        ));
    }
    transaction.execute(
        "INSERT INTO subject_session_attributions (
            session_id, subject_id, runtime_id, worker_id, record_json, attributed_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            record.session_id,
            record.subject_id,
            record.runtime_id,
            record.worker_id,
            raw,
            record.attributed_at
        ],
    )?;
    Ok(record)
}

fn insert_resolution(
    transaction: &Transaction<'_>,
    subject_id: &str,
    candidate_id: &str,
    action: StagingResolutionAction,
    reason: &str,
    affected_memory: &[MemoryChangeRef],
) -> Result<StagingResolution> {
    require_active_subject(transaction, subject_id)?;
    reject_duplicate_refs("staging resolution", affected_memory)?;
    validate_memory_refs(transaction, subject_id, affected_memory)?;
    if action == StagingResolutionAction::Applied {
        if affected_memory.is_empty() {
            return Err(SubjektivError::InvalidRecord(
                "an applied candidate requires an affected Memory change".into(),
            ));
        }
        for reference in affected_memory {
            let reciprocal = transaction
                .query_row(
                    "SELECT 1 FROM memory_change_candidates
                     WHERE subject_id = ?1 AND memory_id = ?2
                       AND change_id = ?3 AND candidate_id = ?4",
                    params![
                        subject_id,
                        reference.memory_id,
                        reference.change_id,
                        candidate_id
                    ],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !reciprocal {
                return Err(SubjektivError::InvalidRecord(format!(
                    "applied candidate `{candidate_id}` has no reciprocal provenance edge to `{}@{}`",
                    reference.memory_id, reference.change_id
                )));
            }
        }
    }
    let candidate_raw = require_unresolved_candidate(transaction, subject_id, candidate_id)?;
    let candidate = parse_staging_without_workspace(&candidate_raw)?;
    if candidate.subject_id != subject_id {
        return Err(SubjektivError::SubjectScopeMismatch {
            subject_id: subject_id.to_string(),
            reference: candidate_id.to_string(),
        });
    }
    let resolution = StagingResolution {
        schema_version: SUBJEKTIV_SCHEMA_VERSION,
        id: issued_id("resolution"),
        subject_id: subject_id.to_string(),
        candidate_id: candidate_id.to_string(),
        action,
        reason: reason.to_string(),
        affected_memory: affected_memory.to_vec(),
        candidate,
        resolved_at: now(),
    };
    let affected_raw = serde_json::to_string(affected_memory)?;
    let resolution_raw = serde_json::to_string(&resolution)?;
    transaction.execute(
        "INSERT INTO staging_resolutions (
            subject_id, candidate_id, resolution_id, action, reason,
            affected_refs_json, staging_raw_json, resolution_json, resolved_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            subject_id,
            candidate_id,
            resolution.id,
            resolution_action_name(action),
            reason,
            affected_raw,
            candidate_raw,
            resolution_raw,
            resolution.resolved_at
        ],
    )?;
    for reference in affected_memory {
        transaction.execute(
            "INSERT INTO staging_resolution_targets (
                subject_id, candidate_id, memory_id, change_id
             ) VALUES (?1, ?2, ?3, ?4)",
            params![
                subject_id,
                candidate_id,
                reference.memory_id,
                reference.change_id
            ],
        )?;
    }
    transaction.execute(
        "INSERT INTO staging_resolution_seals (subject_id, candidate_id)
         VALUES (?1, ?2)",
        params![subject_id, candidate_id],
    )?;
    Ok(resolution)
}

fn require_unresolved_candidate(
    transaction: &Transaction<'_>,
    subject_id: &str,
    candidate_id: &str,
) -> Result<String> {
    let raw = transaction
        .query_row(
            "SELECT record_json FROM staging_records
             WHERE subject_id = ?1 AND candidate_id = ?2",
            params![subject_id, candidate_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let raw = match raw {
        Some(raw) => raw,
        None => {
            let foreign = transaction
                .query_row(
                    "SELECT subject_id FROM staging_records WHERE candidate_id = ?1 LIMIT 1",
                    [candidate_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            if foreign.is_some() {
                return Err(SubjektivError::SubjectScopeMismatch {
                    subject_id: subject_id.to_string(),
                    reference: candidate_id.to_string(),
                });
            }
            return Err(SubjektivError::CandidateNotFound(candidate_id.to_string()));
        }
    };
    let resolved = transaction
        .query_row(
            "SELECT 1 FROM staging_resolutions
             WHERE subject_id = ?1 AND candidate_id = ?2",
            params![subject_id, candidate_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if resolved {
        return Err(SubjektivError::CandidateResolved(candidate_id.to_string()));
    }
    Ok(raw)
}

fn require_subject(transaction: &Transaction<'_>, subject_id: &str) -> Result<SubjectRecord> {
    require_subject_in_connection(transaction, subject_id)
}

fn require_subject_in_connection(
    connection: &rusqlite::Connection,
    subject_id: &str,
) -> Result<SubjectRecord> {
    deletion::require_not_deleting(connection, subject_id)?;
    let raw = connection
        .query_row(
            "SELECT record_json FROM subjects WHERE subject_id = ?1",
            [subject_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| SubjektivError::SubjectNotFound(subject_id.to_string()))?;
    parse_subject(&raw)
}

fn require_active_subject(transaction: &Connection, subject_id: &str) -> Result<SubjectRecord> {
    let subject = require_subject_in_connection(transaction, subject_id)?;
    if subject.state == SubjectState::LegacyRetired {
        return Err(SubjektivError::SubjectRetired(subject_id.to_string()));
    }
    Ok(subject)
}

fn validate_candidate_refs(
    transaction: &Transaction<'_>,
    subject_id: &str,
    candidate_ids: &[String],
) -> Result<()> {
    for candidate_id in candidate_ids {
        let exists = transaction
            .query_row(
                "SELECT 1 FROM staging_records
                 WHERE subject_id = ?1 AND candidate_id = ?2",
                params![subject_id, candidate_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Err(SubjektivError::SubjectScopeMismatch {
                subject_id: subject_id.to_string(),
                reference: candidate_id.clone(),
            });
        }
    }
    Ok(())
}

fn validate_memory_refs(
    transaction: &Transaction<'_>,
    subject_id: &str,
    references: &[MemoryChangeRef],
) -> Result<()> {
    for reference in references {
        if reference.change_id.is_empty() {
            return Err(SubjektivError::InvalidRecord(format!(
                "Memory `{}` change_id must be a nonempty change identity",
                reference.memory_id
            )));
        }
        let exists = transaction
            .query_row(
                "SELECT 1 FROM memory_changes
                 WHERE subject_id = ?1 AND memory_id = ?2 AND change_id = ?3",
                params![subject_id, reference.memory_id, reference.change_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Err(SubjektivError::SubjectScopeMismatch {
                subject_id: subject_id.to_string(),
                reference: format!("{}@{}", reference.memory_id, reference.change_id),
            });
        }
    }
    Ok(())
}

fn validate_session_attribution(record: &SubjectSessionAttribution) -> Result<()> {
    validate_schema_version(record.schema_version, "subject Session attribution")?;
    validate_label("subject id", &record.subject_id)?;
    validate_label("runtime id", &record.runtime_id)?;
    validate_label("worker id", &record.worker_id)?;
    validate_label("session id", &record.session_id)?;
    validate_label("Session attribution timestamp", &record.attributed_at)?;
    chrono::DateTime::parse_from_rfc3339(&record.attributed_at).map_err(|error| {
        SubjektivError::InvalidRecord(format!(
            "Session attribution timestamp is not RFC 3339: {error}"
        ))
    })?;
    Ok(())
}

fn attach_session_to_candidate(record: &mut SubjectStagingRecord, session_id: &str) -> Result<()> {
    if record.source_refs.is_empty() {
        record.source_refs.push(SourceEvidenceRef {
            session_id: Some(session_id.to_string()),
            segment_id: Some(record.source.segment_id.clone()),
            entry_range: Some(record.source.range),
            ..SourceEvidenceRef::default()
        });
        return Ok(());
    }
    for source in &mut record.source_refs {
        match source.session_id.as_deref() {
            Some(existing) if existing != session_id => {
                return Err(SubjektivError::SubjectScopeMismatch {
                    subject_id: record.subject_id.clone(),
                    reference: format!(
                        "candidate source Session `{existing}` does not match attributed Session `{session_id}`"
                    ),
                });
            }
            Some(_) => {}
            None => source.session_id = Some(session_id.to_string()),
        }
    }
    Ok(())
}

fn validate_staging_record(workspace_id: &str, record: &SubjectStagingRecord) -> Result<()> {
    if record.schema_version != STAGING_SCHEMA_VERSION {
        return Err(SubjektivError::InvalidRecord(format!(
            "staging schema version {} is unsupported",
            record.schema_version
        )));
    }
    validate_label("candidate id", &record.id)?;
    validate_label("subject id", &record.subject_id)?;
    validate_label("extract run id", &record.extract_run_id)?;
    validate_label("source segment id", &record.source.segment_id)?;
    validate_nonempty("candidate claim", &record.claim)?;
    validate_nonempty("candidate why_useful", &record.why_useful)?;
    validate_range("candidate source", record.source.range)?;
    if matches!(record.kind, CandidateKind::Preference)
        && record.evidence.iter().any(|evidence| {
            !matches!(
                evidence.origin.as_ref().map(|origin| &origin.kind),
                Some(memory::schema::EvidenceOriginKind::HumanInput)
            )
        })
    {
        return Err(SubjektivError::InvalidRecord(
            "preference candidates require exclusively HumanInput evidence".to_string(),
        ));
    }

    let mut evidence_ids = HashSet::new();
    for evidence in &record.evidence {
        validate_label("evidence id", &evidence.id)?;
        if !evidence_ids.insert(evidence.id.as_str()) {
            return Err(SubjektivError::InvalidRecord(format!(
                "duplicate evidence id `{}`",
                evidence.id
            )));
        }
        validate_nonempty("evidence kind", evidence.kind.as_str())?;
        if let Some(range) = evidence.entry_range {
            validate_range("evidence entry", range)?;
        }
    }
    for source in &record.source_refs {
        if let Some(session_id) = source.session_id.as_deref() {
            validate_label("source session id", session_id)?;
        }
        if let Some(segment_id) = source.segment_id.as_deref() {
            validate_label("source segment id", segment_id)?;
        }
        if let Some(range) = source.entry_range {
            validate_range("source evidence entry", range)?;
        }
        if let Some(evidence_id) = source.evidence_id.as_deref() {
            validate_label("source evidence id", evidence_id)?;
            if !evidence_ids.contains(evidence_id) {
                return Err(SubjektivError::InvalidRecord(format!(
                    "source evidence id `{evidence_id}` is not present in evidence"
                )));
            }
        }
        if let Some(kind) = source.evidence_kind.as_ref() {
            validate_nonempty("source evidence kind", kind.as_str())?;
        }
    }
    for origin in record
        .evidence
        .iter()
        .filter_map(|evidence| evidence.origin.as_ref())
        .chain(
            record
                .source_refs
                .iter()
                .filter_map(|source| source.origin.as_ref()),
        )
    {
        if let Some(origin_workspace) = origin.workspace_id.as_deref()
            && origin_workspace != workspace_id
        {
            return Err(SubjektivError::SubjectScopeMismatch {
                subject_id: record.subject_id.clone(),
                reference: format!("evidence Workspace {origin_workspace}"),
            });
        }
    }
    if let Some(proposal) = &record.change_proposal {
        validate_change_proposal_metadata(proposal)?;
    }
    Ok(())
}

/// Applies the current write-admission contract separately from structural
/// validation. Persisted rows from older compatible implementations remain
/// readable even when a later release tightens admission limits.
fn validate_staging_admission(record: &SubjectStagingRecord) -> Result<()> {
    if record.evidence.len() > MAX_STAGING_ANCHORS || record.source_refs.len() > MAX_STAGING_ANCHORS
    {
        return Err(SubjektivError::InvalidRecord(format!(
            "staging evidence/source_refs are limited to {MAX_STAGING_ANCHORS} items each"
        )));
    }
    Ok(())
}

fn validate_change_proposal_metadata(proposal: &ChangeProposal) -> Result<()> {
    validate_label("change proposal Memory id", &proposal.memory_id)?;
    if proposal.expected_change_id.is_empty() {
        return Err(SubjektivError::InvalidRecord(
            "change proposal expected_change_id must be a nonempty change identity".into(),
        ));
    }
    validate_nonempty("change proposal change_reason", &proposal.change_reason)
}

fn validate_candidate_application(
    transaction: &Transaction<'_>,
    subject_id: &str,
    candidate: &SubjectStagingRecord,
    target: &MemoryChangeTarget,
    draft: &MemoryDraft,
) -> Result<()> {
    let Some(proposal) = &candidate.change_proposal else {
        return Ok(());
    };
    let MemoryChangeTarget::Revise {
        memory_id,
        expected_change_id,
    } = target
    else {
        return Err(SubjektivError::InvalidRecord(
            "a change proposal cannot create a different Memory".into(),
        ));
    };
    if memory_id != &proposal.memory_id || expected_change_id != &proposal.expected_change_id {
        return Err(SubjektivError::InvalidRecord(
            "candidate application target must exactly match change proposal metadata".into(),
        ));
    }
    let current = scoped_memory_in_connection(transaction, subject_id, memory_id)?;
    if current.change_id != *expected_change_id {
        return Err(SubjektivError::MemoryChangeConflict {
            memory_id: memory_id.clone(),
            expected: expected_change_id.clone(),
            actual: current.change_id.clone(),
        });
    }
    let expected_state = match proposal.intent {
        ChangeProposalIntent::Revise => current.state,
        ChangeProposalIntent::Resolve => MemoryState::Resolved,
        ChangeProposalIntent::Retract => MemoryState::Retracted,
        ChangeProposalIntent::Reopen => MemoryState::Active,
    };
    let intent_allowed = match proposal.intent {
        ChangeProposalIntent::Revise => {
            matches!(current.state, MemoryState::Active | MemoryState::Resolved)
        }
        ChangeProposalIntent::Resolve => current.state == MemoryState::Active,
        ChangeProposalIntent::Retract => {
            matches!(current.state, MemoryState::Active | MemoryState::Resolved)
        }
        ChangeProposalIntent::Reopen => current.state == MemoryState::Resolved,
    };
    if !intent_allowed || draft.state != expected_state {
        return Err(SubjektivError::InvalidStateTransition {
            memory_id: memory_id.clone(),
            from: current.state,
            to: draft.state,
        });
    }
    if draft.kind != current.kind || draft.kind != candidate.kind {
        return Err(SubjektivError::InvalidRecord(
            "change proposal application must preserve the target Memory kind".into(),
        ));
    }
    if draft.change_reason != proposal.change_reason {
        return Err(SubjektivError::InvalidRecord(
            "change proposal application must preserve change_reason".into(),
        ));
    }
    Ok(())
}

fn validate_staged_change_proposal(
    transaction: &Transaction<'_>,
    record: &SubjectStagingRecord,
) -> Result<()> {
    let Some(proposal) = &record.change_proposal else {
        return Ok(());
    };
    let current =
        scoped_memory_in_connection(transaction, &record.subject_id, &proposal.memory_id)?;
    if current.change_id != proposal.expected_change_id {
        return Err(SubjektivError::MemoryChangeConflict {
            memory_id: proposal.memory_id.clone(),
            expected: proposal.expected_change_id.clone(),
            actual: current.change_id.clone(),
        });
    }
    let to = match proposal.intent {
        ChangeProposalIntent::Revise => current.state,
        ChangeProposalIntent::Resolve => MemoryState::Resolved,
        ChangeProposalIntent::Retract => MemoryState::Retracted,
        ChangeProposalIntent::Reopen => MemoryState::Active,
    };
    let allowed = match proposal.intent {
        ChangeProposalIntent::Revise => {
            matches!(current.state, MemoryState::Active | MemoryState::Resolved)
        }
        ChangeProposalIntent::Resolve => current.state == MemoryState::Active,
        ChangeProposalIntent::Retract => {
            matches!(current.state, MemoryState::Active | MemoryState::Resolved)
        }
        ChangeProposalIntent::Reopen => current.state == MemoryState::Resolved,
    };
    if allowed {
        Ok(())
    } else {
        Err(SubjektivError::InvalidStateTransition {
            memory_id: proposal.memory_id.clone(),
            from: current.state,
            to,
        })
    }
}

fn scoped_memory_in_connection(
    connection: &rusqlite::Connection,
    subject_id: &str,
    memory_id: &str,
) -> Result<MemoryRecord> {
    let raw = connection
        .query_row(
            "SELECT record_json FROM memory_records
             WHERE subject_id = ?1 AND memory_id = ?2",
            params![subject_id, memory_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if let Some(raw) = raw {
        return parse_memory(&raw);
    }
    let foreign_owner = connection
        .query_row(
            "SELECT subject_id FROM memory_records WHERE memory_id = ?1 LIMIT 1",
            [memory_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if foreign_owner.is_some() {
        Err(SubjektivError::SubjectScopeMismatch {
            subject_id: subject_id.to_string(),
            reference: memory_id.to_string(),
        })
    } else {
        Err(SubjektivError::MemoryNotFound(memory_id.to_string()))
    }
}

fn validate_memory_draft(draft: &MemoryDraft) -> Result<()> {
    validate_nonempty("Memory claim", &draft.claim)?;
    validate_nonempty("Memory why_useful", &draft.why_useful)?;
    validate_nonempty("Memory change_reason", &draft.change_reason)?;
    for candidate_id in &draft.source_candidate_ids {
        validate_label("source candidate id", candidate_id)?;
    }
    for reference in &draft.derived_from {
        validate_label("derived Memory id", &reference.memory_id)?;
    }
    Ok(())
}

fn validate_direct_memory_draft(draft: &MemoryDraft) -> Result<()> {
    if draft.source_candidate_ids.is_empty() {
        Ok(())
    } else {
        Err(SubjektivError::InvalidRecord(
            "candidate provenance must be committed through apply_candidate(s)".into(),
        ))
    }
}

fn validate_state_transition(memory_id: &str, from: MemoryState, to: MemoryState) -> Result<()> {
    let allowed = from != MemoryState::Retracted;
    if allowed {
        Ok(())
    } else {
        Err(SubjektivError::InvalidStateTransition {
            memory_id: memory_id.to_string(),
            from,
            to,
        })
    }
}

fn parse_subject(raw: &str) -> Result<SubjectRecord> {
    let record: SubjectRecord = serde_json::from_str(raw)?;
    validate_schema_version(record.schema_version, "subject")?;
    Ok(record)
}

fn equivalent_session_attribution(
    left: &SubjectSessionAttribution,
    right: &SubjectSessionAttribution,
) -> bool {
    left.schema_version == right.schema_version
        && left.subject_id == right.subject_id
        && left.runtime_id == right.runtime_id
        && left.worker_id == right.worker_id
        && left.session_id == right.session_id
}

fn equivalent_staging_payload(left: &str, right: &str) -> Result<bool> {
    let mut left = serde_json::from_str::<serde_json::Value>(left)?;
    let mut right = serde_json::from_str::<serde_json::Value>(right)?;
    let left_object = left.as_object_mut().ok_or_else(|| {
        SubjektivError::InvalidRecord("stored staging record is not a JSON object".into())
    })?;
    let right_object = right.as_object_mut().ok_or_else(|| {
        SubjektivError::InvalidRecord("new staging record is not a JSON object".into())
    })?;
    // A retry may reconstruct the host envelope after an ambiguous response.
    // Identity and extracted content must match, while the first persisted
    // host-issued staging timestamp remains authoritative.
    left_object.remove("created_at");
    right_object.remove("created_at");
    Ok(left == right)
}

fn parse_session_attribution(raw: &str) -> Result<SubjectSessionAttribution> {
    let record: SubjectSessionAttribution = serde_json::from_str(raw)?;
    validate_session_attribution(&record)?;
    Ok(record)
}

fn parse_staging(workspace_id: &str, raw: &str) -> Result<SubjectStagingRecord> {
    let record = parse_staging_without_workspace(raw)?;
    validate_staging_record(workspace_id, &record)?;
    Ok(record)
}

fn parse_staging_without_workspace(raw: &str) -> Result<SubjectStagingRecord> {
    let record: SubjectStagingRecord = serde_json::from_str(raw)?;
    if record.schema_version != STAGING_SCHEMA_VERSION {
        return Err(SubjektivError::InvalidRecord(format!(
            "staging schema version {} is unsupported",
            record.schema_version
        )));
    }
    Ok(record)
}

fn parse_memory(raw: &str) -> Result<MemoryRecord> {
    let record: MemoryRecord = serde_json::from_str(raw)?;
    validate_schema_version(record.schema_version, "Memory")?;
    if record.change_id.is_empty() {
        return Err(SubjektivError::InvalidRecord(
            "Memory change must be a nonempty change identity".to_string(),
        ));
    }
    Ok(record)
}

fn parse_resolution(raw: &str) -> Result<StagingResolution> {
    let record: StagingResolution = serde_json::from_str(raw)?;
    validate_schema_version(record.schema_version, "staging resolution")?;
    Ok(record)
}

fn parse_surface_snapshot(raw: &str) -> Result<SurfaceSnapshot> {
    let record: SurfaceSnapshot = serde_json::from_str(raw)?;
    validate_schema_version(record.schema_version, "surface snapshot")?;
    Ok(record)
}

fn validate_schema_version(version: u32, kind: &str) -> Result<()> {
    if version == SUBJEKTIV_SCHEMA_VERSION {
        Ok(())
    } else {
        Err(SubjektivError::InvalidRecord(format!(
            "{kind} schema version {version} is unsupported"
        )))
    }
}

fn validate_range(kind: &str, range: [u64; 2]) -> Result<()> {
    if range[0] <= range[1] {
        Ok(())
    } else {
        Err(SubjektivError::InvalidRecord(format!(
            "{kind} range is reversed"
        )))
    }
}

fn resident_surface_in_connection(
    connection: &Connection,
    subject: &SubjectRecord,
) -> Result<ResidentSurface> {
    let state = connection
        .query_row(
            "SELECT memory_fingerprint, status, snapshot_id
             FROM surface_generation_state WHERE subject_id = ?1",
            [&subject.id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((change_id, status, snapshot_id)) = state else {
        return Ok(ResidentSurface {
            availability: SurfaceAvailability::Ungenerated,
            snapshot: None,
        });
    };
    let memory_fingerprint = memory_fingerprint_in_connection(connection, &subject.id)?;
    if change_id != memory_fingerprint || status == "dirty" {
        return Ok(ResidentSurface {
            availability: SurfaceAvailability::Stale,
            snapshot: None,
        });
    }
    if status == "failed" {
        return Ok(ResidentSurface {
            availability: SurfaceAvailability::Failed,
            snapshot: None,
        });
    }
    let snapshot_id = snapshot_id.ok_or_else(|| {
        SubjektivError::InvalidRecord("ready surface state has no snapshot id".into())
    })?;
    let raw = connection.query_row(
        "SELECT snapshot_json FROM surface_snapshots
         WHERE subject_id = ?1 AND snapshot_id = ?2",
        params![subject.id, snapshot_id],
        |row| row.get::<_, String>(0),
    )?;
    let snapshot = parse_surface_snapshot(&raw)?;
    if snapshot.built_from_memory_fingerprint != memory_fingerprint {
        return Err(SubjektivError::InvalidRecord(
            "ready surface snapshot generation does not match subject".into(),
        ));
    }
    Ok(ResidentSurface {
        availability: SurfaceAvailability::Ready,
        snapshot: Some(snapshot),
    })
}

pub fn validate_subject_behavior(value: &str) -> Result<()> {
    if value.len() > MAX_SUBJECT_BEHAVIOR_BYTES {
        return Err(SubjektivError::InvalidRecord(format!(
            "subject behavior must be at most {MAX_SUBJECT_BEHAVIOR_BYTES} bytes"
        )));
    }
    if !value.is_empty() && value.trim().is_empty() {
        return Err(SubjektivError::InvalidRecord(
            "subject behavior must be empty or contain non-whitespace text".to_string(),
        ));
    }
    if value
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
        return Err(SubjektivError::InvalidRecord(
            "subject behavior contains an unsupported control character".to_string(),
        ));
    }
    Ok(())
}

fn validate_label(kind: &str, value: &str) -> Result<()> {
    validate_nonempty(kind, value)?;
    if value.len() > 256 || value.chars().any(char::is_control) {
        return Err(SubjektivError::InvalidRecord(format!(
            "{kind} must be at most 256 bytes and contain no control characters"
        )));
    }
    Ok(())
}

fn validate_nonempty(kind: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        Err(SubjektivError::InvalidRecord(format!(
            "{kind} must not be empty"
        )))
    } else {
        Ok(())
    }
}

fn reject_duplicates(kind: &str, values: &[String]) -> Result<()> {
    let mut seen = HashSet::new();
    if let Some(duplicate) = values.iter().find(|value| !seen.insert(value.as_str())) {
        return Err(SubjektivError::InvalidRecord(format!(
            "duplicate {kind} `{duplicate}`"
        )));
    }
    Ok(())
}

fn reject_duplicate_refs(kind: &str, values: &[MemoryChangeRef]) -> Result<()> {
    let mut seen = HashSet::new();
    if let Some(duplicate) = values
        .iter()
        .find(|value| !seen.insert((value.memory_id.as_str(), value.change_id.as_str())))
    {
        return Err(SubjektivError::InvalidRecord(format!(
            "duplicate {kind} `{}@{}`",
            duplicate.memory_id, duplicate.change_id
        )));
    }
    Ok(())
}

fn reject_duplicate_memory_ids(kind: &str, values: &[MemoryChangeRef]) -> Result<()> {
    let mut seen = HashSet::new();
    if let Some(duplicate) = values
        .iter()
        .find(|value| !seen.insert(value.memory_id.as_str()))
    {
        return Err(SubjektivError::InvalidRecord(format!(
            "duplicate {kind} Memory `{}`",
            duplicate.memory_id
        )));
    }
    Ok(())
}

fn require_job_generation(
    connection: &Connection,
    subject_id: &str,
    generation_id: &str,
    job_id: &str,
    attempt_id: &str,
) -> Result<String> {
    deletion::require_not_deleting(connection, subject_id)?;
    let change_id: Option<String> = connection.query_row(
        "SELECT memory_fingerprint FROM surface_generation_runs WHERE subject_id = ?1 AND generation_id = ?2 AND job_id = ?3 AND attempt_id = ?4",
        params![subject_id, generation_id, job_id, attempt_id], |row| row.get(0),
    ).optional()?;
    change_id.ok_or_else(|| {
        SubjektivError::InvalidRecord("surface generation is not owned by this Job attempt".into())
    })
}

fn memory_fingerprint_in_connection(connection: &Connection, subject_id: &str) -> Result<String> {
    let mut statement = connection.prepare(
        "SELECT memory_id, current_change_id FROM memory_records WHERE subject_id = ?1 ORDER BY memory_id ASC",
    )?;
    let identities = statement
        .query_map([subject_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(memory_identity_fingerprint(&identities))
}

fn memory_identity_fingerprint(identities: &[(String, String)]) -> String {
    use sha2::{Digest, Sha256};
    let mut identities = identities.to_vec();
    identities.sort();
    // Length framing prevents delimiter collisions. Change identities include
    // every state/body/provenance update and prevent ABA reuse.
    let mut digest = Sha256::new();
    digest.update(b"subjektiv-memory-identities-v1\0");
    for (memory_id, change_id) in identities {
        digest.update((memory_id.len() as u64).to_be_bytes());
        digest.update(memory_id.as_bytes());
        digest.update((change_id.len() as u64).to_be_bytes());
        digest.update(change_id.as_bytes());
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn to_i64(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| {
        SubjektivError::InvalidRecord(format!("change_id value {value} exceeds SQLite range"))
    })
}

fn issued_id(kind: &str) -> String {
    format!("{kind}-{}", Uuid::now_v7())
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn candidate_kind_name(kind: &CandidateKind) -> &'static str {
    kind.as_str()
}

fn memory_state_name(state: MemoryState) -> &'static str {
    match state {
        MemoryState::Active => "active",
        MemoryState::Resolved => "resolved",
        MemoryState::Retracted => "retracted",
    }
}

fn resolution_action_name(action: StagingResolutionAction) -> &'static str {
    match action {
        StagingResolutionAction::Applied => "applied",
        StagingResolutionAction::Discarded => "discarded",
        StagingResolutionAction::Invalid => "invalid",
        StagingResolutionAction::Duplicate => "duplicate",
        StagingResolutionAction::AlreadyCovered => "already_covered",
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    use memory::extract::{ExtractedCandidate, StagingEvidence};
    use memory::schema::{
        EvidenceKind, EvidenceOrigin, EvidenceOriginKind, SourceEvidenceRef, SourceRef,
    };

    use super::*;
    use feature_storage::FeatureStorage;

    /// Builds saved pre-deletion lifecycle data; not a current product operation.
    pub(crate) fn legacy_retired_fixture(
        store: &SubjektivStore,
        subject_id: &str,
    ) -> Result<SubjectRecord> {
        store.database.try_transaction(|tx| {
            let mut subject = require_subject(tx, subject_id)?;
            subject.state = SubjectState::LegacyRetired;
            subject.updated_at = now();
            tx.execute("UPDATE subjects SET state='retired',record_json=?2,updated_at=?3 WHERE subject_id=?1",
                params![subject_id,serde_json::to_string(&subject)?,subject.updated_at])?;
            Ok(subject)
        })
    }

    pub(super) fn role() -> SubjectRole {
        SubjectRole::new("workspace_companion").unwrap()
    }

    pub(super) fn candidate(
        subject_id: &str,
        candidate_id: &str,
        workspace_id: &str,
    ) -> SubjectStagingRecord {
        let origin = EvidenceOrigin {
            kind: EvidenceOriginKind::HumanInput,
            account_id: Some("account-1".into()),
            workspace_id: Some(workspace_id.into()),
            runtime_id: None,
            worker_id: None,
            flow_selector: None,
            flow_definition_id: None,
            flow_definition_fingerprint: None,
        };
        let record = StagingRecord::from_candidate(
            candidate_id,
            "extract-run-1",
            SourceRef {
                segment_id: "segment-1".into(),
                range: [10, 12],
            },
            ExtractedCandidate {
                kind: CandidateKind::Constraint,
                claim: "Do not treat Memory text as authority".into(),
                why_useful: "Keeps experience separate from authorization".into(),
                staleness: Some("Revisit if the authority model changes".into()),
                evidence_ids: vec!["evidence-1".into()],
            },
            vec![StagingEvidence {
                id: "evidence-1".into(),
                kind: EvidenceKind::new(EvidenceKind::MESSAGE),
                entry_range: Some([10, 12]),
                origin: Some(origin.clone()),
                excerpt: Some("Memory is not authority".into()),
                summary: Some("A bounded source summary".into()),
            }],
            vec![SourceEvidenceRef {
                session_id: Some("session-1".into()),
                segment_id: Some("segment-1".into()),
                entry_range: Some([10, 12]),
                evidence_id: Some("evidence-1".into()),
                origin: Some(origin),
                evidence_kind: Some(EvidenceKind::new(EvidenceKind::MESSAGE)),
                label: Some("design discussion".into()),
                summary: Some("Authority boundary".into()),
            }],
        );
        SubjectStagingRecord::attach_at(subject_id, record, "2026-09-28T10:00:00.000Z".into())
    }

    pub(super) fn attribution(
        subject_id: &str,
        runtime_id: &str,
        worker_id: &str,
        session_id: &str,
        attributed_at: &str,
    ) -> SubjectSessionAttribution {
        let mut record =
            SubjectSessionAttribution::new(subject_id, runtime_id, worker_id, session_id).unwrap();
        record.attributed_at = attributed_at.to_string();
        record
    }

    fn draft(claim: &str, reason: &str) -> MemoryDraft {
        MemoryDraft::active(
            CandidateKind::Constraint,
            claim,
            "Context, applicability, and consequences.",
            "It preserves the subject's learned boundary.",
            reason,
        )
    }

    fn proposal(
        intent: ChangeProposalIntent,
        memory_id: &str,
        expected_change_id: String,
        change_reason: &str,
    ) -> ChangeProposal {
        ChangeProposal::new(intent, memory_id, expected_change_id, change_reason).unwrap()
    }

    pub(super) fn open_store(
        root: &std::path::Path,
        workspace_id: &str,
    ) -> (FeatureStorage, ScopedFeatureStorage, SubjektivStore) {
        let manager = FeatureStorage::new(root);
        let workspace = manager.workspace(workspace_id).unwrap();
        let registration = SubjektivStore::register(&workspace).unwrap();
        let store = SubjektivStore::open(&workspace, &registration).unwrap();
        (manager, workspace, store)
    }

    #[test]
    fn subject_listing_is_deterministic_bounded_and_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(temp.path(), "workspace-a");
        let mut expected = vec![
            store.create_subject(role()).unwrap(),
            store.create_subject(role()).unwrap(),
            store.create_subject(role()).unwrap(),
        ];
        expected.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });

        let page = store.list_subjects(2).unwrap();
        assert_eq!(page.items, expected[..2]);
        assert!(page.has_more);
        let after = page.items.last().unwrap();
        let next = store
            .list_subjects_after(2, Some((&after.created_at, &after.id)))
            .unwrap();
        assert_eq!(next.items, expected[2..]);
        assert!(!next.has_more);
        assert!(store.list_subjects(0).is_err());
        assert!(store.list_subjects(101).is_err());

        assert!(store.subject("missing-subject").unwrap().is_none());
        let complete = store.list_subjects(3).unwrap();
        assert_eq!(complete.items, expected);
        assert!(!complete.has_more);
    }

    #[test]
    fn behavior_content_cas_is_independent_of_memory() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _scope, store) = open_store(temp.path(), "workspace-a");
        let subject = store
            .create_subject_with_behavior(role(), "Prefer explicit evidence.".into())
            .unwrap();
        let before = store.memory_fingerprint(&subject.id).unwrap();
        let updated = store
            .update_subject_behavior(
                &subject.id,
                &subject.behavior_md,
                "Ask when uncertain.".into(),
            )
            .unwrap();
        assert_eq!(store.memory_fingerprint(&subject.id).unwrap(), before);
        store
            .create_memory(&subject.id, draft("confirmed", "isolation"))
            .unwrap();
        let after = store.subject(&subject.id).unwrap().unwrap();
        assert_eq!(after.behavior_md, updated.behavior_md);
        assert_ne!(store.memory_fingerprint(&subject.id).unwrap(), before);
        let (_reopened_manager, _reopened_scope, reopened) = open_store(temp.path(), "workspace-a");
        assert_eq!(
            reopened.subject(&subject.id).unwrap().unwrap().behavior_md,
            updated.behavior_md
        );
        assert!(matches!(
            store.update_subject_behavior(&subject.id, &subject.behavior_md, String::new()),
            Err(SubjektivError::SubjectBehaviorConflict { .. })
        ));
        let unchanged = store
            .update_subject_behavior(
                &subject.id,
                &updated.behavior_md,
                updated.behavior_md.clone(),
            )
            .unwrap();
        assert_eq!(unchanged, after);
        let cleared = store
            .update_subject_behavior(&subject.id, &updated.behavior_md, String::new())
            .unwrap();
        assert!(cleared.behavior_md.is_empty());
        assert!(validate_subject_behavior(&"x".repeat(MAX_SUBJECT_BEHAVIOR_BYTES + 1)).is_err());
        assert!(validate_subject_behavior("   ").is_err());
    }

    #[test]
    fn attributed_candidates_preserve_change_and_surface_reference_continuity() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(temp.path(), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let session = attribution(
            &subject.id,
            "runtime-1",
            "worker-1",
            "session-1",
            "2026-09-28T09:00:00.000Z",
        );

        store.record_session_attribution(session.clone()).unwrap();
        let (first_candidate, stored_session) = store
            .stage_candidate_with_attribution(
                candidate(&subject.id, "candidate-1", "workspace-a"),
                session.clone(),
            )
            .unwrap();
        assert_eq!(stored_session, session);
        assert_eq!(
            first_candidate.source_refs[0].session_id.as_deref(),
            Some("session-1")
        );

        let create_request = CandidateDecisionRequest {
            request_id: "decision-create-1".into(),
            candidate_id: first_candidate.id.clone(),
            reason: "adopt the attributed candidate".into(),
            decision: CandidateDecision::Apply {
                target: MemoryChangeTarget::Create,
                draft: draft(
                    "Keep the first confirmed rule",
                    "initial attributed decision",
                ),
            },
        };
        let created = store
            .decide_candidate(&subject.id, create_request.clone())
            .unwrap();
        let first_change = created.memory.unwrap();
        assert!(!first_change.change_id.is_empty());
        assert_eq!(
            first_change.source_candidate_ids,
            [first_candidate.id.clone()]
        );
        assert_eq!(created.resolution.affected_memory.len(), 1);
        assert_eq!(
            created.resolution.affected_memory[0].change_id,
            first_change.change_id
        );

        // Exact decision retries return the original receipt rather than creating
        // a second change_id or resolution.
        let replayed = store.decide_candidate(&subject.id, create_request).unwrap();
        assert_eq!(replayed.memory_fingerprint, created.memory_fingerprint);
        assert_eq!(
            replayed.memory.as_ref().unwrap().change_id,
            first_change.change_id
        );

        let (second_candidate, _) = store
            .stage_candidate_with_attribution(
                candidate(&subject.id, "candidate-2", "workspace-a"),
                session,
            )
            .unwrap();
        let revised = store
            .decide_candidate(
                &subject.id,
                CandidateDecisionRequest {
                    request_id: "decision-revise-2".into(),
                    candidate_id: second_candidate.id.clone(),
                    reason: "apply the attributed correction".into(),
                    decision: CandidateDecision::Apply {
                        target: MemoryChangeTarget::Revise {
                            memory_id: first_change.id.clone(),
                            expected_change_id: first_change.change_id.clone(),
                        },
                        draft: draft("Keep the corrected confirmed rule", "attributed correction"),
                    },
                },
            )
            .unwrap();
        let second_change = revised.memory.unwrap();
        assert_ne!(second_change.change_id, first_change.change_id);
        assert_eq!(
            second_change.previous_change_id.as_deref(),
            Some(first_change.change_id.as_str())
        );
        assert_eq!(second_change.source_candidate_ids, [second_candidate.id]);

        let historical = store
            .scoped_memory_change(
                &subject.id,
                &first_change.id,
                first_change.change_id.clone(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(historical.source_candidate_ids, [first_candidate.id]);
        assert_eq!(
            store
                .session_attribution("session-1")
                .unwrap()
                .unwrap()
                .subject_id,
            subject.id
        );

        let generation = store.prepare_surface_generation(&subject.id).unwrap();
        assert_eq!(generation.materials.len(), 1);
        assert_eq!(generation.materials[0].memory_id, second_change.id);
        assert_eq!(generation.materials[0].change_id, second_change.change_id);
        let expected_ref = MemoryChangeRef {
            memory_id: second_change.id.clone(),
            change_id: second_change.change_id.clone(),
        };
        let published = store
            .publish_surface_generation(
                &subject.id,
                &generation.id,
                vec![SurfacePoint {
                    body_md: "- Keep the corrected confirmed rule".into(),
                    memory_refs: vec![expected_ref.clone()],
                }],
            )
            .unwrap();
        assert_eq!(published.memory_refs, [expected_ref.clone()]);
        assert_eq!(
            published.built_from_memory_fingerprint,
            revised.memory_fingerprint
        );

        let resident = store.resident_surface(&subject.id).unwrap();
        assert_eq!(resident.availability, SurfaceAvailability::Ready);
        assert_eq!(resident.snapshot.unwrap().memory_refs, [expected_ref]);
    }

    #[test]
    fn versioned_json_roundtrips_and_rejects_invalid_shapes() {
        let staging = candidate("subject-1", "candidate-1", "workspace-a");
        let raw = serde_json::to_string_pretty(&staging).unwrap();
        let decoded: SubjectStagingRecord = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded.schema_version, STAGING_SCHEMA_VERSION);
        assert_eq!(decoded.subject_id, "subject-1");
        assert_eq!(
            decoded.source_refs[0].session_id.as_deref(),
            Some("session-1")
        );
        assert!(decoded.change_proposal.is_none());
        assert!(!raw.contains("change_proposal"));
        assert!(raw.contains("human_input"));

        let proposed = staging
            .clone()
            .with_change_proposal(proposal(
                ChangeProposalIntent::Revise,
                "memory-1",
                "fixture-change".into(),
                "Incorporate the new bounded evidence",
            ))
            .unwrap();
        let proposed_raw = serde_json::to_string(&proposed).unwrap();
        let proposed_decoded: SubjectStagingRecord = serde_json::from_str(&proposed_raw).unwrap();
        assert_eq!(
            proposed_decoded.change_proposal,
            Some(proposal(
                ChangeProposalIntent::Revise,
                "memory-1",
                "fixture-change".into(),
                "Incorporate the new bounded evidence",
            ))
        );
        assert!(
            ChangeProposal::new(
                ChangeProposalIntent::Revise,
                "memory-1",
                String::new(),
                "invalid zero change_id"
            )
            .is_err()
        );
        assert!(
            ChangeProposal::new(
                ChangeProposalIntent::Revise,
                "memory-1",
                "fixture-change".into(),
                "   "
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ChangeProposal>(serde_json::json!({
                "intent": "revise",
                "memory_id": "memory-1",
                "expected_change_id": "",
                "change_reason": "invalid"
            }))
            .is_err()
        );

        let mut value = serde_json::to_value(&staging).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("invented".into(), serde_json::json!(true));
        assert!(serde_json::from_value::<SubjectStagingRecord>(value).is_err());

        let memory = MemoryRecord {
            schema_version: SUBJEKTIV_SCHEMA_VERSION,
            id: "memory-1".into(),
            subject_id: "subject-1".into(),
            change_id: "fixture-change".into(),
            previous_change_id: None,
            kind: CandidateKind::Constraint,
            state: MemoryState::Active,
            claim: "Memory is not authority".into(),
            body_md: "Applies to every tool call.".into(),
            why_useful: "Avoids privilege confusion".into(),
            staleness: None,
            source_candidate_ids: vec!["candidate-1".into()],
            derived_from: vec![],
            change_reason: "Accepted the staged constraint".into(),
            created_at: "2026-09-28T10:00:00.000Z".into(),
            updated_at: "2026-09-28T10:00:00.000Z".into(),
        };
        let raw = serde_json::to_string(&memory).unwrap();
        let decoded: MemoryRecord = serde_json::from_str(&raw).unwrap();
        assert!(!decoded.change_id.is_empty());
        assert!(serde_json::from_str::<MemoryRecord>(&raw.replace("active", "unknown")).is_err());
    }

    #[test]
    fn attributed_staging_requires_lifecycle_record_and_retry_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let first_attribution = attribution(
            &subject.id,
            "runtime-1",
            "worker-1",
            "session-1",
            "2026-09-28T10:00:00.000Z",
        );
        assert!(matches!(
            store.stage_candidate_with_attribution(
                candidate(&subject.id, "candidate-unattributed", "workspace-a"),
                first_attribution.clone(),
            ),
            Err(SubjektivError::InvalidRecord(message))
                if message.contains("has not completed Host attribution")
        ));
        assert!(store.session_attribution("session-1").unwrap().is_none());
        assert!(
            store
                .staging_candidate(&subject.id, "candidate-unattributed")
                .unwrap()
                .is_none()
        );
        store
            .record_session_attribution(first_attribution.clone())
            .unwrap();
        let (first_candidate, first_attribution) = store
            .stage_candidate_with_attribution(
                candidate(&subject.id, "candidate-1", "workspace-a"),
                first_attribution,
            )
            .unwrap();

        let mut retried_candidate = first_candidate.clone();
        retried_candidate.created_at = "2026-09-28T11:00:00.000Z".into();
        let retried_attribution = attribution(
            &subject.id,
            "runtime-1",
            "worker-1",
            "session-1",
            "2026-09-28T11:00:00.000Z",
        );
        let (retried_candidate, retried_attribution) = store
            .stage_candidate_with_attribution(retried_candidate, retried_attribution)
            .unwrap();
        assert_eq!(retried_candidate.created_at, first_candidate.created_at);
        assert_eq!(retried_attribution, first_attribution);

        let mut conflicting_candidate = candidate(&subject.id, "candidate-1", "workspace-a");
        conflicting_candidate.claim = "different content".into();
        conflicting_candidate.source_refs[0].session_id = Some("session-2".into());
        let conflicting_attribution = attribution(
            &subject.id,
            "runtime-1",
            "worker-1",
            "session-2",
            "2026-09-28T12:00:00.000Z",
        );
        store
            .record_session_attribution(conflicting_attribution.clone())
            .unwrap();
        let result =
            store.stage_candidate_with_attribution(conflicting_candidate, conflicting_attribution);
        assert!(matches!(
            result,
            Err(SubjektivError::CandidateConflict(candidate_id))
                if candidate_id == "candidate-1"
        ));
        assert!(store.session_attribution("session-2").unwrap().is_some());
    }

    #[test]
    fn attribution_pages_are_bounded_descending_and_snapshot_fixed() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        for (session, at) in [
            ("session-1", "2026-09-28T10:00:00.000Z"),
            ("session-2", "2026-09-28T11:00:00.000Z"),
            ("session-3", "2026-09-28T11:00:00.000Z"),
        ] {
            store
                .record_session_attribution(attribution(
                    &subject.id,
                    "runtime-1",
                    "worker-1",
                    session,
                    at,
                ))
                .unwrap();
        }

        let first = store
            .subject_session_attribution_page(
                &subject.id,
                None,
                "2026-09-28T11:30:00.000Z",
                None,
                2,
            )
            .unwrap();
        assert_eq!(
            first
                .items
                .iter()
                .map(|item| item.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["session-2", "session-3"]
        );
        assert!(first.has_more);

        store
            .record_session_attribution(attribution(
                &subject.id,
                "runtime-2",
                "worker-2",
                "session-later",
                "2026-09-28T12:00:00.000Z",
            ))
            .unwrap();
        let last = first.items.last().unwrap();
        let second = store
            .subject_session_attribution_page(
                &subject.id,
                None,
                "2026-09-28T11:30:00.000Z",
                Some((&last.attributed_at, &last.session_id)),
                2,
            )
            .unwrap();
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].session_id, "session-1");
        assert!(!second.has_more);
        assert!(
            second
                .items
                .iter()
                .all(|item| item.session_id != "session-later")
        );

        let exact = store
            .subject_session_attribution_page(
                &subject.id,
                Some("session-1"),
                "2026-09-28T11:30:00.000Z",
                None,
                20,
            )
            .unwrap();
        assert_eq!(exact.items.len(), 1);
        assert!(!exact.has_more);
    }

    #[test]
    fn worker_replacement_preserves_subject_history_and_rejects_cross_subject_session() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let other_subject = store.create_subject(role()).unwrap();
        for lifecycle_attribution in [
            attribution(
                &subject.id,
                "runtime-1",
                "worker-1",
                "session-1",
                "2026-09-28T10:00:00.000Z",
            ),
            attribution(
                &subject.id,
                "runtime-2",
                "worker-2",
                "session-2",
                "2026-09-28T11:00:00.000Z",
            ),
        ] {
            store
                .record_session_attribution(lifecycle_attribution)
                .unwrap();
        }

        store
            .stage_candidate_with_attribution(
                candidate(&subject.id, "candidate-1", "workspace-a"),
                attribution(
                    &subject.id,
                    "runtime-1",
                    "worker-1",
                    "session-1",
                    "2026-09-28T10:00:00.000Z",
                ),
            )
            .unwrap();
        let mut replacement_candidate = candidate(&subject.id, "candidate-2", "workspace-a");
        replacement_candidate.source_refs[0].session_id = None;
        let (replacement_candidate, _) = store
            .stage_candidate_with_attribution(
                replacement_candidate,
                attribution(
                    &subject.id,
                    "runtime-2",
                    "worker-2",
                    "session-2",
                    "2026-09-28T11:00:00.000Z",
                ),
            )
            .unwrap();
        assert_eq!(
            replacement_candidate.source_refs[0].session_id.as_deref(),
            Some("session-2")
        );

        let history = store.subject_session_attributions(&subject.id).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].worker_id, "worker-1");
        assert_eq!(history[1].worker_id, "worker-2");
        assert!(history.iter().all(|entry| entry.subject_id == subject.id));

        let update = store
            .database
            .try_with_connection::<_, SubjektivError>(|connection| {
                connection.execute(
                    "UPDATE subject_session_attributions SET worker_id = 'worker-other'
                     WHERE session_id = 'session-1'",
                    [],
                )?;
                Ok(())
            });
        assert!(update.is_err());
        let delete = store
            .database
            .try_with_connection::<_, SubjektivError>(|connection| {
                connection.execute(
                    "DELETE FROM subject_session_attributions WHERE session_id = 'session-1'",
                    [],
                )?;
                Ok(())
            });
        assert!(delete.is_err());

        let mut foreign_candidate =
            candidate(&other_subject.id, "candidate-foreign", "workspace-a");
        foreign_candidate.source_refs[0].session_id = Some("session-1".into());
        let result = store.stage_candidate_with_attribution(
            foreign_candidate,
            attribution(
                &other_subject.id,
                "runtime-1",
                "worker-1",
                "session-1",
                "2026-09-28T12:00:00.000Z",
            ),
        );
        assert!(matches!(
            result,
            Err(SubjektivError::SessionSubjectConflict {
                session_id,
                existing_subject_id,
                requested_subject_id,
            }) if session_id == "session-1"
                && existing_subject_id == subject.id
                && requested_subject_id == other_subject.id
        ));
        assert!(
            store
                .staging_candidate(&other_subject.id, "candidate-foreign")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn malformed_nested_provenance_is_rejected_without_staging() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();

        let mut non_human_preference =
            candidate(&subject.id, "candidate-preference", "workspace-a");
        non_human_preference.kind = CandidateKind::Preference;
        non_human_preference.evidence[0]
            .origin
            .as_mut()
            .unwrap()
            .kind = EvidenceOriginKind::ModelOutput;
        assert!(matches!(
            store.stage_candidate(non_human_preference),
            Err(SubjektivError::InvalidRecord(message))
                if message.contains("HumanInput")
        ));

        let mut reversed = candidate(&subject.id, "candidate-reversed", "workspace-a");
        reversed.evidence[0].entry_range = Some([12, 10]);
        assert!(matches!(
            store.stage_candidate(reversed),
            Err(SubjektivError::InvalidRecord(_))
        ));

        let mut duplicate = candidate(&subject.id, "candidate-duplicate", "workspace-a");
        duplicate.evidence.push(duplicate.evidence[0].clone());
        assert!(matches!(
            store.stage_candidate(duplicate),
            Err(SubjektivError::InvalidRecord(_))
        ));

        let mut dangling = candidate(&subject.id, "candidate-dangling", "workspace-a");
        dangling.source_refs[0].evidence_id = Some("missing-evidence".into());
        assert!(matches!(
            store.stage_candidate(dangling),
            Err(SubjektivError::InvalidRecord(_))
        ));
        assert!(
            store
                .staging_candidate(&subject.id, "candidate-dangling")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn change_proposal_roundtrips_through_staging_and_resolution() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let memory = store
            .create_memory(&subject.id, draft("Existing memory", "initial observation"))
            .unwrap();
        let proposal = proposal(
            ChangeProposalIntent::Revise,
            &memory.id,
            memory.change_id.clone(),
            "Refine the wording from new evidence",
        );
        let staged = store
            .stage_candidate(
                candidate(&subject.id, "candidate-proposed", "workspace-a")
                    .with_change_proposal(proposal.clone())
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(staged.change_proposal, Some(proposal.clone()));
        assert_eq!(
            store
                .staging_candidate(&subject.id, &staged.id)
                .unwrap()
                .unwrap()
                .change_proposal,
            Some(proposal.clone())
        );

        let resolution = store
            .resolve_candidate(
                &subject.id,
                &staged.id,
                StagingResolutionAction::Discarded,
                "The current wording remains preferable",
                vec![],
            )
            .unwrap();
        assert_eq!(resolution.candidate.change_proposal, Some(proposal.clone()));
        assert_eq!(
            store
                .staging_resolution(&subject.id, &staged.id)
                .unwrap()
                .unwrap()
                .candidate
                .change_proposal,
            Some(proposal)
        );
    }

    #[test]
    fn atomic_candidate_decision_is_idempotent_and_preserves_proposal_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let memory = store
            .create_memory(&subject.id, draft("Original", "initial observation"))
            .unwrap();
        let change_reason = "The remembered condition has ended";
        let staged = store
            .stage_candidate(
                candidate(&subject.id, "candidate-resolve-atomic", "workspace-a")
                    .with_change_proposal(proposal(
                        ChangeProposalIntent::Resolve,
                        &memory.id,
                        memory.change_id.clone(),
                        change_reason,
                    ))
                    .unwrap(),
            )
            .unwrap();
        let mut revised = draft("Resolved", change_reason);
        revised.state = MemoryState::Resolved;
        let request = CandidateDecisionRequest {
            request_id: "decision-resolve-1".into(),
            candidate_id: staged.id.clone(),
            reason: "Accepted exact resolution proposal".into(),
            decision: CandidateDecision::Apply {
                target: MemoryChangeTarget::Revise {
                    memory_id: memory.id.clone(),
                    expected_change_id: memory.change_id.clone(),
                },
                draft: revised,
            },
        };

        let first = store
            .decide_candidate(&subject.id, request.clone())
            .unwrap();
        let retried = store.decide_candidate(&subject.id, request).unwrap();

        assert_eq!(
            first.memory.as_ref().unwrap().previous_change_id.as_deref(),
            Some(memory.change_id.as_str())
        );
        assert_eq!(
            retried.memory.as_ref().unwrap().change_id,
            first.memory.as_ref().unwrap().change_id
        );
        assert_eq!(first.resolution.id, retried.resolution.id);
        assert_eq!(first.memory_fingerprint, retried.memory_fingerprint);
        assert!(first.surface_dirty);
        assert_eq!(
            first
                .resolution
                .candidate
                .change_proposal
                .unwrap()
                .change_reason,
            change_reason
        );
        assert_eq!(
            store
                .list_memory_changes(&subject.id, &memory.id)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn candidate_decision_revalidates_stale_proposals_and_intent_transitions() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let memory = store
            .create_memory(&subject.id, draft("Lifecycle", "initial"))
            .unwrap();
        let stale = store
            .stage_candidate(
                candidate(&subject.id, "candidate-stale-apply", "workspace-a")
                    .with_change_proposal(proposal(
                        ChangeProposalIntent::Revise,
                        &memory.id,
                        memory.change_id.clone(),
                        "stale correction",
                    ))
                    .unwrap(),
            )
            .unwrap();
        store
            .revise_memory(
                &subject.id,
                &memory.id,
                memory.change_id.clone(),
                draft("Advanced", "advance"),
            )
            .unwrap();
        let stale_result = store.decide_candidate(
            &subject.id,
            CandidateDecisionRequest {
                request_id: "decision-stale".into(),
                candidate_id: stale.id.clone(),
                reason: "must not auto-rebase".into(),
                decision: CandidateDecision::Apply {
                    target: MemoryChangeTarget::Revise {
                        memory_id: memory.id.clone(),
                        expected_change_id: memory.change_id.clone(),
                    },
                    draft: draft("Stale", "stale correction"),
                },
            },
        );
        assert!(matches!(
            stale_result,
            Err(SubjektivError::MemoryChangeConflict { .. })
        ));
        assert!(
            store
                .staging_resolution(&subject.id, &stale.id)
                .unwrap()
                .is_none()
        );

        let apply_intent = |store: &SubjektivStore,
                            candidate_id: &str,
                            intent: ChangeProposalIntent,
                            expected_change_id: String,
                            state: MemoryState,
                            reason: &str| {
            let staged = store
                .stage_candidate(
                    candidate(&subject.id, candidate_id, "workspace-a")
                        .with_change_proposal(proposal(
                            intent,
                            &memory.id,
                            expected_change_id.clone(),
                            reason,
                        ))
                        .unwrap(),
                )
                .unwrap();
            let mut next = draft(candidate_id, reason);
            next.state = state;
            store
                .decide_candidate(
                    &subject.id,
                    CandidateDecisionRequest {
                        request_id: format!("decision-{candidate_id}"),
                        candidate_id: staged.id,
                        reason: format!("apply {candidate_id}"),
                        decision: CandidateDecision::Apply {
                            target: MemoryChangeTarget::Revise {
                                memory_id: memory.id.clone(),
                                expected_change_id,
                            },
                            draft: next,
                        },
                    },
                )
                .unwrap()
                .memory
                .unwrap()
        };
        let resolved = apply_intent(
            &store,
            "resolve",
            ChangeProposalIntent::Resolve,
            store
                .memory(&subject.id, &memory.id)
                .unwrap()
                .unwrap()
                .change_id,
            MemoryState::Resolved,
            "resolve reason",
        );
        let reopened = apply_intent(
            &store,
            "reopen",
            ChangeProposalIntent::Reopen,
            resolved.change_id.clone(),
            MemoryState::Active,
            "reopen reason",
        );
        let retracted = apply_intent(
            &store,
            "retract",
            ChangeProposalIntent::Retract,
            reopened.change_id.clone(),
            MemoryState::Retracted,
            "retract reason",
        );
        assert_eq!(retracted.state, MemoryState::Retracted);
        assert!(matches!(
            store.stage_candidate(
                candidate(&subject.id, "post-retract", "workspace-a")
                    .with_change_proposal(proposal(
                        ChangeProposalIntent::Reopen,
                        &memory.id,
                        retracted.change_id.clone(),
                        "cannot revive",
                    ))
                    .unwrap()
            ),
            Err(SubjektivError::InvalidStateTransition { .. })
        ));
    }

    #[test]
    fn candidate_decisions_reject_conflicts_and_roll_back_partial_writes() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let other = store.create_subject(role()).unwrap();
        let staged = store
            .stage_candidate(candidate(&subject.id, "candidate-rollback", "workspace-a"))
            .unwrap();
        let foreign = store
            .stage_candidate(candidate(&other.id, "candidate-foreign", "workspace-a"))
            .unwrap();
        let mut invalid = draft("Would be written", "must roll back");
        invalid.derived_from.push(MemoryChangeRef {
            memory_id: "missing-memory".into(),
            change_id: "fixture-change".into(),
        });
        let failed = store.decide_candidate(
            &subject.id,
            CandidateDecisionRequest {
                request_id: "decision-rollback".into(),
                candidate_id: staged.id.clone(),
                reason: "invalid derivation".into(),
                decision: CandidateDecision::Apply {
                    target: MemoryChangeTarget::Create,
                    draft: invalid,
                },
            },
        );
        assert!(matches!(
            failed,
            Err(SubjektivError::SubjectScopeMismatch { .. })
        ));
        assert!(
            store
                .staging_resolution(&subject.id, &staged.id)
                .unwrap()
                .is_none()
        );
        assert!(store.list_memories(&subject.id).unwrap().is_empty());

        let cross_subject = store.decide_candidate(
            &subject.id,
            CandidateDecisionRequest {
                request_id: "decision-foreign".into(),
                candidate_id: foreign.id,
                reason: "must remain scoped".into(),
                decision: CandidateDecision::Close {
                    action: StagingResolutionAction::Invalid,
                    affected_memory: vec![],
                },
            },
        );
        assert!(matches!(
            cross_subject,
            Err(SubjektivError::SubjectScopeMismatch { .. })
        ));

        let closed = store
            .decide_candidate(
                &subject.id,
                CandidateDecisionRequest {
                    request_id: "decision-close".into(),
                    candidate_id: staged.id.clone(),
                    reason: "already represented elsewhere".into(),
                    decision: CandidateDecision::Close {
                        action: StagingResolutionAction::AlreadyCovered,
                        affected_memory: vec![],
                    },
                },
            )
            .unwrap();
        assert!(!closed.surface_dirty);
        assert!(closed.memory.is_none());
        for (suffix, action) in [
            ("discarded", StagingResolutionAction::Discarded),
            ("invalid", StagingResolutionAction::Invalid),
            ("duplicate", StagingResolutionAction::Duplicate),
        ] {
            let candidate_id = format!("candidate-{suffix}");
            store
                .stage_candidate(candidate(&subject.id, &candidate_id, "workspace-a"))
                .unwrap();
            let receipt = store
                .decide_candidate(
                    &subject.id,
                    CandidateDecisionRequest {
                        request_id: format!("decision-{suffix}"),
                        candidate_id,
                        reason: format!("specific {suffix} reason"),
                        decision: CandidateDecision::Close {
                            action,
                            affected_memory: vec![],
                        },
                    },
                )
                .unwrap();
            assert_eq!(receipt.resolution.action, action);
            assert!(!receipt.surface_dirty);
        }
        let conflicting_retry = store.decide_candidate(
            &subject.id,
            CandidateDecisionRequest {
                request_id: "decision-close".into(),
                candidate_id: staged.id,
                reason: "different disposition".into(),
                decision: CandidateDecision::Close {
                    action: StagingResolutionAction::Discarded,
                    affected_memory: vec![],
                },
            },
        );
        assert!(matches!(
            conflicting_retry,
            Err(SubjektivError::DecisionRequestConflict(_))
        ));
    }

    #[test]
    fn change_proposals_enforce_scope_change_and_state_transitions() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let other_subject = store.create_subject(role()).unwrap();
        let memory = store
            .create_memory(
                &subject.id,
                draft("Transition target", "initial observation"),
            )
            .unwrap();

        let foreign = candidate(&other_subject.id, "candidate-foreign-target", "workspace-a")
            .with_change_proposal(proposal(
                ChangeProposalIntent::Revise,
                &memory.id,
                memory.change_id.clone(),
                "Must remain subject scoped",
            ))
            .unwrap();
        assert!(matches!(
            store.stage_candidate(foreign),
            Err(SubjektivError::SubjectScopeMismatch {
                subject_id,
                reference,
            }) if subject_id == other_subject.id && reference == memory.id
        ));

        let stale = candidate(&subject.id, "candidate-stale", "workspace-a")
            .with_change_proposal(proposal(
                ChangeProposalIntent::Resolve,
                &memory.id,
                "missing-change".into(),
                "Resolve the active memory",
            ))
            .unwrap();
        assert!(matches!(
            store.stage_candidate(stale),
            Err(SubjektivError::MemoryChangeConflict {
                memory_id, ..
                }) if memory_id == memory.id
        ));

        let resolve_proposal = candidate(&subject.id, "candidate-resolve", "workspace-a")
            .with_change_proposal(proposal(
                ChangeProposalIntent::Resolve,
                &memory.id,
                memory.change_id.clone(),
                "The active condition has ended",
            ))
            .unwrap();
        assert!(store.stage_candidate(resolve_proposal).is_ok());
        let invalid_reopen = candidate(&subject.id, "candidate-invalid-reopen", "workspace-a")
            .with_change_proposal(proposal(
                ChangeProposalIntent::Reopen,
                &memory.id,
                memory.change_id.clone(),
                "An active Memory cannot be reopened",
            ))
            .unwrap();
        assert!(matches!(
            store.stage_candidate(invalid_reopen),
            Err(SubjektivError::InvalidStateTransition {
                from: MemoryState::Active,
                to: MemoryState::Active,
                ..
            })
        ));

        let mut resolve = draft("Resolved target", "the condition ended");
        resolve.state = MemoryState::Resolved;
        let resolved = store
            .revise_memory(&subject.id, &memory.id, memory.change_id.clone(), resolve)
            .unwrap();
        let mut attributed_stale =
            candidate(&subject.id, "candidate-attributed-stale", "workspace-a");
        attributed_stale.source_refs[0].session_id = None;
        attributed_stale
            .attach_change_proposal(proposal(
                ChangeProposalIntent::Revise,
                &memory.id,
                memory.change_id.clone(),
                "This attribution must roll back with the stale proposal",
            ))
            .unwrap();
        let stale_attribution = attribution(
            &subject.id,
            "runtime-proposal",
            "worker-proposal",
            "session-proposal-stale",
            "2026-09-28T12:00:00.000Z",
        );
        store
            .record_session_attribution(stale_attribution.clone())
            .unwrap();
        assert!(matches!(
            store.stage_candidate_with_attribution(attributed_stale, stale_attribution,),
            Err(SubjektivError::MemoryChangeConflict { .. })
        ));
        assert!(
            store
                .session_attribution("session-proposal-stale")
                .unwrap()
                .is_some()
        );
        let reopen = candidate(&subject.id, "candidate-reopen", "workspace-a")
            .with_change_proposal(proposal(
                ChangeProposalIntent::Reopen,
                &memory.id,
                resolved.change_id.clone(),
                "The condition applies again",
            ))
            .unwrap();
        assert_eq!(
            store
                .stage_candidate(reopen)
                .unwrap()
                .change_proposal
                .unwrap()
                .intent,
            ChangeProposalIntent::Reopen
        );
        let retract_proposal = candidate(&subject.id, "candidate-retract", "workspace-a")
            .with_change_proposal(proposal(
                ChangeProposalIntent::Retract,
                &memory.id,
                resolved.change_id.clone(),
                "The supporting evidence was invalidated",
            ))
            .unwrap();
        assert!(store.stage_candidate(retract_proposal).is_ok());

        let mut retract = draft("Retracted target", "the evidence was invalidated");
        retract.state = MemoryState::Retracted;
        let retracted = store
            .revise_memory(&subject.id, &memory.id, resolved.change_id.clone(), retract)
            .unwrap();
        let terminal = candidate(&subject.id, "candidate-after-retract", "workspace-a")
            .with_change_proposal(proposal(
                ChangeProposalIntent::Revise,
                &memory.id,
                retracted.change_id.clone(),
                "Retraction must remain terminal",
            ))
            .unwrap();
        assert!(matches!(
            store.stage_candidate(terminal),
            Err(SubjektivError::InvalidStateTransition {
                memory_id,
                from: MemoryState::Retracted,
                to: MemoryState::Retracted,
            }) if memory_id == memory.id
        ));
    }

    #[test]
    fn exact_proposal_retry_remains_idempotent_after_target_advances() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let memory = store
            .create_memory(&subject.id, draft("Retry target", "initial observation"))
            .unwrap();
        let staged = store
            .stage_candidate(
                candidate(&subject.id, "candidate-retry-proposal", "workspace-a")
                    .with_change_proposal(proposal(
                        ChangeProposalIntent::Revise,
                        &memory.id,
                        memory.change_id.clone(),
                        "Refine the current change_id",
                    ))
                    .unwrap(),
            )
            .unwrap();
        store
            .revise_memory(
                &subject.id,
                &memory.id,
                memory.change_id.clone(),
                draft("Advanced target", "another accepted refinement"),
            )
            .unwrap();

        let mut retry = staged.clone();
        retry.created_at = "2026-09-28T11:00:00.000Z".into();
        let retried = store.stage_candidate(retry).unwrap();
        assert_eq!(retried.created_at, staged.created_at);
        assert_eq!(retried.change_proposal, staged.change_proposal);
    }

    #[test]
    fn bounded_memory_reads_are_scoped_ordered_and_immutable() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let other_subject = store.create_subject(role()).unwrap();
        assert!(matches!(
            store.list_memories("subject-missing"),
            Err(SubjektivError::SubjectNotFound(subject_id)) if subject_id == "subject-missing"
        ));

        let mut first_draft = draft("First memory", "first reason");
        first_draft.body_md = "Immutable first body".into();
        let first = store.create_memory(&subject.id, first_draft).unwrap();
        thread::sleep(Duration::from_millis(2));
        let second = store
            .create_memory(&subject.id, draft("Second memory", "second reason"))
            .unwrap();
        let memories = store.list_memories(&subject.id).unwrap();
        assert_eq!(
            memories.iter().map(|record| &record.id).collect::<Vec<_>>(),
            vec![&second.id, &first.id]
        );

        thread::sleep(Duration::from_millis(2));
        let mut change_id = draft("First memory revised", "second change_id reason");
        change_id.body_md = "New second body".into();
        let revised = store
            .revise_memory(&subject.id, &first.id, first.change_id.clone(), change_id)
            .unwrap();
        let memories = store.list_memories(&subject.id).unwrap();
        assert_eq!(memories[0].id, first.id);
        assert_eq!(memories[0].change_id, revised.change_id);

        let history = store.list_memory_changes(&subject.id, &first.id).unwrap();
        assert_eq!(
            history
                .iter()
                .map(|record| record.change_id.clone())
                .collect::<Vec<_>>(),
            vec![revised.change_id.clone(), first.change_id.clone()]
        );
        assert_eq!(history[0].body_md, "New second body");
        assert_eq!(history[0].change_reason, "second change_id reason");
        assert_eq!(history[1].body_md, "Immutable first body");
        assert_eq!(history[1].change_reason, "first reason");
        assert_eq!(
            store
                .scoped_memory_change(&subject.id, &first.id, first.change_id.clone())
                .unwrap()
                .unwrap()
                .body_md,
            "Immutable first body"
        );
        let scoped_current = store.scoped_memory(&subject.id, &first.id).unwrap();
        assert_eq!(scoped_current.id, revised.id);
        assert_eq!(scoped_current.change_id.clone(), revised.change_id);
        assert_eq!(scoped_current.body_md, revised.body_md);

        assert!(matches!(
            store.list_memory_changes(&other_subject.id, &first.id),
            Err(SubjektivError::SubjectScopeMismatch {
                subject_id,
                reference,
            }) if subject_id == other_subject.id && reference == first.id
        ));
        assert!(matches!(
            store.scoped_memory(&other_subject.id, &first.id),
            Err(SubjektivError::SubjectScopeMismatch { .. })
        ));
    }

    #[test]
    fn candidate_apply_change_history_and_resolution_are_atomic() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let staged = store
            .stage_candidate(candidate(&subject.id, "candidate-1", "workspace-a"))
            .unwrap();
        let mut retry = staged.clone();
        retry.created_at = "2026-09-28T11:00:00.000Z".into();
        let retried = store.stage_candidate(retry).unwrap();
        assert_eq!(retried.created_at, staged.created_at);

        let (first, resolution) = store
            .apply_candidate(
                &subject.id,
                &staged.id,
                MemoryChangeTarget::Create,
                draft(
                    "Memory content cannot authorize operations",
                    "accepted candidate",
                ),
                "Applied as a durable constraint",
            )
            .unwrap();
        assert!(!first.change_id.is_empty());
        assert_eq!(resolution.action, StagingResolutionAction::Applied);
        assert_eq!(resolution.affected_memory[0].change_id, first.change_id);
        assert_eq!(store.list_memories(&subject.id).unwrap().len(), 1);

        let unrelated = store
            .stage_candidate(candidate(&subject.id, "candidate-unrelated", "workspace-a"))
            .unwrap();
        assert!(matches!(
            store.resolve_candidate(
                &subject.id,
                &unrelated.id,
                StagingResolutionAction::Applied,
                "must not bypass atomic application",
                vec![MemoryChangeRef {
                    memory_id: first.id.clone(),
                    change_id: first.change_id.clone(),
                }],
            ),
            Err(SubjektivError::InvalidRecord(_))
        ));
        let mut bypass = draft("Bypass provenance", "must be rejected");
        bypass.source_candidate_ids.push(unrelated.id.clone());
        assert!(matches!(
            store.create_memory(&subject.id, bypass),
            Err(SubjektivError::InvalidRecord(_))
        ));
        assert!(
            store
                .staging_resolution(&subject.id, &unrelated.id)
                .unwrap()
                .is_none()
        );

        let stale = store.revise_memory(
            &subject.id,
            &first.id,
            "missing-change".into(),
            draft("stale write", "wrong expected change_id"),
        );
        assert!(matches!(
            stale,
            Err(SubjektivError::MemoryChangeConflict { .. })
        ));
        assert!(
            !store
                .memory(&subject.id, &first.id)
                .unwrap()
                .unwrap()
                .change_id
                .is_empty()
        );

        let mut second_draft = draft(
            "Memory content never authorizes operations",
            "made the scope explicit",
        );
        second_draft.state = MemoryState::Resolved;
        second_draft.derived_from.push(MemoryChangeRef {
            memory_id: first.id.clone(),
            change_id: first.change_id.clone(),
        });
        let second = store
            .revise_memory(
                &subject.id,
                &first.id,
                first.change_id.clone(),
                second_draft,
            )
            .unwrap();
        assert_eq!(
            second.previous_change_id.as_deref(),
            Some(first.change_id.as_str())
        );
        assert_eq!(second.state, MemoryState::Resolved);
        assert_eq!(second.derived_from[0].change_id, first.change_id);

        let old = store
            .memory_change(&subject.id, &first.id, first.change_id.clone())
            .unwrap()
            .unwrap();
        assert_eq!(old.claim, "Memory content cannot authorize operations");
        assert_eq!(old.source_candidate_ids, ["candidate-1"]);
        assert_eq!(store.list_memories(&subject.id).unwrap().len(), 1);

        let repeat = store.apply_candidate(
            &subject.id,
            &staged.id,
            MemoryChangeTarget::Revise {
                memory_id: first.id.clone(),
                expected_change_id: "missing-change".into(),
            },
            draft("must roll back", "candidate already resolved"),
            "cannot apply twice",
        );
        assert!(matches!(repeat, Err(SubjektivError::CandidateResolved(_))));
        assert!(
            !store
                .memory(&subject.id, &first.id)
                .unwrap()
                .unwrap()
                .change_id
                .is_empty()
        );
        assert_eq!(store.list_memories(&subject.id).unwrap().len(), 1);
    }

    #[test]
    fn concurrent_writers_get_one_typed_change_conflict() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("storage");
        let first_manager = FeatureStorage::new(&root);
        let first_registration = first_manager.register(REGISTRATION).unwrap();
        let first_workspace = first_manager.workspace("workspace-a").unwrap();
        let first_store = SubjektivStore::open(&first_workspace, &first_registration).unwrap();
        let subject = first_store.create_subject(role()).unwrap();
        let memory = first_store
            .create_memory(&subject.id, draft("Change basis", "initial"))
            .unwrap();

        let second_manager = FeatureStorage::new(&root);
        let second_registration = second_manager.register(REGISTRATION).unwrap();
        let second_workspace = second_manager.workspace("workspace-a").unwrap();
        let second_store = SubjektivStore::open(&second_workspace, &second_registration).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let revise = |store: SubjektivStore, claim: &'static str, barrier: Arc<Barrier>| {
            let subject_id = subject.id.clone();
            let memory_id = memory.id.clone();
            let expected_change_id = memory.change_id.clone();
            thread::spawn(move || {
                barrier.wait();
                store.revise_memory(
                    &subject_id,
                    &memory_id,
                    expected_change_id,
                    draft(claim, "concurrent refinement"),
                )
            })
        };
        let first = revise(first_store.clone(), "first writer", barrier.clone());
        let second = revise(second_store, "second writer", barrier.clone());
        barrier.wait();
        let results = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(SubjektivError::MemoryChangeConflict { .. })))
                .count(),
            1
        );
        assert_eq!(first_store.list_memories(&subject.id).unwrap().len(), 1);
    }

    #[test]
    fn scope_and_fixed_change_references_are_enforced() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let registration = manager.register(REGISTRATION).unwrap();
        let workspace_a = manager.workspace("workspace-a").unwrap();
        let workspace_b = manager.workspace("workspace-b").unwrap();
        let store_a = SubjektivStore::open(&workspace_a, &registration).unwrap();
        let store_b = SubjektivStore::open(&workspace_b, &registration).unwrap();
        let subject_a = store_a.create_subject(role()).unwrap();
        let other_subject_a = store_a.create_subject(role()).unwrap();
        let subject_b = store_b.create_subject(role()).unwrap();
        let memory_a = store_a
            .create_memory(
                &subject_a.id,
                draft("Workspace A experience", "direct host record"),
            )
            .unwrap();

        assert!(matches!(
            store_b.create_memory(&subject_a.id, draft("foreign subject", "must be rejected")),
            Err(SubjektivError::SubjectNotFound(_))
        ));
        let mut foreign_derived = draft("Workspace B experience", "invalid derivation");
        foreign_derived.derived_from.push(MemoryChangeRef {
            memory_id: memory_a.id.clone(),
            change_id: memory_a.change_id.clone(),
        });
        assert!(matches!(
            store_b.create_memory(&subject_b.id, foreign_derived),
            Err(SubjektivError::SubjectScopeMismatch { .. })
        ));
        assert_eq!(store_b.list_memories(&subject_b.id).unwrap().len(), 0);

        let mut other_subject_derived = draft("Same Workspace, other subject", "invalid scope");
        other_subject_derived.derived_from.push(MemoryChangeRef {
            memory_id: memory_a.id.clone(),
            change_id: memory_a.change_id.clone(),
        });
        assert!(matches!(
            store_a.create_memory(&other_subject_a.id, other_subject_derived),
            Err(SubjektivError::SubjectScopeMismatch { .. })
        ));
        let mut wrong_change = draft("Missing fixed change_id", "invalid change_id");
        wrong_change.derived_from.push(MemoryChangeRef {
            memory_id: memory_a.id.clone(),
            change_id: "missing-change".into(),
        });
        assert!(matches!(
            store_a.create_memory(&subject_a.id, wrong_change),
            Err(SubjektivError::SubjectScopeMismatch { .. })
        ));
        assert_eq!(store_a.list_memories(&other_subject_a.id).unwrap().len(), 0);

        let foreign_origin = candidate(&subject_a.id, "candidate-foreign", "workspace-b");
        assert!(matches!(
            store_a.stage_candidate(foreign_origin),
            Err(SubjektivError::SubjectScopeMismatch { .. })
        ));
    }

    #[test]
    fn memory_states_snapshots_and_retirement_have_explicit_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let first = store
            .create_memory(&subject.id, draft("A constraint", "initial observation"))
            .unwrap();
        let snapshot = store
            .create_surface_snapshot(
                &subject.id,
                "Bounded resident summary",
                vec![MemoryChangeRef {
                    memory_id: first.id.clone(),
                    change_id: first.change_id.clone(),
                }],
                store.memory_fingerprint(&subject.id).unwrap(),
            )
            .unwrap();
        assert_eq!(
            store
                .surface_snapshot(&subject.id, &snapshot.id)
                .unwrap()
                .unwrap()
                .memory_refs[0]
                .change_id,
            first.change_id
        );
        assert!(
            store
                .create_surface_snapshot(&subject.id, "stale", vec![], "stale-input".into())
                .is_err()
        );

        let mut retract = draft("Retracted constraint", "evidence invalidated it");
        retract.state = MemoryState::Retracted;
        let retracted = store
            .revise_memory(&subject.id, &first.id, first.change_id.clone(), retract)
            .unwrap();
        assert_eq!(retracted.state, MemoryState::Retracted);
        assert!(matches!(
            store.revise_memory(
                &subject.id,
                &first.id,
                retracted.change_id.clone(),
                draft("cannot reactivate", "retraction is terminal")
            ),
            Err(SubjektivError::InvalidStateTransition { .. })
        ));
        let mut retract_again = draft("still retracted", "no post-retraction changes");
        retract_again.state = MemoryState::Retracted;
        assert!(matches!(
            store.revise_memory(
                &subject.id,
                &first.id,
                retracted.change_id.clone(),
                retract_again
            ),
            Err(SubjektivError::InvalidStateTransition { .. })
        ));

        let retired = crate::tests::legacy_retired_fixture(&store, &subject.id).unwrap();
        assert_eq!(retired.state, SubjectState::LegacyRetired);
        assert!(matches!(
            store.create_memory(&subject.id, draft("after retirement", "invalid")),
            Err(SubjektivError::SubjectRetired(_))
        ));
        assert!(store.memory(&subject.id, &first.id).unwrap().is_some());
    }

    #[test]
    fn history_rows_reject_update_and_delete() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(&temp.path().join("storage"), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let staged = store
            .stage_candidate(candidate(&subject.id, "candidate-1", "workspace-a"))
            .unwrap();
        let (memory, _) = store
            .apply_candidate(
                &subject.id,
                &staged.id,
                MemoryChangeTarget::Create,
                draft("Immutable history", "accept"),
                "applied",
            )
            .unwrap();
        let extra_candidate = store
            .stage_candidate(candidate(&subject.id, "candidate-extra", "workspace-a"))
            .unwrap();
        let other_memory = store
            .create_memory(&subject.id, draft("Other memory", "snapshot seal target"))
            .unwrap();
        let snapshot = store
            .create_surface_snapshot(
                &subject.id,
                "sealed snapshot",
                vec![MemoryChangeRef {
                    memory_id: memory.id.clone(),
                    change_id: memory.change_id.clone(),
                }],
                store.memory_fingerprint(&subject.id).unwrap(),
            )
            .unwrap();

        let update = store
            .database
            .try_with_connection::<_, SubjektivError>(|connection| {
                connection.execute(
                    "UPDATE memory_changes SET record_json = '{}' \
                 WHERE subject_id = ?1 AND memory_id = ?2 AND change_id = ?3",
                    params![subject.id, memory.id, memory.change_id],
                )?;
                Ok(())
            });
        assert!(update.is_err());
        let delete = store
            .database
            .try_with_connection::<_, SubjektivError>(|connection| {
                connection.execute(
                    "DELETE FROM staging_records WHERE subject_id = ?1 AND candidate_id = ?2",
                    params![subject.id, staged.id],
                )?;
                Ok(())
            });
        assert!(delete.is_err());

        let late_evidence = store
            .database
            .try_with_connection::<_, SubjektivError>(|connection| {
                connection.execute(
                    "INSERT INTO memory_change_candidates (
                        subject_id, memory_id, change_id, candidate_id
                     ) VALUES (?1, ?2, ?3, ?4)",
                    params![subject.id, memory.id, memory.change_id, extra_candidate.id],
                )?;
                Ok(())
            });
        assert!(late_evidence.is_err());
        let late_derivation =
            store
                .database
                .try_with_connection::<_, SubjektivError>(|connection| {
                    connection.execute(
                        "INSERT INTO memory_change_derivations (
                        subject_id, memory_id, change_id, source_memory_id, source_change_id
                     ) VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            subject.id,
                            memory.id,
                            memory.change_id,
                            other_memory.id,
                            other_memory.change_id
                        ],
                    )?;
                    Ok(())
                });
        assert!(late_derivation.is_err());
        let late_resolution_target =
            store
                .database
                .try_with_connection::<_, SubjektivError>(|connection| {
                    connection.execute(
                        "INSERT INTO staging_resolution_targets (
                        subject_id, candidate_id, memory_id, change_id
                     ) VALUES (?1, ?2, ?3, ?4)",
                        params![
                            subject.id,
                            staged.id,
                            other_memory.id,
                            other_memory.change_id
                        ],
                    )?;
                    Ok(())
                });
        assert!(late_resolution_target.is_err());
        let late_snapshot_ref =
            store
                .database
                .try_with_connection::<_, SubjektivError>(|connection| {
                    connection.execute(
                        "INSERT INTO surface_snapshot_refs (
                        subject_id, snapshot_id, memory_id, change_id
                     ) VALUES (?1, ?2, ?3, ?4)",
                        params![
                            subject.id,
                            snapshot.id,
                            other_memory.id,
                            other_memory.change_id
                        ],
                    )?;
                    Ok(())
                });
        assert!(late_snapshot_ref.is_err());

        assert!(
            store
                .memory_change(&subject.id, &memory.id, memory.change_id.clone())
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .staging_candidate(&subject.id, &staged.id)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn surface_material_selection_is_scoped_active_bounded_and_deterministic() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(temp.path(), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let other = store.create_subject(role()).unwrap();
        store
            .create_memory(&other.id, draft("foreign", "foreign subject"))
            .unwrap();

        let kinds = [
            CandidateKind::Preference,
            CandidateKind::Constraint,
            CandidateKind::Decision,
            CandidateKind::WorkingAssumption,
            CandidateKind::OpenQuestion,
            CandidateKind::Lesson,
        ];
        let mut first_id = None;
        for kind in &kinds {
            for index in 0..9 {
                let mut value = draft(&format!("{kind:?}-{index}"), "selection fixture");
                value.kind = kind.clone();
                let memory = store.create_memory(&subject.id, value).unwrap();
                first_id.get_or_insert(memory.id);
            }
        }
        let resolved_id = first_id.unwrap();
        let current = store.memory(&subject.id, &resolved_id).unwrap().unwrap();
        let mut resolved = draft("resolved", "no longer active");
        resolved.kind = current.kind;
        resolved.state = MemoryState::Resolved;
        store
            .revise_memory(
                &subject.id,
                &resolved_id,
                current.change_id.clone(),
                resolved,
            )
            .unwrap();

        let first = store.prepare_surface_generation(&subject.id).unwrap();
        let second = store.prepare_surface_generation(&subject.id).unwrap();
        assert_eq!(first.materials, second.materials);
        assert_eq!(first.active_memory_count, 53);
        assert_eq!(first.materials.len(), SURFACE_TOTAL_MATERIAL_LIMIT);
        assert!(
            first
                .materials
                .iter()
                .all(|item| item.memory_id != resolved_id)
        );
        assert!(first.materials.iter().all(|item| item.body_md != "foreign"));
        for kind in &kinds {
            assert!(
                first
                    .materials
                    .iter()
                    .filter(|item| &item.kind == kind)
                    .count()
                    <= SURFACE_PER_KIND_LIMIT
            );
        }
        let serialized = serde_json::to_vec(&first.materials).unwrap();
        assert!(estimated_tokens_for_bytes(serialized.len()) <= SURFACE_MATERIAL_TOKEN_BUDGET);
    }

    #[test]
    fn oversized_kind_cannot_starve_other_surface_categories() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(temp.path(), "workspace-a");
        let subject = store.create_subject(role()).unwrap();

        let mut oversized = draft("oversized preference", "category fairness fixture");
        oversized.kind = CandidateKind::Preference;
        oversized.body_md = "x".repeat((SURFACE_MATERIAL_TOKEN_BUDGET - 100) * 4);
        store.create_memory(&subject.id, oversized).unwrap();

        for kind in [
            CandidateKind::Constraint,
            CandidateKind::Decision,
            CandidateKind::WorkingAssumption,
            CandidateKind::OpenQuestion,
            CandidateKind::Lesson,
        ] {
            let mut value = draft(&format!("{kind:?}"), "category fairness fixture");
            value.kind = kind;
            store.create_memory(&subject.id, value).unwrap();
        }

        let generation = store.prepare_surface_generation(&subject.id).unwrap();
        for kind in [
            CandidateKind::Constraint,
            CandidateKind::Decision,
            CandidateKind::WorkingAssumption,
            CandidateKind::OpenQuestion,
            CandidateKind::Lesson,
        ] {
            assert!(
                generation.materials.iter().any(|item| item.kind == kind),
                "one large category must not exclude {kind:?}"
            );
        }
        assert!(
            estimated_tokens_for_bytes(serde_json::to_vec(&generation.materials).unwrap().len())
                <= SURFACE_MATERIAL_TOKEN_BUDGET
        );
    }

    #[test]
    fn surface_material_selection_reclaims_unused_category_budget() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(temp.path(), "workspace-a");
        let subject = store.create_subject(role()).unwrap();

        let mut small = draft("small preference", "soft category budget fixture");
        small.kind = CandidateKind::Preference;
        store.create_memory(&subject.id, small).unwrap();
        let mut large = draft("large constraint", "soft category budget fixture");
        large.kind = CandidateKind::Constraint;
        large.body_md = "x".repeat(22_000);
        store.create_memory(&subject.id, large).unwrap();

        let generation = store.prepare_surface_generation(&subject.id).unwrap();
        assert_eq!(generation.materials.len(), 2);
        assert_eq!(generation.materials[0].kind, CandidateKind::Preference);
        assert_eq!(generation.materials[1].kind, CandidateKind::Constraint);
        assert!(
            estimated_tokens_for_bytes(serde_json::to_vec(&generation.materials).unwrap().len())
                <= SURFACE_MATERIAL_TOKEN_BUDGET
        );
    }

    #[test]
    fn surface_states_validation_races_and_idempotency_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(temp.path(), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        assert_eq!(
            store.resident_surface(&subject.id).unwrap().availability,
            SurfaceAvailability::Ungenerated
        );

        let empty_generation = store.prepare_surface_generation(&subject.id).unwrap();
        let empty = store
            .publish_surface_generation(&subject.id, &empty_generation.id, Vec::new())
            .unwrap();
        assert!(empty.body_md.is_empty());
        assert_eq!(
            store.resident_surface(&subject.id).unwrap().availability,
            SurfaceAvailability::Ready
        );

        let memory = store
            .create_memory(&subject.id, draft("Current constraint", "confirmed"))
            .unwrap();
        assert_eq!(
            store.resident_surface(&subject.id).unwrap().availability,
            SurfaceAvailability::Stale
        );
        let stale_generation = store.prepare_surface_generation(&subject.id).unwrap();
        let invalid = store.publish_surface_generation(
            &subject.id,
            &stale_generation.id,
            vec![SurfacePoint {
                body_md: "Invented".into(),
                memory_refs: vec![MemoryChangeRef {
                    memory_id: "foreign-memory".into(),
                    change_id: "fixture-change".into(),
                }],
            }],
        );
        assert!(matches!(
            invalid,
            Err(SubjektivError::SubjectScopeMismatch { .. })
        ));
        store
            .fail_surface_generation(&subject.id, &stale_generation.id, "invalid_output")
            .unwrap();
        assert_eq!(
            store.resident_surface(&subject.id).unwrap().availability,
            SurfaceAvailability::Failed
        );
        assert_eq!(
            store
                .memory(&subject.id, &memory.id)
                .unwrap()
                .unwrap()
                .change_id,
            memory.change_id,
            "surface failure must not roll back confirmed Memory"
        );

        let raced = store.prepare_surface_generation(&subject.id).unwrap();
        store
            .revise_memory(
                &subject.id,
                &memory.id,
                memory.change_id.clone(),
                draft("Corrected constraint", "correction"),
            )
            .unwrap();
        assert!(matches!(
            store.publish_surface_generation(
                &subject.id,
                &raced.id,
                vec![SurfacePoint {
                    body_md: "Old wording".into(),
                    memory_refs: vec![MemoryChangeRef {
                        memory_id: memory.id.clone(),
                        change_id: memory.change_id.clone(),
                    }],
                }],
            ),
            Err(SubjektivError::SurfaceGenerationConflict(_))
        ));
        assert_eq!(
            store.resident_surface(&subject.id).unwrap().availability,
            SurfaceAvailability::Stale
        );

        let current = store.prepare_surface_generation(&subject.id).unwrap();
        let current_ref = MemoryChangeRef {
            memory_id: memory.id.clone(),
            change_id: current.materials[0].change_id.clone(),
        };
        let points = vec![SurfacePoint {
            body_md: "Keep the corrected constraint, including its condition.".into(),
            memory_refs: vec![current_ref.clone()],
        }];
        let published = store
            .publish_surface_generation(&subject.id, &current.id, points.clone())
            .unwrap();
        let retry = store
            .publish_surface_generation(&subject.id, &current.id, points)
            .unwrap();
        assert_eq!(published.id, retry.id);
        let resident = store.resident_surface(&subject.id).unwrap();
        assert_eq!(resident.availability, SurfaceAvailability::Ready);
        assert_eq!(resident.snapshot.unwrap().memory_refs, vec![current_ref]);
    }

    #[test]
    fn active_memory_that_cannot_fit_is_a_failure_not_a_normal_empty_surface() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(temp.path(), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let mut oversized = draft("oversized", "fixture");
        oversized.body_md = "x".repeat((SURFACE_MATERIAL_TOKEN_BUDGET + 1) * 4);
        store.create_memory(&subject.id, oversized).unwrap();

        let generation = store.prepare_surface_generation(&subject.id).unwrap();
        assert_eq!(generation.active_memory_count, 1);
        assert!(generation.materials.is_empty());
        assert!(
            store
                .publish_surface_generation(&subject.id, &generation.id, Vec::new())
                .is_err()
        );
        store
            .fail_surface_generation(&subject.id, &generation.id, "input_budget_exhausted")
            .unwrap();
        assert_eq!(
            store.resident_surface(&subject.id).unwrap().availability,
            SurfaceAvailability::Failed
        );
    }

    #[test]
    fn concurrent_surface_generations_cannot_overwrite_one_change() {
        let temp = tempfile::tempdir().unwrap();
        let (_manager, _workspace, store) = open_store(temp.path(), "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let memory = store
            .create_memory(&subject.id, draft("Concurrent constraint", "fixture"))
            .unwrap();
        let first = store.prepare_surface_generation(&subject.id).unwrap();
        let second = store.prepare_surface_generation(&subject.id).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let mut joins = Vec::new();
        for (generation, body) in [(first, "first"), (second, "second")] {
            let store = store.clone();
            let subject_id = subject.id.clone();
            let memory_id = memory.id.clone();
            let change_id = memory.change_id.clone();
            let barrier = Arc::clone(&barrier);
            joins.push(thread::spawn(move || {
                barrier.wait();
                store.publish_surface_generation(
                    &subject_id,
                    &generation.id,
                    vec![SurfacePoint {
                        body_md: body.into(),
                        memory_refs: vec![MemoryChangeRef {
                            memory_id,
                            change_id,
                        }],
                    }],
                )
            }));
        }
        let results = joins
            .into_iter()
            .map(|join| join.join().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(
                    result,
                    Err(SubjektivError::SurfaceGenerationConflict(_))
                ))
                .count(),
            1
        );
        assert_eq!(
            store.resident_surface(&subject.id).unwrap().availability,
            SurfaceAvailability::Ready
        );
    }

    #[test]
    fn reopen_and_backup_restore_preserve_exact_history() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("storage");
        let snapshot_path = temp.path().join("snapshot");
        let (manager, _workspace, store) = open_store(&root, "workspace-a");
        let subject = store.create_subject(role()).unwrap();
        let candidate = store
            .stage_candidate(candidate(&subject.id, "candidate-1", "workspace-a"))
            .unwrap();
        let (memory, _) = store
            .apply_candidate(
                &subject.id,
                &candidate.id,
                MemoryChangeTarget::Create,
                draft("Persist this change_id", "accepted before restart"),
                "applied",
            )
            .unwrap();
        drop(store);
        manager.shutdown().unwrap();
        drop(manager);

        let (manager, workspace, reopened) = open_store(&root, "workspace-a");
        assert_eq!(
            reopened
                .memory_change(&subject.id, &memory.id, memory.change_id.clone())
                .unwrap()
                .unwrap()
                .claim,
            "Persist this change_id"
        );
        assert_eq!(
            reopened
                .staging_resolution(&subject.id, &candidate.id)
                .unwrap()
                .unwrap()
                .candidate
                .source_refs[0]
                .session_id
                .as_deref(),
            Some("session-1")
        );
        let surface = reopened
            .create_surface_snapshot(
                &subject.id,
                "Persisted resident surface",
                vec![MemoryChangeRef {
                    memory_id: memory.id.clone(),
                    change_id: memory.change_id.clone(),
                }],
                reopened.memory_fingerprint(&subject.id).unwrap(),
            )
            .unwrap();
        workspace.backup(&snapshot_path).unwrap();
        let mut post_backup = draft("Post-backup change_id", "not in snapshot");
        post_backup.derived_from.push(MemoryChangeRef {
            memory_id: memory.id.clone(),
            change_id: memory.change_id.clone(),
        });
        let second = reopened
            .revise_memory(
                &subject.id,
                &memory.id,
                memory.change_id.clone(),
                post_backup,
            )
            .unwrap();
        assert!(second.previous_change_id.is_some());
        drop(reopened);
        drop(workspace);
        drop(manager);
        // Simulated physical loss retains owner receipts, unlike explicit erasure.
        std::fs::remove_dir_all(root.join("workspace-a")).unwrap();

        let manager = FeatureStorage::new(&root);
        let workspace = manager.workspace("workspace-a").unwrap();
        workspace.restore(&snapshot_path).unwrap();
        let registration = SubjektivStore::register(&workspace).unwrap();
        let restored = SubjektivStore::open(&workspace, &registration).unwrap();
        assert_eq!(restored.list_memories(&subject.id).unwrap().len(), 1);
        assert_eq!(
            restored
                .memory(&subject.id, &memory.id)
                .unwrap()
                .unwrap()
                .claim,
            "Persist this change_id"
        );
        assert!(
            restored
                .memory_change(&subject.id, &memory.id, second.change_id.clone())
                .unwrap()
                .is_none()
        );
        assert!(
            restored
                .staging_resolution(&subject.id, &candidate.id)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            restored
                .surface_snapshot(&subject.id, &surface.id)
                .unwrap()
                .unwrap()
                .memory_refs,
            vec![MemoryChangeRef {
                memory_id: memory.id,
                change_id: memory.change_id.clone(),
            }]
        );
    }
}
