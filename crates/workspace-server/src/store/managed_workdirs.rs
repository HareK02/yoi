//! Managed connection compare-and-swap and read-only legacy diagnostics.
//! The retained operation table supplies historical evidence, never authorization
//! or an exclusion for a current connection.
use super::*;
use server_api::worker_workdirs::{
    ManagedWorkerWorkdirMutationRequest as Request, ManagedWorkerWorkdirOperation as Operation,
    ManagedWorkerWorkdirOperationState as State,
};

/// Preserve the historical operation table for existing evidence and imports.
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

pub(crate) type EvidenceRead = (WorkdirEvidence, Option<ManagedWorkdirOperationRecord>);

/// Read access to the retained operation evidence, never a control grant.
pub(crate) trait ManagedWorkdirOperationStore: Send + Sync {
    fn workdir_evidence(
        &self,
        workspace: &str,
        source: &str,
        request: &WorkdirEvidenceRequest,
    ) -> Result<EvidenceRead>;
    fn managed_workdir_operation(
        &self,
        workspace: &str,
        source_namespace: &str,
        request: &Request,
    ) -> Result<Option<ManagedWorkdirOperationRecord>>;
}

fn conflict() -> Error {
    Error::WorkdirAttachmentConflict(
        "managed Workdir connection, operation identity or state changed".into(),
    )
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
        let record = ManagedWorkdirOperationRecord {
            operation: Operation {
                failure: None,
                runtime_observation: None,
                current_connection: None,
                workspace_id: workspace.to_owned(),
                request: serde_json::from_str(&request)
                    .map_err(|error| Error::Store(error.to_string()))?,
                state: serde_json::from_str(&state)
                    .map_err(|error| Error::Store(error.to_string()))?,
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

#[cfg(test)]
fn seed_legacy_operation(conn: &Connection, record: &ManagedWorkdirOperationRecord) -> Result<()> {
    let json = |value: &dyn Fn() -> serde_json::Result<String>| {
        value().map_err(|error| Error::Store(error.to_string()))
    };
    conn.execute(
        "INSERT INTO managed_worker_workdir_operations VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            record.operation.workspace_id,
            record.operation.request.operation_id,
            record.source_namespace,
            json(&|| serde_json::to_string(&record.operation.request))?,
            json(&|| serde_json::to_string(&record.runtime_request))?,
            json(&|| serde_json::to_string(&record.operation.state))?,
        ],
    )?;
    Ok(())
}

use protocol::control_failure::RemovalConflictStage;
use server_api::worker_workdirs::{
    ChangeCheckpoint, ChangeEvidence, ConflictEvidence, RemovalCheckpoint, RemovalEvidence,
    WorkdirEvidence, WorkdirEvidenceRequest,
};

// Read-only compatibility for historical audit links. The linked change can
// concern a different Worker via a shared Workdir; apply current scope below.
#[derive(serde::Deserialize)]
struct LegacyConflictLink {
    stage: RemovalConflictStage,
    change_operation_id: String,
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
            let link: LegacyConflictLink = serde_json::from_str(&detail)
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
    // must not turn an out-of-scope ID into an existence oracle.
    let mut query = conn.prepare(
        "SELECT request_json,state_json,runtime_request_json FROM managed_worker_workdir_operations
         WHERE workspace_id=?1 AND operation_id=?2 AND source_namespace=?3",
    )?;
    let mut rows = query.query(params![workspace, change_id, source])?;
    let mut unresolved = None;
    if let Some(row) = rows.next()?
        && let Ok(owner) = serde_json::from_str::<Request>(&row.get::<_, String>(0)?)
        && &owner.target == target
        && owner.operation_id == change_id
        && let Ok(state) = serde_json::from_str::<State>(&row.get::<_, String>(1)?)
    {
        evidence.change = Some(ChangeEvidence {
            change_operation_id: change_id,
            runtime_observation: None,
            checkpoint: match state {
                State::Accepted => ChangeCheckpoint::AcceptedApplicationUnconfirmed,
                State::Unknown { .. } => ChangeCheckpoint::ApplicationUnknown,
                State::Failed { .. } => ChangeCheckpoint::NotApplied,
                State::Settling { .. } => ChangeCheckpoint::AppliedReleaseUnconfirmed,
                State::Applied { .. } => ChangeCheckpoint::AppliedReleaseConfirmed,
            },
        });
        // Only an explicit reference to an unresolved change can need a child.
        // A damaged child never takes away the visible parent or removal facts.
        if matches!(request, WorkdirEvidenceRequest::Change { .. })
            && matches!(state, State::Unknown { .. })
            && let Ok(child) = row.get_ref(2)?.as_str()
            && let Ok(runtime_request) = serde_json::from_str(child)
        {
            unresolved = Some(ManagedWorkdirOperationRecord {
                operation: Operation {
                    workspace_id: workspace.to_owned(),
                    request: owner,
                    state,
                    failure: None,
                    runtime_observation: None,
                    current_connection: None,
                },
                source_namespace: source.to_owned(),
                runtime_request,
            });
        }
    }
    Ok((evidence, unresolved))
}

/// Binding is checked against current removal and actual attachment reservation
/// state, never against a saved management request.
pub(super) fn require_worker_workdir_binding_admission_on(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
    planned_workdir_ids: &[&str],
) -> Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    require_worker_not_removing_on(&tx, workspace, worker)?;
    for workdir in planned_workdir_ids {
        let removing = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workdir_removal_operations WHERE workspace_id=?1 AND workdir_id=?2 AND state='pending')",
            params![workspace, workdir], |row| row.get::<_, bool>(0),
        )?;
        if removing {
            return Err(Error::WorkdirAttachmentConflict(
                "Workdir has current removal admission".into(),
            ));
        }
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn list_worker_workdir_links_for_binding_on(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Vec<WorkerWorkdirLinkRecord>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    require_worker_not_removing_on(&tx, workspace, worker)?;
    let links = list_worker_workdir_links_on(&tx, workspace, worker)?;
    tx.commit()?;
    Ok(links)
}

pub(super) fn require_worker_not_removing_on(
    conn: &Connection,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<()> {
    // Planning does not exclude changes. Executing/uncertain/completed
    // removal excludes publication to this Worker lifetime.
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

fn validate_application(
    runtime_worker: &RuntimeWorkerRef,
    request: &Request,
    child: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    receipt: &runtime_api::WorkerWorkdirAttachmentsOperationReceipt,
) -> Result<()> {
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

    Ok(())
}

fn replace_connection_on(
    tx: &rusqlite::Transaction<'_>,
    workspace: &str,
    runtime_worker: &RuntimeWorkerRef,
    request: &Request,
    child: &runtime_api::WorkerWorkdirAttachmentsOperationRequest,
    committed_at: &str,
) -> Result<Option<server_api::worker_workdirs::ManagedWorkerWorkdirConnection>> {
    let links = list_worker_workdir_links_on(tx, workspace, runtime_worker)?;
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
        require_destination_on(tx, workspace, &desired.working_directory_id, active)?;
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
    Ok(connection)
}

// In-process exclusion over live connection admission. Key by the verified
// physical catalog, not by the API instance: WorkspaceApi and its authority
// may open independent handles on the same catalog. Persisted ordinary spawn
// reservations and link CAS checks still protect the saved resource state.
#[derive(Clone, PartialEq, Eq, Hash)]
enum AdmissionCatalog {
    Managed(String),
    Fixture(usize),
}

type AdmissionKey = (AdmissionCatalog, String, String);
static CONNECTION_ADMISSIONS: std::sync::LazyLock<Mutex<HashSet<AdmissionKey>>> =
    std::sync::LazyLock::new(Mutex::default);

pub(crate) struct WorkdirConnectionAdmission {
    keys: Vec<AdmissionKey>,
    // Retain fixture identity for the lifetime of the in-process admission.
    _store: StoreConnection,
}

impl Drop for WorkdirConnectionAdmission {
    fn drop(&mut self) {
        let mut active = CONNECTION_ADMISSIONS
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        for key in &self.keys {
            active.remove(key);
        }
    }
}

impl SqliteWorkspaceStore {
    /// Refuse competing acquisition without holding a SQL transaction or a
    /// global mutex across Runtime calls. Both ends of a replacement can be
    /// claimed together; no partial acquisition waits on another Worker.
    pub(crate) fn try_admit_workdir_connections<'a>(
        &self,
        workspace: &str,
        workdirs: impl IntoIterator<Item = &'a str>,
    ) -> Result<WorkdirConnectionAdmission> {
        let catalog = match &self.conn {
            StoreConnection::Managed(db) => {
                AdmissionCatalog::Managed(db.identity().physical.clone())
            }
            StoreConnection::Fixture(conn) => AdmissionCatalog::Fixture(Arc::as_ptr(conn) as usize),
            StoreConnection::AuthorityReader(_) => {
                return Err(Error::Store(
                    "read-only authority cannot admit Workdir connections".into(),
                ));
            }
        };
        let keys: Vec<_> = workdirs
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|id| (catalog.clone(), workspace.to_owned(), id.to_owned()))
            .collect();
        let mut active = CONNECTION_ADMISSIONS
            .lock()
            .map_err(|_| Error::Store("Workdir connection admission lock was poisoned".into()))?;
        if let Some((_, _, id)) = keys.iter().find(|key| active.contains(*key)) {
            return Err(Error::WorkdirAttachmentConflict(format!(
                "Workdir {id} is busy changing its connection"
            )));
        }
        active.extend(keys.iter().cloned());
        Ok(WorkdirConnectionAdmission {
            keys,
            _store: self.conn.clone(),
        })
    }

    pub(crate) fn check_live_managed_workdir_change(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
        request: &Request,
    ) -> Result<()> {
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
            require_worker_not_removing_on(&tx, workspace, worker)?;
            let links = list_worker_workdir_links_on(&tx, workspace, worker)?;
            let active = links.iter().find(|link| link.alias == request.alias);
            if active.map(link_connection) != request.expected_connection {
                return Err(conflict());
            }
            if let Some(destination) = &request.desired {
                require_destination_on(&tx, workspace, &destination.working_directory_id, active)?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Compare and publish only the current connection. No operation row is
    /// created or needed to authorize this transaction.
    pub(crate) fn commit_live_managed_workdir_change(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
        request: &Request,
        receipt: &runtime_api::WorkerWorkdirAttachmentsOperationReceipt,
        at: &str,
    ) -> Result<Option<server_api::worker_workdirs::ManagedWorkerWorkdirConnection>> {
        validate_application(worker, request, &receipt.request, receipt)?;
        self.with_conn(|conn| {
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            require_worker_not_removing_on(&tx, workspace, worker)?;
            let connection =
                replace_connection_on(&tx, workspace, worker, request, &receipt.request, at)?;
            tx.commit()?;
            Ok(connection)
        })
    }
}

impl ManagedWorkdirOperationStore for SqliteWorkspaceStore {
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
                    failure: None,
                    runtime_observation: None,
                    current_connection: None,
                    workspace_id: "w".into(),
                    request,
                    state: State::Accepted,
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
        let mut unknown = record;
        unknown.operation.state = State::Unknown {
            reason: "old dispatch lost".into(),
        };
        seed_legacy_operation(&conn, &unknown).unwrap();
        (conn, unknown)
    }

    fn publish(
        conn: &Connection,
        record: &ManagedWorkdirOperationRecord,
    ) -> Result<Option<server_api::worker_workdirs::ManagedWorkerWorkdirConnection>> {
        let worker = worker(record);
        let response = receipt(record);
        validate_application(
            &worker,
            &record.operation.request,
            &record.runtime_request,
            &response,
        )?;
        let tx = conn.unchecked_transaction()?;
        require_worker_not_removing_on(&tx, "w", &worker)?;
        let connection = replace_connection_on(
            &tx,
            "w",
            &worker,
            &record.operation.request,
            &record.runtime_request,
            "now",
        )?;
        tx.commit()?;
        Ok(connection)
    }

    #[test]
    fn live_commit_ignores_legacy_unknown_and_checks_exact_current_lifetime() {
        let (conn, old) = canonical_fixture();
        let identity = worker(&old);
        assert_eq!(
            list_worker_workdir_links_for_binding_on(&conn, "w", &identity)
                .unwrap()
                .len(),
            1
        );
        let first = plan(
            &old,
            "new",
            old.operation.request.expected_connection.clone(),
            Some(("d2", workdir::WorkdirSessionCapabilities::READ_WRITE)),
        );
        let successor = publish(&conn, &first).unwrap().unwrap();
        assert_eq!(successor.working_directory_id, "d2");
        let stale = plan(
            &old,
            "late",
            old.operation.request.expected_connection.clone(),
            None,
        );
        assert!(matches!(
            publish(&conn, &stale),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert_eq!(
            list_worker_workdir_links_on(&conn, "w", &identity)
                .unwrap()
                .iter()
                .map(link_connection)
                .collect::<Vec<_>>(),
            vec![successor]
        );
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(old));
        assert!(load(&conn, "w", "new").unwrap().is_none());
    }

    #[test]
    fn real_destination_reservation_and_worker_removal_block_before_current_commit() {
        let (conn, old) = canonical_fixture();
        let identity = worker(&old);
        let intent = plan(
            &old,
            "move",
            old.operation.request.expected_connection.clone(),
            Some(("d2", workdir::WorkdirSessionCapabilities::READ_ONLY)),
        );
        conn.execute("INSERT INTO worker_workdir_attachment_reservations VALUES ('w','d2','live-reservation','before')", []).unwrap();
        assert!(matches!(
            publish(&conn, &intent),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        conn.execute("DELETE FROM worker_workdir_attachment_reservations WHERE reservation_id='live-reservation'", []).unwrap();
        conn.execute(
            "INSERT INTO worker_removal_operations VALUES ('w','deletion',?1,?2,'executing')",
            params![identity.runtime_id, identity.worker_id],
        )
        .unwrap();
        assert!(matches!(
            publish(&conn, &intent),
            Err(Error::WorkdirAttachmentConflict(_))
        ));
        assert_eq!(
            list_worker_workdir_links_on(&conn, "w", &identity).unwrap()[0].connection_id,
            "old-connection"
        );
    }
}
