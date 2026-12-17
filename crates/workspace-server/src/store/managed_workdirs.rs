//! Parent operation identity over Runtime's canonical attachment operation receipt.
//! This table is not an attachment registry, grant, or a copy of Runtime outcomes.
use super::*;
use server_api::worker_workdirs::{
    ChangeAttempt, ManagedWorkerWorkdirMutationRequest as Request,
    ManagedWorkerWorkdirOperation as Operation, ManagedWorkerWorkdirOperationState as State,
};

/// Install through the normal schema migration owner, never lazily on an API call.
/// The parent must also update latest_schema.sql and migration fixtures.
pub(crate) const MANAGED_WORKDIR_OPERATIONS_SCHEMA: &str = r#"
CREATE TABLE managed_worker_workdir_operations (
    workspace_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    source_namespace TEXT NOT NULL,
    request_json TEXT NOT NULL,
    runtime_request_json TEXT NOT NULL,
    state_json TEXT NOT NULL,
    PRIMARY KEY (workspace_id, operation_id),
    FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
);
"#;

pub(crate) fn migrate_managed_workdir_operations(conn: &Connection) -> Result<()> {
    conn.execute_batch(MANAGED_WORKDIR_OPERATIONS_SCHEMA)?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManagedWorkdirOperationRecord {
    pub operation: Operation,
    /// Host-authenticated namespace; never caller-supplied provenance.
    pub source_namespace: String,
    pub runtime_request: runtime_api::WorkerWorkdirAttachmentsOperationRequest,
}

// Optional metadata in the existing journal payload. Old checkpoints have no
// failure; diagnostic writes cannot change state or authorize transitions.
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredCheckpoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_attempt: Option<ChangeAttempt>,
    #[serde(flatten)]
    state: State,
}

pub(crate) type EvidenceRead = (WorkdirEvidence, Option<ManagedWorkdirOperationRecord>);

/// Shared canonical DB lane, not a second connection or independent service store.
/// Implementations must perform accept and compare/replace atomically.
pub(crate) trait ManagedWorkdirOperationStore: Send + Sync {
    fn workdir_evidence(
        &self,
        workspace: &str,
        source: &str,
        request: &WorkdirEvidenceRequest,
    ) -> Result<EvidenceRead>;
    fn record_attempt(
        &self,
        expected: &ManagedWorkdirOperationRecord,
        attempt: ChangeAttempt,
    ) -> Result<()>;
    fn managed_workdir_operation(
        &self,
        workspace: &str,
        source_namespace: &str,
        request: &Request,
    ) -> Result<Option<ManagedWorkdirOperationRecord>>;
    /// Atomically checks the expected link and competing canonical admissions,
    /// then acquires the durable worker/Workdir fence. Call BEFORE Runtime reserve.
    /// Returns false for an exact replay. A replay must never dispatch again.
    fn accept_managed_workdir_operation(
        &self,
        record: &ManagedWorkdirOperationRecord,
    ) -> Result<bool>;
    /// Only an explicit Runtime pre-publication rejection can settle dispatched
    /// intent as Failed. Missing/unknown transport evidence is not rejection.
    fn reject_managed_workdir_operation(
        &self,
        expected: &ManagedWorkdirOperationRecord,
        response: &crate::hosts::RuntimeOperationResponse,
        attempt: ChangeAttempt,
    ) -> Result<ManagedWorkdirOperationRecord>;
    /// Commit an authenticated Runtime receipt and the canonical link together.
    /// `runtime_worker` is the Host's routed identity: Runtime receipts contain
    /// only a Worker ID, not the Runtime namespace. The caller must retain current
    /// control/resource authority and session/use guards through this commit.
    /// The exact saved owner bypasses only its own durable admission fence.
    /// First application requires the exact saved Unknown record. A failed or lost
    /// commit response is not evidence of Runtime rejection or permission to dispatch
    /// again. Exact replay reads the atomic Settling/Applied checkpoint, not today's link.
    fn commit_managed_workdir_operation(
        &self,
        _expected: &ManagedWorkdirOperationRecord,
        _runtime_worker: &RuntimeWorkerRef,
        _receipt: &runtime_api::WorkerWorkdirAttachmentsOperationReceipt,
        _committed_at: &str,
    ) -> Result<ManagedWorkdirOperationRecord> {
        Err(Error::Store(
            "canonical managed Workdir commit is unsupported by this store".into(),
        ))
    }
    /// Only canonical commit may create Settling. The Host confirms release with
    /// Settling -> Applied while preserving the exact committed connection.
    fn compare_replace_managed_workdir_operation(
        &self,
        expected: &ManagedWorkdirOperationRecord,
        state: State,
    ) -> Result<ManagedWorkdirOperationRecord>;
}

fn conflict() -> Error {
    Error::WorkdirAttachmentConflict("managed Workdir operation identity or state changed".into())
}

