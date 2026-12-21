//! Shared policy storage. This does not admit or execute Worker removal. A
//! prepared consumer uses the saved policy id and digest, not the current pointer.

use tokio_postgres::{Row, Transaction};
use worker_runtime::retention::{DiagnosticsDisposition, SessionDisposition};

use super::{catalog::PostgresCatalog, membership::lock_workspace_settings_owner, unavailable};
use crate::{
    Error, Result,
    auth::now_rfc3339,
    retention::{
        ArchiveRetention, CONSERVATIVE_POLICY_ID, MetadataDisposition, StoredWorkerRetentionPolicy,
        WorkerRetentionError, WorkerRetentionPolicy, WorkerRetentionPolicySnapshot,
        WorkerRetentionPolicyUpdate, archive_kind, archive_seconds, check_policy_digest, diag,
        map_error, meta, sess, validate_policy, worker_retention_policy_digest,
    },
};

impl PostgresCatalog {
    /// Read the current policy under the same active-owner fence as Workspace
    /// settings. The store caller must supply the authenticated account, not a
    /// user-supplied actor. This is not an HTTP or Runtime authorization entry.
    pub async fn worker_retention_policy(
        &self,
        workspace: &str,
        account: &str,
    ) -> Result<Option<WorkerRetentionPolicy>> {
        self.pool()
            .transact(async |tx| {
                lock_workspace_settings_owner(tx, workspace, account, false).await?;
                load_current(tx, workspace).await
            })
            .await
    }

    /// Resolve an immutable policy version under current Workspace authority.
    /// Missing snapshots stay missing even when a current policy exists.
    pub async fn worker_retention_policy_snapshot(
        &self,
        workspace: &str,
        account: &str,
        policy_id: &str,
        policy_digest: &str,
    ) -> Result<Option<WorkerRetentionPolicySnapshot>> {
        self.pool()
            .transact(async |tx| {
                lock_workspace_settings_owner(tx, workspace, account, false).await?;
                tx.query_opt(
                    "SELECT policy_id, policy_digest, session_disposition, metadata_disposition,
                        archive_retention_kind, archive_retention_seconds,
                        diagnostics_disposition, diagnostics_retention_seconds, created_at
                   FROM workspace_worker_retention_policy_snapshots
                  WHERE workspace_id=$1 AND policy_id=$2 AND policy_digest=$3",
                    &[&workspace, &policy_id, &policy_digest],
                )
                .await
                .map_err(unavailable)?
                .as_ref()
                .map(|row| decode_snapshot(workspace, row))
                .transpose()
            })
            .await
    }

    /// Change the current pointer using the legacy content-digest CAS. Snapshot
    /// insertion, authority, CAS and the returned version share one transaction.
    pub async fn update_worker_retention_policy(
        &self,
        workspace: &str,
        account: &str,
        expected: &str,
        update: &WorkerRetentionPolicyUpdate,
    ) -> std::result::Result<WorkerRetentionPolicy, WorkerRetentionError> {
        // The pool returns crate::Error for unavailable / unacknowledged DB
        // operations. A domain rejection can commit only the read-only branch.
        self.pool()
            .transact(async |tx| {
                lock_workspace_settings_owner(tx, workspace, account, true).await?;
                if let Err(error) = validate_policy(update) {
                    return Ok(Err(error));
                }
                let current = load_current(tx, workspace).await?;
                check_policy_digest(
                    workspace,
                    expected,
                    current.as_ref().map(|p| p.policy_digest.as_str()),
                )?;
                let digest = worker_retention_policy_digest(update);
                let now = now_rfc3339();
                let (archive, diagnostics) = match (
                    persist_seconds(archive_seconds(update.archive_retention)),
                    persist_seconds(update.diagnostics_retention_seconds),
                ) {
                    (Ok(archive), Ok(diagnostics)) => (archive, diagnostics),
                    (Err(error), _) | (_, Err(error)) => return Ok(Err(error)),
                };
                tx.execute(
                    "INSERT INTO workspace_worker_retention_policy_snapshots
                 (workspace_id,policy_id,policy_digest,session_disposition,metadata_disposition,
                  archive_retention_kind,archive_retention_seconds,diagnostics_disposition,
                  diagnostics_retention_seconds,created_at)
                 VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)
                 ON CONFLICT (workspace_id,policy_id,policy_digest) DO NOTHING",
                    &[
                        &workspace,
                        &update.policy_id,
                        &digest,
                        &sess(update.session_disposition),
                        &meta(update.metadata_disposition),
                        &archive_kind(update.archive_retention),
                        &archive,
                        &diag(update.diagnostics_disposition),
                        &diagnostics,
                        &now,
                    ],
                )
                .await
                .map_err(unavailable)?;
                let moved = tx
                    .execute(
                        "UPDATE workspace_worker_retention_policies
                    SET policy_id=$2,policy_digest=$3,updated_at=$4
                  WHERE workspace_id=$1 AND policy_digest=$5",
                        &[&workspace, &update.policy_id, &digest, &now, &expected],
                    )
                    .await
                    .map_err(unavailable)?;
                // The locked Workspace serializes policy writers. A missing CAS
                // row here is an inconsistent catalog, not a committed snapshot.
                if moved != 1 {
                    return Err(Error::DbExecutorUnavailable);
                }
                let result = load_current(tx, workspace)
                    .await?
                    .ok_or(Error::DbExecutorUnavailable)?;
                Ok(Ok(result))
            })
            .await
            .map_err(map_error)?
    }
}

