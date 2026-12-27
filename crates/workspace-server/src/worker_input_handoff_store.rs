//! Journal deletion intent and immutable recording scope on the existing Worker
//! removal operation. Checkpoints and Job completion remain owned by their stores.
//! Legacy archive handoffs are read for saved receipts and admitted pin cleanup;
//! removal no longer creates them or admits their input.

use super::*;
use crate::retention::PreparedWorkerRemoval;
use feature_storage::DatabaseIdentity;
use session_store::capture::RecordingPosition;

pub(super) const MIGRATION_NAME: &str = "Journal frozen scope on Worker removal intents";
pub(super) const SCHEMA_SQL: &str = r#"
ALTER TABLE worker_removal_operations ADD COLUMN journal_removal_json TEXT
    CHECK(journal_removal_json IS NULL OR (
        json_valid(journal_removal_json)
        AND json_extract(journal_removal_json,'$.phase') IN
            ('awaiting_quiescence','recording','awaiting_effects_end','released','completed')
    ));
CREATE UNIQUE INDEX worker_removal_journal_active
    ON worker_removal_operations(workspace_id,runtime_id,worker_id)
    WHERE journal_removal_json IS NOT NULL AND state IN ('planned','executing','failed');
CREATE TRIGGER worker_removal_journal_immutable
BEFORE UPDATE ON worker_removal_operations
WHEN OLD.journal_removal_json IS NOT NULL AND (
    NEW.journal_removal_json IS NULL
    OR NEW.operation_id!=OLD.operation_id OR NEW.plan_id!=OLD.plan_id
    OR NEW.input_fingerprint!=OLD.input_fingerprint
    OR NEW.workspace_id!=OLD.workspace_id OR NEW.runtime_id!=OLD.runtime_id
    OR NEW.worker_id!=OLD.worker_id
    OR json_extract(NEW.journal_removal_json,'$.binding')
        IS NOT json_extract(OLD.journal_removal_json,'$.binding')
    OR (json_type(OLD.journal_removal_json,'$.members')='array'
        AND json_extract(NEW.journal_removal_json,'$.members')
            IS NOT json_extract(OLD.journal_removal_json,'$.members'))
)
BEGIN SELECT RAISE(ABORT,'Journal removal identity is immutable'); END;
"#;

/// One observed intent, including a held recovery error. Keeping the original row
/// identity lets discovery advance its cursor without authorizing an ambiguous owner.
#[derive(Debug)]
pub struct PendingWorkerRemovalIntent {
    pub operation_id: String,
    pub worker: RuntimeWorkerRef,
    pub preparation: Result<PreparedWorkerRemoval>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerInputHandoffMember {
    pub session_id: String,
    pub active_segment_id: Option<session_store::SegmentId>,
    pub materialized: bool,
    pub end: RecordingPosition,
    pub descriptors: Vec<session_store::public_material::PublicMaterialDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_end: Option<runtime_api::WorkerRemovalRecordingEnd>,
}

impl From<&runtime_api::WorkerRemovalSessionMember> for WorkerInputHandoffMember {
    fn from(member: &runtime_api::WorkerRemovalSessionMember) -> Self {
        Self {
            session_id: member.session_id.to_string(),
            active_segment_id: member.active_segment_id,
            materialized: member.materialized,
            end: member.end,
            descriptors: member.descriptors.clone(),
            recording_end: None,
        }
    }
}

impl From<&runtime_api::WorkerRemovalRecordingBoundary> for WorkerInputHandoffMember {
    fn from(member: &runtime_api::WorkerRemovalRecordingBoundary) -> Self {
        Self {
            session_id: member.session_id.to_string(),
            active_segment_id: member.active_segment_id,
            materialized: member.materialized,
            end: member.end,
            descriptors: Vec::new(),
            recording_end: Some(member.recording_end.clone()),
        }
    }
}

impl WorkerInputHandoffMember {
    pub(crate) fn removal_boundary(&self) -> Result<runtime_api::WorkerRemovalRecordingBoundary> {
        let recording_end = match &self.recording_end {
            Some(end) if self.descriptors.is_empty() => end.clone(),
            None => {
                if self.end.canonical_order != self.descriptors.len() as u64
                    || self
                        .descriptors
                        .iter()
                        .enumerate()
                        .any(|(index, entry)| entry.canonical_order != index as u64)
                {
                    return Err(invalid("Invalid saved Worker removal catalog"));
                }
                runtime_api::WorkerRemovalRecordingEnd::from_catalog(&self.descriptors)
            }
            Some(_) => return Err(invalid("Ambiguous Worker removal recording evidence")),
        };
        Ok(runtime_api::WorkerRemovalRecordingBoundary {
            session_id: self
                .session_id
                .parse()
                .map_err(|_| invalid("Invalid fixed Session identity"))?,
            active_segment_id: self.active_segment_id,
            materialized: self.materialized,
            end: self.end,
            recording_end,
        })
    }

