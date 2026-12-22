//! Personal notification reads and receipts on the product catalog.
use server_api::{UserNotification, UserNotificationsQuery, UserNotificationsResponse};
use tokio_postgres::{IsolationLevel, Transaction};

use super::{catalog::PostgresCatalog, membership, unavailable};
use crate::{
    Error, Result,
    user_notifications::{Target, projection::*},
};

impl PostgresCatalog {
    pub(crate) async fn user_notification_page(
        &self,
        workspace: &str,
        account: &str,
        query: UserNotificationsQuery,
    ) -> Result<UserNotificationsResponse> {
        // Membership, watermark, page rows and visibility must share the same
        // snapshot. Reading the watermark separately can skip a committed insert.
        self.pool()
            .transact_at(IsolationLevel::RepeatableRead, async |tx| {
                require_read_access(tx, workspace, account).await?;
                let watermark = tx
                    .query_one(WATERMARK, &[&workspace, &account])
                    .await
                    .map_err(unavailable)?
                    .try_get(0)
                    .map_err(unavailable)?;
                let window = PageWindow::new(workspace, account, query, watermark)?;
                let rows = tx
                    .query(
                        window.sql(),
                        &[
                            &workspace,
                            &account,
                            &window.position,
                            &window.through,
                            &window.fetch_count(),
                        ],
                    )
                    .await
                    .map_err(unavailable)?
                    .into_iter()
                    .map(|row| {
                        Ok((
                            row.try_get(0).map_err(unavailable)?,
                            row.try_get(1).map_err(unavailable)?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let mut batch = window.batch(rows);
                for id in std::mem::take(&mut batch.ids) {
                    batch.observe(id, item(tx, workspace, account, id, false).await?);
                }
                batch.finish()
            })
            .await
    }

    /// Execute the shared mention-page query with its fixed parameter and row layout.
    pub(crate) async fn ticket_mention_rows(
        &self,
        workspace: &str,
        account: &str,
        before: i64,
        fetch_count: i64,
        sql: &str,
    ) -> Result<Vec<(i64, server_api::TicketMentionEntry)>> {
        self.pool()
            .transact_at(IsolationLevel::RepeatableRead, async |tx| {
                require_read_access(tx, workspace, account).await?;
                tx.query(sql, &[&workspace, &account, &before, &fetch_count])
                    .await
                    .map_err(unavailable)?
                    .into_iter()
                    .map(|row| {
                        Ok((
                            row.try_get(0).map_err(unavailable)?,
                            server_api::TicketMentionEntry {
                                ticket_ref: row.try_get(1).map_err(unavailable)?,
                                event_ref: row.try_get(2).map_err(unavailable)?,
                                at: row.try_get(3).map_err(unavailable)?,
                            },
                        ))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await
    }

    pub(crate) async fn authorize_notification_subscription(
        &self,
        workspace: &str,
        account: &str,
    ) -> Result<()> {
        self.pool()
            .transact_at(IsolationLevel::RepeatableRead, async |tx| {
                require_workspace(tx, workspace).await?;
                require_member(membership::can_access(tx, workspace, account).await?)
            })
            .await
    }

    pub(crate) async fn mark_user_notification_read(
        &self,
        workspace: &str,
        account: &str,
        notification: &str,
    ) -> Result<(UserNotification, bool)> {
        let id = notification_id(notification)?;
        self.pool()
            .transact(async |tx| {
                require_workspace(tx, workspace).await?;
                require_member(
                    membership::workspace_access_in_transaction(tx, workspace, account).await?,
                )?;
                // Lock the exact recipient row and the visible target before writing.
                // A concurrent read observes the first receipt after taking the lock.
                let mut current = item(tx, workspace, account, id, true)
                    .await?
                    .ok_or_else(notification_unavailable)?;
                let changed = current.read_at.is_none();
                if changed {
                    let at = chrono::Utc::now().to_rfc3339();
                    tx.execute(MARK_READ, &[&workspace, &account, &id, &at])
                        .await
                        .map_err(unavailable)?;
                    current.read_at = Some(at);
                }
                Ok((current, changed))
            })
            .await
    }
}

async fn require_read_access(tx: &Transaction<'_>, workspace: &str, account: &str) -> Result<()> {
    require_workspace(tx, workspace).await?;
    require_member(membership::can_access(tx, workspace, account).await?)
}

async fn require_workspace(tx: &Transaction<'_>, workspace: &str) -> Result<()> {
    if workspace.contains('\0')
        || tx
            .query_opt(
                "SELECT 1 FROM workspaces WHERE workspace_id=$1",
                &[&workspace],
            )
            .await
            .map_err(unavailable)?
            .is_none()
    {
        return Err(Error::WorkspaceIdMismatch);
    }
    Ok(())
}

fn require_member(allowed: bool) -> Result<()> {
    if !allowed {
        return Err(Error::WorkspacePermissionDenied(
            "Workspace membership required".into(),
        ));
    }
    Ok(())
}

async fn item(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
    id: i64,
    for_update: bool,
) -> Result<Option<UserNotification>> {
    let item_sql = if for_update {
        format!("{ITEM} FOR UPDATE")
    } else {
        ITEM.to_owned()
    };
    let Some(row) = tx
        .query_opt(&item_sql, &[&workspace, &account, &id])
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    let stored = StoredItem::new(
        row.try_get(0).map_err(unavailable)?,
        row.try_get(1).map_err(unavailable)?,
        row.try_get(2).map_err(unavailable)?,
    )?;
    let target_sql = if for_update {
        format!("{TICKET_POST} FOR SHARE OF t,k,e,a")
    } else {
        TICKET_POST.to_owned()
    };
    let key = match &stored.target {
        Target::TicketPost {
            ticket_id,
            event_ref,
        } => tx
            .query_opt(&target_sql, &[&workspace, ticket_id, event_ref])
            .await
            .map_err(unavailable)?
            .map(|row| row.try_get(0).map_err(unavailable))
            .transpose()?,
    };
    Ok(stored.project(id, key))
}