async fn load_current(
    tx: &Transaction<'_>,
    workspace: &str,
) -> Result<Option<WorkerRetentionPolicy>> {
    let row = tx.query_opt(
        "SELECT r.policy_id, r.policy_digest, r.session_disposition, r.metadata_disposition,
                r.archive_retention_kind, r.archive_retention_seconds,
                r.diagnostics_disposition, r.diagnostics_retention_seconds, r.created_at, p.updated_at
           FROM workspace_worker_retention_policies p
           JOIN workspace_worker_retention_policy_snapshots r USING (workspace_id, policy_id, policy_digest)
          WHERE p.workspace_id=$1",
        &[&workspace],
    ).await.map_err(unavailable)?;
    row.as_ref()
        .map(|row| {
            Ok(decode_snapshot(workspace, row)?.into_current(row.try_get(9).map_err(unavailable)?))
        })
        .transpose()
}

fn decode_snapshot(workspace: &str, row: &Row) -> Result<WorkerRetentionPolicySnapshot> {
    StoredWorkerRetentionPolicy {
        workspace,
        policy_id: row.try_get(0).map_err(unavailable)?,
        policy_digest: row.try_get(1).map_err(unavailable)?,
        session_disposition: row.try_get(2).map_err(unavailable)?,
        metadata_disposition: row.try_get(3).map_err(unavailable)?,
        archive_retention_kind: row.try_get(4).map_err(unavailable)?,
        archive_retention_seconds: row.try_get(5).map_err(unavailable)?,
        diagnostics_disposition: row.try_get(6).map_err(unavailable)?,
        diagnostics_retention_seconds: row.try_get(7).map_err(unavailable)?,
        created_at: row.try_get(8).map_err(unavailable)?,
    }
    .decode()
    .map_err(|_| Error::DbExecutorUnavailable)
}

fn persist_seconds(value: Option<u64>) -> std::result::Result<Option<i64>, WorkerRetentionError> {
    value.map(i64::try_from).transpose().map_err(|_| {
        WorkerRetentionError::Invalid("retention seconds exceed the supported integer range".into())
    })
}

/// A new product Workspace and a pre-policy PG Workspace use the same initial
/// policy. `None` is only for the version upgrade where no such rows exist yet.
/// Offline import does not call this: it must insert the archive's actual rows.
pub(super) async fn seed_initial_policies(
    tx: &Transaction<'_>,
    workspace: Option<&str>,
) -> Result<()> {
    let policy = WorkerRetentionPolicyUpdate {
        policy_id: CONSERVATIVE_POLICY_ID.into(),
        session_disposition: SessionDisposition::Archive,
        metadata_disposition: MetadataDisposition::Tombstone,
        archive_retention: ArchiveRetention::Forever,
        diagnostics_disposition: DiagnosticsDisposition::Purge,
        diagnostics_retention_seconds: None,
    };
    let digest = worker_retention_policy_digest(&policy);
    let seeded = tx.execute(
        "WITH initial AS (
            INSERT INTO workspace_worker_retention_policy_snapshots
             (workspace_id,policy_id,policy_digest,session_disposition,metadata_disposition,
              archive_retention_kind,diagnostics_disposition,created_at)
            SELECT workspace_id,$2,$3,$4,$5,$6,$7,created_at FROM workspaces
              WHERE $1::text IS NULL OR workspace_id=$1
            RETURNING workspace_id,policy_id,policy_digest,created_at
         ) INSERT INTO workspace_worker_retention_policies (workspace_id,policy_id,policy_digest,updated_at)
            SELECT workspace_id,policy_id,policy_digest,created_at FROM initial",
        &[&workspace,&policy.policy_id,&digest,&sess(policy.session_disposition),
          &meta(policy.metadata_disposition),&archive_kind(policy.archive_retention),
          &diag(policy.diagnostics_disposition)],
    ).await.map_err(unavailable)?;
    if workspace.is_some() && seeded != 1 {
        return Err(Error::DbExecutorUnavailable);
    }
    Ok(())
}
