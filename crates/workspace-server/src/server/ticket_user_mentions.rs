//! Personal mention projection over immutable notification sources. Reading this
//! feed never acknowledges human attention or creates a work obligation.
use super::*;
use rusqlite::{Connection, params};
use server_api::{TicketMentionEntry, TicketMentionsQuery, TicketMentionsResponse};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u8,
    workspace_id: String,
    account_id: String,
    before: i64,
}

fn before(cursor: Option<&str>, workspace: &str, account: &str) -> Result<i64> {
    let Some(value) = cursor else {
        return Ok(i64::MAX);
    };
    let invalid = || Error::InvalidInput("Invalid ticket mention cursor".into());
    if value.len() > 4096 {
        return Err(invalid());
    }
    let cursor: Cursor = serde_json::from_str(value).map_err(|_| invalid())?;
    if cursor.version != 1
        || cursor.workspace_id != workspace
        || cursor.account_id != account
        || cursor.before <= 0
    {
        return Err(invalid());
    }
    Ok(cursor.before)
}

pub(super) async fn read(
    api: &WorkspaceApi,
    context: server_api::ServerRequestContext,
    workspace: String,
    query: TicketMentionsQuery,
) -> ApiResult<TicketMentionsResponse> {
    validate_workspace_scope(api, &workspace)?;
    let headers =
        contract_request_headers(&context).map_err(|error| Error::Config(error.message))?;
    if authenticated_ticket_worker_source(&headers, &context)?.is_some() {
        return Err(Error::WorkspacePermissionDenied(
            "Personal mentions require an authenticated User, not a Worker or Subject".into(),
        )
        .into());
    }
    let actor = context.actor.ok_or_else(|| {
        Error::WorkspacePermissionDenied("Personal mentions require an authenticated User".into())
    })?;
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(Error::InvalidInput("Ticket mention limit must be 1..=100".into()).into());
    }
    let before = before(query.cursor.as_deref(), &workspace, &actor.account_id)?;
    let store = api.config_store.clone();
    api.store
        .db_executor()
        .run(move || {
            store.with_conn(|conn| {
                // Membership and visibility share the query's read snapshot, including
                // active Workspace/User checks. Saved recipient facts are not authority.
                let tx = conn.unchecked_transaction()?;
                crate::store::require_member(&tx, &workspace, &actor.account_id)?;
                page(&tx, &workspace, &actor.account_id, before, limit)
            })
        })
        .await
        .map_err(Into::into)
}

fn page(
    conn: &Connection,
    workspace: &str,
    account: &str,
    before: i64,
    limit: usize,
) -> Result<TicketMentionsResponse> {
    // Closed Tickets remain visible. Archived posts and removed Ticket/key rows do
    // not. Current post attributes are joined, never a retained body preview.
    let mut stmt = conn.prepare(
        "SELECT s.sequence,k.resource_key,e.event_ref,e.at
         FROM notification_sources s
         JOIN typed_tickets t ON t.workspace_id=s.workspace_id AND t.ticket_id=s.ticket_id
         JOIN workspace_resource_keys k ON k.workspace_id=t.workspace_id AND k.resource_kind='ticket' AND k.resource_id=t.ticket_id
         JOIN typed_ticket_events e ON e.workspace_id=s.workspace_id AND e.ticket_id=s.ticket_id AND e.event_index=s.event_index
         JOIN typed_ticket_event_attributes a ON a.workspace_id=e.workspace_id AND a.ticket_id=e.ticket_id AND a.event_index=e.event_index AND a.key='conversation_author'
         WHERE s.workspace_id=?1 AND s.role='conversation_user' AND s.kind='comment'
           AND json_extract(s.facts_json,'$.principal_kind')='user'
           AND json_extract(s.facts_json,'$.principal_id')=?2
           AND e.event_ref=json_extract(s.facts_json,'$.conversation.post_ref')
           AND e.kind='comment' AND e.archived=0 AND s.sequence<?3
         ORDER BY s.sequence DESC LIMIT ?4"
    )?;
    let mut rows = stmt
        .query_map(
            params![workspace, account, before, (limit + 1) as i64],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    TicketMentionEntry {
                        ticket_ref: row.get(1)?,
                        event_ref: row.get(2)?,
                        at: row.get(3)?,
                    },
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next_cursor = if has_more {
        rows.last()
            .map(|(sequence, _)| {
                serde_json::to_string(&Cursor {
                    version: 1,
                    workspace_id: workspace.into(),
                    account_id: account.into(),
                    before: *sequence,
                })
            })
            .transpose()
            .map_err(|error| Error::Store(error.to_string()))?
    } else {
        None
    };
    Ok(TicketMentionsResponse {
        workspace_id: workspace.into(),
        items: rows.into_iter().map(|(_, item)| item).collect(),
        next_cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_is_workspace_and_account_bound_and_bounded() {
        let cursor = serde_json::to_string(&Cursor {
            version: 1,
            workspace_id: "W".into(),
            account_id: "A".into(),
            before: 7,
        })
        .unwrap();
        assert_eq!(before(Some(&cursor), "W", "A").unwrap(), 7);
        assert!(before(Some(&cursor), "other", "A").is_err());
        assert!(before(Some(&cursor), "W", "other").is_err());
        assert!(before(Some(&"x".repeat(4097)), "W", "A").is_err());
        assert!(before(Some("{}"), "W", "A").is_err());
        assert_eq!(before(None, "W", "A").unwrap(), i64::MAX);
    }
}