fn load(
    conn: &Connection,
    workspace: &str,
    operation_id: &str,
) -> Result<Option<ManagedWorkdirOperationRecord>> {
    let row = conn
        .query_row(
            "SELECT source_namespace, request_json, runtime_request_json, state_json
             FROM managed_worker_workdir_operations WHERE workspace_id=?1 AND operation_id=?2",
            params![workspace, operation_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    row.map(|(source_namespace, request, runtime_request, state)| {
        let saved: StoredCheckpoint =
            serde_json::from_str(&state).map_err(|error| Error::Store(error.to_string()))?;
        let record = ManagedWorkdirOperationRecord {
            operation: Operation {
                workspace_id: workspace.to_owned(),
                request: serde_json::from_str(&request)
                    .map_err(|error| Error::Store(error.to_string()))?,
                state: saved.state,
                last_attempt: saved.last_attempt,
                runtime_observation: None,
            },
            source_namespace,
            runtime_request: serde_json::from_str(&runtime_request)
                .map_err(|error| Error::Store(error.to_string()))?,
        };
        if record.operation.request.operation_id != operation_id {
            return Err(Error::RegistryInconsistency(
                "managed Workdir operation row identity is inconsistent".into(),
            ));
        }
        Ok(record)
    })
    .transpose()
}

fn json(value: &impl serde::Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|error| Error::Store(error.to_string()))
}

fn pending(state: &State) -> bool {
    matches!(
        state,
        State::Accepted | State::Unknown { .. } | State::Settling { .. }
    )
}

fn operation_workdir_ids(record: &ManagedWorkdirOperationRecord) -> Vec<&str> {
    record
        .operation
        .request
        .expected_connection
        .iter()
        .map(|link| link.working_directory_id.as_str())
        .chain(
            record
                .operation
                .request
                .desired
                .iter()
                .map(|link| link.working_directory_id.as_str()),
        )
        .chain(
            record
                .runtime_request
                .logical_workdir_attachments
                .iter()
                .map(|link| link.working_directory_id.as_str()),
        )
        .collect()
}

/// Canonical admission, not a second reservation registry. Writers must call this
/// inside their IMMEDIATE transaction, including Worker/Workdir removal (before
/// cascading deletes). Binding readers must use the fenced list seam below.
/// Inspection readers deliberately remain unfenced.
///
/// Runtime replaces the whole set, so a pending operation fences the whole Worker
/// and every current/planned/expected Workdir, not just its selected alias.
/// Only receipt commit may pass an owner, and it must be the exact saved record.
pub(crate) fn require_managed_workdir_admission_on(
    conn: &Connection,
    workspace: &str,
    worker: Option<&RuntimeWorkerRef>,
    workdir_ids: &[&str],
    owner: Option<&ManagedWorkdirOperationRecord>,
) -> Result<()> {
    if pending_owner(conn, workspace, worker, workdir_ids, owner)?.is_some() {
        return Err(Error::WorkdirAttachmentConflict(
            "Worker or Workdir has a pending durable managed attachment operation".into(),
        ));
    }
    Ok(())
}

fn pending_owner(
    conn: &Connection,
    workspace: &str,
    worker: Option<&RuntimeWorkerRef>,
    workdir_ids: &[&str],
    owner: Option<&ManagedWorkdirOperationRecord>,
) -> Result<Option<String>> {
    if let Some(owner) = owner {
        let target = RuntimeWorkerRef::new(
            owner.operation.request.target.runtime_id.clone(),
            owner.operation.request.target.worker_id.clone(),
        );
        if owner.operation.workspace_id != workspace
            || worker != Some(&target)
            || !matches!(&owner.operation.state, State::Unknown { .. })
            || load(conn, workspace, &owner.operation.request.operation_id)?.as_ref() != Some(owner)
        {
            return Err(conflict());
        }
    }
    let mut touched = workdir_ids
        .iter()
        .map(|id| (*id).to_owned())
        .collect::<Vec<_>>();
    if let Some(owner) = owner {
        touched.extend(operation_workdir_ids(owner).into_iter().map(str::to_owned));
    }
    if let Some(worker) = worker {
        touched.extend(
            list_worker_workdir_links_on(conn, workspace, worker)?
                .into_iter()
                .map(|link| link.workdir_id),
        );
    }
    let ids = {
        let mut statement = conn.prepare(
            "SELECT operation_id FROM managed_worker_workdir_operations WHERE workspace_id=?1",
        )?;
        let rows = statement.query_map([workspace], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in ids {
        let saved = load(conn, workspace, &id)?.ok_or_else(conflict)?;
        if !pending(&saved.operation.state) || owner == Some(&saved) {
            continue;
        }
        let request = &saved.operation.request;
        let target = RuntimeWorkerRef::new(
            request.target.runtime_id.clone(),
            request.target.worker_id.clone(),
        );
        let same_worker = worker == Some(&target);
        let mut protected = list_worker_workdir_links_on(conn, workspace, &target)?
            .into_iter()
            .map(|link| link.workdir_id)
            .collect::<Vec<_>>();
        protected.extend(operation_workdir_ids(&saved).into_iter().map(str::to_owned));
        if same_worker || protected.iter().any(|id| touched.contains(id)) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

use protocol::control_failure::{RemovalAttempt, RemovalConflictStage};
use server_api::worker_workdirs::{
    ChangeCheckpoint, ChangeEvidence, ConflictEvidence, RemovalCheckpoint, RemovalEvidence,
    WorkdirEvidence, WorkdirEvidenceRequest,
};

// Private reference only. The change can concern a *different* Worker via a
// shared Workdir. Never put its ID in a public conflict or an operator log.
#[derive(serde::Serialize, serde::Deserialize)]
struct ConflictLink {
    stage: RemovalConflictStage,
    change_operation_id: String,
}

/// Called before any writes, inside the same IMMEDIATE transaction as the
/// protected step. On refusal commit only an audit link, not a plan transition.
pub(crate) fn admit_removal<'a>(
    tx: rusqlite::Transaction<'a>,
    plan: &crate::retention::WorkerRemovalPlan,
    stage: RemovalConflictStage,
) -> Result<rusqlite::Transaction<'a>> {
    let Some(change_operation_id) =
        pending_owner(&tx, &plan.workspace_id, Some(&plan.worker), &[], None)?
    else {
        return Ok(tx);
    };
    let worker_id = uuid::Uuid::parse_str(&plan.worker.worker_id)
        .ok()
        .filter(|id| id.get_version_num() == 7 && id.to_string() == plan.worker.worker_id)
        .ok_or_else(|| Error::RegistryInconsistency("Invalid Worker removal target".into()))?;
    let conflict = RemovalAttempt {
        cause: protocol::control_failure::RuntimeControlCause::RemovalManagedWorkdirConflict,
        stage,
        operation_id: plan.operation_id.clone(),
        worker_id,
        correlation: uuid::Uuid::now_v7(),
    };
    let link = ConflictLink {
        stage,
        change_operation_id,
    };
    let recorded = tx.execute(
        "INSERT INTO worker_retention_audit_events(event_id,operation_id,workspace_id,event_kind,detail,created_at)
         VALUES(?1,?2,?3,'managed_workdir_conflict',?4,?5)",
        params![conflict.correlation.to_string(),plan.operation_id,plan.workspace_id,json(&link)?,chrono::Utc::now().to_rfc3339()],
    ).and_then(|_| tx.commit()).is_ok();
    // Losing the diagnostic write cannot turn a confirmed fence into an
    // uncertain execution. Callers can check for the exact correlation later.
    tracing::warn!(workspace = %plan.workspace_id, runtime = %plan.worker.runtime_id, %worker_id,
        operation = %plan.operation_id, correlation = %conflict.correlation, ?stage, recorded,
        "Worker removal blocked by managed Workdir operation");
    Err(Error::RemovalAttempt(conflict))
}

fn read_evidence(
    conn: &Connection,
    workspace: &str,
    source: &str,
    request: &WorkdirEvidenceRequest,
) -> Result<EvidenceRead> {
    let target = request.target();
    let mut evidence = WorkdirEvidence {
        target: target.clone(),
        removal: None,
        change: None,
    };
    let change_id = match request {
        WorkdirEvidenceRequest::Change {
            change_operation_id,
            ..
        } => change_operation_id.clone(),
        WorkdirEvidenceRequest::Removal {
            removal_operation_id,
            correlation,
            ..
        } => {
            let state: Option<String> = conn.query_row(
                "SELECT state FROM worker_removal_operations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND operation_id=?4",
                params![workspace,target.runtime_id,target.worker_id,removal_operation_id], |row| row.get(0),
            ).optional()?;
            let plan = match state.as_deref() {
                None => return Ok((evidence, None)),
                Some("planned") => RemovalCheckpoint::Planned,
                Some("blocked") => RemovalCheckpoint::Blocked,
                Some("executing") => RemovalCheckpoint::Executing,
                Some("failed") => RemovalCheckpoint::Failed,
                Some("stale") => RemovalCheckpoint::Stale,
                Some("succeeded") => RemovalCheckpoint::Succeeded,
                _ => return Err(Error::Store("Invalid removal checkpoint".into())),
            };
            let mut removal = RemovalEvidence {
                removal_operation_id: removal_operation_id.clone(),
                plan,
                recorded_conflict: None,
            };
            let event: Option<(String,String)> = conn.query_row(
                "SELECT event_id,detail FROM worker_retention_audit_events WHERE workspace_id=?1 AND operation_id=?2
                 AND event_kind='managed_workdir_conflict' AND (?3 IS NULL OR event_id=?3) ORDER BY rowid DESC LIMIT 1",
                params![workspace,removal_operation_id,correlation], |row| Ok((row.get(0)?,row.get(1)?)),
            ).optional()?;
            let Some((correlation, detail)) = event else {
                evidence.removal = Some(removal);
                return Ok((evidence, None));
            };
            let link: ConflictLink = serde_json::from_str(&detail)
                .map_err(|_| Error::Store("Invalid conflict link".into()))?;
            removal.recorded_conflict = Some(ConflictEvidence {
                correlation,
                stage: link.stage,
            });
            evidence.removal = Some(removal);
            link.change_operation_id
        }
    };
    // Restrict the row before decoding. Even a corrupt private child payload
    // must not turn an out-of-scope ID into an existence oracle. This read only
    // needs the parent checkpoint, not a live route or an internal binding.
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT request_json, state_json FROM managed_worker_workdir_operations
         WHERE workspace_id=?1 AND operation_id=?2 AND source_namespace=?3",
            params![workspace, change_id, source],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((request, state)) = row
        && let Ok(owner) = serde_json::from_str::<Request>(&request)
        && &owner.target == target
        && owner.operation_id == change_id
        && let Ok(saved) = serde_json::from_str::<StoredCheckpoint>(&state)
    {
        evidence.change = Some(ChangeEvidence {
            change_operation_id: change_id.clone(),
            last_attempt: saved.last_attempt,
            runtime_observation: None,
            checkpoint: match saved.state {
                State::Accepted => ChangeCheckpoint::AcceptedApplicationUnconfirmed,
                State::Unknown { .. } => ChangeCheckpoint::ApplicationUnknown,
                State::Failed { .. } => ChangeCheckpoint::NotApplied,
                State::Settling { .. } => ChangeCheckpoint::AppliedReleaseUnconfirmed,
                State::Applied { .. } => ChangeCheckpoint::AppliedReleaseConfirmed,
            },
        });
    }
    // Decode the private child only after binding the visible parent. A damaged
    // child must not suppress the removal or link checkpoint.
    let child = if evidence.change.is_some() {
        load(conn, workspace, &change_id).ok().flatten()
    } else {
        None
    };
    Ok((evidence, child))
}

/// Before-effects Restore/restart admission, including planned bindings which
/// are not yet canonical links (and even an empty attachment set on this Worker).
/// This is a snapshot check, not a new durable reservation. The Host must retain
/// its existing Worker/Workdir use guards from this check through live activation
/// and Runtime dispatch. There is deliberately no owner bypass on binding paths.
///
/// Expose through ControlPlaneStore::require_worker_workdir_binding_admission;
/// call before opening providers or sending a Restore/restart request.
pub(super) fn require_worker_workdir_binding_admission_on(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
    planned_workdir_ids: &[&str],
) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    require_managed_workdir_admission_on(&tx, workspace, Some(worker), planned_workdir_ids, None)?;
    tx.commit()?;
    Ok(())
}

/// Restore/restart binding must not revive a connection while Runtime and the
/// canonical link may disagree. Query/history readers use the unfenced readers.
/// The check and returned links share one read snapshot; the Host still retains
/// its use guards through effects. Unlike inspection, an empty set is fenced too.
pub(super) fn list_worker_workdir_links_for_binding_on(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Vec<WorkerWorkdirLinkRecord>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    require_managed_workdir_admission_on(&tx, workspace, Some(worker), &[], None)?;
    let links = list_worker_workdir_links_on(&tx, workspace, worker)?;
    tx.commit()?;
    Ok(links)
}

fn require_worker_not_removing_on(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<()> {
    // Planned removal has no execution admission yet; its begin transaction must
    // check managed admission. Executing/uncertain/completed removal is already
    // an exclusion, matching the canonical live-Worker predicate.
    let removing: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM worker_removal_operations
         WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3
           AND state IN ('executing','failed','succeeded'))",
        params![workspace, worker.runtime_id, worker.worker_id],
        |row| row.get(0),
    )?;
    if removing {
        return Err(Error::WorkdirAttachmentConflict(
            "Worker has a durable removal execution".into(),
        ));
    }
    Ok(())
}

fn accept(conn: &Connection, record: &ManagedWorkdirOperationRecord) -> Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if let Some(existing) = load(
        &tx,
        &record.operation.workspace_id,
        &record.operation.request.operation_id,
    )? {
        // The child request is immutable too: observing a new Runtime generation
        // cannot silently rewrite the operation after a lost response.
        if existing.source_namespace != record.source_namespace
            || existing.operation.request != record.operation.request
            || existing.runtime_request != record.runtime_request
        {
            return Err(conflict());
        }
        tx.commit()?;
        return Ok(false);
    }
    if record.operation.state != State::Accepted {
        return Err(conflict());
    }
    let request = &record.operation.request;
    workdir::WorkdirAttachmentAlias::new(request.alias.clone())
        .map_err(|error| Error::InvalidInput(error.to_string()))?;
    let target = RuntimeWorkerRef::new(
        request.target.runtime_id.clone(),
        request.target.worker_id.clone(),
    );
    require_worker_not_removing_on(&tx, &record.operation.workspace_id, &target)?;
    let links = list_worker_workdir_links_on(&tx, &record.operation.workspace_id, &target)?;
    let active = links.iter().find(|link| link.alias == request.alias);
    if active.map(link_connection) != request.expected_connection {
        return Err(conflict());
    }
    let mut touched = links
        .iter()
        .map(|link| link.workdir_id.as_str())
        .collect::<Vec<_>>();
    touched.extend(operation_workdir_ids(record));
    require_managed_workdir_admission_on(
        &tx,
        &record.operation.workspace_id,
        Some(&target),
        &touched,
        None,
    )?;
    // Check competing canonical admissions before Runtime can reserve anything.
    // Recheck at commit as external grant/materialization state may still change.
    for id in &touched {
        let competing: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM worker_workdir_attachment_reservations
                 WHERE workspace_id=?1 AND workdir_id=?2)
             OR EXISTS(SELECT 1 FROM workdir_removal_operations
                 WHERE workspace_id=?1 AND workdir_id=?2 AND state='pending')",
            params![record.operation.workspace_id, id],
            |row| row.get(0),
        )?;
        if competing {
            return Err(Error::WorkdirAttachmentConflict(
                "Workdir has a competing attachment reservation or pending removal".into(),
            ));
        }
    }
    if let Some(desired) = &request.desired {
        require_destination_on(
            &tx,
            &record.operation.workspace_id,
            &desired.working_directory_id,
            active,
        )?;
    }
    tx.execute(
        "INSERT INTO managed_worker_workdir_operations
         (workspace_id,operation_id,source_namespace,request_json,runtime_request_json,state_json)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            record.operation.workspace_id,
            record.operation.request.operation_id,
            record.source_namespace,
            json(&record.operation.request)?,
            json(&record.runtime_request)?,
            json(&record.operation.state)?,
        ],
    )?;
    tx.commit()?;
    Ok(true)
}

