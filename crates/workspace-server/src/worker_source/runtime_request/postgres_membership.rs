//! Shared-catalog membership. A Workspace lock fences changes to the
//! owner, lifecycle, and membership collection; account and user locks fence
//! identity and activation. No Workspace bootstrap or deletion is done here.

use server_api::{
    RequestActor, WorkspaceMember, WorkspaceMemberAddRequest, WorkspaceMemberListQuery,
    WorkspaceMemberListResponse, WorkspaceMemberMutationResponse, WorkspaceMemberRemoveRequest,
};
use tokio_postgres::Transaction;

use super::{PostgresProofStore, catalog::PostgresCatalog, unavailable};
use crate::{
    Error, Result,
    auth::{normalize_handle, now_rfc3339},
};

impl PostgresCatalog {
    // The scoped HTTP admission check precedes decoding the payload. Each store
    // operation separately checks current owner authority under its own locks.
    pub(crate) async fn authorize_membership_management(
        &self,
        workspace: &str,
        actor: &RequestActor,
    ) -> Result<()> {
        let account = &actor.account_id;
        self.pool()
            .transact(async |tx| {
                if !workspace_access_in_transaction(tx, workspace, account).await? {
                    if workspace_deleting_owner_in_transaction(
                        tx,
                        workspace,
                        account,
                        &actor.user_id,
                    )
                    .await?
                    {
                        return Err(Error::RepositoryConflict(
                            "Workspace is deleting and no longer accepts requests".into(),
                        ));
                    }
                    return Err(Error::WorkspacePermissionDenied(
                        "Workspace membership required".into(),
                    ));
                }
                if tx
                    .query_opt(
                        "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND owner_account_id=$2",
                        &[&workspace, &account],
                    )
                    .await
                    .map_err(unavailable)?
                    .is_none()
                {
                    return Err(Error::WorkspacePermissionDenied(
                        "Workspace settings require the owner account".into(),
                    ));
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn list_workspace_members(
        &self,
        workspace: &str,
        actor: &RequestActor,
        query: &WorkspaceMemberListQuery,
    ) -> Result<WorkspaceMemberListResponse> {
        self.authority()
            .list_workspace_members(workspace, &actor.account_id, query)
            .await
    }

    pub(crate) async fn add_workspace_member(
        &self,
        workspace: &str,
        actor: &RequestActor,
        request: &WorkspaceMemberAddRequest,
    ) -> Result<WorkspaceMemberMutationResponse> {
        self.authority()
            .add_workspace_member(workspace, &actor.account_id, request)
            .await
    }

    pub(crate) async fn remove_workspace_member(
        self: &std::sync::Arc<Self>,
        workspace: &str,
        actor: &RequestActor,
        account: &str,
        request: &WorkspaceMemberRemoveRequest,
    ) -> Result<WorkspaceMemberMutationResponse> {
        if self.drive.is_none() {
            return self
                .authority()
                .remove_workspace_member(workspace, &actor.account_id, account, request)
                .await;
        }
        let store = self.clone();
        let workspace = workspace.to_owned();
        let actor = actor.account_id.clone();
        let account = account.to_owned();
        let request = request.clone();
        self.with_drive_revocation_fence(workspace, move |workspace| async move {
            store
                .authority()
                .remove_workspace_member_with_drive_fence(
                    &workspace, &actor, &account, &request, true,
                )
                .await
        })
        .await
    }
}

impl PostgresProofStore {
    /// A standalone observation. A protected caller must use the check and
    /// its protected read/write in the same transaction, not cache this bool.
    pub(in crate::worker_source::runtime_request) async fn workspace_user_has_access(
        &self,
        workspace: &str,
        account: &str,
    ) -> Result<bool> {
        self.0
            .transact(async |tx| workspace_access_in_transaction(tx, workspace, account).await)
            .await
    }

    /// Classifies denial only; a deleting Workspace never grants access.
    pub(in crate::worker_source::runtime_request) async fn workspace_is_deleting_owner(
        &self,
        workspace: &str,
        account: &str,
        user: &str,
    ) -> Result<bool> {
        self.0
            .transact(async |tx| {
                workspace_deleting_owner_in_transaction(tx, workspace, account, user).await
            })
            .await
    }

    pub(in crate::worker_source::runtime_request) async fn list_workspace_members(
        &self,
        workspace: &str,
        actor: &str,
        query: &WorkspaceMemberListQuery,
    ) -> Result<WorkspaceMemberListResponse> {
        let limit = query.limit.unwrap_or(100);
        if !(1..=100).contains(&limit) {
            return Err(Error::InvalidInput("member limit must be 1..100".into()));
        }
        if let Some(after) = &query.after_account_id {
            text(after, "after_account_id")?;
        }
        self.0.transact(async |tx| {
            lock_owned_workspace(tx, workspace, actor, false).await?;
            lock_identities(tx, actor, None).await?;
            require_eligible_owner(tx, workspace, actor).await?;
            let rows = tx.query("SELECT a.account_id,a.handle,a.display_name,a.account_id=w.owner_account_id,m.membership_key
                FROM workspaces w JOIN accounts a ON a.account_id=w.owner_account_id OR EXISTS(
                    SELECT 1 FROM workspace_members x WHERE x.workspace_id=w.workspace_id AND x.account_id=a.account_id)
                LEFT JOIN workspace_members m ON m.workspace_id=w.workspace_id AND m.account_id=a.account_id
                WHERE w.workspace_id=$1 AND ($2::text IS NULL OR a.account_id COLLATE \"C\">$2)
                ORDER BY a.account_id COLLATE \"C\" LIMIT $3",
                &[&workspace,&query.after_account_id,&(i64::from(limit)+1)]).await.map_err(unavailable)?;
            let mut members: Vec<WorkspaceMember> = rows.iter().map(|r| Ok(WorkspaceMember {
                account_id:r.try_get(0)?, handle:r.try_get(1)?, display_name:r.try_get(2)?,
                is_owner:r.try_get(3)?, membership_key:r.try_get(4)?,
            })).collect::<std::result::Result<_, tokio_postgres::Error>>().map_err(unavailable)?;
            let next_after_account_id = if members.len() > limit as usize {
                members.truncate(limit as usize);
                members.last().map(|m| m.account_id.clone())
            } else { None };
            Ok(WorkspaceMemberListResponse { workspace_id:workspace.into(),
                membership_change_key:change_key(tx, workspace).await?, members, next_after_account_id })
        }).await
    }

    pub(in crate::worker_source::runtime_request) async fn add_workspace_member(
        &self,
        workspace: &str,
        actor: &str,
        request: &WorkspaceMemberAddRequest,
    ) -> Result<WorkspaceMemberMutationResponse> {
        text(&request.operation_key, "operation_key")?;
        if let Some(key) = &request.expected_membership_change_key {
            text(key, "expected_membership_change_key")?;
        }
        let handle = normalize_handle(&request.account_handle)?;
        let input = json(&("add", request))?;
        self.0
            .transact(async |tx| {
                lock_owned_workspace(tx, workspace, actor, true).await?;
                // This preflight limits target lookup; it is not authorization to write.
                require_eligible_owner(tx, workspace, actor).await?;
                let target: Option<String> = tx
                    .query_opt(
                        "SELECT account_id FROM accounts WHERE kind='user' AND handle=$1",
                        &[&handle],
                    )
                    .await
                    .map_err(unavailable)?
                    .map(|r| r.try_get(0))
                    .transpose()
                    .map_err(unavailable)?;
                lock_identities(tx, actor, target.as_deref()).await?;
                require_eligible_owner(tx, workspace, actor).await?;
                if let Some(receipt) =
                    replay(tx, workspace, actor, &request.operation_key, &input).await?
                {
                    return Ok(receipt);
                }
                if change_key(tx, workspace).await? != request.expected_membership_change_key {
                    return Err(Error::RepositoryConflict(
                        "Workspace membership observation changed; reread before adding".into(),
                    ));
                }
                let account = target.ok_or(Error::WorkspaceMemberAccountNotFound)?;
                if tx
                    .query_opt(
                        "SELECT 1 FROM accounts a JOIN users u USING(account_id)
                WHERE a.kind='user' AND a.handle=$1 AND a.account_id=$2
                  AND NOT EXISTS(SELECT 1 FROM user_activations p WHERE p.user_id=u.user_id)",
                        &[&handle, &account],
                    )
                    .await
                    .map_err(unavailable)?
                    .is_none()
                {
                    return Err(Error::WorkspaceMemberAccountNotFound);
                }
                if account == actor
                    || tx
                        .execute(
                            "INSERT INTO workspace_members(workspace_id,account_id,membership_key)
                VALUES($1,$2,$3) ON CONFLICT (workspace_id,account_id) DO NOTHING",
                            &[&workspace, &account, &request.operation_key],
                        )
                        .await
                        .map_err(unavailable)?
                        != 1
                {
                    return Err(Error::RepositoryConflict(
                        "Account is already a Workspace member".into(),
                    ));
                }
                let receipt = WorkspaceMemberMutationResponse {
                    workspace_id: workspace.into(),
                    account_id: account,
                    membership_key: Some(request.operation_key.clone()),
                    membership_change_key: request.operation_key.clone(),
                    present: true,
                    replayed: false,
                };
                save(tx, actor, &request.operation_key, &input, &receipt).await?;
                Ok(receipt)
            })
            .await
    }

    pub(in crate::worker_source::runtime_request) async fn remove_workspace_member(
        &self,
        workspace: &str,
        actor: &str,
        account: &str,
        request: &WorkspaceMemberRemoveRequest,
    ) -> Result<WorkspaceMemberMutationResponse> {
        self.remove_workspace_member_with_drive_fence(workspace, actor, account, request, false)
            .await
    }

    async fn remove_workspace_member_with_drive_fence(
        &self,
        workspace: &str,
        actor: &str,
        account: &str,
        request: &WorkspaceMemberRemoveRequest,
        fenced: bool,
    ) -> Result<WorkspaceMemberMutationResponse> {
        text(&request.operation_key, "operation_key")?;
        text(&request.expected_membership_key, "expected_membership_key")?;
        text(account, "account_id")?;
        let input = json(&("remove", account, request))?;
        self.0.transact(async |tx| {
            if !fenced {
                super::drive::require_no_drive_placement(tx).await?;
            }
            lock_owned_workspace(tx, workspace, actor, true).await?;
            lock_identities(tx, actor, None).await?;
            require_eligible_owner(tx, workspace, actor).await?;
            if let Some(receipt) = replay(tx, workspace, actor, &request.operation_key, &input).await? {
                return Ok(receipt);
            }
            if account == actor {
                return Err(Error::WorkspacePermissionDenied("The Workspace owner cannot be removed".into()));
            }
            if tx.execute("DELETE FROM workspace_members WHERE workspace_id=$1 AND account_id=$2 AND membership_key=$3",
                &[&workspace,&account,&request.expected_membership_key]).await.map_err(unavailable)? != 1 {
                return Err(Error::RepositoryConflict("Workspace membership observation changed; reread before removing".into()));
            }
            let receipt = WorkspaceMemberMutationResponse { workspace_id:workspace.into(), account_id:account.into(),
                membership_key:None, membership_change_key:request.operation_key.clone(), present:false, replayed:false };
            save(tx, actor, &request.operation_key, &input, &receipt).await?;
            Ok(receipt)
        }).await
    }
}

/// Classifies a denial without granting access.
pub(super) async fn workspace_deleting_owner_in_transaction(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
    user: &str,
) -> Result<bool> {
    tx.query_one(
        "SELECT EXISTS(SELECT 1 FROM workspaces w
                JOIN accounts a ON a.account_id=w.owner_account_id AND a.kind='user'
                JOIN users u ON u.account_id=a.account_id AND u.user_id=$3
                WHERE w.workspace_id=$1 AND w.owner_account_id=$2 AND w.state='deleting'
                AND NOT EXISTS(SELECT 1 FROM user_activations p WHERE p.user_id=u.user_id))",
        &[&workspace, &account, &user],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

/// Lock authority before accessing protected data, with the same transaction
/// holding those locks until commit. Use before locking feature-specific rows.
pub(super) async fn workspace_access_in_transaction(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
) -> Result<bool> {
    if tx
        .query_opt(
            "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Ok(false);
    }
    lock_identities(tx, account, None).await?;
    can_access(tx, workspace, account).await
}

// Shared current human identity predicate. A lost name does not revoke the
// reader's access to a saved post; both observations use the same policy.
const VISIBLE_ACCOUNTS: &str = "FROM workspaces w JOIN accounts a ON a.kind='user'
    WHERE w.workspace_id=$1 AND w.state='active' AND (w.owner_account_id=a.account_id OR EXISTS(
      SELECT 1 FROM workspace_members m WHERE m.workspace_id=w.workspace_id AND m.account_id=a.account_id))
    AND NOT EXISTS(SELECT 1 FROM users u JOIN user_activations p USING(user_id) WHERE u.account_id=a.account_id)";

pub(super) async fn can_access(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
) -> Result<bool> {
    tx.query_one(
        &format!("SELECT EXISTS(SELECT 1 {VISIBLE_ACCOUNTS} AND a.account_id=$2)"),
        &[&workspace, &account],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

pub(super) async fn visible_account_labels(
    tx: &Transaction<'_>,
    workspace: &str,
    accounts: &[String],
) -> Result<std::collections::BTreeMap<String, String>> {
    if accounts.is_empty() {
        return Ok(Default::default());
    }
    tx.query(
        &format!(
            "SELECT a.account_id,COALESCE(NULLIF(a.display_name,''),a.handle)
                      {VISIBLE_ACCOUNTS} AND a.account_id=ANY($2::text[])"
        ),
        &[&workspace, &accounts],
    )
    .await
    .map_err(unavailable)?
    .into_iter()
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .collect::<std::result::Result<_, tokio_postgres::Error>>()
    .map_err(unavailable)
}

fn owner_denied() -> Error {
    Error::WorkspacePermissionDenied(
        "Workspace membership management requires the active owner account".into(),
    )
}

async fn require_eligible_owner(tx: &Transaction<'_>, workspace: &str, actor: &str) -> Result<()> {
    // Called only with the active owner row already locked. Read pending status
    // in a new statement after any identity-lock wait (READ COMMITTED).
    if !can_access(tx, workspace, actor).await? {
        return Err(owner_denied());
    }
    Ok(())
}

async fn lock_owned_workspace(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &str,
    write: bool,
) -> Result<()> {
    // NO KEY UPDATE serializes membership changes, including absent rows, but
    // does not block an unrelated FK's KEY SHARE on the Workspace.
    let lock = if write {
        "FOR NO KEY UPDATE"
    } else {
        "FOR SHARE"
    };
    let sql = format!(
        "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND owner_account_id=$2 AND state='active' {lock}"
    );
    tx.query_opt(&sql, &[&workspace, &actor])
        .await
        .map_err(unavailable)?
        .ok_or_else(owner_denied)?;
    Ok(())
}

pub(super) async fn lock_workspace_settings_owner(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
    write: bool,
) -> Result<()> {
    let result = async {
        lock_owned_workspace(tx, workspace, account, write).await?;
        lock_identities(tx, account, None).await?;
        require_eligible_owner(tx, workspace, account).await
    }
    .await;
    result.map_err(|error| match error {
        Error::WorkspacePermissionDenied(_) => Error::WorkspacePermissionDenied(
            "Workspace settings require the active owner account".into(),
        ),
        other => other,
    })
}

pub(super) async fn lock_identities(
    tx: &Transaction<'_>,
    actor: &str,
    target: Option<&str>,
) -> Result<()> {
    // Match activation's account -> user order, including ordering multiple IDs.
    tx.query(
        "SELECT account_id FROM accounts WHERE account_id IN ($1,$2) ORDER BY account_id FOR SHARE",
        &[&actor, &target],
    )
    .await
    .map_err(unavailable)?;
    tx.query(
        // Reissue orders its two user locks by Rust string order.
        "SELECT user_id FROM users WHERE account_id IN ($1,$2) ORDER BY user_id COLLATE \"C\" FOR SHARE",
        &[&actor, &target],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

async fn change_key(tx: &Transaction<'_>, workspace: &str) -> Result<Option<String>> {
    tx.query_opt(
        "SELECT last_operation_key FROM workspace_membership_changes WHERE workspace_id=$1",
        &[&workspace],
    )
    .await
    .map_err(unavailable)?
    .map(|r| r.try_get(0))
    .transpose()
    .map_err(unavailable)
}

async fn replay(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &str,
    key: &str,
    input: &str,
) -> Result<Option<WorkspaceMemberMutationResponse>> {
    let Some(row) = tx
        .query_opt(
            "SELECT actor_account_id,request_json,receipt_json FROM workspace_membership_operations
        WHERE workspace_id=$1 AND operation_key=$2",
            &[&workspace, &key],
        )
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    if row.try_get::<_, &str>(0).map_err(unavailable)? != actor
        || row.try_get::<_, &str>(1).map_err(unavailable)? != input
    {
        return Err(Error::RepositoryConflict(
            "membership operation key was used with different input".into(),
        ));
    }
    let mut receipt: WorkspaceMemberMutationResponse =
        serde_json::from_str(row.try_get(2).map_err(unavailable)?)
            .map_err(|e| Error::Store(e.to_string()))?;
    receipt.replayed = true;
    Ok(Some(receipt))
}

async fn save(
    tx: &Transaction<'_>,
    actor: &str,
    key: &str,
    input: &str,
    receipt: &WorkspaceMemberMutationResponse,
) -> Result<()> {
    let workspace = &receipt.workspace_id;
    tx.execute(
        "INSERT INTO workspace_membership_changes(workspace_id,last_operation_key) VALUES($1,$2)
        ON CONFLICT(workspace_id) DO UPDATE SET last_operation_key=excluded.last_operation_key",
        &[workspace, &key],
    )
    .await
    .map_err(unavailable)?;
    tx.execute("INSERT INTO workspace_membership_operations(workspace_id,operation_key,actor_account_id,request_json,receipt_json,created_at)
        VALUES($1,$2,$3,$4,$5,$6)", &[workspace,&key,&actor,&input,&json(receipt)?,&now_rfc3339()]).await.map_err(unavailable)?;
    Ok(())
}

fn json(value: &impl serde::Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|e| Error::Store(e.to_string()))
}

fn text(value: &str, field: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 200
        || value.trim() != value
        || value.chars().any(char::is_control)
    {
        return Err(Error::InvalidInput(format!(
            "{field} must be nonempty bounded text without surrounding whitespace or controls"
        )));
    }
    Ok(())
}