    pub(crate) fn same_removal_members(saved: &[Self], current: &[Self]) -> Result<bool> {
        if saved == current {
            return Ok(true);
        }
        if saved.len() != current.len() {
            return Ok(false);
        }
        for (previous, incoming) in saved.iter().zip(current) {
            if previous.recording_end.is_none()
                && incoming.recording_end.is_none()
                && previous != incoming
            {
                return Ok(false);
            }
            if previous.removal_boundary()? != incoming.removal_boundary()? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerInputHandoffBinding {
    pub subject_id: String,
    pub writer_session_id: String,
    pub writer_binding_id: String,
    #[serde(with = "database_identity::Identity")]
    pub database: DatabaseIdentity,
}

mod database_identity {
    use super::*;
    #[derive(Serialize, Deserialize)]
    #[serde(remote = "DatabaseIdentity", deny_unknown_fields)]
    pub struct Identity {
        pub scope: String,
        pub feature: String,
        pub physical: String,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerInputHandoffPhase {
    AwaitingQuiescence,
    #[serde(rename = "recording")]
    PreparingInput,
    AwaitingEffectsEnd,
    Released,
    Completed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerInputHandoffCause {
    RecordingDisabled,
    SourceUnavailable,
    OwnershipUnknown,
    JobPending,
    JobFailed,
    ExecutionUnconfirmed,
    StorageUnavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerInputHandoffProgress {
    pub plan_id: String,
    pub operation_id: String,
    pub input_fingerprint: String,
    pub workspace_id: String,
    pub worker: RuntimeWorkerRef,
    pub metadata: WorkerInputHandoffMetadata,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerInputHandoffMetadata {
    pub binding: WorkerInputHandoffBinding,
    pub phase: WorkerInputHandoffPhase,
    pub cause: Option<WorkerInputHandoffCause>,
    /// Parent approval to discard unrecorded input, never recording completion evidence.
    #[serde(default)]
    pub discard_unrecorded: bool,
    /// None means the source is not yet frozen; Some(empty) is a confirmed empty scope.
    pub members: Option<Vec<WorkerInputHandoffMember>>,
    /// Legacy archive ownership, retained only to read saved handoffs and receipts.
    #[serde(rename = "retained_recording")]
    pub released_input_handoff: Option<ReleasedInputHandoff>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasedInputHandoff {
    pub archive_id: String,
    /// Historical recording completion, retained only for persisted compatibility.
    /// Neither this flag nor a pending receipt authorizes automatic re-admission.
    #[serde(rename = "completed")]
    pub legacy_completed: bool,
    pub cause: Option<WorkerInputHandoffCause>,
    #[serde(default)]
    pub handoff_status: InputHandoffStatus,
    /// Independent of admission: replay the full fixed scope until every unpin succeeds.
    /// Missing on old receipts means cleanup is still owed, never re-admission.
    #[serde(default)]
    pub original_pins_released: bool,
}

/// Only admission is tracked here. No state depends on recording Job completion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputHandoffStatus {
    #[default]
    Pending,
    Admitted,
    SubjectDeleted,
}

impl InputHandoffStatus {
    pub fn terminal(self) -> bool {
        self != Self::Pending
    }
}

pub(super) fn validate_handoff_transition(
    current: InputHandoffStatus,
    next: InputHandoffStatus,
    cause: Option<WorkerInputHandoffCause>,
) -> Result<()> {
    if (current.terminal() && current != next) || (next.terminal() && cause.is_some()) {
        return Err(invalid(
            "Terminal input handoff cannot be reopened or carry a failure",
        ));
    }
    Ok(())
}

fn invalid(message: &str) -> Error {
    Error::InvalidInput(message.into())
}

fn validate_binding(binding: &WorkerInputHandoffBinding) -> Result<()> {
    for value in [
        &binding.subject_id,
        &binding.writer_session_id,
        &binding.writer_binding_id,
        &binding.database.scope,
        &binding.database.feature,
        &binding.database.physical,
    ] {
        if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
            return Err(invalid("Invalid Journal removal binding identifier"));
        }
    }
    Ok(())
}

fn validate_prepared(conn: &Connection, prepared: &PreparedWorkerRemoval) -> Result<()> {
    let plan = &prepared.plan;
    let request = &prepared.runtime_request;
    if request.operation_id != plan.operation_id
        || request.input_fingerprint != plan.input_fingerprint
        || request.workspace_id != plan.workspace_id
        || request.source_runtime_id != plan.worker.runtime_id
        || request.worker_id.to_string() != plan.worker.worker_id
    {
        return Err(invalid("Journal removal prepared scope mismatch"));
    }
    validate_plan(conn, plan)
}

fn validate_plan(conn: &Connection, plan: &crate::retention::WorkerRemovalPlan) -> Result<()> {
    let exact: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM worker_removal_operations
         WHERE plan_id=?1 AND operation_id=?2 AND input_fingerprint=?3
           AND workspace_id=?4 AND runtime_id=?5 AND worker_id=?6)",
        params![
            plan.plan_id,
            plan.operation_id,
            plan.input_fingerprint,
            plan.workspace_id,
            plan.worker.runtime_id,
            plan.worker.worker_id
        ],
        |row| row.get(0),
    )?;
    if !exact {
        return Err(invalid("Journal removal does not match existing plan"));
    }
    Ok(())
}

fn load(conn: &Connection, operation_id: &str) -> Result<Option<WorkerInputHandoffProgress>> {
    let row = conn.query_row(
        "SELECT plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,journal_removal_json
         FROM worker_removal_operations WHERE operation_id=?1 AND journal_removal_json IS NOT NULL",
        [operation_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
            row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get::<_, String>(4)?,
            row.get::<_, String>(5)?)),
    ).optional()?;
    row.map(
        |(plan_id, input_fingerprint, workspace_id, runtime_id, worker_id, json)| {
            let metadata = serde_json::from_str(&json)
                .map_err(|_| Error::Store("Invalid Journal removal metadata".into()))?;
            Ok(WorkerInputHandoffProgress {
                plan_id,
                operation_id: operation_id.into(),
                input_fingerprint,
                workspace_id,
                worker: RuntimeWorkerRef {
                    runtime_id,
                    worker_id,
                },
                metadata,
            })
        },
    )
    .transpose()
}

fn save(
    conn: &Connection,
    operation_id: &str,
    metadata: &WorkerInputHandoffMetadata,
) -> Result<()> {
    let json =
        serde_json::to_string(metadata).map_err(|_| invalid("Invalid Journal removal metadata"))?;
    // Keep frozen JSON subtrees byte-for-byte: legacy object key ordering can
    // differ from Serde's current output, and the identity trigger fences text.
    conn.execute(
        "UPDATE worker_removal_operations SET journal_removal_json=
         CASE WHEN journal_removal_json IS NULL THEN ?1 ELSE
           json_set(journal_removal_json,
             '$.phase',json_extract(?1,'$.phase'),
             '$.cause',json_extract(?1,'$.cause'),
             '$.discard_unrecorded',json(CASE json_extract(?1,'$.discard_unrecorded')
                WHEN 1 THEN 'true' ELSE 'false' END),
             '$.members',CASE WHEN json_type(journal_removal_json,'$.members')='array'
                THEN json_extract(journal_removal_json,'$.members') ELSE json_extract(?1,'$.members') END,
             '$.retained_recording',json_extract(?1,'$.retained_recording')) END,
         updated_at=?2 WHERE operation_id=?3",
        params![json, chrono::Utc::now().to_rfc3339(), operation_id],
    )?;
    Ok(())
}

impl SqliteWorkspaceStore {
    /// Read retained recording progress without reconstructing an executable
    /// request from Worker metadata which may have been intentionally purged.
    pub fn get_worker_input_handoff_for_plan(
        &self,
        plan: &crate::retention::WorkerRemovalPlan,
    ) -> Result<Option<WorkerInputHandoffProgress>> {
        self.with_conn(|conn| {
            validate_plan(conn, plan)?;
            load(conn, &plan.operation_id)
        })
    }

    pub fn get_worker_input_handoff(
        &self,
        prepared: &PreparedWorkerRemoval,
    ) -> Result<Option<WorkerInputHandoffProgress>> {
        self.with_conn(|conn| {
            validate_prepared(conn, prepared)?;
            load(conn, &prepared.plan.operation_id)
        })
    }

    pub fn init_worker_input_handoff(
        &self,
        prepared: &PreparedWorkerRemoval,
        binding: &WorkerInputHandoffBinding,
    ) -> Result<WorkerInputHandoffProgress> {
        validate_binding(binding)?;
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            validate_prepared(&tx, prepared)?;
            if let Some(current) = load(&tx, &prepared.plan.operation_id)? {
                if &current.metadata.binding != binding {
                    return Err(invalid("Journal removal binding changed"));
                }
                tx.commit()?;
                return Ok(current);
            }
            let executable: bool = tx.query_row(
                "SELECT state='executing' FROM worker_removal_operations WHERE operation_id=?1",
                [&prepared.plan.operation_id],
                |row| row.get(0),
            )?;
            if !executable {
                return Err(invalid(
                    "Journal removal requires an executing prepared intent",
                ));
            }
            save(
                &tx,
                &prepared.plan.operation_id,
                &WorkerInputHandoffMetadata {
                    binding: binding.clone(),
                    phase: WorkerInputHandoffPhase::AwaitingQuiescence,
                    cause: None,
                    discard_unrecorded: false,
                    members: None,
                    released_input_handoff: None,
                },
            )?;
            let current = load(&tx, &prepared.plan.operation_id)?.expect("saved removal intent");
            tx.commit()?;
            Ok(current)
        })
    }

    /// Bind once after Runtime has fenced input and confirmed quiescence. This
    /// stores only Session identities and ends; it does not attest Runtime quiescence.
    pub fn freeze_worker_input_handoff(
        &self,
        prepared: &PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
        members: &[WorkerInputHandoffMember],
    ) -> Result<WorkerInputHandoffProgress> {
        let mut seen = HashSet::new();
        for member in members {
            if member.session_id.is_empty()
                || member.session_id.len() > 512
                || member.session_id.chars().any(char::is_control)
                || !seen.insert(&member.session_id)
            {
                return Err(invalid("Invalid or duplicate frozen Session identity"));
            }
        }
        self.change_worker_input_handoff(prepared, expected, |_, metadata| {
            if let Some(frozen) = &metadata.members {
                if !WorkerInputHandoffMember::same_removal_members(frozen, members)? {
                    return Err(invalid("Journal removal frozen scope changed"));
                }
                return Ok(());
            }
            if metadata.phase != WorkerInputHandoffPhase::AwaitingQuiescence {
                return Err(invalid("Journal removal is not awaiting quiescence"));
            }
            metadata.members = Some(members.to_vec());
            metadata.phase = WorkerInputHandoffPhase::PreparingInput;
            metadata.cause = None;
            Ok(())
        })
    }

    pub fn list_pending_released_input_handoffs(
        &self,
        workspace_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkerInputHandoffProgress>> {
        if !(1..=100).contains(&limit) {
            return Err(invalid("Recording page limit must be 1..=100"));
        }
        self.with_conn(|conn| {
            let ids = conn.prepare("SELECT operation_id FROM worker_removal_operations WHERE workspace_id=?1 AND json_type(journal_removal_json,'$.retained_recording')='object' AND COALESCE(json_extract(journal_removal_json,'$.retained_recording.handoff_status'),'pending')='pending' AND (?2 IS NULL OR operation_id>?2) ORDER BY operation_id LIMIT ?3")?
                .query_map(params![workspace_id,after,limit as i64], |r|r.get::<_,String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids.iter().map(|id| load(conn,id)?.ok_or_else(|| invalid("Recording responsibility disappeared"))).collect()
        })
    }

    /// Cleanup discovery is deliberately separate from input admission recovery.
    pub fn list_pending_removal_original_pin_cleanup(
        &self,
        workspace_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkerInputHandoffProgress>> {
        if !(1..=100).contains(&limit) {
            return Err(invalid("Pin cleanup page limit must be 1..=100"));
        }
        self.with_conn(|conn| {
            let ids = conn.prepare("SELECT operation_id FROM worker_removal_operations WHERE workspace_id=?1 AND json_extract(journal_removal_json,'$.retained_recording.handoff_status')='admitted' AND COALESCE(json_extract(journal_removal_json,'$.retained_recording.original_pins_released'),0)=0 AND (?2 IS NULL OR operation_id>?2) ORDER BY operation_id LIMIT ?3")?
                .query_map(params![workspace_id,after,limit as i64], |r|r.get::<_,String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids.iter().map(|id| load(conn,id)?.ok_or_else(|| invalid("Pin cleanup responsibility disappeared"))).collect()
        })
    }

    /// Only a successful full-scope Runtime release may settle this obligation.
    /// A partial failure or lost response leaves it pending for idempotent replay.
    pub fn complete_removal_original_pin_cleanup(
        &self,
        expected: &WorkerInputHandoffProgress,
    ) -> Result<WorkerInputHandoffProgress> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut current = load(&tx, &expected.operation_id)?
                .ok_or_else(|| invalid("Pin cleanup handoff missing"))?;
            if &current != expected {
                return Err(invalid("Pin cleanup progress CAS conflict"));
            }
            let handoff = current
                .metadata
                .released_input_handoff
                .as_mut()
                .ok_or_else(|| invalid("Pin cleanup handoff missing"))?;
            if handoff.handoff_status != InputHandoffStatus::Admitted {
                return Err(invalid("Pin cleanup requires admitted input"));
            }
            handoff.original_pins_released = true;
            save(&tx, &current.operation_id, &current.metadata)?;
            tx.commit()?;
            Ok(current)
        })
    }

    /// Preserve terminal legacy admission receipts without reopening their input.
    /// Only admitted receipts are eligible for original-pin cleanup.
    pub fn update_released_input_handoff(
        &self,
        expected: &WorkerInputHandoffProgress,
        status: InputHandoffStatus,
        cause: Option<WorkerInputHandoffCause>,
    ) -> Result<WorkerInputHandoffProgress> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut current = load(&tx, &expected.operation_id)?
                .ok_or_else(|| invalid("Recording handoff missing"))?;
            if &current != expected {
                return Err(invalid("Recording progress CAS conflict"));
            }
            let recording = current
                .metadata
                .released_input_handoff
                .as_mut()
                .ok_or_else(|| invalid("Recording handoff missing"))?;
            validate_handoff_transition(recording.handoff_status, status, cause)?;
            recording.handoff_status = status;
            recording.cause = cause;
            save(&tx, &current.operation_id, &current.metadata)?;
            tx.commit()?;
            Ok(current)
        })
    }