fn replace(
    conn: &Connection,
    expected: &ManagedWorkdirOperationRecord,
    state: State,
) -> Result<ManagedWorkdirOperationRecord> {
    replace_with_rejection_proof(conn, expected, state, false)
}

fn replace_with_rejection_proof(
    conn: &Connection,
    expected: &ManagedWorkdirOperationRecord,
    state: State,
    rejected_before_publication: bool,
) -> Result<ManagedWorkdirOperationRecord> {
    write_checkpoint(conn, expected, state, rejected_before_publication, None)
}

fn write_checkpoint(
    conn: &Connection,
    expected: &ManagedWorkdirOperationRecord,
    state: State,
    rejected_before_publication: bool,
    last_attempt: Option<ChangeAttempt>,
) -> Result<ManagedWorkdirOperationRecord> {
    // Accepted -> Unknown is committed before dispatch. Once uncertain, only an
    // exact receipt + ledger commit or typed pre-publication rejection can settle it.
    let valid = match (&expected.operation.state, &state) {
        (State::Settling { connection: before }, State::Applied { connection: after }) => {
            before == after
        }
        _ => {
            matches!(
                (&expected.operation.state, &state),
                (State::Accepted, State::Unknown { .. })
                    | (State::Accepted, State::Failed { .. })
                    | (State::Unknown { .. }, State::Unknown { .. })
            ) || (rejected_before_publication
                && matches!(
                    (&expected.operation.state, &state),
                    (State::Unknown { .. }, State::Failed { .. })
                ))
        }
    };
    if !valid {
        return Err(conflict());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if load(
        &tx,
        &expected.operation.workspace_id,
        &expected.operation.request.operation_id,
    )?
    .as_ref()
        != Some(expected)
    {
        return Err(conflict());
    }
    tx.execute(
        "UPDATE managed_worker_workdir_operations SET state_json=?1
         WHERE workspace_id=?2 AND operation_id=?3",
        params![
            json(&StoredCheckpoint {
                state: state.clone(),
                last_attempt
            })?,
            expected.operation.workspace_id,
            expected.operation.request.operation_id,
        ],
    )?;
    tx.commit()?;
    let mut updated = expected.clone();
    updated.operation.state = state;
    updated.operation.last_attempt = last_attempt;
    Ok(updated)
}

fn link_connection(
    link: &WorkerWorkdirLinkRecord,
) -> server_api::worker_workdirs::ManagedWorkerWorkdirConnection {
    server_api::worker_workdirs::ManagedWorkerWorkdirConnection {
        connection_id: link.connection_id.clone(),
        working_directory_id: link.workdir_id.clone(),
        capabilities: link.capabilities,
    }
}

fn require_destination_on(
    conn: &Connection,
    workspace: &str,
    workdir_id: &str,
    active: Option<&WorkerWorkdirLinkRecord>,
) -> Result<()> {
    let available: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM workdir_registry
             WHERE workspace_id=?1 AND workdir_id=?2 AND materialization_status='present')
             AND NOT EXISTS(SELECT 1 FROM external_workdir_grants
                 WHERE workspace_id=?1 AND workdir_id=?2 AND status IN ('revoked','expired'))
             AND NOT EXISTS(SELECT 1 FROM worker_workdir_attachment_reservations
                 WHERE workspace_id=?1 AND workdir_id=?2)
             AND NOT EXISTS(SELECT 1 FROM workdir_removal_operations
                 WHERE workspace_id=?1 AND workdir_id=?2 AND state='pending')",
        params![workspace, workdir_id],
        |row| row.get(0),
    )?;
    if !available {
        return Err(Error::WorkdirAttachmentConflict(
            "desired Workdir is unavailable, terminal, reserved, or pending removal".into(),
        ));
    }
    let occupied = conn
        .query_row(
            "SELECT workspace_id, runtime_id, worker_id, workdir_id, alias,
                        capabilities, linked_at, unlinked_at, connection_id
                 FROM worker_workdir_links
                 WHERE workspace_id=?1 AND workdir_id=?2 AND unlinked_at IS NULL",
            params![workspace, workdir_id],
            read_worker_workdir_link_record,
        )
        .optional()?;
    if let Some(occupied) = occupied {
        if Some(&occupied) != active {
            return Err(Error::WorkdirOccupied {
                workdir_id: workdir_id.to_owned(),
                runtime_id: occupied.worker.runtime_id,
                worker_id: occupied.worker.worker_id,
            });
        }
    }
    Ok(())
}

fn commit(
    conn: &Connection,
    expected: &ManagedWorkdirOperationRecord,
    runtime_worker: &RuntimeWorkerRef,
    receipt: &runtime_api::WorkerWorkdirAttachmentsOperationReceipt,
    committed_at: &str,
) -> Result<ManagedWorkdirOperationRecord> {
    let request = &expected.operation.request;
    let child = &expected.runtime_request;
    if runtime_worker.runtime_id != request.target.runtime_id
        || runtime_worker.worker_id != request.target.worker_id
        || receipt.worker_ref.worker_id.to_string() != runtime_worker.worker_id
        || receipt.request != *child
        || child.request_id.trim().is_empty()
        || child.expected_generation.trim().is_empty()
        || receipt.resulting_generation.trim().is_empty()
        || receipt.resulting_generation == child.expected_generation
    {
        return Err(conflict());
    }
    workdir::WorkdirAttachmentAlias::new(request.alias.clone())
        .map_err(|error| Error::InvalidInput(error.to_string()))?;
    // Check the saved plan as well as receipt equality; an exact receipt for a
    // malformed child must not settle a different parent intent.
    let matching = child
        .logical_workdir_attachments
        .iter()
        .filter(|attachment| attachment.alias.as_str() == request.alias)
        .collect::<Vec<_>>();
    let valid_plan = match &request.desired {
        None => matching.is_empty(),
        Some(desired) => {
            matching.len() == 1
                && matching[0].working_directory_id == desired.working_directory_id
                && matching[0].capabilities == desired.capabilities
        }
    };
    if !valid_plan {
        return Err(conflict());
    }

    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let saved =
        load(&tx, &expected.operation.workspace_id, &request.operation_id)?.ok_or_else(conflict)?;
    if saved.source_namespace != expected.source_namespace
        || saved.operation.request != *request
        || saved.runtime_request != *child
    {
        return Err(conflict());
    }
    if matches!(
        &saved.operation.state,
        State::Settling { .. } | State::Applied { .. }
    ) {
        // Do not inspect, repair, or rewrite today's connection, even if the
        // Workdir/Worker was subsequently removed or the alias was reused.
        tx.commit()?;
        return Ok(saved);
    }
    if saved != *expected || !matches!(&saved.operation.state, State::Unknown { .. }) {
        return Err(conflict());
    }
    let workspace = &saved.operation.workspace_id;
    require_worker_not_removing_on(&tx, workspace, runtime_worker)?;
    require_managed_workdir_admission_on(&tx, workspace, Some(runtime_worker), &[], Some(&saved))?;
    let links = list_worker_workdir_links_on(&tx, workspace, runtime_worker)?;
    let active = links.iter().find(|link| link.alias == request.alias);
    if active.map(link_connection) != request.expected_connection {
        return Err(conflict());
    }
    // Runtime replaces a whole attachment set. Preserve the other canonical
    // aliases and reject duplicated or omitted entries, rather than certifying
    // a one-alias projection of a different whole-set mutation.
    let mut planned = child.logical_workdir_attachments.clone();
    planned.sort_by(|a, b| a.alias.as_str().cmp(b.alias.as_str()));
    let mut canonical = links
        .iter()
        .filter(|link| link.alias != request.alias)
        .map(|link| {
            Ok(runtime_api::LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new(link.alias.clone())
                    .map_err(|error| Error::InvalidInput(error.to_string()))?,
                working_directory_id: link.workdir_id.clone(),
                capabilities: link.capabilities,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(desired) = &request.desired {
        canonical.push(runtime_api::LogicalWorkdirAttachment {
            alias: workdir::WorkdirAttachmentAlias::new(request.alias.clone())
                .map_err(|error| Error::InvalidInput(error.to_string()))?,
            working_directory_id: desired.working_directory_id.clone(),
            capabilities: desired.capabilities,
        });
        // These are the canonical attach fences, inside the same writer
        // transaction as unlink/insert/Settling. No reservation is stolen or
        // consumed. Host admission must coordinate its own resource guards.
        require_destination_on(&tx, workspace, &desired.working_directory_id, active)?;
    }
    canonical.sort_by(|a, b| a.alias.as_str().cmp(b.alias.as_str()));
    if canonical != planned {
        return Err(conflict());
    }
    let unchanged = match (active, &request.desired) {
        (Some(link), Some(desired)) => {
            link.workdir_id == desired.working_directory_id
                && link.capabilities == desired.capabilities
        }
        (None, None) => true,
        _ => false,
    };
    let connection = if unchanged {
        active.map(link_connection)
    } else {
        if let Some(active) = active {
            let changed = tx.execute(
                "UPDATE worker_workdir_links SET unlinked_at=?6
                 WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3
                   AND alias=?4 AND connection_id=?5 AND unlinked_at IS NULL",
                params![
                    workspace,
                    runtime_worker.runtime_id,
                    runtime_worker.worker_id,
                    request.alias,
                    active.connection_id,
                    committed_at,
                ],
            )?;
            if changed != 1 {
                return Err(conflict());
            }
        }
        if let Some(desired) = &request.desired {
            let connection_id = request
                .prepared_connection(&child.request_id)
                .ok_or_else(conflict)?
                .connection_id;
            // Explicit replacement, not the intersection used by ordinary attach.
            // Reusing a historical row must never reuse its connection lifetime.
            tx.execute(
                "INSERT INTO worker_workdir_links
                 (workspace_id,runtime_id,worker_id,workdir_id,alias,capabilities,
                  linked_at,unlinked_at,connection_id)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,NULL,?8)
                 ON CONFLICT(workspace_id,runtime_id,worker_id,workdir_id,alias)
                 DO UPDATE SET capabilities=excluded.capabilities,
                    linked_at=excluded.linked_at, unlinked_at=NULL,
                    connection_id=excluded.connection_id",
                params![
                    workspace,
                    runtime_worker.runtime_id,
                    runtime_worker.worker_id,
                    desired.working_directory_id,
                    request.alias,
                    encode_workdir_link_capabilities(desired.capabilities)?,
                    committed_at,
                    connection_id,
                ],
            )?;
            Some(
                server_api::worker_workdirs::ManagedWorkerWorkdirConnection {
                    connection_id,
                    working_directory_id: desired.working_directory_id.clone(),
                    capabilities: desired.capabilities,
                },
            )
        } else {
            None
        }
    };
    let mut applied = saved;
    applied.operation.state = State::Settling { connection };
    applied.operation.last_attempt = None;
    let changed = tx.execute(
        "UPDATE managed_worker_workdir_operations SET state_json=?1
         WHERE workspace_id=?2 AND operation_id=?3",
        params![
            json(&applied.operation.state)?,
            applied.operation.workspace_id,
            request.operation_id,
        ],
    )?;
    if changed != 1 {
        return Err(conflict());
    }
    tx.commit()?;
    Ok(applied)
}

impl SqliteWorkspaceStore {
    /// Read-only preparation proof for the authenticated target Runtime. It can
    /// describe only the exact dispatched child; it is not a writer admission
    /// bypass and cannot reopen an uncertain operation with a different source.
    pub(crate) fn managed_workdir_runtime_source(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
        child: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    ) -> Result<ManagedWorkdirOperationRecord> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
            let operation_id: String = tx
                .query_row(
                    "SELECT operation_id FROM managed_worker_workdir_operations
                 WHERE workspace_id=?1 AND json_extract(runtime_request_json,'$.request_id')=?2
                   AND json_extract(request_json,'$.target.runtime_id')=?3
                   AND json_extract(request_json,'$.target.worker_id')=?4",
                    params![
                        workspace,
                        child.request_id,
                        worker.runtime_id,
                        worker.worker_id
                    ],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(conflict)?;
            let record = load(&tx, workspace, &operation_id)?.ok_or_else(conflict)?;
            if record.runtime_request != *child
                || !matches!(record.operation.state, State::Unknown { .. })
            {
                return Err(conflict());
            }
            let links = list_worker_workdir_links_on(&tx, workspace, worker)?;
            if links
                .iter()
                .find(|link| link.alias == record.operation.request.alias)
                .map(link_connection)
                != record.operation.request.expected_connection
            {
                return Err(conflict());
            }
            tx.commit()?;
            Ok(record)
        })
    }
}

