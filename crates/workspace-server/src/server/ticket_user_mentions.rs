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

fn request_account(context: &server_api::ServerRequestContext) -> ApiResult<&str> {
    let headers =
        contract_request_headers(context).map_err(|error| Error::Config(error.message))?;
    if authenticated_ticket_worker_source(&headers, context)?.is_some() {
        return Err(Error::WorkspacePermissionDenied(
            "Personal mentions require an authenticated User, not a Worker or Subject".into(),
        )
        .into());
    }
    let actor = context.actor.as_ref().ok_or_else(|| {
        Error::WorkspacePermissionDenied("Personal mentions require an authenticated User".into())
    })?;
    Ok(&actor.account_id)
}

struct PageWindow {
    workspace: String,
    account: String,
    before: i64,
    limit: usize,
}

impl PageWindow {
    fn new(workspace: String, account: String, query: TicketMentionsQuery) -> Result<Self> {
        let limit = query.limit.unwrap_or(20);
        if !(1..=100).contains(&limit) {
            return Err(Error::InvalidInput(
                "Ticket mention limit must be 1..=100".into(),
            ));
        }
        let before = before(query.cursor.as_deref(), &workspace, &account)?;
        Ok(Self {
            workspace,
            account,
            before,
            limit,
        })
    }

    fn fetch_count(&self) -> i64 {
        (self.limit + 1) as i64
    }

    fn finish(self, mut rows: Vec<(i64, TicketMentionEntry)>) -> Result<TicketMentionsResponse> {
        let has_more = rows.len() > self.limit;
        rows.truncate(self.limit);
        let next_cursor = if has_more {
            rows.last()
                .map(|(sequence, _)| {
                    serde_json::to_string(&Cursor {
                        version: 1,
                        workspace_id: self.workspace.clone(),
                        account_id: self.account.clone(),
                        before: *sequence,
                    })
                })
                .transpose()
                .map_err(|error| Error::Store(error.to_string()))?
        } else {
            None
        };
        Ok(TicketMentionsResponse {
            workspace_id: self.workspace,
            items: rows.into_iter().map(|(_, item)| item).collect(),
            next_cursor,
        })
    }
}

// Only JSON extraction differs between stores. Closed Tickets remain visible;
// archived posts and removed Ticket/key rows do not. Join current post
// attributes, never a retained body preview.
macro_rules! page_sql {
    ($principal_kind:literal, $principal_id:literal, $post_ref:literal) => {
        concat!(
            "SELECT s.sequence,k.resource_key,e.event_ref,e.at
             FROM notification_sources s
             JOIN typed_tickets t ON t.workspace_id=s.workspace_id AND t.ticket_id=s.ticket_id
             JOIN workspace_resource_keys k ON k.workspace_id=t.workspace_id AND k.resource_kind='ticket' AND k.resource_id=t.ticket_id
             JOIN typed_ticket_events e ON e.workspace_id=s.workspace_id AND e.ticket_id=s.ticket_id AND e.event_index=s.event_index
             JOIN typed_ticket_event_attributes a ON a.workspace_id=e.workspace_id AND a.ticket_id=e.ticket_id AND a.event_index=e.event_index AND a.key='conversation_author'
             WHERE s.workspace_id=$1 AND s.role='conversation_user' AND s.kind='comment'
               AND ", $principal_kind, "='user'
               AND ", $principal_id, "=$2
               AND e.event_ref=", $post_ref, "
               AND e.kind='comment' AND NOT e.archived AND s.sequence<$3
             ORDER BY s.sequence DESC LIMIT $4"
        )
    };
}

const SQLITE_PAGE: &str = page_sql!(
    "json_extract(s.facts_json,'$.principal_kind')",
    "json_extract(s.facts_json,'$.principal_id')",
    "json_extract(s.facts_json,'$.conversation.post_ref')"
);

#[cfg(unix)]
const POSTGRES_PAGE: &str = page_sql!(
    "(s.facts_json::jsonb ->> 'principal_kind')",
    "(s.facts_json::jsonb ->> 'principal_id')",
    "(s.facts_json::jsonb #>> '{conversation,post_ref}')"
);

pub(super) async fn read(
    api: &WorkspaceApi,
    context: server_api::ServerRequestContext,
    workspace: String,
    query: TicketMentionsQuery,
) -> ApiResult<TicketMentionsResponse> {
    validate_workspace_scope(api, &workspace)?;
    let window = PageWindow::new(workspace, request_account(&context)?.to_owned(), query)?;
    let store = api.config_store.clone();
    api.store
        .db_executor()
        .run(move || {
            store.with_conn(|conn| {
                // Membership and visibility share the query's read snapshot, including
                // active Workspace/User checks. Saved recipient facts are not authority.
                let tx = conn.unchecked_transaction()?;
                crate::store::require_member(&tx, &window.workspace, &window.account)?;
                let rows = sqlite_rows(&tx, &window)?;
                window.finish(rows)
            })
        })
        .await
        .map_err(Into::into)
}

#[cfg(unix)]
pub(super) async fn read_postgres(
    store: &crate::worker_source::PostgresCatalog,
    context: server_api::ServerRequestContext,
    workspace: String,
    query: TicketMentionsQuery,
) -> std::result::Result<TicketMentionsResponse, server_api::RepositoryApiError> {
    let account = request_account(&context).map_err(ApiError::into_repository_api_error)?;
    let window = PageWindow::new(workspace, account.to_owned(), query)
        .map_err(user_notifications::catalog_error)?;
    let rows = store
        .ticket_mention_rows(
            &window.workspace,
            &window.account,
            window.before,
            window.fetch_count(),
            POSTGRES_PAGE,
        )
        .await
        .map_err(user_notifications::catalog_error)?;
    window
        .finish(rows)
        .map_err(user_notifications::catalog_error)
}

fn sqlite_rows(conn: &Connection, window: &PageWindow) -> Result<Vec<(i64, TicketMentionEntry)>> {
    let mut stmt = conn.prepare(SQLITE_PAGE)?;
    let rows = stmt
        .query_map(
            params![
                window.workspace,
                window.account,
                window.before,
                window.fetch_count()
            ],
            |row| {
                Ok((
                    row.get(0)?,
                    TicketMentionEntry {
                        ticket_ref: row.get(1)?,
                        event_ref: row.get(2)?,
                        at: row.get(3)?,
                    },
                ))
            },
        )?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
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
