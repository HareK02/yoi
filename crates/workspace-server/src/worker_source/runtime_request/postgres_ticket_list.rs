//! Bounded summary projection; no Ticket bodies, relation graph or MR reads.

use serde::Deserialize;
use server_api::{
    QueryPage, RequestActor, TicketListHttpQuery, TicketListItemSummary, TicketListResponse,
};
use ticket::{
    SqliteTicketListCursor, TicketCaseAction, TicketCaseHistoryEntry, TicketLegacyWorkflowSnapshot,
    TicketState, WorkspaceTag, current_ticket_closure,
};

use super::{RECORD_AUTHORITY, require_workspace_access, unavailable};
use crate::{
    Error, Result,
    authority::{make_ticket_summary_cursor, parse_ticket_summary_cursor},
    worker_source::PostgresCatalog,
};

#[derive(Deserialize)]
struct StoredSummary {
    id: String,
    resource_key: Option<String>,
    title: String,
    state: TicketState,
    priority: String,
    updated_at: Option<String>,
    queued_by: Option<String>,
    queued_at: Option<String>,
    tags: Vec<WorkspaceTag>,
    closure_operation_key: Option<String>,
    closure: Option<TicketCaseHistoryEntry>,
    legacy_handoff: Option<TicketLegacyWorkflowSnapshot>,
}

impl StoredSummary {
    fn cursor(&self) -> SqliteTicketListCursor {
        SqliteTicketListCursor {
            state_rank: match self.state {
                TicketState::Open => 0,
                TicketState::Closed => 1,
            },
            updated_at: self.updated_at.clone(),
            ticket_id: self.id.clone(),
        }
    }

    fn into_item(self) -> Result<TicketListItemSummary> {
        let resource_key = self
            .resource_key
            .ok_or_else(|| Error::Store(format!("missing resource key for {}", self.id)))?;
        if self
            .closure
            .as_ref()
            .is_some_and(|entry| matches!(entry.action, TicketCaseAction::Reopen))
        {
            return Err(Error::Store("Closure key names a reopen receipt".into()));
        }
        let current_closure = current_ticket_closure(self.state, self.closure.as_slice());
        Ok(TicketListItemSummary {
            id: self.id,
            resource_key,
            title: self.title,
            state: self.state.into(),
            priority: self.priority,
            updated_at: self.updated_at,
            queued_by: self.queued_by,
            queued_at: self.queued_at,
            tags: self.tags,
            // With no execution overlay, a Ticket case does not imply readiness.
            workspace_action_priority: "background".into(),
            record_source: "postgres_yoi_ticket".into(),
            closure_operation_key: self.closure_operation_key,
            current_closure,
            legacy_handoff: self.legacy_handoff,
        })
    }
}

impl PostgresCatalog {
    pub(crate) async fn list_tickets(
        &self,
        workspace: &str,
        actor: &RequestActor,
        query: TicketListHttpQuery,
    ) -> Result<TicketListResponse> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let limit = query.limit.unwrap_or(30).clamp(1, 100);
                let mut states = query
                    .states
                    .as_deref()
                    .unwrap_or_default()
                    .split(',')
                    .filter(|state| !state.is_empty())
                    .collect::<Vec<_>>();
                states.sort_unstable();
                states.dedup();
                for state in &states {
                    TicketState::parse(state).ok_or_else(|| {
                        Error::InvalidRecordId(format!("unsupported ticket state `{state}`"))
                    })?;
                }
                let fingerprint = format!(
                    "ticket-summary:v2:workspace={workspace}:sort=priority:states={}",
                    states.join(",")
                );
                let after = query
                    .cursor
                    .as_deref()
                    .map(|cursor| parse_ticket_summary_cursor(cursor, &fingerprint))
                    .transpose()?;
                if after.as_ref().is_some_and(|cursor| {
                    !(0..=1).contains(&cursor.state_rank)
                        || cursor.ticket_id.is_empty()
                        || cursor.ticket_id.contains('\0')
                        || cursor
                            .updated_at
                            .as_deref()
                            .is_some_and(|value| value.contains('\0'))
                }) {
                    return Err(Error::InvalidRecordId("cursor is malformed".into()));
                }
                let rows = tx
                    .query(
                        include_str!("postgres_ticket_list.sql"),
                        &[
                            &workspace,
                            &states,
                            &after.as_ref().map(|cursor| cursor.ticket_id.as_str()),
                            &after.as_ref().map(|cursor| cursor.state_rank),
                            &after
                                .as_ref()
                                .and_then(|cursor| cursor.updated_at.as_deref()),
                            &((limit + 1) as i64),
                        ],
                    )
                    .await
                    .map_err(unavailable)?;
                let has_more = rows.len() > limit;
                let summaries = rows
                    .into_iter()
                    .take(limit)
                    .map(|row| {
                        let json: &str = row.try_get(0).map_err(unavailable)?;
                        serde_json::from_str::<StoredSummary>(json).map_err(|_| {
                            Error::Store("invalid PostgreSQL Ticket list summary".into())
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let next_cursor = summaries
                    .last()
                    .filter(|_| has_more)
                    .map(|item| make_ticket_summary_cursor(&fingerprint, item.cursor()));
                let items = summaries
                    .into_iter()
                    .map(StoredSummary::into_item)
                    .collect::<Result<Vec<_>>>()?;
                Ok(TicketListResponse {
                    workspace_id: workspace.into(),
                    limit,
                    page: QueryPage {
                        limit,
                        returned: items.len(),
                        has_more,
                        next_cursor,
                        sort: "priority".into(),
                        source_limit: None,
                        source_truncated: false,
                    },
                    items,
                    invalid_records: Vec::new(),
                    record_authority: RECORD_AUTHORITY.into(),
                })
            })
            .await
    }
}
