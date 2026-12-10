//! Lightweight Tickets browser contract, separate from authoritative evidence queries.
use crate::{BrowserTicketState, QueryPage};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketBrowseQueryRequest {
    #[cfg_attr(feature = "typescript", ts(type = "TicketParentFilter | null"))]
    pub parent: Option<ticket::TicketParentFilter>,
    pub query: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "typescript", ts(type = "Array<BrowserTicketState>"))]
    pub states: Vec<ticket::TicketState>,
    /// Every supplied active tag ID must match (AND).
    #[serde(default)]
    pub tag_ids: Vec<String>,
    #[cfg_attr(
        feature = "typescript",
        ts(type = "TicketAssignmentPrincipalSnapshot | null")
    )]
    pub assigned_principal: Option<ticket::TicketAssignmentPrincipalSnapshot>,
    #[cfg_attr(
        feature = "typescript",
        ts(type = "TicketAssignmentTrackingStatus | null")
    )]
    pub handling_status: Option<ticket::TicketAssignmentTrackingStatus>,
    /// Exact current closed-case reason; historical reasons do not match this filter.
    #[cfg_attr(feature = "typescript", ts(type = "TicketClosureReason | null"))]
    pub closure_reason: Option<ticket::TicketClosureReason>,
    /// Only updated_desc is supported; defaults to updated_desc.
    pub sort: Option<String>,
    #[schemars(range(min = 0, max = 1000))]
    pub limit: Option<usize>,
    /// Browse-only cursor bound to the Workspace, canonical filters, and sort.
    pub cursor: Option<String>,
    /// Direct numbered lookup, mutually exclusive with cursor. Valid pages beyond
    /// the result set clamp to the last page; an empty result is page 1 of 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1000000))]
    pub page_number: Option<u32>,
}

impl TicketBrowseQueryRequest {
    /// Validate pagination independently of transport so typed callers cannot
    /// bypass the same bounded input contract used by HTTP.
    pub fn validate_pagination(&self) -> Result<(), &'static str> {
        if let Some(page) = self.page_number {
            if !(1..=1_000_000).contains(&page) {
                return Err("Ticket browse page_number must be between 1 and 1000000");
            }
            if self.cursor.is_some() {
                return Err("Ticket browse page_number and cursor are mutually exclusive");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketBrowseStateTotals {
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    pub open: u64,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    pub closed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketBrowsePagination {
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    pub page_number: u64,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    pub page_size: usize,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    pub total_items: u64,
    #[schemars(range(min = 0, max = 9_007_199_254_740_991_u64))]
    #[cfg_attr(feature = "typescript", ts(type = "number"))]
    pub total_pages: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketBrowseQueryItem {
    pub id: String,
    pub resource_key: String,
    pub title: String,
    pub state: BrowserTicketState,
    pub updated_at: Option<String>,
    #[cfg_attr(feature = "typescript", ts(type = "Array<WorkspaceTag>"))]
    pub tags: Vec<ticket::WorkspaceTag>,
    #[cfg_attr(feature = "typescript", ts(type = "TicketClosureJudgment | null"))]
    pub current_closure: Option<ticket::TicketClosureJudgment>,
    #[cfg_attr(
        feature = "typescript",
        ts(type = "Array<TicketAssignmentTrackingProjection>")
    )]
    pub assignment_tracking: Vec<ticket::TicketAssignmentTrackingProjection>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[cfg_attr(feature = "typescript", derive(ts_rs::TS))]
#[serde(deny_unknown_fields)]
pub struct TicketBrowseQueryResponse {
    pub items: Vec<TicketBrowseQueryItem>,
    pub page: QueryPage,
    /// Counts with every browse filter applied except states (and pagination).
    pub state_totals: TicketBrowseStateTotals,
    /// Present only for numbered requests; counts and items share a read snapshot.
    pub pagination: Option<TicketBrowsePagination>,
    pub record_authority: String,
}