impl ManagedWorkdirOperationStore for SqliteWorkspaceStore {
    fn record_attempt(
        &self,
        expected: &ManagedWorkdirOperationRecord,
        attempt: ChangeAttempt,
    ) -> Result<()> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn,TransactionBehavior::Immediate)?;
            let operation = &expected.operation;
            if load(&tx, &operation.workspace_id, &operation.request.operation_id)?.as_ref() != Some(expected) { return Err(conflict()); }
            let saved = StoredCheckpoint { state: operation.state.clone(), last_attempt: Some(attempt) };
            if tx.execute("UPDATE managed_worker_workdir_operations SET state_json=?1 WHERE workspace_id=?2 AND operation_id=?3",params![json(&saved)?, operation.workspace_id, operation.request.operation_id])? != 1 { return Err(conflict()); }
            tx.commit()?;
            Ok(())
        })
    }
    fn workdir_evidence(
        &self,
        workspace: &str,
        source: &str,
        request: &WorkdirEvidenceRequest,
    ) -> Result<EvidenceRead> {
        self.with_conn(|conn| {
            let tx = conn.unchecked_transaction()?;
            read_evidence(&tx, workspace, source, request)
        })
    }

    fn managed_workdir_operation(
        &self,
        workspace: &str,
        source_namespace: &str,
        request: &Request,
    ) -> Result<Option<ManagedWorkdirOperationRecord>> {
        self.with_conn(|conn| {
            let record = load(conn, workspace, &request.operation_id)?;
            if record.as_ref().is_some_and(|record| {
                record.source_namespace != source_namespace || record.operation.request != *request
            }) {
                return Err(conflict());
            }
            Ok(record)
        })
    }

    fn accept_managed_workdir_operation(
        &self,
        record: &ManagedWorkdirOperationRecord,
    ) -> Result<bool> {
        self.with_conn(|conn| accept(conn, record))
    }

    fn reject_managed_workdir_operation(
        &self,
        expected: &ManagedWorkdirOperationRecord,
        response: &crate::hosts::RuntimeOperationResponse,
        attempt: ChangeAttempt,
    ) -> Result<ManagedWorkdirOperationRecord> {
        use crate::hosts::RuntimeOperationStatus;
        if !matches!(
            response.status,
            RuntimeOperationStatus::Rejected | RuntimeOperationStatus::Unsupported
        ) {
            return Err(conflict());
        }
        self.with_conn(|conn| {
            write_checkpoint(
                conn,
                expected,
                State::Failed {
                    reason: "runtime_rejected_before_publication".into(),
                },
                true,
                Some(attempt),
            )
        })
    }

    fn commit_managed_workdir_operation(
        &self,
        expected: &ManagedWorkdirOperationRecord,
        runtime_worker: &RuntimeWorkerRef,
        receipt: &runtime_api::WorkerWorkdirAttachmentsOperationReceipt,
        committed_at: &str,
    ) -> Result<ManagedWorkdirOperationRecord> {
        self.with_conn(|conn| commit(conn, expected, runtime_worker, receipt, committed_at))
    }

    fn compare_replace_managed_workdir_operation(
        &self,
        expected: &ManagedWorkdirOperationRecord,
        state: State,
    ) -> Result<ManagedWorkdirOperationRecord> {
        self.with_conn(|conn| replace(conn, expected, state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Connection, ManagedWorkdirOperationRecord) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE workspaces(workspace_id TEXT PRIMARY KEY); INSERT INTO workspaces VALUES ('w');").unwrap();
        migrate_managed_workdir_operations(&conn).unwrap();
        canonical_schema(&conn);
        let request: Request = serde_json::from_value(serde_json::json!({
            "operation_id":"op", "target":{"runtime_id":"r", "worker_id":"00000000-0000-7000-8000-000000000001"},
            "alias":"source", "expected_connection":null, "desired":null
        }))
        .unwrap();
        (
            conn,
            ManagedWorkdirOperationRecord {
                operation: Operation {
                    workspace_id: "w".into(),
                    request,
                    state: State::Accepted,
                    last_attempt: None,
                    runtime_observation: None,
                },
                source_namespace: "host-source".into(),
                runtime_request: runtime_api::WorkerWorkdirAttachmentsOperationRequest {
                    request_id: "child-op".into(),
                    expected_generation: "generation".into(),
                    logical_workdir_attachments: Vec::new(),
                },
            },
        )
    }

    // Real SQLite + production commit/codec/readers. Only the canonical lane's
    // referenced columns are projected here; retain its PKs, FKs, capability
    // domain and partial active-link uniqueness. This is not a migration, Host
    // authorization, provider admission, or Runtime execution fixture.
    fn canonical_schema(conn: &Connection) {
        conn.execute_batch(
            r#"
            PRAGMA foreign_keys=ON;
            CREATE TABLE worker_registry (
                workspace_id TEXT NOT NULL, runtime_id TEXT NOT NULL, worker_id TEXT NOT NULL,
                PRIMARY KEY(workspace_id,runtime_id,worker_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE);
            CREATE TABLE worker_removal_operations (
                workspace_id TEXT NOT NULL, operation_id TEXT NOT NULL,
                runtime_id TEXT NOT NULL, worker_id TEXT NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('planned','blocked','executing','failed','succeeded','stale')),
                PRIMARY KEY(workspace_id,operation_id));
            CREATE TABLE workdir_registry (
                workspace_id TEXT NOT NULL, workdir_id TEXT NOT NULL,
                materialization_status TEXT NOT NULL CHECK(materialization_status IN
                    ('pending','present','not_found','corrupted','unknown','failed')),
                PRIMARY KEY(workspace_id,workdir_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE);
            CREATE TABLE worker_workdir_links (
                workspace_id TEXT NOT NULL, runtime_id TEXT NOT NULL, worker_id TEXT NOT NULL,
                workdir_id TEXT NOT NULL, alias TEXT NOT NULL,
                capabilities TEXT NOT NULL CHECK(capabilities IN
                    ('all','read_only','read_write','command_only','read_command')),
                linked_at TEXT NOT NULL, unlinked_at TEXT, connection_id TEXT NOT NULL,
                PRIMARY KEY(workspace_id,runtime_id,worker_id,workdir_id,alias),
                FOREIGN KEY(workspace_id,runtime_id,worker_id)
                    REFERENCES worker_registry(workspace_id,runtime_id,worker_id) ON DELETE CASCADE,
                FOREIGN KEY(workspace_id,workdir_id)
                    REFERENCES workdir_registry(workspace_id,workdir_id) ON DELETE CASCADE);
            CREATE UNIQUE INDEX active_workdir ON worker_workdir_links(workspace_id,workdir_id)
                WHERE unlinked_at IS NULL;
            CREATE UNIQUE INDEX active_alias ON worker_workdir_links(workspace_id,runtime_id,worker_id,alias)
                WHERE unlinked_at IS NULL;
            CREATE TABLE worker_workdir_attachment_reservations (
                workspace_id TEXT NOT NULL, workdir_id TEXT NOT NULL,
                reservation_id TEXT NOT NULL, reserved_at TEXT NOT NULL,
                PRIMARY KEY(workspace_id,workdir_id), UNIQUE(workspace_id,reservation_id),
                FOREIGN KEY(workspace_id,workdir_id)
                    REFERENCES workdir_registry(workspace_id,workdir_id) ON DELETE CASCADE);
            CREATE TABLE workdir_removal_operations (
                workspace_id TEXT NOT NULL, operation_id TEXT NOT NULL, workdir_id TEXT NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('pending','failed','completed')),
                PRIMARY KEY(workspace_id,operation_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE);
            CREATE UNIQUE INDEX pending_removal ON workdir_removal_operations(workspace_id,workdir_id)
                WHERE state='pending';
            CREATE TABLE external_workdir_grants (
                workspace_id TEXT NOT NULL, grant_id TEXT NOT NULL, workdir_id TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('pending','online','offline','revoked','expired')),
                PRIMARY KEY(workspace_id,grant_id), UNIQUE(workspace_id,workdir_id),
                FOREIGN KEY(workspace_id,workdir_id)
                    REFERENCES workdir_registry(workspace_id,workdir_id) ON DELETE CASCADE);
            INSERT INTO workdir_registry VALUES ('w','d1','present'),('w','d2','present');
            "#,
        )
        .unwrap();
    }

    fn worker(record: &ManagedWorkdirOperationRecord) -> RuntimeWorkerRef {
        RuntimeWorkerRef::new(
            record.operation.request.target.runtime_id.clone(),
            record.operation.request.target.worker_id.clone(),
        )
    }

    fn receipt(
        record: &ManagedWorkdirOperationRecord,
    ) -> runtime_api::WorkerWorkdirAttachmentsOperationReceipt {
        serde_json::from_value(serde_json::json!({
            "worker_ref": {"worker_id": record.operation.request.target.worker_id},
            "request": record.runtime_request,
            "resulting_generation": "result-generation"
        }))
        .unwrap()
    }

    fn dispatch(
        conn: &Connection,
        record: &ManagedWorkdirOperationRecord,
    ) -> ManagedWorkdirOperationRecord {
        assert!(accept(conn, record).unwrap());
        replace(
            conn,
            record,
            State::Unknown {
                reason: "dispatched".into(),
            },
        )
        .unwrap()
    }

    fn plan(
        previous: &ManagedWorkdirOperationRecord,
        operation_id: &str,
        expected_connection: Option<server_api::worker_workdirs::ManagedWorkerWorkdirConnection>,
        desired: Option<(&str, workdir::WorkdirSessionCapabilities)>,
    ) -> ManagedWorkdirOperationRecord {
        let mut record = previous.clone();
        record.operation.state = State::Accepted;
        record.operation.request.operation_id = operation_id.into();
        record.operation.request.expected_connection = expected_connection;
        record.operation.request.desired = desired.map(|(id, capabilities)| {
            server_api::worker_workdirs::ManagedWorkerWorkdirDesired {
                working_directory_id: id.into(),
                capabilities,
            }
        });
        record.runtime_request.request_id = format!("child-{operation_id}");
        record.runtime_request.logical_workdir_attachments = record
            .operation
            .request
            .desired
            .as_ref()
            .map(|desired| runtime_api::LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new(record.operation.request.alias.clone())
                    .unwrap(),
                working_directory_id: desired.working_directory_id.clone(),
                capabilities: desired.capabilities,
            })
            .into_iter()
            .collect();
        record
    }

    fn committed_connection(
        record: &ManagedWorkdirOperationRecord,
    ) -> Option<server_api::worker_workdirs::ManagedWorkerWorkdirConnection> {
        match &record.operation.state {
            State::Settling { connection } | State::Applied { connection } => connection.clone(),
            state => panic!("expected committed connection checkpoint, got {state:?}"),
        }
    }

    fn finish(
        conn: &Connection,
        settling: &ManagedWorkdirOperationRecord,
    ) -> ManagedWorkdirOperationRecord {
        replace(
            conn,
            settling,
            State::Applied {
                connection: committed_connection(settling),
            },
        )
        .unwrap()
    }

    fn reject_fixture_operation(conn: &Connection, pending: &ManagedWorkdirOperationRecord) {
        replace_with_rejection_proof(
            conn,
            pending,
            State::Failed {
                reason: "fixture Runtime rejection before publication".into(),
            },
            true,
        )
        .unwrap();
    }

    fn all_links(conn: &Connection) -> Vec<WorkerWorkdirLinkRecord> {
        let mut statement = conn
            .prepare(
                "SELECT workspace_id,runtime_id,worker_id,workdir_id,alias,capabilities,
                    linked_at,unlinked_at,connection_id
             FROM worker_workdir_links ORDER BY workspace_id,runtime_id,worker_id,workdir_id,alias",
            )
            .unwrap();
        let rows = statement
            .query_map([], read_worker_workdir_link_record)
            .unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
    }

    fn canonical_fixture() -> (Connection, ManagedWorkdirOperationRecord) {
        let (conn, record) = fixture();
        let identity = worker(&record);
        conn.execute(
            "INSERT INTO worker_registry VALUES ('w',?1,?2)",
            params![identity.runtime_id, identity.worker_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO worker_workdir_links VALUES ('w',?1,?2,'d1','source','read_only','before',NULL,'old-connection')",
            params![identity.runtime_id, identity.worker_id],
        )
        .unwrap();
        let record = plan(
            &record,
            "op",
            Some(link_connection(&all_links(&conn)[0])),
            Some(("d1", workdir::WorkdirSessionCapabilities::READ_WRITE)),
        );
        let unknown = dispatch(&conn, &record);
        (conn, unknown)
    }

    #[test]
    fn canonical_commit_replaces_capabilities_mints_lifetimes_and_replay_never_writes_later_links()
    {
        let (conn, unknown) = canonical_fixture();
        let identity = worker(&unknown);
        let proof = receipt(&unknown);
        let committed = commit(&conn, &unknown, &identity, &proof, "upgrade").unwrap();
        let upgraded = committed_connection(&committed).unwrap();
        assert!(matches!(&committed.operation.state, State::Settling { .. }));
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(committed.clone()));
        assert!(replace(&conn, &committed, State::Applied { connection: None }).is_err());
        let applied = replace(
            &conn,
            &committed,
            State::Applied {
                connection: Some(upgraded.clone()),
            },
        )
        .unwrap();
        assert_eq!(
            upgraded.capabilities,
            workdir::WorkdirSessionCapabilities::READ_WRITE
        );
        assert_ne!(upgraded.connection_id, "old-connection");
        assert_eq!(all_links(&conn)[0].connection_id, upgraded.connection_id);
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(applied.clone()));
        assert!(
            replace(
                &conn,
                &applied,
                State::Unknown {
                    reason: "rewind".into()
                },
            )
            .is_err()
        );

        let disconnect = dispatch(
            &conn,
            &plan(&unknown, "disconnect", Some(upgraded.clone()), None),
        );
        let removed = commit(
            &conn,
            &disconnect,
            &identity,
            &receipt(&disconnect),
            "detach",
        )
        .unwrap();
        assert_eq!(committed_connection(&removed), None);
        assert_eq!(all_links(&conn)[0].unlinked_at.as_deref(), Some("detach"));
        let removed = finish(&conn, &removed);
        let reconnect = dispatch(
            &conn,
            &plan(
                &unknown,
                "reconnect",
                None,
                Some(("d1", workdir::WorkdirSessionCapabilities::READ_ONLY)),
            ),
        );
        let later = commit(
            &conn,
            &reconnect,
            &identity,
            &receipt(&reconnect),
            "reconnect",
        )
        .unwrap();
        let later_connection = committed_connection(&later).unwrap();
        assert_ne!(later_connection.connection_id, upgraded.connection_id);
        assert_eq!(
            later_connection.capabilities,
            workdir::WorkdirSessionCapabilities::READ_ONLY
        );
        let snapshot = all_links(&conn);
        let changes: i64 = conn
            .query_row("SELECT total_changes()", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            commit(&conn, &unknown, &identity, &proof, "ignored").unwrap(),
            applied
        );
        assert_eq!(
            commit(
                &conn,
                &disconnect,
                &identity,
                &receipt(&disconnect),
                "ignored"
            )
            .unwrap(),
            removed
        );
        // An Applied row is not permission to reuse the key for different input.
        let mut changed = unknown.clone();
        changed.source_namespace = "other-source".into();
        assert!(commit(&conn, &changed, &identity, &proof, "ignored").is_err());
        changed = unknown.clone();
        changed.runtime_request.expected_generation = "different-generation".into();
        assert!(commit(&conn, &changed, &identity, &receipt(&changed), "ignored").is_err());
        changed = unknown.clone();
        changed.operation.request.expected_connection = None;
        assert!(commit(&conn, &changed, &identity, &proof, "ignored").is_err());
        assert_eq!(all_links(&conn), snapshot);
        assert_eq!(
            conn.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            changes
        );
    }

    #[test]
    fn canonical_commit_rejects_foreign_receipts_changed_intents_and_stale_connection_observations()
    {
        let (conn, unknown) = canonical_fixture();
        let identity = worker(&unknown);
        let proof = receipt(&unknown);
        let snapshot = all_links(&conn);
        let mut invalid = Vec::new();
        let mut changed = proof.clone();
        changed.worker_ref = serde_json::from_value(serde_json::json!({
            "worker_id":"00000000-0000-7000-8000-000000000002"
        }))
        .unwrap();
        invalid.push(changed);
        let mut changed = proof.clone();
        changed.request.request_id = "other-child".into();
        invalid.push(changed);
        let mut changed = proof.clone();
        changed.request.expected_generation = "other-generation".into();
        invalid.push(changed);
        let mut changed = proof.clone();
        changed.request.logical_workdir_attachments.clear();
        invalid.push(changed);
        for generation in [
            "",
            "  ",
            unknown.runtime_request.expected_generation.as_str(),
        ] {
            let mut changed = proof.clone();
            changed.resulting_generation = generation.into();
            invalid.push(changed);
        }
        for invalid in invalid {
            assert!(commit(&conn, &unknown, &identity, &invalid, "now").is_err());
        }
        assert!(
            commit(
                &conn,
                &unknown,
                &RuntimeWorkerRef::new("different-runtime", identity.worker_id.clone()),
                &proof,
                "now"
            )
            .is_err()
        );
        for change in ["source", "desired", "expected", "workspace", "state"] {
            let mut record = unknown.clone();
            match change {
                "source" => record.source_namespace = "other-source".into(),
                "desired" => record.operation.request.desired = None,
                "expected" => record.operation.request.expected_connection = None,
                "workspace" => record.operation.workspace_id = "other-workspace".into(),
                _ => record.operation.state = State::Accepted,
            }
            assert!(commit(&conn, &record, &identity, &receipt(&record), "now").is_err());
        }
        assert_eq!(all_links(&conn), snapshot);
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(unknown.clone()));
        for (column, value) in [
            ("connection_id", "new-lifetime"),
            ("capabilities", "read_write"),
            ("workdir_id", "d2"),
            ("unlinked_at", "detached"),
        ] {
            // A fresh DB per CAS observation; no stale connection may be repaired.
            let (conn, unknown) = canonical_fixture();
            conn.execute(
                &format!("UPDATE worker_workdir_links SET {column}=?1"),
                [value],
            )
            .unwrap();
            let before = all_links(&conn);
            assert!(
                commit(
                    &conn,
                    &unknown,
                    &worker(&unknown),
                    &receipt(&unknown),
                    "now"
                )
                .is_err()
            );
            assert_eq!(all_links(&conn), before);
            assert_eq!(load(&conn, "w", "op").unwrap(), Some(unknown));
        }
    }

    #[test]
    fn canonical_commit_cannot_certify_malformed_saved_child_or_failed_parent() {
        for malformed in [
            "missing",
            "duplicate",
            "wrong-workdir",
            "wrong-capabilities",
        ] {
            let (conn, previous) = canonical_fixture();
            reject_fixture_operation(&conn, &previous);
            let mut record = plan(
                &previous,
                "malformed",
                previous.operation.request.expected_connection.clone(),
                Some(("d1", workdir::WorkdirSessionCapabilities::READ_WRITE)),
            );
            let attachments = &mut record.runtime_request.logical_workdir_attachments;
            match malformed {
                "missing" => attachments.clear(),
                "duplicate" => attachments.push(attachments[0].clone()),
                "wrong-workdir" => attachments[0].working_directory_id = "d2".into(),
                _ => attachments[0].capabilities = workdir::WorkdirSessionCapabilities::READ_ONLY,
            }
            let record = dispatch(&conn, &record);
            let before = all_links(&conn);
            // Receipt equality alone is insufficient for a malformed saved plan.
            assert!(commit(&conn, &record, &worker(&record), &receipt(&record), "now").is_err());
            assert_eq!(all_links(&conn), before);
            assert_eq!(load(&conn, "w", "malformed").unwrap(), Some(record));
        }
        let (conn, unknown) = canonical_fixture();
        let failed = replace_with_rejection_proof(
            &conn,
            &unknown,
            State::Failed {
                reason: "rejected".into(),
            },
            true,
        )
        .unwrap();
        let before = all_links(&conn);
        assert!(commit(&conn, &failed, &worker(&failed), &receipt(&failed), "now").is_err());
        assert_eq!(all_links(&conn), before);
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(failed));
    }

    #[test]
    fn canonical_commit_preserves_attach_fences_and_never_settles_unknown_on_rejection() {
        for blocker in [
            "reserved",
            "removal",
            "revoked",
            "expired",
            "missing",
            "unknown",
            "occupied",
            "other-alias",
        ] {
            let (conn, previous) = canonical_fixture();
            reject_fixture_operation(&conn, &previous);
            // Keep the observed source intact so these failures exercise the
            // destination fences, not an earlier expected-connection mismatch.
            let unknown = dispatch(
                &conn,
                &plan(
                    &previous,
                    "switch",
                    previous.operation.request.expected_connection.clone(),
                    Some(("d2", workdir::WorkdirSessionCapabilities::READ_WRITE)),
                ),
            );
            let identity = worker(&unknown);
            match blocker {
                "reserved" => {
                    conn.execute_batch("INSERT INTO worker_workdir_attachment_reservations VALUES ('w','d2','reservation','now')").unwrap();
                }
                "removal" => {
                    conn.execute_batch("INSERT INTO workdir_removal_operations VALUES ('w','remove','d2','pending')").unwrap();
                }
                "revoked" | "expired" => {
                    conn.execute(
                        "INSERT INTO external_workdir_grants VALUES ('w','grant','d2',?1)",
                        [blocker],
                    )
                    .unwrap();
                }
                "missing" => {
                    conn.execute_batch("DELETE FROM workdir_registry WHERE workdir_id='d2'")
                        .unwrap();
                }
                "unknown" => {
                    conn.execute_batch("UPDATE workdir_registry SET materialization_status='unknown' WHERE workdir_id='d2'").unwrap();
                }
                "occupied" => {
                    conn.execute_batch(
                        "INSERT INTO worker_registry VALUES ('w','r','other');
                         INSERT INTO worker_workdir_links VALUES
                         ('w','r','other','d2','source','read_only','before',NULL,'other-connection');",
                    )
                    .unwrap();
                }
                _ => {
                    conn.execute(
                        "INSERT INTO worker_workdir_links VALUES
                         ('w',?1,?2,'d2','docs','read_only','before',NULL,'docs-connection')",
                        params![identity.runtime_id, identity.worker_id],
                    )
                    .unwrap();
                }
            }
            let before = all_links(&conn);
            let result = commit(&conn, &unknown, &identity, &receipt(&unknown), "now");
            if matches!(blocker, "occupied" | "other-alias") {
                assert!(
                    matches!(result, Err(Error::WorkdirOccupied { .. })),
                    "{blocker}"
                );
            } else {
                assert!(
                    matches!(result, Err(Error::WorkdirAttachmentConflict(_))),
                    "{blocker}"
                );
            }
            assert_eq!(all_links(&conn), before, "{blocker}");
            assert_eq!(load(&conn, "w", "switch").unwrap(), Some(unknown));
        }
    }

    #[test]
    fn canonical_link_and_applied_parent_roll_back_together_and_can_be_retried() {
        let (conn, unknown) = canonical_fixture();
        conn.execute_batch(
            "CREATE TRIGGER fail_parent BEFORE UPDATE ON managed_worker_workdir_operations
             BEGIN SELECT RAISE(ABORT,'injected parent write failure'); END;",
        )
        .unwrap();
        let before = all_links(&conn);
        assert!(
            commit(
                &conn,
                &unknown,
                &worker(&unknown),
                &receipt(&unknown),
                "failed"
            )
            .is_err()
        );
        assert_eq!(all_links(&conn), before);
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(unknown.clone()));
        conn.execute_batch(
            "DROP TRIGGER fail_parent;
            CREATE TRIGGER fail_link BEFORE INSERT ON worker_workdir_links
            BEGIN SELECT RAISE(ABORT,'injected link write failure'); END;",
        )
        .unwrap();
        assert!(
            commit(
                &conn,
                &unknown,
                &worker(&unknown),
                &receipt(&unknown),
                "failed"
            )
            .is_err()
        );
        assert_eq!(all_links(&conn), before);
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(unknown.clone()));
        conn.execute_batch("DROP TRIGGER fail_link").unwrap();
        let applied = commit(
            &conn,
            &unknown,
            &worker(&unknown),
            &receipt(&unknown),
            "success",
        )
        .unwrap();
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(applied.clone()));
        assert_eq!(
            Some(link_connection(&all_links(&conn)[0])),
            committed_connection(&applied)
        );
    }

    #[test]
    fn canonical_commit_can_switch_workdirs_but_keeps_noop_lifetime_and_unrelated_aliases() {
        let (conn, unknown) = canonical_fixture();
        let identity = worker(&unknown);
        reject_fixture_operation(&conn, &unknown);
        let switch = plan(
            &unknown,
            "switch",
            unknown.operation.request.expected_connection.clone(),
            Some(("d2", workdir::WorkdirSessionCapabilities::READ_ONLY)),
        );
        let switch = dispatch(&conn, &switch);
        let switched = commit(&conn, &switch, &identity, &receipt(&switch), "switch").unwrap();
        let current = committed_connection(&switched).unwrap();
        finish(&conn, &switched);
        assert_eq!(current.working_directory_id, "d2");
        assert_ne!(current.connection_id, "old-connection");
        assert_eq!(all_links(&conn)[0].unlinked_at.as_deref(), Some("switch"));
        // Attach an unrelated alias; only a complete Runtime set may settle.
        conn.execute("INSERT INTO worker_workdir_links VALUES ('w',?1,?2,'d1','docs','read_only','docs',NULL,'docs-connection')",
            params![identity.runtime_id, identity.worker_id]).unwrap();
        let incomplete = dispatch(
            &conn,
            &plan(
                &unknown,
                "incomplete",
                Some(current.clone()),
                Some(("d2", current.capabilities)),
            ),
        );
        assert!(commit(&conn, &incomplete, &identity, &receipt(&incomplete), "now").is_err());
        reject_fixture_operation(&conn, &incomplete);
        let mut noop = plan(
            &unknown,
            "noop",
            Some(current.clone()),
            Some(("d2", current.capabilities)),
        );
        noop.runtime_request.logical_workdir_attachments.push(
            runtime_api::LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new("docs").unwrap(),
                working_directory_id: "d1".into(),
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            },
        );
        let noop = dispatch(&conn, &noop);
        let before = all_links(&conn);
        let applied = commit(&conn, &noop, &identity, &receipt(&noop), "noop").unwrap();
        assert_eq!(committed_connection(&applied), Some(current));
        assert_eq!(all_links(&conn), before);
    }

    #[test]
    fn canonical_commit_reopens_saved_applied_and_second_connection_replays_without_writing() {
        let (seed, unknown) = canonical_fixture();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canonical.db");
        seed.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        drop(seed);
        let first = Connection::open(&path).unwrap();
        let second = Connection::open(&path).unwrap();
        first.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        second.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        let identity = worker(&unknown);
        let proof = receipt(&unknown);
        let applied = commit(&first, &unknown, &identity, &proof, "first").unwrap();
        assert_eq!(
            commit(&second, &unknown, &identity, &proof, "second").unwrap(),
            applied
        );
        assert_eq!(
            second
                .query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        let current = committed_connection(&applied).unwrap();
        let applied = finish(&first, &applied);
        // A different operation wins before the first caller recovers its result.
        let later = dispatch(
            &second,
            &plan(
                &unknown,
                "later",
                Some(current),
                Some(("d2", workdir::WorkdirSessionCapabilities::READ_ONLY)),
            ),
        );
        let later = commit(&second, &later, &identity, &receipt(&later), "later").unwrap();
        drop(first);
        drop(second);
        let reopened = Connection::open(&path).unwrap();
        assert_eq!(load(&reopened, "w", "op").unwrap(), Some(applied.clone()));
        let before = all_links(&reopened);
        assert_eq!(
            commit(&reopened, &unknown, &identity, &proof, "recovered").unwrap(),
            applied
        );
        assert_eq!(all_links(&reopened), before);
        assert_eq!(load(&reopened, "w", "later").unwrap(), Some(later));
        assert_eq!(
            reopened
                .query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        // Historical replay also needs no surviving Worker or Workdir row.
        reopened
            .execute_batch(
                "PRAGMA foreign_keys=ON; DELETE FROM worker_registry;
            DELETE FROM workdir_registry;",
            )
            .unwrap();
        assert_eq!(
            commit(&reopened, &unknown, &identity, &proof, "removed").unwrap(),
            applied
        );
        assert!(all_links(&reopened).is_empty());
    }

    #[test]
    fn canonical_commit_requires_absence_observation_for_attach_and_detach_noop() {
        let (conn, previous) = canonical_fixture();
        reject_fixture_operation(&conn, &previous);
        let identity = worker(&previous);
        let absent = plan(&previous, "absent", None, None);
        assert!(accept(&conn, &absent).is_err());
        assert_eq!(load(&conn, "w", "absent").unwrap(), None);
        conn.execute_batch("DELETE FROM worker_workdir_links")
            .unwrap();
        let absent = dispatch(&conn, &absent);
        let applied = commit(&conn, &absent, &identity, &receipt(&absent), "absent").unwrap();
        assert_eq!(committed_connection(&applied), None);
        assert!(all_links(&conn).is_empty());
        finish(&conn, &applied);
        let attach = dispatch(
            &conn,
            &plan(
                &previous,
                "attach",
                None,
                Some(("d1", workdir::WorkdirSessionCapabilities::READ_ONLY)),
            ),
        );
        let attached = commit(&conn, &attach, &identity, &receipt(&attach), "attach").unwrap();
        assert_eq!(
            Some(link_connection(&all_links(&conn)[0])),
            committed_connection(&attached)
        );
        assert_ne!(
            committed_connection(&attached).unwrap().connection_id,
            "old-connection"
        );
    }

    #[test]
    fn pending_admission_survives_reopen_fences_binding_and_releases_only_after_settlement() {
        for checkpoint in ["accepted", "unknown", "settling"] {
            let (seed, previous) = canonical_fixture();
            reject_fixture_operation(&seed, &previous);
            let accepted = plan(
                &previous,
                "switch",
                previous.operation.request.expected_connection.clone(),
                Some(("d2", workdir::WorkdirSessionCapabilities::READ_ONLY)),
            );
            assert!(accept(&seed, &accepted).unwrap());
            let saved = if checkpoint == "accepted" {
                accepted.clone()
            } else {
                let unknown = replace(
                    &seed,
                    &accepted,
                    State::Unknown {
                        reason: "dispatch".into(),
                    },
                )
                .unwrap();
                if checkpoint == "settling" {
                    commit(
                        &seed,
                        &unknown,
                        &worker(&unknown),
                        &receipt(&unknown),
                        "now",
                    )
                    .unwrap()
                } else {
                    unknown
                }
            };
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("pending.db");
            seed.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
                .unwrap();
            drop(seed);
            let reopened = Connection::open(&path).unwrap();
            let identity = worker(&saved);
            assert_eq!(load(&reopened, "w", "switch").unwrap(), Some(saved.clone()));
            assert!(!accept(&reopened, &accepted).unwrap());
            assert!(
                require_managed_workdir_admission_on(&reopened, "w", Some(&identity), &[], None)
                    .is_err()
            );
            for id in ["d1", "d2"] {
                assert!(
                    require_managed_workdir_admission_on(&reopened, "w", None, &[id], None)
                        .is_err(),
                    "{checkpoint}: {id}"
                );
            }
            assert!(list_worker_workdir_links_for_binding_on(&reopened, "w", &identity).is_err());
            // Empty Restore plans still touch the whole Worker. Another Worker's
            // planned bindings must also respect this operation's Workdir fence.
            assert!(
                require_worker_workdir_binding_admission_on(&reopened, "w", &identity, &[],)
                    .is_err()
            );
            let restore_target = RuntimeWorkerRef::new("r", "restore-target");
            for id in ["d1", "d2"] {
                assert!(
                    require_worker_workdir_binding_admission_on(
                        &reopened,
                        "w",
                        &restore_target,
                        &[id],
                    )
                    .is_err()
                );
            }
            require_worker_workdir_binding_admission_on(
                &reopened,
                "w",
                &restore_target,
                &["unrelated-workdir"],
            )
            .unwrap();
            // Inspection still exposes the canonical connection, even when binding
            // would revive an old link or an unconfirmed Runtime connection.
            assert_eq!(
                list_worker_workdir_links_on(&reopened, "w", &identity)
                    .unwrap()
                    .len(),
                1
            );
            let unrelated = RuntimeWorkerRef::new("r", "unrelated");
            require_managed_workdir_admission_on(&reopened, "w", Some(&unrelated), &["d3"], None)
                .unwrap();
            let mut same_worker = plan(&accepted, "other-alias", None, None);
            same_worker.operation.request.alias = "docs".into();
            assert!(accept(&reopened, &same_worker).is_err());
            let mut same_workdir = plan(
                &accepted,
                "other-worker",
                None,
                Some(("d2", workdir::WorkdirSessionCapabilities::READ_ONLY)),
            );
            same_workdir.operation.request.target.worker_id = "unrelated".into();
            assert!(accept(&reopened, &same_workdir).is_err());
            assert_eq!(load(&reopened, "w", "other-worker").unwrap(), None);
            let settling = match &saved.operation.state {
                State::Accepted => {
                    let unknown = replace(
                        &reopened,
                        &saved,
                        State::Unknown {
                            reason: "dispatch".into(),
                        },
                    )
                    .unwrap();
                    commit(&reopened, &unknown, &identity, &receipt(&unknown), "now").unwrap()
                }
                State::Unknown { .. } => {
                    // Only the exact saved Unknown owner for this Worker bypasses.
                    require_managed_workdir_admission_on(
                        &reopened,
                        "w",
                        Some(&identity),
                        &["d2"],
                        Some(&saved),
                    )
                    .unwrap();
                    let mut stale = saved.clone();
                    stale.source_namespace = "forged-owner".into();
                    assert!(
                        require_managed_workdir_admission_on(
                            &reopened,
                            "w",
                            Some(&identity),
                            &[],
                            Some(&stale)
                        )
                        .is_err()
                    );
                    assert!(
                        require_managed_workdir_admission_on(
                            &reopened,
                            "w",
                            Some(&unrelated),
                            &[],
                            Some(&saved)
                        )
                        .is_err()
                    );
                    commit(&reopened, &saved, &identity, &receipt(&saved), "now").unwrap()
                }
                State::Settling { .. } => saved,
                _ => unreachable!(),
            };
            assert!(list_worker_workdir_links_for_binding_on(&reopened, "w", &identity).is_err());
            finish(&reopened, &settling);
            require_managed_workdir_admission_on(
                &reopened,
                "w",
                Some(&identity),
                &["d1", "d2"],
                None,
            )
            .unwrap();
            let current =
                list_worker_workdir_links_for_binding_on(&reopened, "w", &identity).unwrap();
            assert_eq!(current[0].workdir_id, "d2");
        }
    }

    fn assert_pending_conflict<T>(result: Result<T>) {
        match result {
            Err(Error::WorkdirAttachmentConflict(reason)) => {
                assert!(
                    reason.contains("pending durable managed attachment operation"),
                    "{reason}"
                );
            }
            Err(error) => panic!("expected durable admission conflict, got {error}"),
            Ok(_) => panic!("pending operation unexpectedly admitted a competing effect"),
        }
    }

    #[test]
    fn whole_set_admission_protects_unselected_alias_and_owner_commit_preserves_it() {
        let (conn, previous) = canonical_fixture();
        reject_fixture_operation(&conn, &previous);
        let identity = worker(&previous);
        conn.execute(
            "INSERT INTO workdir_registry VALUES ('w','docs-workdir','present')",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO worker_workdir_links VALUES ('w',?1,?2,'docs-workdir','docs','read_only','before',NULL,'docs-connection')",
            params![identity.runtime_id, identity.worker_id]).unwrap();
        let mut accepted = plan(
            &previous,
            "whole-set",
            previous.operation.request.expected_connection.clone(),
            Some(("d2", workdir::WorkdirSessionCapabilities::READ_ONLY)),
        );
        accepted.runtime_request.logical_workdir_attachments.push(
            runtime_api::LogicalWorkdirAttachment {
                alias: workdir::WorkdirAttachmentAlias::new("docs").unwrap(),
                working_directory_id: "docs-workdir".into(),
                capabilities: workdir::WorkdirSessionCapabilities::READ_ONLY,
            },
        );
        let unknown = dispatch(&conn, &accepted);
        assert_pending_conflict(require_managed_workdir_admission_on(
            &conn,
            "w",
            None,
            &["docs-workdir"],
            None,
        ));
        assert_pending_conflict(require_worker_workdir_binding_admission_on(
            &conn,
            "w",
            &RuntimeWorkerRef::new("r", "other"),
            &["docs-workdir"],
        ));
        let settling = commit(&conn, &unknown, &identity, &receipt(&unknown), "commit").unwrap();
        let links = list_worker_workdir_links_on(&conn, "w", &identity).unwrap();
        let docs = links.iter().find(|link| link.alias == "docs").unwrap();
        assert_eq!(docs.connection_id, "docs-connection");
        assert_pending_conflict(require_managed_workdir_admission_on(
            &conn,
            "w",
            None,
            &["docs-workdir"],
            None,
        ));
        finish(&conn, &settling);
        require_worker_workdir_binding_admission_on(&conn, "w", &identity, &["docs-workdir"])
            .unwrap();
    }

    #[test]
    fn canonical_writer_entrypoints_must_not_bypass_any_pending_checkpoint() {
        // Projected schema intentionally calls the real ControlPlaneStore writers,
        // not a mock admission service. These regressions require the parent-owned
        // store.rs transaction hooks; do not substitute helper-only assertions.
        for checkpoint in ["accepted", "unknown", "settling"] {
            let (conn, previous) = canonical_fixture();
            reject_fixture_operation(&conn, &previous);
            let accepted = plan(
                &previous,
                "switch",
                previous.operation.request.expected_connection.clone(),
                Some(("d2", workdir::WorkdirSessionCapabilities::READ_ONLY)),
            );
            accept(&conn, &accepted).unwrap();
            let saved = if checkpoint == "accepted" {
                accepted
            } else {
                let unknown = replace(
                    &conn,
                    &accepted,
                    State::Unknown {
                        reason: "dispatch".into(),
                    },
                )
                .unwrap();
                if checkpoint == "settling" {
                    commit(
                        &conn,
                        &unknown,
                        &worker(&unknown),
                        &receipt(&unknown),
                        "commit",
                    )
                    .unwrap()
                } else {
                    unknown
                }
            };
            let identity = worker(&saved);
            // Historical compensation touches the same Worker even though its
            // Workdir was never selected or planned by this operation.
            conn.execute(
                "INSERT INTO workdir_registry VALUES ('w','history','present')",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO worker_workdir_links VALUES ('w',?1,?2,'history','docs','read_only','before','unlinked','history-connection')",
                params![identity.runtime_id, identity.worker_id]).unwrap();
            let history = all_links(&conn)
                .into_iter()
                .find(|link| link.workdir_id == "history")
                .unwrap();
            let before = all_links(&conn);
            let store = SqliteWorkspaceStore {
                conn: StoreConnection::Fixture(Arc::new(Mutex::new(conn))),
                plugin_manifest_cache: Arc::default(),
                db_executor: crate::db_executor::DbExecutor::new(
                    crate::db_executor::DbExecutorLimits::default(),
                )
                .unwrap(),
            };
            let current = store.list_worker_workdir_links("w", &identity).unwrap();
            assert_eq!(
                current.len(),
                1,
                "inspection stays available at {checkpoint}"
            );
            assert_pending_conflict(store.attach_worker_workdir(&current[0]));
            assert_pending_conflict(
                store.replace_worker_workdir_link_capabilities("w", &identity, &current),
            );
            assert_pending_conflict(store.detach_worker_workdir(
                "w",
                &identity,
                Some(&current[0].workdir_id),
                "detach",
            ));
            assert_pending_conflict(store.detach_worker_workdir_connection(
                "w",
                &identity,
                &current[0].alias,
                &current[0].connection_id,
                "detach",
            ));
            assert_pending_conflict(store.restore_worker_workdir_connection(&history));
            assert_pending_conflict(
                store.reserve_worker_workdir_attachment("w", "d2", "spawn", "reserve"),
            );
            // A missing reservation must not let the same Worker's finalize path
            // evade admission; rejection must come from the durable fence first.
            assert_pending_conflict(
                store.finalize_reserved_worker_workdir_attachment(&current[0], "spawn"),
            );
            assert_pending_conflict(store.delete_worker_registry("w", &identity));
            store
                .with_conn(|conn| {
                    assert_eq!(all_links(conn), before);
                    assert_eq!(load(conn, "w", "switch")?, Some(saved));
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn acceptance_checks_expected_link_and_competing_canonical_admissions_before_saving_intent() {
        for blocker in [
            "stale-link",
            "reserved-old",
            "reserved-new",
            "removal-old",
            "removal-new",
            "executing",
            "failed",
            "succeeded",
            "revoked",
            "expired",
        ] {
            let (conn, previous) = canonical_fixture();
            reject_fixture_operation(&conn, &previous);
            let mut accepted = plan(
                &previous,
                "new",
                previous.operation.request.expected_connection.clone(),
                Some(("d2", workdir::WorkdirSessionCapabilities::READ_ONLY)),
            );
            match blocker {
                "stale-link" => {
                    accepted
                        .operation
                        .request
                        .expected_connection
                        .as_mut()
                        .unwrap()
                        .connection_id = "stale".into()
                }
                "reserved-old" | "reserved-new" => {
                    let id = if blocker == "reserved-old" {
                        "d1"
                    } else {
                        "d2"
                    };
                    conn.execute("INSERT INTO worker_workdir_attachment_reservations VALUES ('w',?1,'reservation','now')", [id]).unwrap();
                }
                "removal-old" | "removal-new" => {
                    let id = if blocker == "removal-old" { "d1" } else { "d2" };
                    conn.execute(
                        "INSERT INTO workdir_removal_operations VALUES ('w','remove',?1,'pending')",
                        [id],
                    )
                    .unwrap();
                }
                "executing" | "failed" | "succeeded" => {
                    let target = worker(&accepted);
                    conn.execute(
                        "INSERT INTO worker_removal_operations VALUES ('w','remove',?1,?2,?3)",
                        params![target.runtime_id, target.worker_id, blocker],
                    )
                    .unwrap();
                }
                _ => {
                    conn.execute(
                        "INSERT INTO external_workdir_grants VALUES ('w','grant','d2',?1)",
                        [blocker],
                    )
                    .unwrap();
                }
            }
            assert!(accept(&conn, &accepted).is_err(), "{blocker}");
            assert_eq!(load(&conn, "w", "new").unwrap(), None, "{blocker}");
            assert_eq!(all_links(&conn)[0].connection_id, "old-connection");
        }
    }

    #[test]
    fn explicit_rejection_releases_pending_admission_without_reusing_operation_identity() {
        let (conn, unknown) = canonical_fixture();
        let identity = worker(&unknown);
        assert!(
            require_managed_workdir_admission_on(&conn, "w", Some(&identity), &[], None).is_err()
        );
        reject_fixture_operation(&conn, &unknown);
        require_managed_workdir_admission_on(&conn, "w", Some(&identity), &[], None).unwrap();
        assert!(
            !accept(
                &conn,
                &plan(
                    &unknown,
                    "op",
                    unknown.operation.request.expected_connection.clone(),
                    Some(("d1", workdir::WorkdirSessionCapabilities::READ_WRITE))
                )
            )
            .unwrap()
        );
        let replacement = plan(
            &unknown,
            "replacement",
            unknown.operation.request.expected_connection.clone(),
            None,
        );
        assert!(accept(&conn, &replacement).unwrap());
    }

    #[test]
    fn exact_accept_replays_but_source_input_and_child_generation_cannot_change() {
        let (conn, record) = fixture();
        assert!(accept(&conn, &record).unwrap());
        assert!(!accept(&conn, &record).unwrap());
        let mut changed = record.clone();
        changed.operation.request.alias = "changed".into();
        assert!(accept(&conn, &changed).is_err());
        let mut changed = record.clone();
        changed.source_namespace = "other-host-source".into();
        assert!(accept(&conn, &changed).is_err());
        let mut changed = record.clone();
        changed.runtime_request.expected_generation = "new-generation".into();
        assert!(accept(&conn, &changed).is_err());
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(record));
    }

    #[test]
    fn saved_dispatch_uncertainty_survives_reopen_and_other_connection_cannot_overwrite_it() {
        let (_, record) = fixture();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.db");
        let first = Connection::open(&path).unwrap();
        first.execute_batch("CREATE TABLE workspaces(workspace_id TEXT PRIMARY KEY); INSERT INTO workspaces VALUES ('w');").unwrap();
        migrate_managed_workdir_operations(&first).unwrap();
        canonical_schema(&first);
        let second = Connection::open(&path).unwrap();
        accept(&first, &record).unwrap();
        let unknown = replace(
            &first,
            &record,
            State::Unknown {
                reason: "dispatch_boundary".into(),
            },
        )
        .unwrap();
        assert!(!accept(&second, &record).unwrap());
        assert!(
            replace(
                &second,
                &record,
                State::Failed {
                    reason: "stale_waiter".into()
                }
            )
            .is_err()
        );
        drop(first);
        drop(second);
        let reopened = Connection::open(&path).unwrap();
        assert_eq!(load(&reopened, "w", "op").unwrap(), Some(unknown));
    }

    #[test]
    fn only_explicit_prepublication_rejection_can_settle_dispatched_intent_as_failed() {
        let (conn, record) = fixture();
        accept(&conn, &record).unwrap();
        let unknown = replace(
            &conn,
            &record,
            State::Unknown {
                reason: "dispatch_boundary".into(),
            },
        )
        .unwrap();
        let failed = replace_with_rejection_proof(
            &conn,
            &unknown,
            State::Failed {
                reason: "runtime_rejected_before_publication".into(),
            },
            true,
        )
        .unwrap();
        assert!(!accept(&conn, &record).unwrap());
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(failed));
    }

    #[test]
    fn uncertainty_is_saved_before_dispatch_and_cannot_be_downgraded_to_failure() {
        let (conn, record) = fixture();
        accept(&conn, &record).unwrap();
        let unknown = replace(
            &conn,
            &record,
            State::Unknown {
                reason: "dispatch_boundary".into(),
            },
        )
        .unwrap();
        assert!(
            replace(
                &conn,
                &record,
                State::Failed {
                    reason: "stale".into()
                }
            )
            .is_err()
        );
        assert!(
            replace(
                &conn,
                &unknown,
                State::Failed {
                    reason: "absent_receipt".into()
                }
            )
            .is_err()
        );
        // Neither link commit nor settlement may be invented by generic status CAS.
        assert!(replace(&conn, &unknown, State::Settling { connection: None }).is_err());
        assert!(replace(&conn, &unknown, State::Applied { connection: None }).is_err());
        assert!(!accept(&conn, &record).unwrap());
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(unknown));
    }
}
