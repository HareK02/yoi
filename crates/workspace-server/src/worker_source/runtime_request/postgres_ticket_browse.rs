//! Browser projection over the shared PostgreSQL Ticket authority. Each page
//! and its totals come from a single statement snapshot after authorization.

use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use server_api::{
    BrowserTicketState, QueryPage, RequestActor, TicketBrowsePagination, TicketBrowseQueryItem,
    TicketBrowseQueryRequest, TicketBrowseQueryResponse, TicketBrowseStateTotals,
};
use sha2::{Digest, Sha256};
use ticket::{TicketCaseAction, TicketCaseHistoryEntry, TicketClosureJudgment, WorkspaceTag};
use tokio_postgres::{Row, Transaction, types::ToSql};

use super::{RECORD_AUTHORITY, require_workspace_access, resolve_parent_filter, unavailable};
use crate::{Error, Result, worker_source::PostgresCatalog};

const SORT: &str = "updated_desc";
const MAX_SAFE_COUNT: u64 = 9_007_199_254_740_991;

// The ordering and normalized scope are the same as SQLite browse. Neither
// the page size nor a numbered request's page index is part of the scope.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BrowseCursor {
    scope: String,
    updated_at: Option<String>,
    id: String,
}

impl PostgresCatalog {
    pub(crate) async fn browse_tickets(
        &self,
        workspace: &str,
        actor: &RequestActor,
        mut query: TicketBrowseQueryRequest,
    ) -> Result<TicketBrowseQueryResponse> {
        query
            .validate_pagination()
            .map_err(|message| Error::InvalidInput(message.into()))?;
        if query.sort.as_deref().is_some_and(|sort| sort != SORT) {
            return Err(Error::InvalidInput(
                "Ticket browse supports only updated_desc".into(),
            ));
        }
        query.sort = Some(SORT.into());
        query.states.sort_by_key(|state| state.as_str());
        query.states.dedup();
        query.tag_ids.sort();
        query.tag_ids.dedup();
        if query.tag_ids.len() > 100 || query.tag_ids.iter().any(|id| id.trim().is_empty()) {
            return Err(Error::InvalidInput(
                "Ticket browse requires at most 100 nonblank tag IDs".into(),
            ));
        }
        query.query = query
            .query
            .take()
            .filter(|text| !text.is_empty())
            .map(|text| text.to_lowercase());
        let cursor = query.cursor.take();
        let requested = query.page_number.take();
        let limit = query.limit.take().unwrap_or(50).clamp(1, 100);

        self.pool()
            .transact(async |tx| {
                // Keep the catalog's READ COMMITTED check after lock waits.
                require_workspace_access(tx, workspace, actor).await?;
                resolve_parent_filter(tx, workspace, &mut query.parent).await?;
                let scope = cursor_scope(workspace, &query)?;
                let after = cursor
                    .as_deref()
                    .map(|s| decode_cursor(s, &scope))
                    .transpose()?;

                let open =
                    query.states.is_empty() || query.states.contains(&ticket::TicketState::Open);
                let closed =
                    query.states.is_empty() || query.states.contains(&ticket::TicketState::Closed);
                let page_states = PageStates { open, closed };
                let window = read_window(
                    tx,
                    workspace,
                    &query,
                    page_states,
                    after.as_ref(),
                    limit,
                    requested,
                )
                .await?;
                window.into_response(scope, limit, requested, page_states)
            })
            .await
    }
}

fn cursor_scope(workspace: &str, query: &TicketBrowseQueryRequest) -> Result<String> {
    let input = serde_json::to_vec(&(workspace, query))
        .map_err(|error| Error::InvalidInput(error.to_string()))?;
    let digest = Sha256::digest(input);
    Ok(format!(
        "ticket-browse-v1:{}",
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ))
}

fn decode_cursor(encoded: &str, scope: &str) -> Result<BrowseCursor> {
    let cursor: BrowseCursor = serde_json::from_str(encoded)
        .map_err(|_| Error::InvalidInput("Invalid Ticket browse cursor".into()))?;
    if cursor.scope != scope || cursor.id.is_empty() {
        return Err(Error::InvalidInput(
            "Ticket browse cursor does not match Workspace, filters or sort".into(),
        ));
    }
    if cursor.id.contains('\0')
        || cursor
            .updated_at
            .as_deref()
            .is_some_and(|s| s.contains('\0'))
    {
        return Err(Error::InvalidInput("Invalid Ticket browse cursor".into()));
    }
    Ok(cursor)
}

