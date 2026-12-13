//! Authenticated HTTP projection and exact-item read operation. Target adapters
//! recheck current domain visibility; generic storage contains no body/title.
use super::*;
use crate::user_notifications::Target;
use rusqlite::{Connection, OptionalExtension, params};
use server_api::{
    UserNotification, UserNotificationTarget, UserNotificationsQuery, UserNotificationsResponse,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u8,
    workspace: String,
    account: String,
    mode: String,
    position: i64,
    through: Option<i64>,
}
fn cursor(
    workspace: &str,
    account: &str,
    mode: &str,
    position: i64,
    through: Option<i64>,
) -> Result<String> {
    serde_json::to_string(&Cursor {
        version: 1,
        workspace: workspace.into(),
        account: account.into(),
        mode: mode.into(),
        position,
        through,
    })
    .map_err(|e| Error::Store(e.to_string()))
}
fn decode(value: &str, workspace: &str, account: &str, mode: &str) -> Result<Cursor> {
    let invalid = || Error::InvalidInput("Invalid User notification cursor".into());
    if value.len() > 4096 {
        return Err(invalid());
    }
    let c: Cursor = serde_json::from_str(value).map_err(|_| invalid())?;
    if c.version != 1
        || c.workspace != workspace
        || c.account != account
        || c.mode != mode
        || c.position < 0
        || c.through.is_some_and(|v| v < c.position)
        || (mode == "older" && c.through.is_some())
    {
        return Err(invalid());
    }
    Ok(c)
}
fn actor(
    api: &WorkspaceApi,
    context: &server_api::ServerRequestContext,
    workspace: &str,
) -> ApiResult<String> {
    validate_workspace_scope(api, workspace)?;
    let headers =
        contract_request_headers(context).map_err(|error| Error::Config(error.message))?;
    if authenticated_ticket_worker_source(&headers, context)?.is_some() {
        return Err(Error::WorkspacePermissionDenied(
            "Personal notifications require an authenticated User, not Worker/Subject".into(),
        )
        .into());
    }
    Ok(context
        .actor
        .as_ref()
        .ok_or_else(|| {
            Error::WorkspacePermissionDenied(
                "Personal notifications require an authenticated User".into(),
            )
        })?
        .account_id
        .clone())
}

