//! Exact PostgreSQL persistence for an already accepted managed Workdir operation.
//! This module does not grant authority or certify Runtime publication or release.
//! It uses the original six TEXT columns only.
//!
//! Wiring contract for acceptance, commit, and fence release:
//!
//! - Use the existing catalog transaction/budget. Take the Worker lifecycle
//!   lock first (even when there are no current links). Read the whole current
//!   attachment set under that lock. Union current, expected, desired, and
//!   Runtime-planned Workdirs and pass the union to `lock_workdirs_on`.
//!   Complete this locking before locking the operation row or making admission
//!   decisions. In the catalog's READ COMMITTED transaction, read pending rows
//!   in a statement after the resource locks have been acquired. A Workdir-only
//!   writer takes the same per-ID lock without later acquiring a Worker lock.
//! - Under those locks, share the durable pending check with binding, ordinary
//!   link changes/reservations, Worker/Workdir removal, and external-grant
//!   cleanup. `Accepted`, `Unknown`, and `Settling` fence the entire Worker and
//!   all current/planned/expected Workdirs. A non-locking pending-row read under
//!   the intersecting resource locks is not a substitute for wiring every
//!   competing path, including paths that would cascade away evidence. Binding
//!   still requires the Host's live use guards through activation/dispatch.
//! - Accept only after comparing the expected connection and checking live
//!   Worker/removal, competing admissions, and destination eligibility. Handle
//!   the operation key race across different targets with the existing primary
//!   key; an exact replay must match source, parent request, and child request
//!   and must not dispatch again. Only first application of the authenticated
//!   receipt may bypass its own exact saved `Unknown` fence; never bypass a
//!   competing row. Recheck expected link, full attachment set, and destination,
//!   then write the link changes and `Settling` in the same transaction. Exact
//!   `Settling`/`Applied` replay returns the checkpoint, not today's links.
//!   Release the fence only at the existing known-rejection or confirmed-release
//!   seam. Unknown commit/transport outcomes are not rejection.
//!
//! Before wiring acceptance/commit, extract the private policy in
//! `store::managed_workdirs` for the rejection transition and receipt/whole-set
//! checks. Keep DB-specific queries for worker removal, link/occupancy,
//! reservations, and destination eligibility behind the common policy.

use server_api::worker_workdirs::{
    ManagedWorkerWorkdirMutationRequest as Request, ManagedWorkerWorkdirOperation as Operation,
    ManagedWorkerWorkdirOperationState as State,
};
use tokio_postgres::{Row, Transaction};
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    unavailable, workdir::lock_workdir, workdir_links::list_worker_workdir_links_on,
    worker_lifecycle::lock_worker_authority,
};
use crate::{
    Error, Result,
    store::{WorkerWorkdirLinkRecord, managed_workdirs::ManagedWorkdirOperationRecord},
};

const SELECT_OPERATION: &str = "SELECT workspace_id, operation_id, source_namespace,
    request_json, runtime_request_json, state_json
    FROM managed_worker_workdir_operations WHERE workspace_id=$1 AND operation_id=$2";

fn conflict() -> Error {
    Error::WorkdirAttachmentConflict("managed Workdir operation identity or state changed".into())
}

fn decode_json<T: serde::de::DeserializeOwned>(text: &str, column: &str) -> Result<T> {
    serde_json::from_str(text)
        .map_err(|_| Error::Store(format!("invalid managed Workdir operation {column}")))
}

fn decode_record(
    workspace: &str,
    operation_id: &str,
    source_namespace: &str,
    request_json: &str,
    runtime_request_json: &str,
    state_json: &str,
) -> Result<ManagedWorkdirOperationRecord> {
    let request: Request = decode_json(request_json, "request_json")?;
    if request.operation_id != operation_id {
        return Err(Error::RegistryInconsistency(
            "managed Workdir operation row identity is inconsistent".into(),
        ));
    }
    Ok(ManagedWorkdirOperationRecord {
        operation: Operation {
            workspace_id: workspace.to_owned(),
            request,
            state: decode_json(state_json, "state_json")?,
            failure: None,
            runtime_observation: None,
            current_connection: None,
        },
        source_namespace: source_namespace.to_owned(),
        runtime_request: decode_json(runtime_request_json, "runtime_request_json")?,
    })
}

fn decode_row(row: &Row) -> Result<ManagedWorkdirOperationRecord> {
    let text = |column: &'static str| row.try_get::<_, &str>(column).map_err(unavailable);
    decode_record(
        text("workspace_id")?,
        text("operation_id")?,
        text("source_namespace")?,
        text("request_json")?,
        text("runtime_request_json")?,
        text("state_json")?,
    )
}