    /// CAS progress only. The Server must read domain checkpoints, execution-end
    /// evidence and guarded writer ownership before recording release. Completed
    /// cannot be supplied here: it is derived from the canonical removal commit.
    pub fn update_worker_input_handoff_progress(
        &self,
        prepared: &PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
        phase: WorkerInputHandoffPhase,
        cause: Option<WorkerInputHandoffCause>,
    ) -> Result<WorkerInputHandoffProgress> {
        use WorkerInputHandoffPhase::*;
        self.change_worker_input_handoff(prepared, expected, |_, metadata| {
            let allowed = matches!(
                (metadata.phase, phase),
                (AwaitingQuiescence, AwaitingQuiescence)
                    | (
                        PreparingInput,
                        PreparingInput | AwaitingEffectsEnd | Released
                    )
                    | (
                        AwaitingEffectsEnd,
                        AwaitingEffectsEnd | PreparingInput | Released
                    )
                    | (Released, Released)
            );
            if !allowed
                || (phase == Released
                    && (cause.is_some() || metadata.members.as_ref().is_none_or(Vec::is_empty)))
            {
                return Err(invalid("Invalid Journal removal phase transition"));
            }
            metadata.phase = phase;
            metadata.cause = cause;
            Ok(())
        })
    }

    /// Persist explicit parent approval without changing the physical removal request
    /// or attesting that Journal recording completed. Callers own target confirmation.
    pub fn approve_worker_removal_unrecorded_discard(
        &self,
        prepared: &PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
    ) -> Result<WorkerInputHandoffProgress> {
        self.change_worker_input_handoff(prepared, expected, |conn, metadata| {
            let executing: bool = conn.query_row(
                "SELECT state='executing' FROM worker_removal_operations WHERE operation_id=?1",
                [&prepared.plan.operation_id],
                |row| row.get(0),
            )?;
            if !executing {
                return Err(invalid(
                    "Discard approval requires an executing removal intent",
                ));
            }
            if !metadata.discard_unrecorded {
                metadata.discard_unrecorded = true;
                // An ordinary release does not prove force-specific writer revocation
                // or pin cleanup. Already-approved replays must retain newer progress.
                if metadata.phase == WorkerInputHandoffPhase::Released {
                    metadata.phase = WorkerInputHandoffPhase::AwaitingEffectsEnd;
                    metadata.cause = None;
                }
            }
            Ok(())
        })
    }