// Shared predicates precede either mode's totals and page selection. Exact
// closure filtering follows only the currently retained judgment of a closed case.
const FILTERED: &str = r#"
WITH filtered AS NOT MATERIALIZED (
    SELECT t.workspace_id, t.ticket_id, t.workflow_state, t.updated_at, t.title
    FROM typed_tickets t
    WHERE t.workspace_id=$1
      AND (NOT $2::boolean OR NOT EXISTS (
          SELECT 1 FROM typed_ticket_parent_links p
          WHERE p.workspace_id=t.workspace_id AND p.ticket_id=t.ticket_id
            AND p.parent_ticket_id IS NOT NULL))
      AND ($3::text IS NULL OR EXISTS (
          SELECT 1 FROM typed_ticket_parent_links p
          WHERE p.workspace_id=t.workspace_id AND p.ticket_id=t.ticket_id AND p.parent_ticket_id=$3))
      AND NOT EXISTS (
          SELECT 1 FROM unnest($4::text[]) AS wanted(tag_id)
          WHERE NOT EXISTS (
              SELECT 1 FROM typed_ticket_tags l
              JOIN workspace_tags tag ON tag.workspace_id=l.workspace_id AND tag.tag_id=l.tag_id
              WHERE l.workspace_id=t.workspace_id AND l.ticket_id=t.ticket_id
                AND l.tag_id=wanted.tag_id AND NOT tag.deleted))
      AND ($5::text IS NULL OR (t.workflow_state='closed' AND EXISTS (
          SELECT 1 FROM typed_ticket_case_metadata m
          JOIN typed_ticket_case_history h ON h.workspace_id=m.workspace_id
            AND h.ticket_id=m.ticket_id AND h.operation_key=m.closure_operation_key
          WHERE m.workspace_id=t.workspace_id AND m.ticket_id=t.ticket_id
            AND (h.judgment_json::jsonb #> '{action,reason}') = $5::text::jsonb)))
)
"#;

const PAGE_ELIGIBLE: &str = r#"
    ((p.workflow_state='open' AND $6::boolean) OR (p.workflow_state='closed' AND $7::boolean))
    AND ($8::text IS NULL OR CASE WHEN $9::text IS NULL THEN
         p.updated_at IS NULL AND p.ticket_id>$8
       ELSE p.updated_at COLLATE "C"<$9 OR p.updated_at IS NULL
         OR (p.updated_at COLLATE "C"=$9 AND p.ticket_id>$8)
       END)
"#;

// Correlated only over possible display rows. Missing resource keys remain
// distinguishable from tickets that have no tags or current judgment.
const DISPLAY: &str = r#"
    (SELECT json_build_object(
        'resource_key', k.resource_key,
        'tags', COALESCE((SELECT json_agg(json_build_object(
                    'workspace_id', tag.workspace_id, 'id', tag.tag_id, 'name', tag.name,
                    'last_operation_key', tag.last_operation_key, 'deleted', false) ORDER BY tag.tag_id)
                FROM typed_ticket_tags l
                JOIN workspace_tags tag ON tag.workspace_id=l.workspace_id AND tag.tag_id=l.tag_id
                WHERE l.workspace_id=p.workspace_id AND l.ticket_id=p.ticket_id AND NOT tag.deleted), '[]'::json),
        'judgment', h.judgment_json)::text
     FROM workspace_resource_keys k
     LEFT JOIN typed_ticket_case_metadata m ON m.workspace_id=k.workspace_id
       AND m.ticket_id=p.ticket_id AND p.workflow_state='closed'
     LEFT JOIN typed_ticket_case_history h ON h.workspace_id=m.workspace_id
       AND h.ticket_id=m.ticket_id AND h.operation_key=m.closure_operation_key
     WHERE k.workspace_id=p.workspace_id AND k.resource_kind='ticket' AND k.resource_id=p.ticket_id)
"#;

#[derive(Clone, Copy)]
struct PageStates {
    open: bool,
    closed: bool,
}

impl PageStates {
    fn count(self, totals: &TicketBrowseStateTotals) -> u64 {
        (if self.open { totals.open } else { 0 }) + (if self.closed { totals.closed } else { 0 })
    }
}

async fn read_window(
    tx: &Transaction<'_>,
    workspace: &str,
    query: &TicketBrowseQueryRequest,
    states: PageStates,
    after: Option<&BrowseCursor>,
    limit: usize,
    requested: Option<u32>,
) -> Result<Window> {
    // PG TEXT cannot contain a NUL; these literal filters cannot match any row.
    if query.query.as_deref().is_some_and(|s| s.contains('\0'))
        || query.tag_ids.iter().any(|id| id.contains('\0'))
        || matches!(query.closure_reason.as_ref(), Some(ticket::TicketClosureReason::Other(s)) if s.contains('\0'))
    {
        return Ok(Window::default());
    }
    let (roots, parent) = match &query.parent {
        None => (false, None),
        Some(ticket::TicketParentFilter::None {}) => (true, None),
        Some(ticket::TicketParentFilter::Parent { ticket }) => (false, Some(ticket.as_str())),
    };
    let reason = query
        .closure_reason
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| Error::InvalidInput(error.to_string()))?;
    let id = after.map(|cursor| cursor.id.as_str());
    let time = after.and_then(|cursor| cursor.updated_at.as_deref());
    let params: [&(dyn ToSql + Sync); 9] = [
        &workspace,
        &roots,
        &parent,
        &query.tag_ids,
        &reason,
        &states.open,
        &states.closed,
        &id,
        &time,
    ];
    match &query.query {
        None => sql_window(tx, params, limit, requested).await,
        Some(needle) => search_window(tx, &params, needle, limit, requested).await,
    }
}

async fn sql_window(
    tx: &Transaction<'_>,
    params: [&(dyn ToSql + Sync); 9],
    limit: usize,
    requested: Option<u32>,
) -> Result<Window> {
    let sql = format!(
        r#"{FILTERED}, counts AS (
        SELECT count(*) FILTER (WHERE workflow_state='open') AS open_count,
               count(*) FILTER (WHERE workflow_state='closed') AS closed_count
        FROM filtered
    ), page_offset AS (
        SELECT CASE WHEN $11::bigint IS NULL THEN 0 ELSE
            LEAST($11-1, GREATEST(0, ((CASE WHEN $6 THEN open_count ELSE 0 END)
                + (CASE WHEN $7 THEN closed_count ELSE 0 END) - 1) / $10::bigint)) * $10 END AS n
        FROM counts
    ), page_rows AS MATERIALIZED (
        SELECT p.* FROM filtered p WHERE {PAGE_ELIGIBLE}
        ORDER BY p.updated_at COLLATE "C" DESC NULLS LAST, p.ticket_id
        LIMIT ($10::bigint+1) OFFSET (SELECT n FROM page_offset)
    )
    SELECT p.ticket_id, p.workflow_state, p.updated_at, p.title, {DISPLAY},
           c.open_count, c.closed_count
    FROM counts c LEFT JOIN page_rows p ON true
    ORDER BY p.updated_at COLLATE "C" DESC NULLS LAST, p.ticket_id
    "#
    );
    let sql_limit = limit as i64;
    let sql_page = requested.map(i64::from);
    let mut params = params.to_vec();
    params.extend([&sql_limit as &(dyn ToSql + Sync), &sql_page]);
    let rows = tx.query(&sql, &params).await.map_err(unavailable)?;
    let first = rows
        .first()
        .ok_or_else(|| Error::Store("Missing Ticket browse totals".into()))?;
    let count = |column| {
        let n: i64 = first.try_get(column).map_err(unavailable)?;
        u64::try_from(n).map_err(|_| Error::Store("Negative Ticket browse count".into()))
    };
    let totals = TicketBrowseStateTotals {
        open: count(5usize)?,
        closed: count(6usize)?,
    };
    let mut items = Vec::with_capacity(limit);
    let has_more = rows.len() > limit;
    for row in rows.iter().take(limit) {
        if let Some(id) = row.try_get::<_, Option<String>>(0).map_err(unavailable)? {
            items.push(RawItem::from_row(row, id)?);
        }
    }
    Ok(Window {
        totals,
        items,
        has_more,
    })
}

async fn search_window(
    tx: &Transaction<'_>,
    params: &[&(dyn ToSql + Sync)],
    needle: &str,
    limit: usize,
    requested: Option<u32>,
) -> Result<Window> {
    // Rust's Unicode lowercase (including contextual mappings) is the browse
    // contract. Stream individual searchable fields, not an aggregated thread.
    // Projection facts for potential page rows ride the same snapshot; never
    // reload the chosen IDs in a later READ COMMITTED statement.
    let sql = format!(
        r#"{FILTERED}
        SELECT p.ticket_id, p.workflow_state, p.updated_at, field.text,
            CASE WHEN field.header AND page.eligible THEN {DISPLAY} END,
            field.header, page.eligible
        FROM filtered p
        CROSS JOIN LATERAL (SELECT ({PAGE_ELIGIBLE}) IS TRUE AS eligible) page
        CROSS JOIN LATERAL (
            SELECT true AS header, p.title AS text
            UNION ALL
            SELECT false, e.body FROM typed_ticket_events e
            WHERE e.workspace_id=p.workspace_id AND e.ticket_id=p.ticket_id
              AND NOT e.archived AND e.event_index>=-1
            UNION ALL
            SELECT false, CASE json_typeof(h.judgment_json::json #> '{{action,reason}}')
                WHEN 'object' THEN 'other ' || (h.judgment_json::json #>> '{{action,reason,other}}')
                ELSE h.judgment_json::json #>> '{{action,reason}}' END
            FROM typed_ticket_case_history h
            WHERE h.workspace_id=p.workspace_id AND h.ticket_id=p.ticket_id
        ) field
        ORDER BY p.updated_at COLLATE "C" DESC NULLS LAST, p.ticket_id, field.header DESC
    "#
    );
    let rows = tx
        .query_raw(&sql, params.iter().copied())
        .await
        .map_err(unavailable)?;
    let mut rows = std::pin::pin!(rows);
    let mut scan = SearchWindow::new(limit, requested);
    let mut current: Option<SearchCandidate> = None;
    while let Some(row) = rows.try_next().await.map_err(unavailable)? {
        if row.try_get(5).map_err(unavailable)? {
            if let Some(candidate) = current.take() {
                scan.record(candidate);
            }
            let item = RawItem::from_row(&row, row.try_get(0).map_err(unavailable)?)?;
            current = Some(SearchCandidate {
                matches: literal_match(&item.title, needle),
                eligible: row.try_get(6).map_err(unavailable)?,
                item,
            });
        } else if let Some(candidate) = &mut current
            && !candidate.matches
            && let Some(text) = row.try_get::<_, Option<&str>>(3).map_err(unavailable)?
        {
            candidate.matches = literal_match(text, needle);
        }
    }
    if let Some(candidate) = current {
        scan.record(candidate);
    }
    Ok(scan.finish())
}

fn literal_match(haystack: &str, lowercase_needle: &str) -> bool {
    haystack.to_lowercase().contains(lowercase_needle)
}

struct SearchCandidate {
    item: RawItem,
    matches: bool,
    eligible: bool,
}

struct SearchWindow {
    window: Window,
    eligible_matches: u64,
    requested_offset: u64,
    limit: u64,
}

impl SearchWindow {
    fn new(limit: usize, requested: Option<u32>) -> Self {
        let limit = limit as u64;
        Self {
            window: Window::default(),
            eligible_matches: 0,
            requested_offset: u64::from(requested.unwrap_or(1) - 1) * limit,
            limit,
        }
    }

    fn record(&mut self, candidate: SearchCandidate) {
        if !candidate.matches {
            return;
        }
        match candidate.item.state {
            BrowserTicketState::Open => self.window.totals.open += 1,
            BrowserTicketState::Closed => self.window.totals.closed += 1,
        }
        if !candidate.eligible {
            return;
        }
        let index = self.eligible_matches;
        self.eligible_matches += 1;
        // Until reaching the requested page, retain only the last nonempty
        // page in case the request has to clamp there. Once reached, freeze it.
        if index < self.requested_offset + self.limit {
            if index % self.limit == 0 {
                self.window.items.clear();
            }
            self.window.items.push(candidate.item);
        }
    }

    fn finish(mut self) -> Window {
        self.window.has_more = self.eligible_matches > self.requested_offset + self.limit;
        self.window
    }
}

struct RawItem {
    id: String,
    state: BrowserTicketState,
    updated_at: Option<String>,
    title: String,
    display: Option<String>,
}

impl RawItem {
    fn from_row(row: &Row, id: String) -> Result<Self> {
        let state = match row.try_get::<_, &str>(1).map_err(unavailable)? {
            "open" => BrowserTicketState::Open,
            "closed" => BrowserTicketState::Closed,
            _ => return Err(Error::Store("Invalid Ticket browse case state".into())),
        };
        Ok(Self {
            id,
            state,
            updated_at: row.try_get(2).map_err(unavailable)?,
            title: row.try_get(3).map_err(unavailable)?,
            display: row.try_get(4).map_err(unavailable)?,
        })
    }

    fn into_item(self) -> Result<TicketBrowseQueryItem> {
        #[derive(Deserialize)]
        struct Display {
            resource_key: String,
            tags: Vec<WorkspaceTag>,
            judgment: Option<String>,
        }
        let display = self
            .display
            .ok_or_else(|| Error::Store(format!("missing resource key for {}", self.id)))?;
        let display: Display = serde_json::from_str(&display)
            .map_err(|_| Error::Store("Invalid stored Ticket browse projection".into()))?;
        let current_closure = display
            .judgment
            .as_deref()
            .map(current_closure)
            .transpose()?;
        Ok(TicketBrowseQueryItem {
            id: self.id,
            resource_key: display.resource_key,
            title: self.title,
            state: self.state,
            updated_at: self.updated_at,
            tags: display.tags,
            current_closure,
        })
    }
}

fn current_closure(json: &str) -> Result<TicketClosureJudgment> {
    let entry: TicketCaseHistoryEntry = serde_json::from_str(json)
        .map_err(|_| Error::Store("Invalid stored Ticket case judgment".into()))?;
    let reason = match entry.action {
        TicketCaseAction::Close { reason } | TicketCaseAction::CorrectClosure { reason } => reason,
        TicketCaseAction::Reopen => {
            return Err(Error::Store("Closure key names a reopen receipt".into()));
        }
    };
    Ok(TicketClosureJudgment {
        operation_key: entry.operation_key,
        reason,
        explanation: entry.explanation,
        references: entry.references,
        author: entry.author,
        at: entry.at,
    })
}

#[derive(Default)]
struct Window {
    totals: TicketBrowseStateTotals,
    items: Vec<RawItem>,
    has_more: bool,
}

impl Window {
    fn into_response(
        self,
        scope: String,
        limit: usize,
        requested: Option<u32>,
        states: PageStates,
    ) -> Result<TicketBrowseQueryResponse> {
        if self
            .totals
            .open
            .checked_add(self.totals.closed)
            .is_none_or(|n| n > MAX_SAFE_COUNT)
        {
            return Err(Error::Store(
                "Ticket browse count exceeds JSON safe-integer range".into(),
            ));
        }
        let pagination = requested.map(|requested| {
            let total_items = states.count(&self.totals);
            let total_pages = total_items.div_ceil(limit as u64).max(1);
            TicketBrowsePagination {
                page_number: u64::from(requested).min(total_pages),
                page_size: limit,
                total_items,
                total_pages,
            }
        });
        let items = self
            .items
            .into_iter()
            .map(RawItem::into_item)
            .collect::<Result<Vec<_>>>()?;
        let next_cursor = if self.has_more && pagination.is_none() {
            items
                .last()
                .map(|item| {
                    serde_json::to_string(&BrowseCursor {
                        scope,
                        updated_at: item.updated_at.clone(),
                        id: item.id.clone(),
                    })
                })
                .transpose()
                .map_err(|error| Error::Store(error.to_string()))?
        } else {
            None
        };
        Ok(TicketBrowseQueryResponse {
            page: QueryPage {
                limit,
                returned: items.len(),
                has_more: self.has_more,
                next_cursor,
                sort: SORT.into(),
                source_limit: None,
                source_truncated: false,
            },
            items,
            state_totals: self.totals,
            pagination,
            record_authority: RECORD_AUTHORITY.into(),
        })
    }
}