async fn load_on(
    tx: &Transaction<'_>,
    workspace: &str,
    operation_id: &str,
    for_update: bool,
) -> Result<Option<ManagedWorkdirOperationRecord>> {
    let locked_sql;
    let sql = if for_update {
        locked_sql = format!("{SELECT_OPERATION} FOR UPDATE");
        locked_sql.as_str()
    } else {
        SELECT_OPERATION
    };
    tx.query_opt(sql, &[&workspace, &operation_id])
        .await
        .map_err(unavailable)?
        .as_ref()
        .map(decode_row)
        .transpose()
}

/// Exact status lookup for the Host-authenticated namespace and original request.
/// Absence is not rejection; this read does not admit or dispatch anything.
pub(super) async fn read_exact_on(
    tx: &Transaction<'_>,
    workspace: &str,
    source_namespace: &str,
    request: &Request,
) -> Result<Option<ManagedWorkdirOperationRecord>> {
    let saved = load_on(tx, workspace, &request.operation_id, false).await?;
    if saved.as_ref().is_some_and(|row| {
        row.operation.workspace_id != workspace
            || row.source_namespace != source_namespace
            || row.operation.request != *request
    }) {
        return Err(conflict());
    }
    Ok(saved)
}

/// Lock the full Workdir set assembled by the common guard, in stable order.
/// For a Worker-scoped change, take its lifecycle lock before reading the current
/// links and calling this helper. Lock acquisition alone does not admit a write.
pub(super) async fn lock_workdirs_on(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir_ids: &mut Vec<&str>,
) -> Result<()> {
    workdir_ids.sort_unstable();
    workdir_ids.dedup();
    for &id in workdir_ids.iter() {
        lock_workdir(tx, workspace, id).await?;
    }
    Ok(())
}

/// Worker-scoped ordinary admission. The returned active set stays protected by
/// the Worker and Workdir locks through the caller's effect transaction.
pub(super) async fn require_managed_workdir_admission_for_worker(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
    planned_workdirs: &[&str],
) -> Result<Vec<WorkerWorkdirLinkRecord>> {
    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
    let active = list_worker_workdir_links_on(tx, workspace, worker).await?;
    let mut touched = planned_workdirs.to_vec();
    touched.extend(active.iter().map(|link| link.workdir_id.as_str()));
    lock_workdirs_on(tx, workspace, &mut touched).await?;
    require_admission_under_locks(tx, workspace, Some(worker), &touched).await?;
    Ok(active)
}

