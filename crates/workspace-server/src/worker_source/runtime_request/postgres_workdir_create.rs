//! PostgreSQL storage for the existing Workdir creation ledger. These are
//! transaction-local helpers: the caller owns current authorization, guard
//! checks and the selection of evidence for finalization. A saved pending row
//! is not a Runtime rejection or permission to dispatch a second time.

use tokio_postgres::Transaction;

use super::{unavailable, workdir::lock_workdir};
use crate::{
    Error, Result,
    store::{
        WorkdirCreateCredentialCandidate, WorkdirCreateCredentialCandidateRole,
        WorkdirCreateOperationRecord,
    },
    workdir_create_operations::{
        check_create_reservation_identity, validate_loaded_workdir_create_candidates,
    },
};

pub(super) async fn load_create(
    tx: &Transaction<'_>,
    workspace: &str,
    operation_id: &str,
) -> Result<Option<WorkdirCreateOperationRecord>> {
    // Fetch the parent and its ordered candidates in one statement. Under
    // READ COMMITTED, separate reads can straddle a credential-binding commit.
    let rows = tx.query(
        "SELECT o.workspace_id,o.operation_id,o.request_fingerprint,o.repository_id,o.selector,
                o.requested_runtime_id,o.resolved_runtime_id,o.config_projection_digest,
                o.source_kind,o.source_uri,o.source_fingerprint,o.credential_id,o.credential_fingerprint,
                o.host_trust_id,o.host_trust_fingerprint,o.repository_access_mode,
                o.working_directory_id,o.state,o.failure,o.created_at,o.updated_at,
                c.ordinal,c.role,c.credential_id,c.credential_fingerprint
         FROM workdir_create_operations o
         LEFT JOIN workdir_create_credential_candidates c USING(workspace_id,operation_id)
         WHERE o.workspace_id=$1 AND o.operation_id=$2 ORDER BY c.ordinal",
        &[&workspace, &operation_id],
    ).await.map_err(unavailable)?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let mut record = WorkdirCreateOperationRecord {
        workspace_id: row.try_get(0).map_err(unavailable)?,
        operation_id: row.try_get(1).map_err(unavailable)?,
        request_fingerprint: row.try_get(2).map_err(unavailable)?,
        repository_id: row.try_get(3).map_err(unavailable)?,
        selector: row.try_get(4).map_err(unavailable)?,
        requested_runtime_id: row.try_get(5).map_err(unavailable)?,
        resolved_runtime_id: row.try_get(6).map_err(unavailable)?,
        config_projection_digest: row.try_get(7).map_err(unavailable)?,
        source_kind: row.try_get(8).map_err(unavailable)?,
        source_uri: row.try_get(9).map_err(unavailable)?,
        source_fingerprint: row.try_get(10).map_err(unavailable)?,
        credential_id: row.try_get(11).map_err(unavailable)?,
        credential_fingerprint: row.try_get(12).map_err(unavailable)?,
        host_trust_id: row.try_get(13).map_err(unavailable)?,
        host_trust_fingerprint: row.try_get(14).map_err(unavailable)?,
        repository_access_mode: row.try_get(15).map_err(unavailable)?,
        working_directory_id: row.try_get(16).map_err(unavailable)?,
        state: row.try_get(17).map_err(unavailable)?,
        failure: row.try_get(18).map_err(unavailable)?,
        created_at: row.try_get(19).map_err(unavailable)?,
        updated_at: row.try_get(20).map_err(unavailable)?,
        credential_candidates: vec![],
    };
    for (index, row) in rows.iter().enumerate() {
        match row.try_get::<_, Option<i64>>(21).map_err(unavailable)? {
            None if rows.len() == 1 => break,
            Some(ordinal) if usize::try_from(ordinal) == Ok(index) => {}
            _ => {
                return Err(Error::Store(
                    "Workdir create credential candidate ordinals are not contiguous".into(),
                ));
            }
        }
        record
            .credential_candidates
            .push(WorkdirCreateCredentialCandidate {
                role: WorkdirCreateCredentialCandidateRole::parse(
                    row.try_get(22).map_err(unavailable)?,
                )?,
                credential_id: row.try_get(23).map_err(unavailable)?,
                credential_fingerprint: row.try_get(24).map_err(unavailable)?,
            });
    }
    validate_loaded_workdir_create_candidates(&record)?;
    Ok(Some(record))
}

/// The boolean reports insertion in this transaction, not a durable
/// dispatch acknowledgement. When false the saved row controls replay.
pub(super) async fn reserve_create(
    tx: &Transaction<'_>,
    record: &WorkdirCreateOperationRecord,
) -> Result<(WorkdirCreateOperationRecord, bool)> {
    lock_workdir(tx, &record.workspace_id, &record.working_directory_id).await?;
    let inserted = tx.execute(
        "INSERT INTO workdir_create_operations (
              workspace_id, operation_id, request_fingerprint, repository_id, selector,
              requested_runtime_id, resolved_runtime_id, config_projection_digest, source_kind,
              source_uri, source_fingerprint, working_directory_id, state, failure, created_at, updated_at
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)
         ON CONFLICT DO NOTHING",
        &[
            &record.workspace_id, &record.operation_id, &record.request_fingerprint,
            &record.repository_id, &record.selector, &record.requested_runtime_id,
            &record.resolved_runtime_id, &record.config_projection_digest, &record.source_kind,
            &record.source_uri, &record.source_fingerprint, &record.working_directory_id,
            &record.state, &record.failure, &record.created_at, &record.updated_at,
        ],
    ).await.map_err(unavailable)?;
    let saved = load_create(tx, &record.workspace_id, &record.operation_id).await?;
    Ok((
        check_create_reservation_identity(saved, record)?,
        inserted == 1,
    ))
}

#[cfg(test)]
#[path = "postgres_workdir_create_tests.rs"]
mod tests;