    fn change_worker_input_handoff(
        &self,
        prepared: &PreparedWorkerRemoval,
        expected: &WorkerInputHandoffProgress,
        update: impl FnOnce(&Connection, &mut WorkerInputHandoffMetadata) -> Result<()>,
    ) -> Result<WorkerInputHandoffProgress> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            validate_prepared(&tx, prepared)?;
            let mut current = load(&tx, &prepared.plan.operation_id)?
                .ok_or_else(|| invalid("Journal removal is not initialized"))?;
            if &current != expected {
                return Err(invalid("Journal removal progress CAS conflict"));
            }
            let active: bool = tx.query_row(
                "SELECT state IN ('executing','failed') FROM worker_removal_operations WHERE operation_id=?1",
                [&current.operation_id], |row| row.get(0),
            )?;
            if !active {
                return Err(invalid("Journal removal intent is no longer active"));
            }
            update(&tx, &mut current.metadata)?;
            save(&tx, &current.operation_id, &current.metadata)?;
            tx.commit()?;
            Ok(current)
        })
    }

    /// Read-only continuation discovery, including intent saved before Journal
    /// binding initialization. A prepared snapshot is not execution authority:
    /// continuation must still begin/revalidate the existing plan and its blockers.
    pub fn list_pending_worker_removal_intents(
        &self,
        workspace_id: &str,
        after_operation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PendingWorkerRemovalIntent>> {
        self.pending_worker_removal_intents(workspace_id, after_operation_id, limit, None)
    }

    pub(crate) fn pending_worker_removal_intents_for_worker(
        &self,
        workspace_id: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<PendingWorkerRemovalIntent>> {
        self.pending_worker_removal_intents(workspace_id, None, 1, Some(worker))
    }

    fn pending_worker_removal_intents(
        &self,
        workspace_id: &str,
        after_operation_id: Option<&str>,
        limit: usize,
        worker: Option<&RuntimeWorkerRef>,
    ) -> Result<Vec<PendingWorkerRemovalIntent>> {
        if !(1..=100).contains(&limit) {
            return Err(invalid("Worker removal page limit must be 1..=100"));
        }
        let candidates = self.with_conn(|conn| {
            conn.prepare(
                "SELECT removal.operation_id,removal.input_fingerprint,removal.runtime_id,removal.worker_id,
                    (SELECT COUNT(*) FROM worker_removal_operations other
                     WHERE other.workspace_id=removal.workspace_id
                       AND other.runtime_id=removal.runtime_id AND other.worker_id=removal.worker_id
                       AND other.state IN ('planned','executing','failed'))
                 FROM worker_removal_operations removal
                 WHERE removal.workspace_id=?1 AND removal.state IN ('planned','executing','failed')
                   AND (?2 IS NULL OR removal.operation_id>?2)
                   AND (?4 IS NULL OR (removal.runtime_id=?4 AND removal.worker_id=?5
                                       AND removal.state IN ('planned','executing')))
                   AND EXISTS(SELECT 1 FROM worker_create_reservations lease
                       WHERE lease.workspace_id=removal.workspace_id
                         AND lease.runtime_id=removal.runtime_id AND lease.worker_id=removal.worker_id
                         AND substr(lease.singleton_key,1,10)='subjektiv:'
                         AND length(lease.singleton_key)>10 AND lease.singleton_generation>0
                         AND lease.state!='removed')
                 ORDER BY removal.operation_id LIMIT ?3",
            )?.query_map(params![workspace_id, after_operation_id, limit as i64,
                worker.map(|worker| worker.runtime_id.as_str()), worker.map(|worker| worker.worker_id.as_str())], |row| {
                Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,
                    RuntimeWorkerRef { runtime_id: row.get(2)?, worker_id: row.get(3)? }, row.get::<_,u64>(4)?))
            })?.collect::<rusqlite::Result<Vec<_>>>().map_err(Error::from)
        })?;
        Ok(candidates
            .into_iter()
            .map(|(operation_id, fingerprint, worker, count)| {
                let preparation = (|| {
                    if count != 1 {
                        return Err(invalid("Ambiguous pending Worker removal intents"));
                    }
                    let prepared = self
                        .recover_worker_removal_execution(workspace_id, &worker)
                        .map_err(|_| invalid("Pending Worker removal intent cannot be recovered"))?
                        .ok_or_else(|| invalid("Pending Worker removal intent is stale"))?;
                    if prepared.plan.operation_id != operation_id
                        || prepared.plan.input_fingerprint != fingerprint
                    {
                        return Err(invalid(
                            "Pending Worker removal intent differs from canonical recovery",
                        ));
                    }
                    Ok(prepared)
                })();
                PendingWorkerRemovalIntent {
                    operation_id,
                    worker,
                    preparation,
                }
            })
            .collect())
    }

    pub fn list_pending_worker_input_handoffs(
        &self,
        workspace_id: &str,
        after_operation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkerInputHandoffProgress>> {
        if !(1..=100).contains(&limit) {
            return Err(invalid("Journal removal page limit must be 1..=100"));
        }
        self.with_conn(|conn| {
            let ids = conn
                .prepare(
                    "SELECT operation_id FROM worker_removal_operations WHERE workspace_id=?1
                 AND journal_removal_json IS NOT NULL AND state IN ('planned','executing','failed')
                 AND (?2 IS NULL OR operation_id>?2) ORDER BY operation_id LIMIT ?3",
                )?
                .query_map(
                    params![workspace_id, after_operation_id, limit as i64],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids.iter()
                .map(|id| {
                    load(conn, id)?
                        .ok_or_else(|| Error::Store("Journal removal disappeared".into()))
                })
                .collect()
        })
    }
}

// Canonical and retained failure histories have actually installed all three
// extensions at 126. The published Journal-124 branch instead jumps directly
// to 127 in one transaction, retaining its original receipt and frozen values.
pub(super) const RETAINED_BRIDGE_NAME: &str =
    "Startup Job and Service causes after retained Journal removal";

/// Called inside the existing fingerprint-fenced failure transaction. Released
/// is retained as an observation, not success: a subsequent physical failure must
/// remain visible without rewriting frozen scope or re-opening writer authority.
pub(crate) fn record_physical_failure(conn: &Connection, operation_id: &str) -> Result<()> {
    if let Some(mut progress) = load(conn, operation_id)?
        && progress.metadata.phase == WorkerInputHandoffPhase::Released
    {
        progress.metadata.cause = Some(WorkerInputHandoffCause::ExecutionUnconfirmed);
        save(conn, operation_id, &progress.metadata)?;
    }
    Ok(())
}

/// Physical completion remains the existing Runtime receipt/catalog transaction,
/// not a caller-supplied Journal completion assertion.
pub(crate) fn complete(conn: &Connection, operation_id: &str) -> Result<()> {
    if let Some(mut progress) = load(conn, operation_id)? {
        if progress.metadata.phase != WorkerInputHandoffPhase::Released {
            return Err(invalid("Journal writer has not been released"));
        }
        progress.metadata.phase = WorkerInputHandoffPhase::Completed;
        progress.metadata.cause = None;
        save(conn, operation_id, &progress.metadata)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Real SQLite metadata persistence and CAS through the production store methods.
    //! Executing removal rows are fixtures; Runtime and Journal effects are outside
    //! this suite. Runs in the normal workspace-server library test target.

    use super::*;

    fn discard_approval_fixture(
        path: &std::path::Path,
        phase: WorkerInputHandoffPhase,
    ) -> (SqliteWorkspaceStore, PreparedWorkerRemoval) {
        use worker_runtime::retention::{
            DiagnosticsDisposition, SessionDisposition, WorkerRetentionExecutionRequest,
        };

        let store = SqliteWorkspaceStore::open_for_test(path).unwrap();
        let worker_id = worker_runtime::identity::WorkerId::from_legacy_u64(1);
        // No approval field: exercise saved metadata predating explicit discard.
        let json = serde_json::json!({
            "binding":{"subject_id":"subject","writer_session_id":"session","writer_binding_id":"binding",
                "database":{"scope":"workspace","feature":"subjektiv","physical":"physical"}},
            "phase":phase,"cause":"execution_unconfirmed",
            "members":[{"session_id":"session","active_segment_id":null,"materialized":true,
                "end":{"canonical_order":0,"byte_offset":0},"descriptors":[]}],
            "retained_recording":{"archive_id":"legacy-archive","completed":false,
                "cause":"job_failed","handoff_status":"admitted","original_pins_released":false}
        });
        store.with_conn(|conn| {
            conn.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('a','user','a','A','t','t');
                INSERT INTO workspaces(workspace_id,display_name,state,created_at,updated_at,owner_account_id) VALUES('w','W','active','t','t','a');")?;
            conn.execute("INSERT INTO worker_removal_operations(operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,worker_updated_at,policy_id,policy_digest,session_disposition,metadata_disposition,archive_retention_kind,diagnostics_disposition,blockers_json,state,reason,created_at,updated_at,journal_removal_json)
                VALUES('op','plan','fp','w','r',?1,'observed','policy','digest','archive','tombstone','forever','purge','[]','executing','cleanup','t','t',?2)", params![worker_id.to_string(),json.to_string()])?;
            Ok(())
        }).unwrap();
        let worker = RuntimeWorkerRef {
            runtime_id: "r".into(),
            worker_id: worker_id.to_string(),
        };
        let plan = store
            .recover_worker_removal_plan("w", &worker)
            .unwrap()
            .unwrap();
        let prepared = PreparedWorkerRemoval {
            runtime_request: WorkerRetentionExecutionRequest {
                operation_id: plan.operation_id.clone(),
                input_fingerprint: plan.input_fingerprint.clone(),
                archive_id: None,
                workspace_id: plan.workspace_id.clone(),
                source_runtime_id: worker.runtime_id,
                worker_id,
                source_created_at: "t".into(),
                removed_at: plan.created_at.clone(),
                effective_profile: None,
                retention_class: None,
                policy_id: plan.policy_id.clone(),
                session_disposition: SessionDisposition::Archive,
                diagnostics_disposition: DiagnosticsDisposition::Purge,
            },
            plan,
            prior_failure_category: None,
        };
        (store, prepared)
    }

    #[test]
    fn discard_approval_defaults_false_and_preserves_progress_across_reopen() {
        use WorkerInputHandoffPhase::*;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("approval.db");
        let (store, prepared) = discard_approval_fixture(&path, PreparingInput);
        let initial = store.get_worker_input_handoff(&prepared).unwrap().unwrap();
        assert!(!initial.metadata.discard_unrecorded);
        // Ordinary progress must also persist a boolean on legacy JSON, not a
        // SQLite numeric 0/1 that Serde would reject when the row is reloaded.
        let progress = store
            .update_worker_input_handoff_progress(
                &prepared,
                &initial,
                PreparingInput,
                Some(WorkerInputHandoffCause::JobFailed),
            )
            .unwrap();
        assert!(!progress.metadata.discard_unrecorded);
        let saved_type: String = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT json_type(journal_removal_json,'$.discard_unrecorded')
                     FROM worker_removal_operations WHERE operation_id='op'",
                    [],
                    |row| row.get(0),
                )
                .map_err(Error::from)
            })
            .unwrap();
        assert_eq!(saved_type, "false");
        assert_eq!(
            store.get_worker_input_handoff(&prepared).unwrap(),
            Some(progress.clone())
        );
        let authority: &dyn ControlPlaneStore = &store;
        let approved = authority
            .approve_worker_removal_unrecorded_discard(&prepared, &progress)
            .unwrap();
        let mut expected = progress.clone();
        expected.metadata.discard_unrecorded = true;
        assert_eq!(approved, expected, "approval is not recording completion");
        drop(store);

        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let authority: &dyn ControlPlaneStore = &store;
        assert_eq!(
            authority.get_worker_input_handoff(&prepared).unwrap(),
            Some(approved.clone())
        );
        assert!(
            authority
                .approve_worker_removal_unrecorded_discard(&prepared, &progress)
                .is_err()
        );
        assert_eq!(
            authority
                .approve_worker_removal_unrecorded_discard(&prepared, &approved)
                .unwrap(),
            approved
        );
        let advanced = authority
            .update_worker_input_handoff_progress(
                &prepared,
                &approved,
                AwaitingEffectsEnd,
                Some(WorkerInputHandoffCause::ExecutionUnconfirmed),
            )
            .unwrap();
        expected.metadata.phase = AwaitingEffectsEnd;
        expected.metadata.cause = Some(WorkerInputHandoffCause::ExecutionUnconfirmed);
        assert_eq!(advanced, expected);
        drop(store);

        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert_eq!(
            store.get_worker_input_handoff(&prepared).unwrap(),
            Some(advanced.clone())
        );
        assert_eq!(
            store
                .approve_worker_removal_unrecorded_discard(&prepared, &advanced)
                .unwrap(),
            advanced
        );
        let mut plan = store
            .recover_worker_removal_plan("w", &prepared.plan.worker)
            .unwrap()
            .unwrap();
        plan.updated_at = prepared.plan.updated_at.clone();
        assert_eq!(
            plan, prepared.plan,
            "physical removal inputs must not change"
        );
    }

    #[test]
    fn discard_approval_rechecks_released_effects_only_on_first_approval() {
        use WorkerInputHandoffPhase::*;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("released.db");
        let (store, prepared) = discard_approval_fixture(&path, Released);
        let released = store.get_worker_input_handoff(&prepared).unwrap().unwrap();
        let approved = store
            .approve_worker_removal_unrecorded_discard(&prepared, &released)
            .unwrap();
        let mut expected = released.clone();
        expected.metadata.discard_unrecorded = true;
        expected.metadata.phase = AwaitingEffectsEnd;
        expected.metadata.cause = None;
        assert_eq!(approved, expected);
        assert!(
            store
                .approve_worker_removal_unrecorded_discard(&prepared, &released)
                .is_err()
        );
        let released = store
            .update_worker_input_handoff_progress(&prepared, &approved, Released, None)
            .unwrap();
        drop(store);

        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert_eq!(
            store
                .approve_worker_removal_unrecorded_discard(&prepared, &released)
                .unwrap(),
            released
        );
        assert_eq!(
            store.get_worker_input_handoff(&prepared).unwrap(),
            Some(released)
        );
    }

    #[test]
    fn discard_approval_rejects_nonexecuting_or_mismatched_operations() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rejected.db");
        let (store, prepared) =
            discard_approval_fixture(&path, WorkerInputHandoffPhase::PreparingInput);
        let initial = store.get_worker_input_handoff(&prepared).unwrap().unwrap();
        let authority: &dyn ControlPlaneStore = &store;
        for state in ["planned", "blocked", "failed", "stale", "succeeded"] {
            store
                .with_conn(|conn| {
                    conn.execute(
                        "UPDATE worker_removal_operations SET state=?1 WHERE operation_id='op'",
                        [state],
                    )?;
                    Ok(())
                })
                .unwrap();
            assert!(
                authority
                    .approve_worker_removal_unrecorded_discard(&prepared, &initial)
                    .is_err(),
                "{state}"
            );
            assert_eq!(
                authority.get_worker_input_handoff(&prepared).unwrap(),
                Some(initial.clone())
            );
        }
        store
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE worker_removal_operations SET state='executing' WHERE operation_id='op'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let mut changed_request = prepared.clone();
        changed_request.runtime_request.operation_id = "other".into();
        let mut changed_plan = prepared.clone();
        changed_plan.plan.plan_id = "other".into();
        let mut changed_target = prepared.clone();
        changed_target.plan.workspace_id = "other".into();
        changed_target.runtime_request.workspace_id = "other".into();
        for wrong in [changed_request, changed_plan, changed_target] {
            assert!(
                authority
                    .approve_worker_removal_unrecorded_discard(&wrong, &initial)
                    .is_err()
            );
        }
        let mut changed_identity = initial.clone();
        changed_identity.input_fingerprint = "other".into();
        let mut changed_binding = initial.clone();
        changed_binding.metadata.binding.writer_binding_id = "other".into();
        for wrong in [changed_identity, changed_binding] {
            assert!(
                authority
                    .approve_worker_removal_unrecorded_discard(&prepared, &wrong)
                    .is_err()
            );
        }
        drop(store);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert_eq!(
            store.get_worker_input_handoff(&prepared).unwrap(),
            Some(initial)
        );
    }

    #[test]
    fn legacy_removal_receipts_preserve_pending_input_without_pin_cleanup() {
        let store = SqliteWorkspaceStore::in_memory_fixture().unwrap();
        store.with_conn(|conn| {
            conn.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('a','user','a','A','t','t');
                INSERT INTO workspaces(workspace_id,display_name,state,created_at,updated_at,owner_account_id) VALUES('w','W','active','t','t','a');")?;
            for (id, completed, status) in [
                ("legacy-complete", true, None),
                ("legacy-unsubmitted", false, None),
                ("already-admitted", false, Some("admitted")),
                ("deleted", true, Some("subject_deleted")),
            ] {
                let mut json = serde_json::json!({
                    "binding": {"subject_id":"subject","writer_session_id":"session","writer_binding_id":"binding",
                        "database":{"scope":"workspace","feature":"subjektiv","physical":"physical"}},
                    "phase":"completed", "cause":null, "members":[],
                    "retained_recording":{"archive_id":"archive","completed":completed,"cause":null},
                });
                if let Some(status) = status { json["retained_recording"]["handoff_status"] = status.into(); }
                conn.execute("INSERT INTO worker_removal_operations(operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,worker_updated_at,policy_id,policy_digest,session_disposition,metadata_disposition,archive_retention_kind,diagnostics_disposition,blockers_json,state,reason,created_at,updated_at,journal_removal_json)
                    VALUES(?1,?1,'fp','w','r','worker','observed','policy','digest','archive','tombstone','forever','purge','[]','succeeded','cleanup','t','t',?2)", params![id,json.to_string()])?;
            }
            Ok(())
        }).unwrap();
        let page = store
            .list_pending_released_input_handoffs("w", None, 100)
            .unwrap();
        assert_eq!(
            page.iter()
                .map(|p| p.operation_id.as_str())
                .collect::<Vec<_>>(),
            ["legacy-complete", "legacy-unsubmitted"]
        );
        let cleanup = store
            .list_pending_removal_original_pin_cleanup("w", None, 100)
            .unwrap();
        assert_eq!(cleanup.len(), 1);
        assert_eq!(cleanup[0].operation_id, "already-admitted");
        assert!(
            !cleanup[0]
                .metadata
                .released_input_handoff
                .as_ref()
                .unwrap()
                .original_pins_released
        );
        let legacy = &page[0];
        let retained = legacy.metadata.released_input_handoff.as_ref().unwrap();
        assert!(retained.legacy_completed);
        assert_eq!(retained.handoff_status, InputHandoffStatus::Pending);
        let terminal = store
            .update_released_input_handoff(legacy, InputHandoffStatus::SubjectDeleted, None)
            .unwrap();
        assert!(
            terminal
                .metadata
                .released_input_handoff
                .as_ref()
                .unwrap()
                .legacy_completed
        );
        assert!(
            store
                .update_released_input_handoff(&terminal, InputHandoffStatus::Pending, None)
                .is_err()
        );
        assert!(
            store
                .update_released_input_handoff(legacy, InputHandoffStatus::Admitted, None)
                .is_err(),
            "stale migration snapshot must be fenced"
        );
        assert_eq!(
            store
                .list_pending_released_input_handoffs("w", None, 100)
                .unwrap()
                .len(),
            1
        );
        let persisted = serde_json::to_value(&terminal.metadata).unwrap();
        assert_eq!(persisted["retained_recording"]["completed"], true);
        assert_eq!(
            persisted["retained_recording"]["handoff_status"],
            "subject_deleted"
        );
    }

    #[test]
    fn admitted_removal_pin_cleanup_survives_partial_release_and_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("cleanup.db");
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        store.with_conn(|conn| {
            conn.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('a','user','a','A','t','t');
                INSERT INTO workspaces(workspace_id,display_name,state,created_at,updated_at,owner_account_id) VALUES('w','W','active','t','t','a');")?;
            let json = serde_json::json!({
                "binding":{"subject_id":"subject","writer_session_id":"session-1","writer_binding_id":"binding",
                    "database":{"scope":"workspace","feature":"subjektiv","physical":"physical"}},
                "phase":"completed", "cause":null,
                "members":[
                    {"session_id":"session-1","active_segment_id":null,"materialized":true,"end":{"canonical_order":0,"byte_offset":0},"descriptors":[]},
                    {"session_id":"session-2","active_segment_id":null,"materialized":true,"end":{"canonical_order":0,"byte_offset":0},"descriptors":[]}
                ],
                "retained_recording":{"archive_id":"archive","completed":false,"cause":null}
            });
            conn.execute("INSERT INTO worker_removal_operations(operation_id,plan_id,input_fingerprint,workspace_id,runtime_id,worker_id,worker_updated_at,policy_id,policy_digest,session_disposition,metadata_disposition,archive_retention_kind,diagnostics_disposition,blockers_json,state,reason,created_at,updated_at,journal_removal_json)
                VALUES('op','plan','fp','w','r','worker','observed','policy','digest','archive','tombstone','forever','purge','[]','succeeded','cleanup','t','t',?1)", [json.to_string()])?;
            Ok(())
        }).unwrap();
        let pending = store
            .list_pending_released_input_handoffs("w", None, 100)
            .unwrap()
            .remove(0);
        assert!(
            store
                .complete_removal_original_pin_cleanup(&pending)
                .is_err()
        );
        let admitted = store
            .update_released_input_handoff(&pending, InputHandoffStatus::Admitted, None)
            .unwrap();
        // Stop at the durable admission boundary, before contacting Runtime.
        drop(store);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert!(
            store
                .list_pending_released_input_handoffs("w", None, 100)
                .unwrap()
                .is_empty()
        );
        let cleanup = store
            .list_pending_removal_original_pin_cleanup("w", None, 100)
            .unwrap()
            .remove(0);
        assert_eq!(cleanup, admitted);
        assert!(
            !cleanup
                .metadata
                .released_input_handoff
                .as_ref()
                .unwrap()
                .original_pins_released
        );
        assert!(
            store
                .complete_removal_original_pin_cleanup(&pending)
                .is_err(),
            "pre-admission CAS must remain fenced"
        );
        let mut changed_identity = cleanup.clone();
        changed_identity.input_fingerprint = "different".into();
        assert!(
            store
                .complete_removal_original_pin_cleanup(&changed_identity)
                .is_err()
        );
        // Runtime stand-in: the first Session is released, the second fails. No
        // completion is saved. Full-scope replay must retain both fixed members.
        let mut remaining_pins = BTreeSet::from(["session-1".to_string(), "session-2".to_string()]);
        remaining_pins.remove(&cleanup.metadata.members.as_ref().unwrap()[0].session_id);
        drop(store);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        let retry = store
            .list_pending_removal_original_pin_cleanup("w", None, 100)
            .unwrap()
            .remove(0);
        assert_eq!(retry, cleanup);
        for member in retry.metadata.members.as_ref().unwrap() {
            remaining_pins.remove(&member.session_id); // already absent is idempotent
        }
        assert!(remaining_pins.is_empty());
        // Simulate a lost completion write after every Runtime unpin succeeded.
        store.with_conn(|conn| {
            conn.execute_batch("CREATE TRIGGER reject_pin_cleanup BEFORE UPDATE ON worker_removal_operations WHEN json_extract(NEW.journal_removal_json,'$.retained_recording.original_pins_released')=1 BEGIN SELECT RAISE(ABORT,'injected pin cleanup failure'); END;")?;
            Ok(())
        }).unwrap();
        assert!(store.complete_removal_original_pin_cleanup(&retry).is_err());
        // The injected trigger is not a published physical schema object. Remove
        // the fault before normal reopen validation, without settling cleanup.
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER reject_pin_cleanup;")?;
                Ok(())
            })
            .unwrap();
        drop(store);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert_eq!(
            store
                .list_pending_removal_original_pin_cleanup("w", None, 100)
                .unwrap(),
            [retry.clone()]
        );
        let completed = store.complete_removal_original_pin_cleanup(&retry).unwrap();
        assert!(
            store.complete_removal_original_pin_cleanup(&retry).is_err(),
            "stale cleanup CAS must be rejected"
        );
        store
            .complete_removal_original_pin_cleanup(&completed)
            .unwrap();
        drop(store);
        let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
        assert!(
            store
                .list_pending_removal_original_pin_cleanup("w", None, 100)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .list_pending_released_input_handoffs("w", None, 100)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.with_conn(|conn| load(conn, "op")).unwrap().unwrap(),
            completed
        );
    }

    #[test]
    fn admitted_legacy_removal_receipt_defaults_to_pending_pin_cleanup() {
        let json = serde_json::json!({"archive_id":"archive","completed":true,"cause":null,"handoff_status":"admitted"});
        let handoff: ReleasedInputHandoff = serde_json::from_value(json).unwrap();
        assert!(!handoff.original_pins_released);
        assert_eq!(handoff.handoff_status, InputHandoffStatus::Admitted);
    }

    #[test]
    fn terminal_handoff_cannot_become_a_recording_retry() {
        for status in [
            InputHandoffStatus::Admitted,
            InputHandoffStatus::SubjectDeleted,
        ] {
            assert!(validate_handoff_transition(status, status, None).is_ok());
            assert!(
                validate_handoff_transition(status, InputHandoffStatus::Pending, None).is_err()
            );
            assert!(
                validate_handoff_transition(
                    status,
                    status,
                    Some(WorkerInputHandoffCause::JobPending)
                )
                .is_err()
            );
        }
    }
}