/// Workdir-only managed fence used before removal (including cascading delete).
/// The caller must not acquire a Worker lifecycle lock after this call.
pub(super) async fn require_managed_workdir_admission_for_removal(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<()> {
    lock_workdir(tx, workspace, workdir).await?;
    require_admission_under_locks(tx, workspace, None, &[workdir]).await
}

/// Ordinary Workdir-only writer check, after taking this Workdir's lock.
pub(super) async fn require_managed_workdir_admission_for_locked_workdir(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<()> {
    require_admission_under_locks(tx, workspace, None, &[workdir]).await
}

fn pending(state: &State) -> bool {
    matches!(
        state,
        State::Accepted | State::Unknown { .. } | State::Settling { .. }
    )
}

fn operation_workdir_ids(record: &ManagedWorkdirOperationRecord) -> impl Iterator<Item = &str> {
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
}

// The touched Workdirs are locked, so their current link owners cannot change
// between these READ COMMITTED queries. Match pending operations by either that
// current ownership, their saved intent, or the Worker itself (even with no links).
// There is deliberately no owner bypass for ordinary callers.
async fn require_admission_under_locks(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: Option<&RuntimeWorkerRef>,
    workdir_ids: &[&str],
) -> Result<()> {
    let mut protected_workers = worker.into_iter().cloned().collect::<Vec<_>>();
    if !workdir_ids.is_empty() {
        let ids = workdir_ids.to_vec();
        for row in tx
            .query(
                "SELECT runtime_id, worker_id FROM worker_workdir_links
                 WHERE workspace_id=$1 AND workdir_id=ANY($2::text[]) AND unlinked_at IS NULL",
                &[&workspace, &ids],
            )
            .await
            .map_err(unavailable)?
        {
            protected_workers.push(RuntimeWorkerRef::new(
                row.try_get::<_, String>("runtime_id")
                    .map_err(unavailable)?,
                row.try_get::<_, String>("worker_id").map_err(unavailable)?,
            ));
        }
    }
    for row in tx
        .query(
            "SELECT workspace_id, operation_id, source_namespace, request_json,
                    runtime_request_json, state_json
             FROM managed_worker_workdir_operations WHERE workspace_id=$1",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
    {
        let saved = decode_row(&row)?;
        if !pending(&saved.operation.state) {
            continue;
        }
        let target = &saved.operation.request.target;
        if protected_workers.iter().any(|worker| {
            worker.runtime_id == target.runtime_id && worker.worker_id == target.worker_id
        }) || operation_workdir_ids(&saved).any(|id| workdir_ids.contains(&id))
        {
            return Err(Error::WorkdirAttachmentConflict(
                "Worker or Workdir has a pending durable managed attachment operation".into(),
            ));
        }
    }
    Ok(())
}

fn require_unknown_checkpoint(from: &State, to: &State) -> Result<()> {
    // The fence-preserving subset of the existing compare/replace transitions.
    if matches!(
        (from, to),
        (
            State::Accepted | State::Unknown { .. },
            State::Unknown { .. }
        )
    ) {
        return Ok(());
    }
    Err(conflict())
}

/// Exact state CAS for `Accepted -> Unknown` and `Unknown -> Unknown` only.
/// Acquire the Worker lock before any Workdir locks or row lock in this transaction.
/// No per-Workdir lock is needed for this checkpoint: both endpoints protect
/// exactly the same resources, and neither the immutable intent nor links change.
/// This cannot manufacture acceptance, release a fence, or certify a link commit.
/// The Host retains its authority and live-use checks; a successful CAS is not
/// itself permission to dispatch. The caller owns transaction completion; an
/// unknown outcome requires reread.
pub(super) async fn compare_replace_unknown_on(
    tx: &Transaction<'_>,
    expected: &ManagedWorkdirOperationRecord,
    state: State,
) -> Result<ManagedWorkdirOperationRecord> {
    require_unknown_checkpoint(&expected.operation.state, &state)?;
    let workspace = expected.operation.workspace_id.as_str();
    let request = &expected.operation.request;
    let operation_id = request.operation_id.as_str();
    lock_worker_authority(tx, workspace, &request.target.worker_id).await?;
    let saved = load_on(tx, workspace, operation_id, true).await?;
    // Compare the decoded preimage under the row lock: no reserialization of
    // the old JSON, and no comparison that ignores the child or source namespace.
    let mut saved = saved.filter(|row| row == expected).ok_or_else(conflict)?;
    let state_json = serde_json::to_string(&state).map_err(|err| Error::Store(err.to_string()))?;
    let changed = tx
        .execute(
            "UPDATE managed_worker_workdir_operations SET state_json=$3
             WHERE workspace_id=$1 AND operation_id=$2",
            &[&workspace, &operation_id, &state_json],
        )
        .await
        .map_err(unavailable)?;
    if changed != 1 {
        return Err(conflict());
    }
    saved.operation.state = state;
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: &str = r#"{
        "operation_id":"parent", "target":{"runtime_id":"runtime","worker_id":"worker"},
        "alias":"main", "expected_connection":null, "desired":null
    }"#;
    const CHILD: &str = r#"{
        "request_id":"child", "expected_generation":"g0", "logical_workdir_attachments":[]
    }"#;
    const ACCEPTED: &str = r#"{ "state":"accepted" }"#;

    #[test]
    fn decode_legacy_row_without_inventing_observations() {
        let saved = decode_record("ws", "parent", "host-source", REQUEST, CHILD, ACCEPTED).unwrap();
        assert_eq!(saved.operation.workspace_id, "ws");
        assert_eq!(saved.operation.request.operation_id, "parent");
        assert_eq!(saved.runtime_request.request_id, "child");
        assert_eq!(saved.operation.state, State::Accepted);
        assert!(saved.operation.failure.is_none());
        assert!(saved.operation.runtime_observation.is_none());
    }

    #[test]
    fn decode_rejects_wrong_key_and_invalid_json_in_each_field() {
        assert!(matches!(
            decode_record("ws", "wrong", "source", REQUEST, CHILD, ACCEPTED),
            Err(Error::RegistryInconsistency(_))
        ));
        for (request, child, state) in [
            ("{", CHILD, ACCEPTED),
            (REQUEST, "{", ACCEPTED),
            (REQUEST, CHILD, r#"{"state":"unrecognized"}"#),
        ] {
            assert!(matches!(
                decode_record("ws", "parent", "source", request, child, state),
                Err(Error::Store(_))
            ));
        }
    }

    #[test]
    fn only_fence_preserving_unknown_checkpoints_are_admitted() {
        let states = [
            State::Accepted,
            State::Unknown {
                reason: "dispatch".into(),
            },
            State::Settling { connection: None },
            State::Applied { connection: None },
            State::Failed {
                reason: "rejected".into(),
            },
        ];
        for (from_index, from) in states.iter().enumerate() {
            for (to_index, to) in states.iter().enumerate() {
                assert_eq!(
                    require_unknown_checkpoint(from, to).is_ok(),
                    from_index <= 1 && to_index == 1,
                    "{from:?} -> {to:?}"
                );
            }
        }
    }
}
