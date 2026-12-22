//! Cursor and target visibility projection shared by both catalog stores.
use super::Target;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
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
pub(crate) const ITEM: &str = "SELECT target_json,at,read_at FROM user_notifications WHERE workspace_id=$1 AND account_id=$2 AND id=$3";
pub(crate) const TICKET_POST: &str = "SELECT k.resource_key FROM typed_tickets t
                 JOIN workspace_resource_keys k ON k.workspace_id=t.workspace_id AND k.resource_kind='ticket' AND k.resource_id=t.ticket_id
                 JOIN typed_ticket_events e ON e.workspace_id=t.workspace_id AND e.ticket_id=t.ticket_id
                 JOIN typed_ticket_event_attributes a ON a.workspace_id=e.workspace_id AND a.ticket_id=e.ticket_id AND a.event_index=e.event_index AND a.key='conversation_author'
                 WHERE t.workspace_id=$1 AND t.ticket_id=$2 AND e.event_ref=$3 AND e.kind='comment' AND NOT e.archived";
pub(crate) const WATERMARK: &str = "SELECT COALESCE(MAX(sequence),0) FROM user_notification_changes WHERE workspace_id=$1 AND account_id=$2";
pub(crate) const AFTER: &str = "SELECT sequence,notification_id FROM user_notification_changes WHERE workspace_id=$1 AND account_id=$2 AND sequence>$3 AND sequence<=$4 ORDER BY sequence ASC LIMIT $5";
pub(crate) const OLDER: &str = "SELECT id,id FROM user_notifications WHERE workspace_id=$1 AND account_id=$2 AND id<$3 AND CAST($4 AS BIGINT)>=0 ORDER BY id DESC LIMIT $5";
pub(crate) const MARK_READ: &str = "UPDATE user_notifications SET read_at=$4 WHERE workspace_id=$1 AND account_id=$2 AND id=$3 AND read_at IS NULL";

pub(crate) fn notification_id(value: &str) -> Result<i64> {
    value
        .parse()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| Error::InvalidInput("Invalid notification id".into()))
}

pub(crate) fn notification_unavailable() -> Error {
    Error::InvalidInput("Notification unavailable".into())
}

pub(crate) struct StoredItem {
    pub(crate) target: Target,
    at: String,
    read_at: Option<String>,
}

impl StoredItem {
    pub(crate) fn new(target: String, at: String, read_at: Option<String>) -> Result<Self> {
        let target = serde_json::from_str(&target)
            .map_err(|_| Error::Store("Invalid personal notification target".into()))?;
        Ok(Self {
            target,
            at,
            read_at,
        })
    }

    pub(crate) fn project(self, id: i64, ticket_ref: Option<String>) -> Option<UserNotification> {
        let target = match self.target {
            Target::TicketPost { event_ref, .. } => UserNotificationTarget::TicketPost {
                ticket_ref: ticket_ref?,
                event_ref,
            },
        };
        Some(UserNotification {
            id: id.to_string(),
            at: self.at,
            read_at: self.read_at,
            target,
        })
    }
}

pub(crate) struct PageWindow<'a> {
    workspace: &'a str,
    account: &'a str,
    after: bool,
    limit: usize,
    pub(crate) position: i64,
    pub(crate) through: i64,
}

impl<'a> PageWindow<'a> {
    pub(crate) fn new(
        workspace: &'a str,
        account: &'a str,
        query: UserNotificationsQuery,
        watermark: i64,
    ) -> Result<Self> {
        let limit = query.limit.unwrap_or(20);
        if !(1..=100).contains(&limit) || (query.cursor.is_some() && query.after.is_some()) {
            return Err(Error::InvalidInput(
                "Notification limit must be 1..=100; cursor and after are exclusive".into(),
            ));
        }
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
        let (position, through) = match &after {
            Some(after) => (
                after.position,
                after.through.unwrap_or(watermark).min(watermark),
            ),
            None => (older.map(|c| c.position).unwrap_or(i64::MAX), watermark),
        };
        Ok(Self {
            workspace,
            account,
            after: after.is_some(),
            limit,
            position,
            through,
        })
    }

    pub(crate) fn sql(&self) -> &str {
        if self.after { AFTER } else { OLDER }
    }
    pub(crate) fn fetch_count(&self) -> i64 {
        (self.limit + 1) as i64
    }

    pub(crate) fn batch(self, mut rows: Vec<(i64, i64)>) -> PageBatch<'a> {
        let more = rows.len() > self.limit;
        rows.truncate(self.limit);
        let last = rows.last().map(|r| r.0);
        let mut seen = std::collections::HashSet::new();
        let ids = rows
            .into_iter()
            .map(|(_, id)| id)
            .filter(|id| seen.insert(*id))
            .collect();
        PageBatch {
            window: self,
            more,
            last,
            ids,
            items: Vec::new(),
            removed_ids: Vec::new(),
        }
    }
}

pub(crate) struct PageBatch<'a> {
    window: PageWindow<'a>,
    more: bool,
    last: Option<i64>,
    pub(crate) ids: Vec<i64>,
    items: Vec<UserNotification>,
    removed_ids: Vec<String>,
}

impl PageBatch<'_> {
    pub(crate) fn observe(&mut self, id: i64, item: Option<UserNotification>) {
        match item {
            Some(item) => self.items.push(item),
            None if self.window.after => self.removed_ids.push(id.to_string()),
            None => (),
        }
    }

    pub(crate) fn finish(self) -> Result<UserNotificationsResponse> {
        let PageWindow {
            workspace,
            account,
            through,
            after,
            ..
        } = self.window;
        let next_cursor = if self.more {
            self.last
                .map(|p| {
                    cursor(
                        workspace,
                        account,
                        if after { "after" } else { "older" },
                        p,
                        after.then_some(through),
                    )
                })
                .transpose()?
        } else {
            None
        };
        let sync_position = if after && self.more {
            self.last.unwrap_or(through)
        } else {
            through
        };
        Ok(UserNotificationsResponse {
            workspace_id: workspace.into(),
            items: self.items,
            removed_ids: self.removed_ids,
            next_cursor,
            sync_cursor: cursor(workspace, account, "after", sync_position, None)?,
        })
    }
}

#[cfg(test)]
mod tests;
