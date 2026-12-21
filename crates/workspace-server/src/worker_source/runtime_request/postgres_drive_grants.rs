//! Historical Drive grant audit in the shared catalog. These rows must not
//! participate in Drive admission, nor can the public API issue new grants.

use server_api::{DriveAccess, DriveGrantResponse, RequestActor};
use tokio_postgres::{Row, Transaction};

use super::{catalog::PostgresCatalog, membership::lock_workspace_settings_owner, unavailable};
use crate::{Error, Result};

const SELECT: &str = "SELECT grant_id, workspace_id, runtime_id, worker_id, access, revoked,
    created_by, created_at, revoked_by, revoked_at FROM workspace_drive_grants";

impl PostgresCatalog {
    pub(crate) async fn authorize_drive_grant_owner(
        &self,
        workspace: &str,
        actor: &RequestActor,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| lock_owner(tx, workspace, actor).await)
            .await
    }

    pub(crate) async fn list_drive_grants(
        &self,
        workspace: &str,
        actor: &RequestActor,
        limit: i64,
        after: i64,
    ) -> Result<Vec<DriveGrantResponse>> {
        self.pool()
            .transact(async |tx| {
                lock_owner(tx, workspace, actor).await?;
                tx.query(
                    &format!(
                        "{SELECT} WHERE workspace_id=$1 AND grant_id>$2 ORDER BY grant_id LIMIT $3"
                    ),
                    &[&workspace, &after, &limit],
                )
                .await
                .map_err(unavailable)?
                .into_iter()
                .map(decode)
                .collect()
            })
            .await
    }

    pub(crate) async fn revoke_drive_grant(
        &self,
        workspace: &str,
        actor: &RequestActor,
        grant_id: i64,
    ) -> Result<Option<DriveGrantResponse>> {
        self.pool()
            .transact(async |tx| {
                lock_owner(tx, workspace, actor).await?;
                // A past revocation remains authoritative. A concurrent UPDATE or
                // Worker removal rechecks the predicate after taking the row lock.
                tx.execute(
                    "UPDATE workspace_drive_grants SET revoked=TRUE, revoked_by=$3, revoked_at=$4
                WHERE workspace_id=$1 AND grant_id=$2 AND NOT revoked",
                    &[
                        &workspace,
                        &grant_id,
                        &actor.account_id,
                        &chrono::Utc::now().to_rfc3339(),
                    ],
                )
                .await
                .map_err(unavailable)?;
                tx.query_opt(
                    &format!("{SELECT} WHERE workspace_id=$1 AND grant_id=$2"),
                    &[&workspace, &grant_id],
                )
                .await
                .map_err(unavailable)?
                .map(decode)
                .transpose()
            })
            .await
    }
}

async fn lock_owner(tx: &Transaction<'_>, workspace: &str, actor: &RequestActor) -> Result<()> {
    if !tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM workspaces WHERE workspace_id=$1)",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .try_get::<_, bool>(0)
        .map_err(unavailable)?
    {
        return Err(Error::WorkspaceIdMismatch);
    }
    lock_workspace_settings_owner(tx, workspace, &actor.account_id, false).await?;
    // The owner helper locks the account and users. Recheck the exact identity,
    // not another User that happens to be associated with the same Account.
    if tx
        .query_opt(
            "SELECT 1 FROM users WHERE user_id=$1 AND account_id=$2",
            &[&actor.user_id, &actor.account_id],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Err(Error::WorkspacePermissionDenied(
            "Drive grants require the active Workspace owner".into(),
        ));
    }
    Ok(())
}

fn decode(row: Row) -> Result<DriveGrantResponse> {
    let access: &str = row.try_get(4).map_err(unavailable)?;
    Ok(DriveGrantResponse {
        grant_id: row.try_get::<_, i64>(0).map_err(unavailable)?.to_string(),
        workspace_id: row.try_get(1).map_err(unavailable)?,
        runtime_id: row.try_get(2).map_err(unavailable)?,
        worker_id: row.try_get(3).map_err(unavailable)?,
        access: match access {
            "read_only" => DriveAccess::ReadOnly,
            "read_write" => DriveAccess::ReadWrite,
            _ => return Err(Error::DbExecutorUnavailable),
        },
        revoked: row.try_get(5).map_err(unavailable)?,
        created_by: row.try_get(6).map_err(unavailable)?,
        created_at: row.try_get(7).map_err(unavailable)?,
        revoked_by: row.try_get(8).map_err(unavailable)?,
        revoked_at: row.try_get(9).map_err(unavailable)?,
    })
}