fn item(
    conn: &Connection,
    workspace: &str,
    account: &str,
    id: i64,
) -> Result<Option<UserNotification>> {
    let raw: Option<(String, String, Option<String>)> = conn.query_row(
        "SELECT target_json,at,read_at FROM user_notifications WHERE workspace_id=?1 AND account_id=?2 AND id=?3",
        params![workspace,account,id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?;
    let Some((target, at, read_at)) = raw else {
        return Ok(None);
    };
    let target: Target = serde_json::from_str(&target).map_err(|e| Error::Store(e.to_string()))?;
    let target = match target {
        Target::TicketPost {
            ticket_id,
            event_ref,
        } => {
            // User Ticket visibility is active Workspace membership. Closed
            // Tickets are visible, archived/removed posts and missing keys aren't.
            let key: Option<String> = conn.query_row(
                "SELECT k.resource_key FROM typed_tickets t
                 JOIN workspace_resource_keys k ON k.workspace_id=t.workspace_id AND k.resource_kind='ticket' AND k.resource_id=t.ticket_id
                 JOIN typed_ticket_events e ON e.workspace_id=t.workspace_id AND e.ticket_id=t.ticket_id
                 JOIN typed_ticket_event_attributes a ON a.workspace_id=e.workspace_id AND a.ticket_id=e.ticket_id AND a.event_index=e.event_index AND a.key='conversation_author'
                 WHERE t.workspace_id=?1 AND t.ticket_id=?2 AND e.event_ref=?3 AND e.kind='comment' AND e.archived=0",
                params![workspace,ticket_id,event_ref], |r| r.get(0),
            ).optional()?;
            let Some(ticket_ref) = key else {
                return Ok(None);
            };
            UserNotificationTarget::TicketPost {
                ticket_ref,
                event_ref,
            }
        }
    };
    Ok(Some(UserNotification {
        id: id.to_string(),
        at,
        read_at,
        target,
    }))
}

fn page(
    conn: &Connection,
    workspace: &str,
    account: &str,
    query: UserNotificationsQuery,
) -> Result<UserNotificationsResponse> {
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) || (query.cursor.is_some() && query.after.is_some()) {
        return Err(Error::InvalidInput(
            "Notification limit must be 1..=100; cursor and after are exclusive".into(),
        ));
    }
    let watermark: i64 = conn.query_row("SELECT COALESCE(MAX(sequence),0) FROM user_notification_changes WHERE workspace_id=?1 AND account_id=?2", params![workspace,account], |r| r.get(0))?;
    let after = query
        .after
        .as_deref()
        .map(|c| decode(c, workspace, account, "after"))
        .transpose()?;
    let older = query
        .cursor
        .as_deref()
        .map(|c| decode(c, workspace, account, "older"))
        .transpose()?;
    let (sql, position, through) = if let Some(after) = &after {
        (
            "SELECT sequence,notification_id FROM user_notification_changes WHERE workspace_id=?1 AND account_id=?2 AND sequence>?3 AND sequence<=?4 ORDER BY sequence ASC LIMIT ?5",
            after.position,
            after.through.unwrap_or(watermark).min(watermark),
        )
    } else {
        (
            "SELECT id,id FROM user_notifications WHERE workspace_id=?1 AND account_id=?2 AND id<?3 AND ?4>=0 ORDER BY id DESC LIMIT ?5",
            older.map(|c| c.position).unwrap_or(i64::MAX),
            watermark,
        )
    };
    let mut statement = conn.prepare(sql)?;
    let mut rows = statement
        .query_map(
            params![workspace, account, position, through, (limit + 1) as i64],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let last = rows.last().map(|r| r.0);
    let mut items = Vec::new();
    let mut removed_ids = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (_, id) in &rows {
        if !seen.insert(*id) {
            continue;
        }
        match item(conn, workspace, account, *id)? {
            Some(item) => items.push(item),
            None if after.is_some() => removed_ids.push(id.to_string()),
            None => (),
        }
    }
    let next_cursor = if more {
        last.map(|p| {
            cursor(
                workspace,
                account,
                if after.is_some() { "after" } else { "older" },
                p,
                after.as_ref().map(|_| through),
            )
        })
        .transpose()?
    } else {
        None
    };
    let sync_position = if after.is_some() && more {
        last.unwrap_or(through)
    } else {
        through
    };
    Ok(UserNotificationsResponse {
        workspace_id: workspace.into(),
        items,
        removed_ids,
        next_cursor,
        sync_cursor: cursor(workspace, account, "after", sync_position, None)?,
    })
}

pub(super) async fn list(
    api: &WorkspaceApi,
    context: server_api::ServerRequestContext,
    workspace: String,
    query: UserNotificationsQuery,
) -> ApiResult<UserNotificationsResponse> {
    let account = actor(api, &context, &workspace)?;
    let store = api.config_store.clone();
    api.store
        .db_executor()
        .run(move || {
            store.with_conn(|conn| {
                let tx = conn.unchecked_transaction()?;
                crate::store::require_member(&tx, &workspace, &account)?;
                page(&tx, &workspace, &account, query)
            })
        })
        .await
        .map_err(Into::into)
}

pub(super) async fn read(
    api: &WorkspaceApi,
    context: server_api::ServerRequestContext,
    workspace: String,
    id: String,
) -> ApiResult<UserNotification> {
    let account = actor(api, &context, &workspace)?;
    let id: i64 = id
        .parse()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| Error::InvalidInput("Invalid notification id".into()))?;
    let store = api.config_store.clone();
    let changed_account = account.clone();
    let (item, changed) = api.store.db_executor().run(move || store.with_conn(|conn| {
        let tx = rusqlite::Transaction::new_unchecked(conn,rusqlite::TransactionBehavior::Immediate)?;
        crate::store::require_member(&tx,&workspace,&account)?;
        let mut current = item(&tx,&workspace,&account,id)?.ok_or_else(|| Error::InvalidInput("Notification unavailable".into()))?;
        let changed = tx.execute("UPDATE user_notifications SET read_at=?4 WHERE workspace_id=?1 AND account_id=?2 AND id=?3 AND read_at IS NULL",params![workspace,account,id,chrono::Utc::now().to_rfc3339()])? > 0;
        if changed { current = item(&tx,&workspace,&account,id)?.expect("visible within write transaction"); }
        tx.commit()?;
        Ok((current,changed))
    })).await?;
    if changed {
        let _ = api.user_notification_changes.send(changed_account);
    }
    Ok(item)
}

#[cfg(test)]
#[path = "user_notifications_tests.rs"]
mod tests;
