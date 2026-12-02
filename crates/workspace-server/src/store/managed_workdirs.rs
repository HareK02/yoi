//! Parent operation identity over Runtime's canonical attachment operation receipt.
//! This table is not an attachment registry, grant, or a copy of Runtime outcomes.
use super::*;
use server_api::worker_workdirs::{
    ManagedWorkerWorkdirMutationRequest as Request, ManagedWorkerWorkdirOperation as Operation,
    ManagedWorkerWorkdirOperationState as State,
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

/// Shared canonical DB lane, not a second connection or independent service store.
/// Implementations must perform accept and compare/replace atomically.
pub(crate) trait ManagedWorkdirOperationStore: Send + Sync {
    fn managed_workdir_operation(
        &self,
        workspace: &str,
        source_namespace: &str,
        request: &Request,
    ) -> Result<Option<ManagedWorkdirOperationRecord>>;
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
    ) -> Result<ManagedWorkdirOperationRecord>;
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
        let record = ManagedWorkdirOperationRecord {
            operation: Operation {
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

fn json(value: &impl serde::Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|error| Error::Store(error.to_string()))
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
    // Accepted -> Unknown is committed before dispatch. Once uncertain, only an
    // exact receipt + ledger commit or typed pre-publication rejection can settle it.
    let valid = matches!(
        (&expected.operation.state, &state),
        (State::Accepted, State::Unknown { .. })
            | (State::Accepted, State::Failed { .. })
            | (State::Unknown { .. }, State::Unknown { .. })
            | (State::Unknown { .. }, State::Applied { .. })
    ) || (rejected_before_publication
        && matches!(
            (&expected.operation.state, &state),
            (State::Unknown { .. }, State::Failed { .. })
        ));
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
            json(&state)?,
            expected.operation.workspace_id,
            expected.operation.request.operation_id,
        ],
    )?;
    tx.commit()?;
    let mut updated = expected.clone();
    updated.operation.state = state;
    Ok(updated)
}

impl ManagedWorkdirOperationStore for SqliteWorkspaceStore {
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
    ) -> Result<ManagedWorkdirOperationRecord> {
        use crate::hosts::RuntimeOperationStatus;
        if !matches!(
            response.status,
            RuntimeOperationStatus::Rejected | RuntimeOperationStatus::Unsupported
        ) {
            return Err(conflict());
        }
        self.with_conn(|conn| {
            replace_with_rejection_proof(
                conn,
                expected,
                State::Failed {
                    reason: "runtime_rejected_before_publication".into(),
                },
                true,
            )
        })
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
        let request: Request = serde_json::from_value(serde_json::json!({
            "operation_id":"op", "target":{"runtime_id":"r", "worker_id":"worker"},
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
        let applied = replace(&conn, &unknown, State::Applied { connection: None }).unwrap();
        assert!(
            replace(
                &conn,
                &applied,
                State::Unknown {
                    reason: "rewind".into()
                }
            )
            .is_err()
        );
        assert!(!accept(&conn, &record).unwrap());
        assert_eq!(load(&conn, "w", "op").unwrap(), Some(applied));
    }
}
