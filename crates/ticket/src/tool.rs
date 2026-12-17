//! LLM tool implementations for typed Ticket backend operations.
//!
//! These tools are intentionally owned by the `ticket` crate so Worker features can
//! install Ticket behavior without reimplementing domain/backend logic or
//! granting generic filesystem write authority. Publication/read access is not mutation
//! authorization: the scoped Workspace backend authenticates and fences each operation.
//! Case judgment, classification, and conversation are independent; none attests
//! MR approval or Worker execution. After stale or unknown outcomes, reread authority;
//! exact retries retain the full original input and key rather than silently rekeying.

use std::sync::Arc;

use agen::tool::{Tool, ToolDefinition, ToolError, ToolMeta, ToolOutput};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    MarkdownText, NewTicket, NewTicketEvent, NewTicketRelation, Result as TicketResult, Ticket,
    TicketBackend, TicketBodyReplacement, TicketDoctorDiagnostic, TicketDoctorReport,
    TicketDoctorSeverity, TicketError, TicketEventKind, TicketIdOrSlug, TicketIntakeSummary,
    TicketListState, TicketMarkReady, TicketRef, TicketRelation, TicketRelationKind,
    TicketRelationView, TicketState, TicketStateChange, TicketSummary, default_author,
};

const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_LIST_LIMIT: usize = 100;
const LIST_TITLE_MAX_CHARS: usize = 96;
const LIST_HINT_MAX_CHARS: usize = 80;
const DEFAULT_EVENT_LIMIT: usize = 20;
const MAX_EVENT_LIMIT: usize = 100;
const DEFAULT_ARTIFACT_LIMIT: usize = 50;
const MAX_ARTIFACT_LIMIT: usize = 200;
const DEFAULT_BODY_MAX_BYTES: usize = 16 * 1024;
const MAX_BODY_MAX_BYTES: usize = 64 * 1024;
const DEFAULT_DIAGNOSTIC_LIMIT: usize = 100;
const MAX_DIAGNOSTIC_LIMIT: usize = 500;

pub const TICKET_BASE_TOOL_NAMES: [&str; 13] = [
    "TicketCreate",
    "TicketEditItem",
    "TicketEditPost",
    "QueryTicket",
    "ShowTicket",
    "TicketComment",
    "TicketPlan",
    "TicketImplementationReport",
    "TicketMarkReady",
    "TicketQueue",
    "TicketCaseUpdate",
    "TicketDependencyCheck",
    "TicketDoctor",
];

pub const TICKET_BASE_READ_ONLY_TOOL_NAMES: [&str; 4] = [
    "QueryTicket",
    "ShowTicket",
    "TicketDependencyCheck",
    "TicketDoctor",
];

pub const TICKET_ORCHESTRATION_TOOL_NAMES: [&str; 3] = [
    "TicketRelationRecord",
    "TicketRelationRemove",
    "TicketRelationQuery",
];

pub const TICKET_ORCHESTRATION_READ_ONLY_TOOL_NAMES: [&str; 1] = ["TicketRelationQuery"];

pub const TICKET_TOOL_NAMES: [&str; 17] = [
    "TicketCreate",
    "TicketEditItem",
    "TicketEditPost",
    "QueryTicket",
    "ShowTicket",
    "TicketComment",
    "TicketPlan",
    "TicketImplementationReport",
    "TicketMarkReady",
    "TicketIntakeReady",
    "TicketQueue",
    "TicketCaseUpdate",
    "TicketDependencyCheck",
    "TicketDoctor",
    "TicketRelationRecord",
    "TicketRelationRemove",
    "TicketRelationQuery",
];

pub const TICKET_READ_ONLY_TOOL_NAMES: [&str; 5] = [
    "QueryTicket",
    "ShowTicket",
    "TicketDependencyCheck",
    "TicketDoctor",
    "TicketRelationQuery",
];

pub const TICKET_MUTATING_TOOL_NAMES: [&str; 12] = [
    "TicketCreate",
    "TicketEditItem",
    "TicketEditPost",
    "TicketComment",
    "TicketPlan",
    "TicketImplementationReport",
    "TicketMarkReady",
    "TicketIntakeReady",
    "TicketQueue",
    "TicketCaseUpdate",
    "TicketRelationRecord",
    "TicketRelationRemove",
];

const CREATE_DESCRIPTION: &str = "Create a Ticket through the configured typed Ticket backend. \
`title` is required, `body` is Markdown, and the backend assigns the id.";
const EDIT_ITEM_DESCRIPTION: &str = "Edit a Ticket item through the configured typed Ticket backend. \
This updates the current item title and/or initial comment body without adding a discussion entry. Intended for \
User/Companion authoring surfaces, not Orchestrator implementation control.";
const EDIT_POST_DESCRIPTION: &str = "Edit an initial or own discussion comment by stable event_ref and exact expected_body. \
Discussion comments require the authenticated original author; initial requirements retain separate authoring permissions. \
Preserves original author and time and records edit metadata without adding a discussion entry. \
System events and case judgments cannot be edited. The Workspace backend supplies the authenticated editor.";
const LIST_DESCRIPTION: &str = "Query Tickets from the configured typed Ticket backend as a bounded \
overview. Workspace-backed Workers replace this definition with the richer authoritative \
text/event/evidence/relation/parent/time/attention query.";
const SHOW_DESCRIPTION: &str = "Read one Ticket by id or exact query. Use view=summary for status/CAS without prose or history; detail (default) for canonical initial_post and bounded recent discussion; history with event_cursor for older thread pages; post with an observed event_ref for the exact full post. Never use truncated bodies for edit CAS or guess event identities. Workspace-backed Workers retain the same views with authoritative delegation and MR evidence.";
const COMMENT_DESCRIPTION: &str = "Append an ordinary Ticket comment for discussion, requests or continuation. Only explicit stable User/Subject mentions select recipients; @text and reply_to do not. Use an observed post event_ref for optional reply context. Mentions or replies require operation_key; never generate a new key after an unknown outcome. Body-only input without a key establishes neither Subject identity nor an exact-replay receipt. The Host authenticates the conversation author. Mentions immediately add conversation members, not work obligations or permissions. With a key, retain the complete input for exact replay of the original post receipt, even after edits. A receipt does not attest delivery, processing or completion.";
const PLAN_DESCRIPTION: &str = "Append a typed Ticket plan event. `body` is Markdown.";
const IMPLEMENTATION_REPORT_DESCRIPTION: &str =
    "Append a typed Ticket implementation_report event. `body` is Markdown.";
const MARK_READY_DESCRIPTION: &str = "Mark an open Ticket ready for routing through the typed Ticket backend. \
Targets are optional; provided targets are validated against the Workspace catalog without Git resolution. \
Records one typed state_changed event and leaves the case open. `reason` is optional.";
const INTAKE_READY_DESCRIPTION: &str = "Record a bounded intake summary and mark an open Ticket ready for routing. \
The backend applies the same optional catalog targets validation as TicketMarkReady and commits the summary, \
state_changed event, effective targets, and routing readiness update atomically.";
const QUEUE_DESCRIPTION: &str = "Retired legacy queue admission. New requests use TicketComment with ordinary conversation mentions/replies. Existing queued input and history remain retained; this operation rejects without creating new work.";
const CASE_UPDATE_DESCRIPTION: &str = "Close, reopen or correct a Ticket closure judgment with typed reasons and content/state/observed-closure-key CAS. Exact input replay does not duplicate history. No Repository/MR prerequisite. Other reasons must be nonblank, NUL-free and at most 1024 UTF-8 bytes. Reopening never revives released work identities.";
const RELATION_RECORD_DESCRIPTION: &str = "Record a forward typed Ticket-to-Ticket relation as durable \
project-level metadata. Supported kinds are depends_on, blocks, related, supersedes, and duplicate_of; \
inverse views are derived, not stored.";
const RELATION_REMOVE_DESCRIPTION: &str = "Remove one exact forward typed Ticket relation identified by \
source Ticket, relation kind, and target Ticket. Use this to correct obsolete or erroneous project-level \
relation metadata; derived inverse views update automatically.";
const RELATION_QUERY_DESCRIPTION: &str = "Query durable typed Ticket relation metadata. When a Ticket \
is provided, both outgoing records owned by it and incoming forward records that target it are returned.";
const DOCTOR_DESCRIPTION: &str = "Run typed Ticket backend consistency checks and return bounded \
diagnostics through the typed backend without shelling out to external commands.";
const DEPENDENCY_CHECK_DESCRIPTION: &str = "Return read-only Ticket dependency diagnostics. Legacy queue eligibility is always false with a retirement reason and no queue candidates; this read does not create requests or transition the Ticket.";

fn base_tool_description(name: &str) -> &'static str {
    match name {
        "TicketCreate" => CREATE_DESCRIPTION,
        "TicketEditItem" => EDIT_ITEM_DESCRIPTION,
        "TicketEditPost" => EDIT_POST_DESCRIPTION,
        "QueryTicket" => LIST_DESCRIPTION,
        "ShowTicket" => SHOW_DESCRIPTION,
        "TicketComment" => COMMENT_DESCRIPTION,
        "TicketPlan" => PLAN_DESCRIPTION,
        "TicketImplementationReport" => IMPLEMENTATION_REPORT_DESCRIPTION,
        "TicketMarkReady" => MARK_READY_DESCRIPTION,
        "TicketIntakeReady" => INTAKE_READY_DESCRIPTION,
        "TicketQueue" => QUEUE_DESCRIPTION,
        "TicketCaseUpdate" => CASE_UPDATE_DESCRIPTION,
        "TicketRelationRecord" => RELATION_RECORD_DESCRIPTION,
        "TicketRelationRemove" => RELATION_REMOVE_DESCRIPTION,
        "TicketRelationQuery" => RELATION_QUERY_DESCRIPTION,
        "TicketDependencyCheck" => DEPENDENCY_CHECK_DESCRIPTION,
        "TicketDoctor" => DOCTOR_DESCRIPTION,
        _ => "Ticket backend tool.",
    }
}

/// Build the model-visible Ticket tool description for a configured Ticket backend.
///
/// `record_language` is the durable Ticket record/tool-body language, distinct from
/// worker response language and Memory language. Keeping this on the tool
/// surface ensures every Ticket-capable Worker sees the policy without hidden context
/// injection or role-launch-only prose.
pub fn ticket_tool_description(name: &str, record_language: Option<&str>) -> String {
    let mut description = base_tool_description(name).to_string();
    if let Some(language) = record_language.filter(|language| !language.trim().is_empty()) {
        description.push_str("\n\nTicket record language: ");
        description.push_str(language.trim());
        description.push_str(". Use this language for durable Ticket record and Ticket tool body text, including Ticket item bodies, thread comments/plans/decisions/implementation reports, reviews, resolutions, and intake summaries. This policy is distinct from worker.language for normal prose and memory.language for Memory. Preserve protocol literals, file paths, commands, logs, identifiers, and quoted external text when translation would reduce fidelity.");
    }
    description
}

/// Backend object used by the LLM-facing Ticket tools.
///
/// Tool execution is intentionally parameterized by this wrapper rather than by
/// `TicketBackend` so Worker hosts can supply an API-backed implementation
/// without changing the model-visible tool surface.
#[derive(Clone)]
pub struct TicketToolBackend {
    backend: Arc<dyn TicketBackend + Send + Sync>,
    record_language: Option<String>,
}

impl TicketToolBackend {
    pub fn new<B>(backend: B) -> Self
    where
        B: TicketBackend + Send + Sync + 'static,
    {
        Self {
            backend: Arc::new(backend),
            record_language: None,
        }
    }

    pub fn with_record_language(mut self, language: Option<&str>) -> Self {
        self.record_language = language
            .map(str::trim)
            .filter(|language| !language.is_empty())
            .map(str::to_string);
        self
    }

    pub fn record_language(&self) -> Option<&str> {
        self.record_language.as_deref()
    }
}

impl From<crate::SqliteTicketBackend> for TicketToolBackend {
    fn from(backend: crate::SqliteTicketBackend) -> Self {
        let record_language = backend.record_language().map(str::to_string);
        Self::new(backend).with_record_language(record_language.as_deref())
    }
}

impl TicketBackend for TicketToolBackend {
    fn get_ticket_parent(&self, id: TicketIdOrSlug) -> TicketResult<crate::TicketParentLink> {
        self.backend.get_ticket_parent(id)
    }
    fn set_ticket_parent(
        &self,
        id: TicketIdOrSlug,
        request: crate::TicketParentSetRequest,
    ) -> TicketResult<crate::TicketParentLink> {
        self.backend.set_ticket_parent(id, request)
    }
    fn query_ticket_children(
        &self,
        id: TicketIdOrSlug,
        request: crate::TicketChildrenRequest,
    ) -> TicketResult<crate::TicketChildrenPage> {
        self.backend.query_ticket_children(id, request)
    }
    fn edit_post_with_snapshots(
        &self,
        id: TicketIdOrSlug,
        edit: crate::TicketPostEdit,
    ) -> TicketResult<(Ticket, Ticket)> {
        self.backend.edit_post_with_snapshots(id, edit)
    }

    fn list_workspace_tags(
        &self,
        request: crate::TagListRequest,
    ) -> TicketResult<Vec<crate::WorkspaceTag>> {
        self.backend.list_workspace_tags(request)
    }

    fn mutate_workspace_tag(
        &self,
        request: crate::WorkspaceTagMutation,
    ) -> TicketResult<crate::WorkspaceTag> {
        self.backend.mutate_workspace_tag(request)
    }

    fn set_ticket_tags(
        &self,
        id: TicketIdOrSlug,
        request: crate::TicketTagSetRequest,
    ) -> TicketResult<Vec<crate::WorkspaceTag>> {
        self.backend.set_ticket_tags(id, request)
    }

    fn default_intake_ready_state_change_body(&self, from: &str) -> String {
        self.backend.default_intake_ready_state_change_body(from)
    }

    fn list(&self, filter: crate::TicketListQuery) -> TicketResult<Vec<TicketSummary>> {
        self.backend.list(filter)
    }

    fn show(&self, id: TicketIdOrSlug) -> TicketResult<Ticket> {
        self.backend.show(id)
    }

    fn create(&self, input: NewTicket) -> TicketResult<TicketRef> {
        self.backend.create(input)
    }

    fn create_with_snapshot(&self, input: NewTicket) -> TicketResult<(TicketRef, Ticket)> {
        self.backend.create_with_snapshot(input)
    }

    fn edit_item(&self, id: TicketIdOrSlug, edit: crate::TicketItemEdit) -> TicketResult<Ticket> {
        self.backend.edit_item(id, edit)
    }

    fn edit_item_with_snapshots(
        &self,
        id: TicketIdOrSlug,
        edit: crate::TicketItemEdit,
    ) -> TicketResult<(Ticket, Ticket)> {
        self.backend.edit_item_with_snapshots(id, edit)
    }

    fn dependency_check(&self, id: TicketIdOrSlug) -> TicketResult<crate::TicketDependencyCheck> {
        self.backend.dependency_check(id)
    }

    fn conversation_comment(
        &self,
        id: TicketIdOrSlug,
        comment: crate::TicketConversationComment,
    ) -> TicketResult<crate::TicketConversationCommentReceipt> {
        self.backend.conversation_comment(id, comment)
    }

    fn add_event(&self, id: TicketIdOrSlug, event: NewTicketEvent) -> TicketResult<()> {
        self.backend.add_event(id, event)
    }

    fn add_state_changed(&self, id: TicketIdOrSlug, change: TicketStateChange) -> TicketResult<()> {
        self.backend.add_state_changed(id, change)
    }

    fn add_intake_summary(
        &self,
        id: TicketIdOrSlug,
        summary: TicketIntakeSummary,
    ) -> TicketResult<()> {
        self.backend.add_intake_summary(id, summary)
    }

    fn update_case(&self, ticket: &str, request: crate::TicketCaseUpdate) -> TicketResult<Ticket> {
        self.backend.update_case(ticket, request)
    }

    fn mark_ready(&self, id: TicketIdOrSlug, request: TicketMarkReady) -> TicketResult<Ticket> {
        self.backend.mark_ready(id, request)
    }

    fn queue_ready(
        &self,
        id: TicketIdOrSlug,
        queued_by: &str,
    ) -> TicketResult<crate::TicketQueueOutcome> {
        self.backend.queue_ready(id, queued_by)
    }

    fn add_ticket_relation(
        &self,
        id: TicketIdOrSlug,
        relation: NewTicketRelation,
    ) -> TicketResult<TicketRelation> {
        self.backend.add_ticket_relation(id, relation)
    }

    fn remove_ticket_relation(
        &self,
        id: TicketIdOrSlug,
        kind: TicketRelationKind,
        target: TicketIdOrSlug,
    ) -> TicketResult<TicketRelation> {
        self.backend.remove_ticket_relation(id, kind, target)
    }

    fn query_ticket_relations(
        &self,
        ticket: Option<TicketIdOrSlug>,
        kind: Option<TicketRelationKind>,
    ) -> TicketResult<Vec<TicketRelation>> {
        self.backend.query_ticket_relations(ticket, kind)
    }

    fn relation_view(&self, id: TicketIdOrSlug) -> TicketResult<TicketRelationView> {
        self.backend.relation_view(id)
    }

    fn doctor(&self) -> TicketResult<TicketDoctorReport> {
        self.backend.doctor()
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketCreateParams {
    /// Ticket title. Must not be empty.
    title: String,
    /// Markdown body for item.md. If omitted, a small default body is used.
    #[serde(default)]
    body: Option<String>,
    /// Optional readiness frontmatter value.
    #[serde(default)]
    readiness: Option<String>,
    /// Optional risk flag frontmatter values.
    #[serde(default)]
    risk_flags: Vec<String>,
    /// Optional state frontmatter value. Defaults to `open`.
    #[serde(default)]
    state: Option<TicketStateParam>,
    /// Optional queued_at frontmatter value.
    #[serde(default)]
    queued_at: Option<String>,
    /// Ordered implementation targets. Selectors may be omitted while planning.
    #[serde(default)]
    targets: Vec<crate::TicketTarget>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketEditItemParams {
    /// Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    ticket: String,
    /// Optional replacement title.
    #[serde(default)]
    title: Option<String>,
    /// Optional replacement Markdown body. This replaces the entire item body.
    #[serde(default)]
    body: Option<String>,
    /// Exact body substring to replace. Must be provided with `new_string`; omitted for whole-body edits.
    #[serde(default)]
    old_string: Option<String>,
    /// Replacement text for `old_string`. Must be provided with `old_string`.
    #[serde(default)]
    new_string: Option<String>,
    /// Replace every occurrence of `old_string`; by default exactly one occurrence is required.
    #[serde(default)]
    replace_all: bool,
    /// Optional ordered targets replacement or clear operation.
    #[serde(default)]
    targets: Option<crate::TicketTargetsEdit>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TicketEditPostParams {
    /// Ticket reference. Prefer T-*; canonical internal ids remain accepted.
    ticket: String,
    /// Persisted post identity returned by ShowTicket, not a display ordinal.
    event_ref: String,
    /// Exact observed Markdown body. A stale or truncated body cannot authorize an edit.
    expected_body: String,
    /// Replacement Markdown body.
    body: String,
}

#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum TicketStateParam {
    Open,
    Closed,
}

impl TicketStateParam {
    fn into_state(self) -> TicketState {
        match self {
            Self::Open => TicketState::Open,
            Self::Closed => TicketState::Closed,
        }
    }
    fn into_list_state(self) -> TicketListState {
        match self {
            Self::Open => TicketListState::Open,
            Self::Closed => TicketListState::Closed,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum QueryTicketStateParam {
    Active,
    Open,
    Closed,
    All,
}

impl QueryTicketStateParam {
    fn as_list_state(self) -> Option<TicketListState> {
        match self {
            Self::Open => Some(TicketListState::Open),
            Self::Closed => Some(TicketListState::Closed),
            Self::Active | Self::All => None,
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct QueryTicketParams {
    /// State filter. Defaults to active Tickets (open cases). Use `all` to include closed Tickets.
    #[serde(default)]
    state: Option<QueryTicketStateParam>,
    /// Explicit workflow-state filter list. Cannot be combined with `state`.
    #[serde(default)]
    states: Option<Vec<TicketStateParam>>,
    /// Maximum number of summaries to return. Defaults to 50, max 100.
    #[serde(default)]
    limit: Option<usize>,
}

impl QueryTicketParams {
    fn into_query(self) -> Result<(crate::TicketListQuery, String, Option<usize>), TicketError> {
        let query = if let Some(states) = self.states {
            if self.state.is_some() {
                return Err(TicketError::Conflict(
                    "QueryTicket accepts either `state` or `states`, not both".to_string(),
                ));
            }
            if states.is_empty() {
                return Err(TicketError::Conflict(
                    "QueryTicket `states` must include at least one workflow state".to_string(),
                ));
            }
            crate::TicketListQuery::states(states.into_iter().map(|state| state.into_list_state()))
        } else {
            match self.state.unwrap_or(QueryTicketStateParam::Active) {
                QueryTicketStateParam::Active => crate::TicketListQuery::active(),
                QueryTicketStateParam::All => crate::TicketListQuery::all(),
                state => crate::TicketListQuery::state(
                    state
                        .as_list_state()
                        .expect("workflow state list param maps to QueryTicketState"),
                ),
            }
        };
        let label = query.state_filter_label();
        Ok((query, label, self.limit))
    }
}

/// Model-facing read modes shared by generic Ticket and Workspace Tool/WIP reads.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ShowTicketView {
    Summary,
    #[default]
    Detail,
    History,
    Post,
}

impl ShowTicketView {
    pub fn validate(
        self,
        event_cursor: Option<&str>,
        event_ref: Option<&str>,
    ) -> Result<(), String> {
        if (self == Self::Post) != event_ref.is_some()
            || event_ref.is_some_and(|value| value.trim().is_empty())
        {
            return Err(
                "event_ref is required only for view=post; use an observed identity".into(),
            );
        }
        if event_cursor.is_some() && !matches!(self, Self::Detail | Self::History) {
            return Err("event_cursor is only valid for detail/history".into());
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ShowTicketParams {
    /// summary omits prose/history; detail is the default; history returns only a thread page; post returns an exact full post up to 1 MiB (larger posts fail, never truncate).
    #[serde(default)]
    view: ShowTicketView,
    /// Opaque continuation from event_page. Valid for detail/history only.
    #[serde(default)]
    event_cursor: Option<String>,
    /// Exact observed post identity. Required only for view=post.
    #[serde(default)]
    event_ref: Option<String>,
    /// Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility. Exactly one of `id` or `query` must be provided.
    #[serde(default)]
    id: Option<String>,
    /// Exact ticket id query. Exactly one of `id` or `query` must be provided.
    #[serde(default)]
    query: Option<String>,
    /// Maximum number of most-recent thread events to return. Defaults to 20, max 100.
    #[serde(default)]
    event_limit: Option<usize>,
    /// Maximum number of artifact metadata entries to return. Defaults to 50, max 200.
    #[serde(default)]
    artifact_limit: Option<usize>,
    /// Maximum bytes for each Markdown body field before adding a truncation marker. Defaults to 16 KiB, max 64 KiB.
    #[serde(default)]
    body_max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TicketCommentParams {
    /// Ticket reference. Prefer T-*.
    ticket: String,
    /// Full original Markdown body, preserved in the creation receipt after edits.
    body: String,
    /// Optional exact-replay key; required for mentions or replies. Never generate one after an unknown outcome.
    #[serde(default)]
    operation_key: Option<String>,
    /// Stable User account or Subject identities, not names or Worker identities.
    #[serde(default)]
    mentions: Vec<crate::TicketConversationPrincipal>,
    /// Observed event_ref of a real comment post in this Ticket, including the initial post.
    #[serde(default)]
    reply_to: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketThreadEventParams {
    /// Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    ticket: String,
    /// Markdown event body.
    body: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketMarkReadyParams {
    /// Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    ticket: String,
    /// Optional reason attached to the state_changed event.
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketIntakeReadyParams {
    /// Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    ticket: String,
    /// Concise bounded intake summary appended before the ready transition.
    intake_summary: String,
    /// Optional reason attached to the state_changed event.
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketQueueParams {
    /// Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    ticket: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TicketCaseUpdateParams {
    /// Ticket reference. Prefer T-*.
    ticket: String,
    expected_content_digest: String,
    expected_state: TicketState,
    /// Explicit null means no closure has been observed. Omission is rejected.
    #[serde(deserialize_with = "crate::deserialize_case_closure_observation")]
    #[schemars(required)]
    expected_closure_operation_key: Option<String>,
    operation_key: String,
    action: crate::TicketCaseAction,
    explanation: String,
    #[serde(default)]
    references: Vec<crate::TicketReference>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketDependencyCheckParams {
    /// Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    ticket: String,
}

#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum TicketRelationKindParam {
    DependsOn,
    Blocks,
    Related,
    Supersedes,
    DuplicateOf,
}

impl TicketRelationKindParam {
    fn into_kind(self) -> TicketRelationKind {
        match self {
            Self::DependsOn => TicketRelationKind::DependsOn,
            Self::Blocks => TicketRelationKind::Blocks,
            Self::Related => TicketRelationKind::Related,
            Self::Supersedes => TicketRelationKind::Supersedes,
            Self::DuplicateOf => TicketRelationKind::DuplicateOf,
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketRelationRecordParams {
    /// Ticket id that owns the forward relation.
    ticket: String,
    /// Forward relation kind: depends_on, blocks, related, supersedes, or duplicate_of.
    kind: TicketRelationKindParam,
    /// Target Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    target: String,
    /// Optional bounded rationale/note.
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketRelationRemoveParams {
    /// Ticket id that owns the forward relation.
    ticket: String,
    /// Forward relation kind to remove.
    kind: TicketRelationKindParam,
    /// Target Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    target: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketRelationQueryParams {
    /// Optional Ticket id to query. Includes outgoing and incoming forward records for that id.
    #[serde(default)]
    ticket: Option<String>,
    /// Optional forward relation kind filter.
    #[serde(default)]
    kind: Option<TicketRelationKindParam>,
    /// Maximum records to return. Defaults to 100, max 200.
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Serialize)]
struct TicketRelationQueryOutput {
    count: usize,
    returned: usize,
    truncated: bool,
    relations: Vec<Value>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TicketDoctorParams {
    /// Maximum diagnostics to return. Defaults to 100, max 500.
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Serialize)]
struct TicketRefOutput {
    id: String,
    state: String,
}

#[derive(Debug, Serialize)]
struct QueryTicketOutput {
    state_filter: String,
    count: usize,
    returned: usize,
    truncated: bool,
    limit: usize,
    tickets: Vec<QueryTicketTicketOutput>,
}

#[derive(Debug, Serialize)]
struct QueryTicketTicketOutput {
    id: String,
    title: String,
    state: String,
    updated_at: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hints: Vec<String>,
}

#[derive(Debug, Serialize)]
struct TicketDoctorOutput {
    ok: bool,
    error_count: usize,
    diagnostic_count: usize,
    returned: usize,
    truncated: bool,
    diagnostics: Vec<Value>,
}

#[derive(Clone)]
struct TicketCreateTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketEditItemTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketEditPostTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct QueryTicketTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct ShowTicketTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketCommentTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketPlanTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketImplementationReportTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketMarkReadyTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketIntakeReadyTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketQueueTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketCaseUpdateTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketRelationRecordTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketRelationRemoveTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketRelationQueryTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketDoctorTool {
    backend: TicketToolBackend,
}

#[derive(Clone)]
struct TicketDependencyCheckTool {
    backend: TicketToolBackend,
}

#[async_trait]
impl Tool for TicketCreateTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketCreateParams = parse_input("TicketCreate", input_json)?;
        execute_ticket_create(&self.backend, params, _ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_create(
    backend: &TicketToolBackend,
    params: TicketCreateParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let created = create_ticket(backend, params)?;
    Ok(command_result(
        format!("Created ticket {}", created.id),
        json!(TicketRefOutput {
            id: created.id,
            state: "open".to_string(),
        }),
    ))
}

fn create_ticket(
    backend: &TicketToolBackend,
    params: TicketCreateParams,
) -> Result<TicketRef, ToolError> {
    if params
        .state
        .is_some_and(|state| !matches!(state.into_state(), TicketState::Open))
    {
        return Err(backend_error(
            "TicketCreate",
            TicketError::InvalidWorkflowTransition {
                from: "creation".to_owned(),
                to: params
                    .state
                    .expect("checked non-open state")
                    .into_state()
                    .as_str()
                    .to_owned(),
            },
        ));
    }
    let mut input = NewTicket::new(params.title);
    if let Some(body) = params.body {
        input.body = MarkdownText::new(body);
    }
    input.author = None;
    input.readiness = params.readiness;
    input.risk_flags = params.risk_flags;
    input.workflow_state = params.state.map(TicketStateParam::into_state);
    input.queued_by = None;
    input.queued_at = params.queued_at;
    input.targets = params.targets;

    backend
        .create(input)
        .map_err(|error| backend_error("TicketCreate", error))
}

#[async_trait]
impl Tool for TicketEditItemTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketEditItemParams = parse_input("TicketEditItem", input_json)?;
        execute_ticket_edit_item(&self.backend, params, _ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_edit_item(
    backend: &TicketToolBackend,
    params: TicketEditItemParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let body_replacement = match (params.old_string, params.new_string) {
        (Some(old_string), Some(new_string)) => Some(TicketBodyReplacement {
            old_string,
            new_string,
            replace_all: params.replace_all,
        }),
        (None, None) => None,
        _ => {
            return Err(backend_error(
                "TicketEditItem",
                TicketError::Conflict(
                    "old_string and new_string must be provided together".to_string(),
                ),
            ));
        }
    };
    let edit = crate::TicketItemEdit {
        title: params.title,
        body: params.body.map(MarkdownText::new),
        body_replacement,
        targets: params.targets,
        author: None,
    };
    let ticket = backend
        .edit_item(TicketIdOrSlug::from(params.ticket), edit)
        .map_err(|error| backend_error("TicketEditItem", error))?;
    Ok(command_result(
        format!("Edited ticket {}", ticket.meta.id),
        ticket_json(
            &ticket,
            DEFAULT_EVENT_LIMIT,
            DEFAULT_ARTIFACT_LIMIT,
            16 * 1024,
        ),
    ))
}

#[async_trait]
impl Tool for TicketEditPostTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketEditPostParams = parse_input("TicketEditPost", input_json)?;
        execute_ticket_edit_post(&self.backend, params, _ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_edit_post(
    backend: &TicketToolBackend,
    params: TicketEditPostParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let ticket = backend
        .edit_post(
            TicketIdOrSlug::from(params.ticket),
            crate::TicketPostEdit {
                event_ref: params.event_ref,
                expected_body: MarkdownText::new(params.expected_body),
                body: MarkdownText::new(params.body),
                author: default_author(),
            },
        )
        .map_err(|error| backend_error("TicketEditPost", error))?;
    Ok(command_result(
        format!("Edited Ticket post in {}", ticket.meta.id),
        ticket_json(
            &ticket,
            DEFAULT_EVENT_LIMIT,
            DEFAULT_ARTIFACT_LIMIT,
            DEFAULT_BODY_MAX_BYTES,
        ),
    ))
}

#[async_trait]
impl Tool for QueryTicketTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: QueryTicketParams = parse_input("QueryTicket", input_json)?;
        execute_query_ticket(&self.backend, params, _ctx).map(TicketCommandResult::into_tool_output)
    }
}

fn execute_query_ticket(
    backend: &TicketToolBackend,
    params: QueryTicketParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let (filter, state_filter, params_limit) = params
        .into_query()
        .map_err(|error| backend_error("QueryTicket", error))?;
    let limit = bounded(params_limit, DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT);
    let tickets = backend
        .list(filter)
        .map_err(|error| backend_error("QueryTicket", error))?;
    let count = tickets.len();
    let returned_tickets: Vec<_> = tickets
        .into_iter()
        .take(limit)
        .map(ticket_summary_json)
        .collect();
    let output = QueryTicketOutput {
        state_filter: state_filter.to_string(),
        count,
        returned: returned_tickets.len(),
        truncated: count > returned_tickets.len(),
        limit,
        tickets: returned_tickets,
    };
    Ok(command_result(
        format!(
            "Listed {} ticket(s) for state {state_filter}{}",
            output.returned,
            if output.truncated { " (truncated)" } else { "" }
        ),
        output,
    ))
}

#[async_trait]
impl Tool for ShowTicketTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: ShowTicketParams = parse_input("ShowTicket", input_json)?;
        execute_show_ticket(&self.backend, params, _ctx).map(TicketCommandResult::into_tool_output)
    }
}

fn execute_show_ticket(
    backend: &TicketToolBackend,
    params: ShowTicketParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    params
        .view
        .validate(params.event_cursor.as_deref(), params.event_ref.as_deref())
        .map_err(ToolError::InvalidArgument)?;
    let query = id_or_query(params.id, params.query)?;
    let event_limit = bounded(params.event_limit, DEFAULT_EVENT_LIMIT, MAX_EVENT_LIMIT);
    let artifact_limit = bounded(
        params.artifact_limit,
        DEFAULT_ARTIFACT_LIMIT,
        MAX_ARTIFACT_LIMIT,
    );
    let body_max_bytes = bounded(
        params.body_max_bytes,
        DEFAULT_BODY_MAX_BYTES,
        MAX_BODY_MAX_BYTES,
    );
    let ticket = backend
        .show(query)
        .map_err(|error| backend_error("ShowTicket", error))?;
    let summary = format!(
        "Ticket {} state {}",
        ticket.meta.id,
        ticket.meta.workflow_state.as_str()
    );
    let value = match params.view {
        ShowTicketView::Summary => ticket_status_json(&ticket),
        ShowTicketView::Post => {
            let event = ticket
                .events
                .iter()
                .find(|event| Some(event.event_ref.as_str()) == params.event_ref.as_deref())
                .ok_or_else(|| {
                    ToolError::InvalidArgument(
                        "Observed post identity not found in this Ticket".into(),
                    )
                })?;
            // Match the Workspace full-post route: never silently truncate CAS input.
            if event.body.as_str().len() > 1024 * 1024 {
                return Err(ToolError::ExecutionFailed(
                        "Exact post exceeds the 1 MiB full-read limit; do not edit from a truncated preview".into(),
                    ));
            }
            json!({"ticket": ticket.meta.id, "post": ticket_event_json(event, usize::MAX)})
        }
        ShowTicketView::Detail | ShowTicketView::History => {
            let (events, page) = ticket_event_page(
                &ticket,
                params.event_cursor.as_deref(),
                event_limit,
                body_max_bytes,
            )?;
            if params.view == ShowTicketView::History {
                json!({"ticket": ticket.meta.id, "thread": events, "event_page": page})
            } else {
                let mut detail = ticket_json(&ticket, event_limit, artifact_limit, body_max_bytes);
                detail["events"] = events;
                detail["event_page"] = page;
                detail
            }
        }
    };
    Ok(command_result(summary, value))
}

fn execute_ticket_comment(
    backend: &TicketToolBackend,
    params: TicketCommentParams,
) -> Result<TicketCommandResult, ToolError> {
    let Some(operation_key) = params.operation_key else {
        if !params.mentions.is_empty() || params.reply_to.is_some() {
            return Err(ToolError::InvalidArgument(
                "TicketComment mentions or reply_to require an explicit operation_key; retain the same key and full input after an unknown outcome".into(),
            ));
        }
        return execute_ticket_thread_event(
            backend,
            "TicketComment",
            TicketEventKind::Comment,
            TicketThreadEventParams {
                ticket: params.ticket,
                body: params.body,
            },
        );
    };
    let receipt = backend
        .conversation_comment(
            TicketIdOrSlug::Query(params.ticket.clone()),
            crate::TicketConversationComment {
                operation_key,
                body: params.body.into(),
                mentions: params.mentions,
                reply_to: params.reply_to,
                author: None,
            },
        )
        .map_err(|error| backend_error("TicketComment", error))?;
    Ok(command_result(
        format!(
            "Recorded comment {} on ticket {}",
            receipt.event_ref, params.ticket
        ),
        json!({"ticket": params.ticket, "receipt": receipt}),
    ))
}

fn execute_ticket_thread_event(
    backend: &TicketToolBackend,
    tool_name: &str,
    kind: TicketEventKind,
    params: TicketThreadEventParams,
) -> Result<TicketCommandResult, ToolError> {
    let role = kind.as_str().to_string();
    backend
        .add_event(
            TicketIdOrSlug::Query(params.ticket.clone()),
            NewTicketEvent::new(kind, params.body),
        )
        .map_err(|error| backend_error(tool_name, error))?;
    Ok(command_result(
        format!("Appended {role} event to ticket {}", params.ticket),
        json!({ "ticket": params.ticket, "event": role, "ok": true }),
    ))
}

#[async_trait]
impl Tool for TicketCommentTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        execute_ticket_comment(&self.backend, parse_input("TicketComment", input_json)?)
            .map(TicketCommandResult::into_tool_output)
    }
}

macro_rules! impl_ticket_thread_event_tool {
    ($tool:ty, $name:literal, $kind:expr) => {
        #[async_trait]
        impl Tool for $tool {
            async fn execute(
                &self,
                input_json: &str,
                _ctx: agen::tool::ToolExecutionContext,
            ) -> Result<ToolOutput, ToolError> {
                execute_ticket_thread_event(
                    &self.backend,
                    $name,
                    $kind,
                    parse_input($name, input_json)?,
                )
                .map(TicketCommandResult::into_tool_output)
            }
        }
    };
}

impl_ticket_thread_event_tool!(TicketPlanTool, "TicketPlan", TicketEventKind::Plan);
impl_ticket_thread_event_tool!(
    TicketImplementationReportTool,
    "TicketImplementationReport",
    TicketEventKind::ImplementationReport
);

#[async_trait]
impl Tool for TicketMarkReadyTool {
    async fn execute(
        &self,
        input_json: &str,
        ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketMarkReadyParams = parse_input("TicketMarkReady", input_json)?;
        execute_ticket_mark_ready(&self.backend, params, ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_mark_ready(
    backend: &TicketToolBackend,
    params: TicketMarkReadyParams,
    ctx: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let ticket = backend
        .mark_ready(
            TicketIdOrSlug::Query(params.ticket.clone()),
            TicketMarkReady {
                operation_key: format!("ticket-mark-ready:{}", ctx.call_id),
                reason: params.reason,
                author: None,
                intake_summary: None,
            },
        )
        .map_err(|error| backend_error("TicketMarkReady", error))?;
    Ok(command_result(
        format!("Marked ticket {} routing readiness ready", params.ticket),
        json!({
            "ticket": ticket.meta.id,
            "state": ticket.meta.workflow_state.as_str(),
            "targets": ticket.meta.targets,
            "ok": true
        }),
    ))
}

#[async_trait]
impl Tool for TicketIntakeReadyTool {
    async fn execute(
        &self,
        input_json: &str,
        ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketIntakeReadyParams = parse_input("TicketIntakeReady", input_json)?;
        execute_ticket_intake_ready(&self.backend, params, ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_intake_ready(
    backend: &TicketToolBackend,
    params: TicketIntakeReadyParams,
    ctx: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let ticket = backend
        .mark_ready(
            TicketIdOrSlug::Query(params.ticket.clone()),
            TicketMarkReady {
                operation_key: format!("ticket-intake-ready:{}", ctx.call_id),
                reason: params.reason,
                author: None,
                intake_summary: Some(TicketIntakeSummary::new(params.intake_summary)),
            },
        )
        .map_err(|error| backend_error("TicketIntakeReady", error))?;
    Ok(command_result(
        format!(
            "Marked ticket {} routing readiness ready after intake",
            params.ticket
        ),
        json!({
            "ticket": ticket.meta.id,
            "state": ticket.meta.workflow_state.as_str(),
            "targets": ticket.meta.targets,
            "ok": true
        }),
    ))
}

#[async_trait]
impl Tool for TicketQueueTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketQueueParams = parse_input("TicketQueue", input_json)?;
        execute_ticket_queue(&self.backend, params, _ctx).map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_queue(
    backend: &TicketToolBackend,
    params: TicketQueueParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let queued_by = default_author();
    let mut outcome = backend
        .queue_ready(TicketIdOrSlug::Query(params.ticket.clone()), &queued_by)
        .map_err(|error| backend_error("TicketQueue", error))?;
    outcome.requested_ticket =
        model_ticket_reference(backend, &outcome.requested_ticket, "TicketQueue")?;
    outcome.queued_tickets = outcome
        .queued_tickets
        .into_iter()
        .map(|ticket| model_ticket_reference(backend, &ticket, "TicketQueue"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(command_result(
        format!(
            "Queued {} ticket(s) for Orchestrator",
            outcome.queued_tickets.len()
        ),
        json!({
            "ticket": outcome.requested_ticket,
            "queued_tickets": outcome.queued_tickets,
            "state": "queued",
            "queued_by": queued_by,
            "ok": true
        }),
    ))
}

#[async_trait]
impl Tool for TicketCaseUpdateTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketCaseUpdateParams = parse_input("TicketCaseUpdate", input_json)?;
        execute_ticket_case_update(&self.backend, params, _ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_case_update(
    backend: &TicketToolBackend,
    params: TicketCaseUpdateParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let record = backend
        .update_case(
            &params.ticket,
            crate::TicketCaseUpdate {
                expected_content_digest: params.expected_content_digest,
                expected_state: params.expected_state,
                expected_closure_operation_key: params.expected_closure_operation_key,
                operation_key: params.operation_key,
                action: params.action,
                explanation: params.explanation,
                references: params.references,
                author: None,
            },
        )
        .map_err(|error| backend_error("TicketCaseUpdate", error))?;
    let reference = model_ticket_reference(backend, &params.ticket, "TicketCaseUpdate")?;
    Ok(command_result(
        format!(
            "Updated Ticket {} case to {}",
            reference, record.meta.workflow_state
        ),
        json!({
            "ticket": reference, "state": record.meta.workflow_state, "closure_operation_key": record.closure_operation_key, "current_closure": record.current_closure.as_ref().map(|j| json!({"operation_key": j.operation_key, "reason": j.reason, "author": j.author, "explanation": truncate_text(&j.explanation, DEFAULT_BODY_MAX_BYTES)})), "ok": true
        }),
    ))
}

#[async_trait]
impl Tool for TicketRelationRecordTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketRelationRecordParams = parse_input("TicketRelationRecord", input_json)?;
        execute_ticket_relation_record(&self.backend, params, _ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_relation_record(
    backend: &TicketToolBackend,
    params: TicketRelationRecordParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let relation = NewTicketRelation {
        kind: params.kind.into_kind(),
        target: params.target.clone(),
        note: params.note,
        author: None,
    };
    let output = backend
        .add_ticket_relation(TicketIdOrSlug::Id(params.ticket.clone()), relation)
        .map_err(|error| backend_error("TicketRelationRecord", error))?;
    Ok(command_result(
        format!(
            "Recorded ticket relation {} {} {}",
            output.ticket_id, output.kind, output.target
        ),
        ticket_relation_json(&output),
    ))
}

#[async_trait]
impl Tool for TicketRelationRemoveTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketRelationRemoveParams = parse_input("TicketRelationRemove", input_json)?;
        execute_ticket_relation_remove(&self.backend, params, _ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_relation_remove(
    backend: &TicketToolBackend,
    params: TicketRelationRemoveParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let output = backend
        .remove_ticket_relation(
            TicketIdOrSlug::Id(params.ticket),
            params.kind.into_kind(),
            TicketIdOrSlug::Id(params.target),
        )
        .map_err(|error| backend_error("TicketRelationRemove", error))?;
    Ok(command_result(
        format!(
            "Removed ticket relation {} {} {}",
            output.ticket_id, output.kind, output.target
        ),
        ticket_relation_json(&output),
    ))
}

#[async_trait]
impl Tool for TicketRelationQueryTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketRelationQueryParams = parse_input("TicketRelationQuery", input_json)?;
        execute_ticket_relation_query(&self.backend, params, _ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_relation_query(
    backend: &TicketToolBackend,
    params: TicketRelationQueryParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let limit = bounded(params.limit, DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT);
    let ticket = params.ticket.clone().map(TicketIdOrSlug::Id);
    let kind = params.kind.map(TicketRelationKindParam::into_kind);
    let relations = backend
        .query_ticket_relations(ticket, kind)
        .map_err(|error| backend_error("TicketRelationQuery", error))?;
    let count = relations.len();
    let truncated = count > limit;
    let returned_relations = relations
        .into_iter()
        .take(limit)
        .map(|relation| ticket_relation_json(&relation))
        .collect::<Vec<_>>();
    Ok(command_result(
        format!(
            "Found {} ticket relation(s){}",
            count,
            if truncated { " (truncated)" } else { "" }
        ),
        TicketRelationQueryOutput {
            count,
            returned: returned_relations.len(),
            truncated,
            relations: returned_relations,
        },
    ))
}

#[async_trait]
impl Tool for TicketDoctorTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketDoctorParams = parse_input("TicketDoctor", input_json)?;
        execute_ticket_doctor(&self.backend, params, _ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_doctor(
    backend: &TicketToolBackend,
    params: TicketDoctorParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let limit = bounded(params.limit, DEFAULT_DIAGNOSTIC_LIMIT, MAX_DIAGNOSTIC_LIMIT);
    let report = backend
        .doctor()
        .map_err(|error| backend_error("TicketDoctor", error))?;
    let output = doctor_output(report, limit);
    Ok(command_result(
        format!(
            "Ticket doctor: {} error(s), {} diagnostic(s){}",
            output.error_count,
            output.diagnostic_count,
            if output.truncated { " (truncated)" } else { "" }
        ),
        output,
    ))
}

#[async_trait]
impl Tool for TicketDependencyCheckTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: TicketDependencyCheckParams = parse_input("TicketDependencyCheck", input_json)?;
        execute_ticket_dependency_check(&self.backend, params, _ctx)
            .map(TicketCommandResult::into_tool_output)
    }
}

fn execute_ticket_dependency_check(
    backend: &TicketToolBackend,
    params: TicketDependencyCheckParams,
    _context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    let check = backend
        .dependency_check(TicketIdOrSlug::Query(params.ticket.clone()))
        .map_err(|error| backend_error("TicketDependencyCheck", error))?;
    Ok(command_result(
        format!(
            "Ticket {} dependency diagnostics (queue admission retired)",
            params.ticket,
        ),
        check,
    ))
}

/// Execute an internal Ticket command after an adapter validates and converts its contract.
///
/// These DTOs are shared with ordinary Tool input conversion, not a native public contract.
/// This boundary never invokes Tools or validates their JSON schemas. Backend authorization,
/// business validation and durable operation identities remain shared.
pub async fn execute_ticket_command(
    backend: TicketToolBackend,
    operation: &str,
    command: Value,
    context: agen::tool::ToolExecutionContext,
) -> Result<ToolOutput, ToolError> {
    execute_ticket_command_result(backend, operation, command, context)
        .map(TicketCommandResult::into_tool_output)
}

/// Execute a converted command and return domain data without rendering a Tool result.
///
/// This shares validation, Backend calls and operation identities with ordinary Tools.
/// Selecting value output adds no retries or reference lookups.
pub async fn execute_ticket_command_value(
    backend: TicketToolBackend,
    operation: &str,
    command: Value,
    context: agen::tool::ToolExecutionContext,
) -> Result<Value, ToolError> {
    execute_ticket_command_result(backend, operation, command, context)
        .map(TicketCommandResult::into_value)
}

fn execute_ticket_command_result(
    backend: TicketToolBackend,
    operation: &str,
    command: Value,
    context: agen::tool::ToolExecutionContext,
) -> Result<TicketCommandResult, ToolError> {
    fn convert<T: serde::de::DeserializeOwned>(command: Value) -> Result<T, ToolError> {
        serde_json::from_value(command)
            .map_err(|error| ToolError::InvalidArgument(format!("invalid Ticket command: {error}")))
    }
    match operation {
        "TicketCreate" => {
            execute_ticket_create(&backend, convert::<TicketCreateParams>(command)?, context)
        }
        "TicketEditItem" => {
            execute_ticket_edit_item(&backend, convert::<TicketEditItemParams>(command)?, context)
        }
        "TicketEditPost" => {
            execute_ticket_edit_post(&backend, convert::<TicketEditPostParams>(command)?, context)
        }
        "QueryTicket" => {
            execute_query_ticket(&backend, convert::<QueryTicketParams>(command)?, context)
        }
        "ShowTicket" => {
            execute_show_ticket(&backend, convert::<ShowTicketParams>(command)?, context)
        }
        "TicketMarkReady" => execute_ticket_mark_ready(
            &backend,
            convert::<TicketMarkReadyParams>(command)?,
            context,
        ),
        "TicketIntakeReady" => execute_ticket_intake_ready(
            &backend,
            convert::<TicketIntakeReadyParams>(command)?,
            context,
        ),
        "TicketQueue" => {
            execute_ticket_queue(&backend, convert::<TicketQueueParams>(command)?, context)
        }
        "TicketCaseUpdate" => execute_ticket_case_update(
            &backend,
            convert::<TicketCaseUpdateParams>(command)?,
            context,
        ),
        "TicketRelationRecord" => execute_ticket_relation_record(
            &backend,
            convert::<TicketRelationRecordParams>(command)?,
            context,
        ),
        "TicketRelationRemove" => execute_ticket_relation_remove(
            &backend,
            convert::<TicketRelationRemoveParams>(command)?,
            context,
        ),
        "TicketRelationQuery" => execute_ticket_relation_query(
            &backend,
            convert::<TicketRelationQueryParams>(command)?,
            context,
        ),
        "TicketDoctor" => {
            execute_ticket_doctor(&backend, convert::<TicketDoctorParams>(command)?, context)
        }
        "TicketDependencyCheck" => execute_ticket_dependency_check(
            &backend,
            convert::<TicketDependencyCheckParams>(command)?,
            context,
        ),
        "TicketComment" => execute_ticket_comment(&backend, convert(command)?),
        "TicketPlan" => execute_ticket_thread_event(
            &backend,
            operation,
            TicketEventKind::Plan,
            convert(command)?,
        ),
        "TicketImplementationReport" => execute_ticket_thread_event(
            &backend,
            operation,
            TicketEventKind::ImplementationReport,
            convert(command)?,
        ),
        _ => Err(ToolError::InvalidArgument(format!(
            "unknown Ticket command: {operation}"
        ))),
    }
}

fn model_ticket_reference(
    backend: &TicketToolBackend,
    reference: &str,
    tool_name: &str,
) -> Result<String, ToolError> {
    let ticket = backend
        .show(TicketIdOrSlug::Id(reference.to_string()))
        .map_err(|error| {
            ToolError::Internal(format!(
                "{tool_name} outcome unknown after mutation while resolving Ticket reference: {error}"
            ))
        })?;
    match ticket.meta.resource_key {
        Some(resource_key) if is_canonical_ticket_resource_key(&resource_key) => Ok(resource_key),
        Some(_) => Err(ToolError::Internal(format!(
            "{tool_name} outcome unknown after mutation: required Ticket key is unavailable"
        ))),
        None => Ok(ticket.meta.id),
    }
}

fn is_canonical_ticket_resource_key(resource_key: &str) -> bool {
    resource_key.strip_prefix("T-").is_some_and(|sequence| {
        !sequence.is_empty() && sequence.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn parse_input<T: for<'de> Deserialize<'de>>(tool: &str, input_json: &str) -> Result<T, ToolError> {
    serde_json::from_str(input_json)
        .map_err(|error| ToolError::InvalidArgument(format!("invalid {tool} input: {error}")))
}

/// Preserve Host preflight classification across domain adapters. General Backend errors
/// retain their existing path; only the dedicated authorization variants use these codes.
pub fn backend_error(tool: &str, error: TicketError) -> ToolError {
    use crate::TicketResponseCause as Cause;
    match error {
        TicketError::Response(response) => {
            let code = match response.cause {
                Cause::Conflict => "ticket_conflict",
                Cause::InvalidRequest => "invalid_ticket_request",
                Cause::NotFound => "ticket_not_found",
                _ => {
                    return ToolError::ExecutionFailed(format!(
                        "{tool}: outcome unknown; reconcile without resending: {response}"
                    ));
                }
            };
            ToolError::StructuredConflict {
                code: code.into(),
                message: format!("{tool}: {response}"),
            }
        }
        TicketError::AuthorizationDenied(message) => ToolError::StructuredConflict {
            code: "host_authorization_denied".into(),
            message,
        },
        TicketError::AuthorizationUnconfirmed(message) => ToolError::StructuredConflict {
            code: "host_authorization_unconfirmed".into(),
            message,
        },
        other => ToolError::ExecutionFailed(format!("{tool} failed: {other}")),
    }
}

fn bounded(value: Option<usize>, default: usize, max: usize) -> usize {
    value.unwrap_or(default).clamp(1, max)
}

fn id_or_query(id: Option<String>, query: Option<String>) -> Result<TicketIdOrSlug, ToolError> {
    let provided = id.iter().chain(query.iter()).count();
    if provided != 1 {
        return Err(ToolError::InvalidArgument(
            "exactly one of id or query must be provided".to_string(),
        ));
    }
    if let Some(id) = id {
        Ok(TicketIdOrSlug::Id(id))
    } else {
        Ok(TicketIdOrSlug::Query(
            query.expect("provided count checked"),
        ))
    }
}

fn ticket_summary_json(ticket: TicketSummary) -> QueryTicketTicketOutput {
    let hints = ticket_list_hints(&ticket);
    QueryTicketTicketOutput {
        id: ticket.id,
        title: truncate_inline(ticket.title.as_str(), LIST_TITLE_MAX_CHARS),
        state: ticket.workflow_state.as_str().to_string(),
        updated_at: ticket.updated_at,
        hints,
    }
}

fn ticket_list_hints(ticket: &TicketSummary) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(readiness) = ticket.readiness.as_deref() {
        hints.push(format!(
            "readiness:{}",
            truncate_inline(readiness, LIST_HINT_MAX_CHARS)
        ));
    }
    hints
}

fn ticket_relation_json(relation: &crate::TicketRelation) -> Value {
    json!({
        "ticket_id": relation.ticket_id,
        "kind": relation.kind.as_str(),
        "target": relation.target,
        "note": relation.note,
        "author": relation.author,
        "at": relation.at,
    })
}

fn ticket_relations_json(ticket: &Ticket) -> Value {
    let outgoing: Vec<_> = ticket
        .relations
        .outgoing
        .iter()
        .map(ticket_relation_json)
        .collect();
    let incoming: Vec<_> = ticket
        .relations
        .incoming
        .iter()
        .map(|relation| {
            json!({
                "source_ticket": relation.source_ticket,
                "inverse_kind": relation.inverse_kind,
                "forward_kind": relation.forward_kind.as_str(),
                "note": relation.note,
                "author": relation.author,
                "at": relation.at,
            })
        })
        .collect();
    let blockers: Vec<_> = ticket
        .relations
        .blockers
        .iter()
        .map(|blocker| {
            json!({
                "blocking_ticket": blocker.blocking_ticket,
                "reason_kind": blocker.reason_kind,
                "relation_kind": blocker.relation_kind.as_str(),
                "note": blocker.note,
                "blocking_state": blocker.blocking_state.as_str(),
            })
        })
        .collect();
    let notices: Vec<_> = ticket
        .relations
        .notices
        .iter()
        .map(|notice| {
            json!({
                "related_ticket": notice.related_ticket,
                "kind": notice.kind.as_str(),
                "message": notice.message,
            })
        })
        .collect();
    json!({
        "outgoing": outgoing,
        "incoming": incoming,
        "blockers": blockers,
        "notices": notices,
    })
}

fn ticket_status_json(ticket: &Ticket) -> Value {
    json!({
        "ticket": ticket.meta.resource_key.as_deref().unwrap_or(&ticket.meta.id),
        "title": ticket.meta.title,
        "state": ticket.meta.workflow_state,
        "content_digest": crate::ticket_content_digest(ticket),
        "closure_operation_key": ticket.closure_operation_key,
        "current_closure": ticket.current_closure.as_ref().map(|j| json!({
            "operation_key": j.operation_key, "reason": j.reason, "author": j.author, "at": j.at
        })),
        "targets": ticket.meta.targets,
        "tags": ticket.tags,
        "readiness": ticket.meta.readiness,
        "updated_at": ticket.meta.updated_at,
        "latest_event_ref": ticket.events.last().map(|event| &event.event_ref),
        "conversation_members": crate::ticket_conversation_members(ticket),
    })
}

// Cursor is the persisted identity of the oldest returned event, never an offset.
// Appending newer events between pages therefore cannot shift the continuation.
fn ticket_event_page(
    ticket: &Ticket,
    cursor: Option<&str>,
    limit: usize,
    body_max_bytes: usize,
) -> Result<(Value, Value), ToolError> {
    let events: Vec<_> = ticket
        .events
        .iter()
        .filter(|event| !event.is_initial)
        .collect();
    let end = match cursor {
        None => events.len(),
        Some(cursor) => events
            .iter()
            .position(|event| event.event_ref == cursor)
            .ok_or_else(|| {
                ToolError::InvalidArgument(
                    "Unknown Ticket event_cursor; reuse a returned cursor".into(),
                )
            })?,
    };
    let start = end.saturating_sub(limit.max(1));
    let items: Vec<_> = events[start..end]
        .iter()
        .map(|event| ticket_event_json(event, body_max_bytes))
        .collect();
    let next_cursor = if start > 0 {
        Some(&events[start].event_ref)
    } else {
        None
    };
    Ok((
        json!({"count": events.len(), "returned": items.len(), "truncated": start > 0, "items": items}),
        json!({"next_cursor": next_cursor, "has_more": start > 0}),
    ))
}

fn ticket_event_json(event: &crate::TicketEvent, body_max_bytes: usize) -> Value {
    use sha2::{Digest, Sha256};
    // The immutable submission is storage/replay input, not an unbounded second
    // copy of the body on the model-facing read surface.
    let attributes: std::collections::BTreeMap<_, _> = event
        .attributes
        .iter()
        .filter(|(key, _)| key.as_str() != crate::conversation::INPUT_ATTRIBUTE)
        .collect();
    json!({
        "conversation_author": crate::ticket_comment_author(event),
        "mentions": crate::ticket_comment_mentions(event),
        "reply_to": crate::ticket_comment_reply_to(event),
        "body_digest": Sha256::digest(event.body.as_str().as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "editable": event.kind == TicketEventKind::Comment
            && (event.is_initial || event.author.as_deref() == Some(default_author().as_str())),
        "event_ref": event.event_ref,
        "is_initial": event.is_initial,
        "kind": event.kind.as_str(),
        "author": event.author,
        "at": event.at,
        "edited_at": event.edited_at,
        "edited_by": event.edited_by,
        "state": event.status,
        "from": event.from,
        "to": event.to,
        "reason": event.reason,
        "state_field": event.state_field,
        "attributes": attributes,
        "references": event.references,
        "heading": event.heading,
        "body": truncate_text(event.body.as_str(), body_max_bytes),
        "body_truncated": event.body.as_str().len() > body_max_bytes,
    })
}

fn ticket_json(
    ticket: &Ticket,
    event_limit: usize,
    artifact_limit: usize,
    body_max_bytes: usize,
) -> Value {
    let (events, event_page) = ticket_event_page(ticket, None, event_limit, body_max_bytes)
        .expect("first thread page has no cursor to reject");
    let artifact_count = ticket.artifacts.len();
    let artifacts: Vec<_> = ticket
        .artifacts
        .iter()
        .take(artifact_limit)
        .map(|artifact| artifact.relative_path.display().to_string())
        .collect();
    json!({
        "meta": {
            "id": ticket.meta.id,
            "title": ticket.meta.title,
            "state": ticket.meta.workflow_state.as_str(),
            "created_at": ticket.meta.created_at,
            "created_by": ticket.meta.created_by,
            "updated_at": ticket.meta.updated_at,
            "readiness": ticket.meta.readiness,
            "risk_flags": ticket.meta.risk_flags,
            "queued_by": ticket.meta.queued_by,
            "queued_at": ticket.meta.queued_at,
            "targets": ticket.meta.targets,
        },
        "content_digest": crate::ticket_content_digest(ticket),
        "closure_operation_key": ticket.closure_operation_key,
        "current_closure": ticket.current_closure.as_ref().map(|j| json!({"operation_key": j.operation_key, "reason": j.reason, "author": j.author, "references": j.references, "at": j.at})),
        "case_history": { "count": ticket.case_history.len(), "items": ticket.case_history.iter().rev().take(event_limit).map(|j| json!({"operation_key": j.operation_key, "previous_closure_operation_key": j.previous_closure_operation_key, "action": j.action, "author": j.author, "references": j.references, "at": j.at})).collect::<Vec<_>>() },
        "legacy_workflow_snapshot": ticket.legacy_workflow_snapshot,
        "conversation_members": crate::ticket_conversation_members(ticket),
        "initial_post": ticket.events.iter().find(|event| event.is_initial).map(|event| ticket_event_json(event, body_max_bytes)),
        "events": events,
        "event_page": event_page,
        "artifacts": {
            "count": artifact_count,
            "returned": artifacts.len(),
            "truncated": artifact_count > artifacts.len(),
            "items": artifacts,
        },
        "relations": ticket_relations_json(ticket),
        "resolution": ticket.resolution.as_ref().map(|resolution| truncate_text(resolution.as_str(), body_max_bytes)),
    })
}

fn doctor_output(report: TicketDoctorReport, limit: usize) -> TicketDoctorOutput {
    let diagnostic_count = report.diagnostics.len();
    let error_count = report.error_count();
    let diagnostics = report
        .diagnostics
        .into_iter()
        .take(limit)
        .map(diagnostic_json)
        .collect::<Vec<_>>();
    TicketDoctorOutput {
        ok: error_count == 0,
        error_count,
        diagnostic_count,
        returned: diagnostics.len(),
        truncated: diagnostic_count > diagnostics.len(),
        diagnostics,
    }
}

fn diagnostic_json(diagnostic: TicketDoctorDiagnostic) -> Value {
    let severity = match diagnostic.severity {
        TicketDoctorSeverity::Error => "error",
        TicketDoctorSeverity::Warning => "warning",
    };
    json!({
        "severity": severity,
        "message": diagnostic.message,
        "path": diagnostic.path.map(|path| path.display().to_string()),
    })
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= max_chars {
        return normalized;
    }
    let marker = "...";
    let take = max_chars.saturating_sub(marker.chars().count());
    let mut out = normalized.chars().take(take).collect::<String>();
    out.push_str(marker);
    out
}

fn truncate_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let marker = format!("\n\n[truncated: {} bytes dropped]", text.len() - max_bytes);
    let mut cut = max_bytes.saturating_sub(marker.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = text[..cut].to_string();
    out.push_str(&marker);
    out
}

// Retain typed payloads until presentation so ordinary Tool JSON keeps its field
// order while native callers never format or reparse Tool text.
#[derive(Serialize)]
#[serde(untagged)]
enum TicketCommandValue {
    Json(Value),
    Query(QueryTicketOutput),
    RelationQuery(TicketRelationQueryOutput),
    Doctor(TicketDoctorOutput),
    Dependency(crate::TicketDependencyCheck),
}

impl From<Value> for TicketCommandValue {
    fn from(value: Value) -> Self {
        Self::Json(value)
    }
}

impl From<QueryTicketOutput> for TicketCommandValue {
    fn from(value: QueryTicketOutput) -> Self {
        Self::Query(value)
    }
}

impl From<TicketRelationQueryOutput> for TicketCommandValue {
    fn from(value: TicketRelationQueryOutput) -> Self {
        Self::RelationQuery(value)
    }
}

impl From<TicketDoctorOutput> for TicketCommandValue {
    fn from(value: TicketDoctorOutput) -> Self {
        Self::Doctor(value)
    }
}

impl From<crate::TicketDependencyCheck> for TicketCommandValue {
    fn from(value: crate::TicketDependencyCheck) -> Self {
        Self::Dependency(value)
    }
}

struct TicketCommandResult {
    summary: String,
    value: TicketCommandValue,
}

impl TicketCommandResult {
    fn into_tool_output(self) -> ToolOutput {
        ToolOutput {
            summary: self.summary,
            content: Some(
                serde_json::to_string_pretty(&self.value).unwrap_or_else(|_| "{}".to_string()),
            ),
            attachments: Vec::new(),
        }
    }

    fn into_value(self) -> Value {
        serde_json::to_value(self.value).unwrap_or_else(|_| json!({}))
    }
}

fn command_result(summary: String, value: impl Into<TicketCommandValue>) -> TicketCommandResult {
    TicketCommandResult {
        summary,
        value: value.into(),
    }
}

fn tool_definition<T>(name: &'static str, backend: TicketToolBackend) -> ToolDefinition
where
    T: Tool + From<TicketToolBackend> + 'static,
{
    let description = ticket_tool_description(name, backend.record_language());
    Arc::new(move || {
        let schema_value = input_schema(name);
        let meta = ToolMeta::new(name)
            .description(description.clone())
            .input_schema(schema_value);
        let tool: Arc<dyn Tool> = Arc::new(T::from(backend.clone()));
        (meta, tool)
    })
}

fn input_schema(name: &str) -> Value {
    match name {
        "TicketCreate" => serde_json::to_value(schemars::schema_for!(TicketCreateParams)),
        "TicketEditItem" => serde_json::to_value(schemars::schema_for!(TicketEditItemParams)),
        "TicketEditPost" => serde_json::to_value(schemars::schema_for!(TicketEditPostParams)),
        "QueryTicket" => serde_json::to_value(schemars::schema_for!(QueryTicketParams)),
        "ShowTicket" => serde_json::to_value(schemars::schema_for!(ShowTicketParams)),
        "TicketComment" => serde_json::to_value(schemars::schema_for!(TicketCommentParams)),
        "TicketPlan" | "TicketImplementationReport" => {
            serde_json::to_value(schemars::schema_for!(TicketThreadEventParams))
        }
        "TicketMarkReady" => serde_json::to_value(schemars::schema_for!(TicketMarkReadyParams)),
        "TicketIntakeReady" => serde_json::to_value(schemars::schema_for!(TicketIntakeReadyParams)),
        "TicketQueue" => serde_json::to_value(schemars::schema_for!(TicketQueueParams)),
        "TicketCaseUpdate" => serde_json::to_value(schemars::schema_for!(TicketCaseUpdateParams)),
        "TicketDependencyCheck" => {
            serde_json::to_value(schemars::schema_for!(TicketDependencyCheckParams))
        }
        "TicketRelationRecord" => {
            serde_json::to_value(schemars::schema_for!(TicketRelationRecordParams))
        }
        "TicketRelationRemove" => {
            serde_json::to_value(schemars::schema_for!(TicketRelationRemoveParams))
        }
        "TicketRelationQuery" => {
            serde_json::to_value(schemars::schema_for!(TicketRelationQueryParams))
        }
        "TicketDoctor" => serde_json::to_value(schemars::schema_for!(TicketDoctorParams)),
        _ => Ok(json!({})),
    }
    .unwrap_or_else(|_| json!({}))
}

macro_rules! impl_from_backend {
    ($tool:ident) => {
        impl From<TicketToolBackend> for $tool {
            fn from(backend: TicketToolBackend) -> Self {
                Self { backend }
            }
        }
    };
}

impl_from_backend!(TicketCreateTool);
impl_from_backend!(TicketEditItemTool);
impl_from_backend!(TicketEditPostTool);
impl_from_backend!(QueryTicketTool);
impl_from_backend!(ShowTicketTool);
impl_from_backend!(TicketCommentTool);
impl_from_backend!(TicketPlanTool);
impl_from_backend!(TicketImplementationReportTool);
impl_from_backend!(TicketMarkReadyTool);
impl_from_backend!(TicketIntakeReadyTool);
impl_from_backend!(TicketQueueTool);
impl_from_backend!(TicketCaseUpdateTool);
impl_from_backend!(TicketRelationRecordTool);
impl_from_backend!(TicketRelationRemoveTool);
impl_from_backend!(TicketRelationQueryTool);
impl_from_backend!(TicketDoctorTool);
impl_from_backend!(TicketDependencyCheckTool);

/// Build all MVP Ticket tool definitions over the supplied backend.
pub fn ticket_tools(backend: impl Into<TicketToolBackend>) -> Vec<ToolDefinition> {
    let backend = backend.into();
    vec![
        tool_definition::<TicketCreateTool>("TicketCreate", backend.clone()),
        tool_definition::<TicketEditItemTool>("TicketEditItem", backend.clone()),
        tool_definition::<TicketEditPostTool>("TicketEditPost", backend.clone()),
        tool_definition::<QueryTicketTool>("QueryTicket", backend.clone()),
        tool_definition::<ShowTicketTool>("ShowTicket", backend.clone()),
        tool_definition::<TicketCommentTool>("TicketComment", backend.clone()),
        tool_definition::<TicketPlanTool>("TicketPlan", backend.clone()),
        tool_definition::<TicketImplementationReportTool>(
            "TicketImplementationReport",
            backend.clone(),
        ),
        tool_definition::<TicketMarkReadyTool>("TicketMarkReady", backend.clone()),
        tool_definition::<TicketIntakeReadyTool>("TicketIntakeReady", backend.clone()),
        tool_definition::<TicketQueueTool>("TicketQueue", backend.clone()),
        tool_definition::<TicketCaseUpdateTool>("TicketCaseUpdate", backend.clone()),
        tool_definition::<TicketDependencyCheckTool>("TicketDependencyCheck", backend.clone()),
        tool_definition::<TicketDoctorTool>("TicketDoctor", backend.clone()),
        tool_definition::<TicketRelationRecordTool>("TicketRelationRecord", backend.clone()),
        tool_definition::<TicketRelationRemoveTool>("TicketRelationRemove", backend.clone()),
        tool_definition::<TicketRelationQueryTool>("TicketRelationQuery", backend.clone()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[derive(Debug)]
    struct TestTargetAuthority;

    impl crate::TicketTargetAuthority for TestTargetAuthority {
        fn resolve_target(
            &self,
            _workspace_id: &str,
            repository_key: &str,
            ref_selector: Option<&str>,
        ) -> crate::Result<crate::ResolvedTicketTarget> {
            Ok(crate::ResolvedTicketTarget {
                repository_key: repository_key.to_owned(),
                ref_selector: Some(ref_selector.unwrap_or("develop").to_owned()),
                access: crate::TicketTargetAccess::ReadOnly,
            })
        }
    }

    fn write_target(repository_key: &str) -> crate::TicketTarget {
        crate::TicketTarget {
            repository_key: repository_key.to_owned(),
            ref_selector: None,
            access: crate::TicketTargetAccess::ReadWrite,
        }
    }

    fn backend(temp: &TempDir) -> crate::SqliteTicketBackend {
        sqlite_backend(temp)
    }

    fn sqlite_backend(temp: &TempDir) -> crate::SqliteTicketBackend {
        crate::SqliteTicketBackend::open(temp.path().join("tickets.db"), "workspace")
            .unwrap()
            .with_event_attributes(std::collections::BTreeMap::from([(
                "source_account_id".into(),
                "test-account".into(),
            )]))
            .with_target_authority(Arc::new(TestTargetAuthority))
    }

    fn tool(definition: ToolDefinition) -> Arc<dyn Tool> {
        let (_, tool) = definition();
        tool
    }

    fn tool_by_name(backend: impl Into<TicketToolBackend>, name: &str) -> Arc<dyn Tool> {
        ticket_tools(backend)
            .into_iter()
            .find_map(|definition| {
                let (meta, tool) = definition();
                (meta.name == name).then_some(tool)
            })
            .expect("tool exists")
    }

    fn tool_description_by_name(backend: impl Into<TicketToolBackend>, name: &str) -> String {
        ticket_tools(backend)
            .into_iter()
            .find_map(|definition| {
                let (meta, _) = definition();
                (meta.name == name).then_some(meta.description)
            })
            .expect("tool exists")
    }

    async fn assert_value_read_matches_tools(
        backend: &crate::SqliteTicketBackend,
        operation: &str,
        input: Value,
    ) -> Value {
        let value = execute_ticket_command_value(
            backend.clone().into(),
            operation,
            input.clone(),
            Default::default(),
        )
        .await
        .unwrap();
        let wrapped = execute_ticket_command(
            backend.clone().into(),
            operation,
            input.clone(),
            Default::default(),
        )
        .await
        .unwrap();
        let ordinary = tool_by_name(backend.clone(), operation)
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap();
        assert_eq!(wrapped.summary, ordinary.summary);
        assert_eq!(wrapped.content, ordinary.content);
        assert!(ordinary.attachments.is_empty());
        assert_eq!(
            value,
            serde_json::from_str::<Value>(ordinary.content.as_deref().unwrap()).unwrap()
        );
        value
    }

    #[tokio::test]
    async fn internal_commands_share_persisted_edits_post_cas_and_dependency_results_with_tools() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let created = execute_ticket_command_value(
            backend.clone().into(),
            "TicketCreate",
            json!({"title":"Shared execution", "body":"Original"}),
            Default::default(),
        )
        .await
        .unwrap();
        let id = created["id"].as_str().unwrap().to_owned();
        assert_eq!(created["state"], "open");
        let listed =
            assert_value_read_matches_tools(&backend, "QueryTicket", json!({"state":"all"})).await;
        assert_eq!(listed["count"], 1, "creation must execute only once");
        let edit = tool_by_name(backend.clone(), "TicketEditItem");
        edit.execute(
            &json!({"ticket":id, "old_string":"Original", "new_string":"Tool edit"}).to_string(),
            Default::default(),
        )
        .await
        .unwrap();
        let edited = execute_ticket_command_value(
            backend.clone().into(),
            "TicketEditItem",
            json!({"ticket":id, "old_string":"Tool edit", "new_string":"Command edit"}),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(edited["initial_post"]["body"], "Command edit");
        let appended = execute_ticket_command_value(
            backend.clone().into(),
            "TicketComment",
            json!({"ticket":id, "body":"Discussion"}),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(appended, json!({"ticket":id, "event":"comment", "ok":true}));
        let before = backend.show(id.clone().into()).unwrap();
        assert_eq!(
            before.events.len(),
            2,
            "one initial post and one appended comment"
        );
        assert_eq!(before.document.body.as_str(), "Command edit");
        let post = before
            .events
            .iter()
            .find(|event| !event.is_initial)
            .unwrap();
        let input = json!({"ticket":id, "event_ref":post.event_ref, "expected_body":"Discussion", "body":"Updated"});
        let edited_post = execute_ticket_command_value(
            backend.clone().into(),
            "TicketEditPost",
            input.clone(),
            Default::default(),
        )
        .await
        .unwrap();
        let native_error = execute_ticket_command_value(
            backend.clone().into(),
            "TicketEditPost",
            input.clone(),
            Default::default(),
        )
        .await
        .unwrap_err();
        let tool_error = tool_by_name(backend.clone(), "TicketEditPost")
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap_err();
        assert_eq!(native_error.to_string(), tool_error.to_string());
        let after = backend.show(id.clone().into()).unwrap();
        assert_eq!(
            after.events.len(),
            2,
            "editing must not append or retry a comment"
        );
        assert_eq!(
            edited_post,
            ticket_json(
                &after,
                DEFAULT_EVENT_LIMIT,
                DEFAULT_ARTIFACT_LIMIT,
                DEFAULT_BODY_MAX_BYTES
            )
        );
        assert_eq!(
            after
                .events
                .iter()
                .find(|event| !event.is_initial)
                .unwrap()
                .body
                .as_str(),
            "Updated"
        );
        let dependency_output = execute_ticket_command(
            backend.clone().into(),
            "TicketDependencyCheck",
            json!({"ticket":id}),
            Default::default(),
        )
        .await
        .unwrap();
        let check = backend.dependency_check(id.clone().into()).unwrap();
        assert_eq!(
            dependency_output.content.as_deref(),
            Some(serde_json::to_string_pretty(&check).unwrap().as_str())
        );
        assert_eq!(
            dependency_output.summary,
            format!("Ticket {id} dependency diagnostics (queue admission retired)")
        );
        assert!(!check.queue_guard.can_queue_for_orchestrator);
        assert!(
            check
                .queue_guard
                .blocked_reason
                .as_deref()
                .unwrap()
                .contains("retired")
        );
        assert!(check.queue_tickets.is_empty());
        for (operation, input) in [
            ("TicketDependencyCheck", json!({"ticket":id})),
            ("ShowTicket", json!({"id":id})),
            ("QueryTicket", json!({"state":"all"})),
            ("TicketDoctor", json!({})),
        ] {
            assert_value_read_matches_tools(&backend, operation, input).await;
        }
    }

    #[tokio::test]
    async fn internal_relation_commands_share_tools_business_validation_and_queries() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let source = backend.create(NewTicket::new("Source")).unwrap().id;
        let target = backend.create(NewTicket::new("Target")).unwrap().id;
        let relation = json!({"ticket":source, "kind":"related", "target":target});
        let recorded = execute_ticket_command_value(
            backend.clone().into(),
            "TicketRelationRecord",
            relation.clone(),
            Default::default(),
        )
        .await
        .unwrap();
        let query = json!({"ticket":source});
        let queried =
            assert_value_read_matches_tools(&backend, "TicketRelationQuery", query.clone()).await;
        assert_eq!(queried["count"], 1);
        assert_eq!(queried["relations"][0], recorded);
        assert_eq!(recorded["ticket_id"], source);
        assert_eq!(recorded["target"], target);
        let removed = execute_ticket_command_value(
            backend.clone().into(),
            "TicketRelationRemove",
            relation,
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(removed, recorded);
        let empty =
            assert_value_read_matches_tools(&backend, "TicketRelationQuery", query.clone()).await;
        assert_eq!(empty["count"], 0);
        let invalid = json!({"ticket":source, "kind":"depends_on", "target":"missing-target"});
        let native = execute_ticket_command_value(
            backend.clone().into(),
            "TicketRelationRecord",
            invalid.clone(),
            Default::default(),
        )
        .await
        .unwrap_err();
        let ordinary = tool_by_name(backend.clone(), "TicketRelationRecord")
            .execute(&invalid.to_string(), Default::default())
            .await
            .unwrap_err();
        assert_eq!(native.to_string(), ordinary.to_string());
        assert!(matches!(
            execute_ticket_command_value(
                backend.clone().into(),
                "TicketRelationRecord",
                json!({"ticket":source,"target":target,"kind":"invalid"}),
                Default::default()
            )
            .await,
            Err(ToolError::InvalidArgument(_))
        ));
        for removed in [
            "TicketOrchestrationPlanRecord",
            "TicketOrchestrationPlanQuery",
            "Unknown",
        ] {
            let error = execute_ticket_command_value(
                backend.clone().into(),
                removed,
                json!({"ticket": source}),
                Default::default(),
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains("unknown Ticket command"),
                "{removed}: {error}"
            );
        }
    }

    #[tokio::test]
    async fn edit_post_tool_and_show_preserve_common_identity_and_metadata() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let mut input = NewTicket::new("Post tools");
        input.author = Some("creator".into());
        input.body = MarkdownText::new("Initial body");
        let reference = backend.create(input).unwrap();
        let comment = tool_by_name(backend.clone(), "TicketComment");
        comment
            .execute(
                &json!({"ticket": reference.id, "body": "Discussion body"}).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let before = backend.show(reference.id.clone().into()).unwrap();
        let edit = tool_by_name(backend.clone(), "TicketEditPost");
        let show = tool_by_name(backend.clone(), "ShowTicket");
        let schema = input_schema("TicketEditPost");
        assert_eq!(schema["additionalProperties"], false);
        for key in ["ticket", "event_ref", "expected_body", "body"] {
            assert!(schema["required"].as_array().unwrap().contains(&json!(key)));
        }
        assert!(
            !schema["properties"]
                .as_object()
                .unwrap()
                .contains_key("author")
        );
        for post in &before.events {
            let args = json!({"ticket": reference.id, "event_ref": post.event_ref, "expected_body": post.body.as_str(), "body": format!("Edited {}", post.body.as_str())});
            let output = edit
                .execute(&args.to_string(), Default::default())
                .await
                .unwrap();
            let value: Value = serde_json::from_str(&output.content.unwrap()).unwrap();
            assert_eq!(value["events"]["count"], 1);
            let projected = if post.is_initial {
                &value["initial_post"]
            } else {
                value["events"]["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|e| e["event_ref"] == post.event_ref)
                    .unwrap()
            };
            assert_eq!(projected["author"], json!(post.author));
            assert_eq!(projected["at"], json!(post.at));
            assert_eq!(projected["is_initial"], post.is_initial);
            assert_eq!(projected["edited_by"], default_author());
            assert!(projected["edited_at"].is_string());
            assert_eq!(projected["body_truncated"], false);
            assert!(
                edit.execute(&args.to_string(), Default::default())
                    .await
                    .is_err()
            );
            let mut spoofed = args.clone();
            spoofed["author"] = json!("spoofed-author");
            assert!(
                edit.execute(&spoofed.to_string(), Default::default())
                    .await
                    .is_err()
            );
        }
        let output = show
            .execute(
                &json!({"id": reference.id, "event_limit": 1}).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&output.content.unwrap()).unwrap();
        assert_eq!(value["events"]["returned"], 1);
        assert_eq!(value["events"]["items"][0]["is_initial"], false);
        assert_eq!(value["initial_post"]["is_initial"], true);
        assert_eq!(
            value["initial_post"]["event_ref"],
            before.events[0].event_ref
        );
        assert_eq!(value["initial_post"]["body"], "Edited Initial body");
        assert!(value.get("body").is_none());
        assert_eq!(value["meta"]["created_by"], "creator");
        assert_eq!(value["initial_post"]["author"], "creator");
        let initial_keys = value["initial_post"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>();
        let comment_keys = value["events"]["items"][0]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>();
        assert_eq!(initial_keys, comment_keys);
        let clipped = ticket_json(&backend.show(reference.id.clone().into()).unwrap(), 1, 0, 3);
        assert_eq!(clipped["initial_post"]["body_truncated"], true);
        assert_eq!(
            clipped["initial_post"]["event_ref"],
            before.events[0].event_ref
        );
        assert_eq!(clipped["initial_post"]["author"], "creator");
        let system_post = tool_by_name(backend.clone(), "TicketPlan");
        system_post
            .execute(
                &json!({"ticket": reference.id, "body": "Immutable judgment"}).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let current = backend.show(reference.id.clone().into()).unwrap();
        let system = current.events.last().unwrap();
        assert!(edit.execute(&json!({"ticket": reference.id, "event_ref": system.event_ref, "expected_body": system.body.as_str(), "body": "Changed judgment"}).to_string(), Default::default()).await.is_err());
        assert_eq!(backend.show(reference.id.into()).unwrap(), current);
        let (_, unknown) = backend
            .create_with_snapshot(NewTicket::new("Unknown creator"))
            .unwrap();
        let unknown_json = ticket_json(&unknown, 1, 0, 100);
        assert!(
            unknown_json["meta"]
                .as_object()
                .unwrap()
                .contains_key("created_by")
        );
        assert!(unknown_json["meta"]["created_by"].is_null());
        assert!(unknown_json["initial_post"]["author"].is_null());
    }

    #[tokio::test]
    async fn conversation_comment_tool_replays_and_show_projects_members_without_original_body_leak()
     {
        let temp = TempDir::new().unwrap();
        // The Store host context binds a stable actor. This does not exercise
        // public authentication, which belongs to the server adapter tests.
        let backend = backend(&temp);
        let reference = backend.create(NewTicket::new("Tool conversation")).unwrap();
        let before = backend.show(reference.id.clone().into()).unwrap();
        let initial = before.events[0].event_ref.clone();
        let input = json!({
            "ticket":reference.id, "body":"Original submission only", "operation_key":"tool-conversation",
            "mentions":[{"kind":"subject","subject_id":"producer"},{"kind":"user","account_id":"reader"}],
            "reply_to":initial,
        });
        let tool = tool_by_name(backend.clone(), "TicketComment");
        let output = tool
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap();
        let first: Value = serde_json::from_str(&output.content.unwrap()).unwrap();
        assert_eq!(first["receipt"]["body"], input["body"]);
        assert_eq!(first["receipt"]["mentions"], input["mentions"]);
        assert_eq!(first["receipt"]["reply_to"], initial);
        assert_eq!(
            first["receipt"]["author"],
            json!({"kind":"user","account_id":"test-account"})
        );
        let replay = execute_ticket_command_value(
            backend.clone().into(),
            "TicketComment",
            input.clone(),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            replay, first,
            "Tool and native command share the same operation receipt"
        );
        let post_ref = first["receipt"]["event_ref"].as_str().unwrap();
        backend
            .edit_post(
                reference.id.clone().into(),
                crate::TicketPostEdit {
                    event_ref: post_ref.into(),
                    expected_body: "Original submission only".into(),
                    body: "Current edited body ".repeat(100).into(),
                    author: "user:test-account".into(),
                },
            )
            .unwrap();
        let shown = execute_ticket_command_value(
            backend.clone().into(),
            "ShowTicket",
            json!({"id":reference.id,"body_max_bytes":128}),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            shown["conversation_members"],
            json!([
                {"kind":"user","account_id":"reader"},
                {"kind":"user","account_id":"test-account"},
                {"kind":"subject","subject_id":"producer"},
            ])
        );
        let post = &shown["events"]["items"][0];
        assert_eq!(post["mentions"], input["mentions"]);
        assert_eq!(post["reply_to"], initial);
        assert_eq!(post["conversation_author"], first["receipt"]["author"]);
        assert_eq!(post["body_truncated"], true);
        assert!(
            post["attributes"]
                .get("conversation_comment_input")
                .is_none()
        );
        assert!(!shown.to_string().contains("Original submission only"));
        let summary = execute_ticket_command_value(
            backend.clone().into(),
            "ShowTicket",
            json!({"id":reference.id,"view":"summary"}),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            summary["conversation_members"],
            shown["conversation_members"]
        );
        let full_post = execute_ticket_command_value(
            backend.clone().into(),
            "ShowTicket",
            json!({"id":reference.id,"view":"post","event_ref":post_ref}),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(full_post["post"]["body_truncated"], false);
        assert!(
            full_post["post"]["attributes"]
                .get("conversation_comment_input")
                .is_none()
        );
        let after_edit_replay = execute_ticket_command_value(
            backend.clone().into(),
            "TicketComment",
            input.clone(),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(after_edit_replay, first);
        let after = backend.show(reference.id.into()).unwrap();
        assert_eq!(after.events.len(), 2);
        assert_eq!(
            crate::ticket_content_digest(&before),
            crate::ticket_content_digest(&after)
        );
    }

    #[tokio::test]
    async fn body_only_comment_keeps_legacy_worker_path_without_conversation_identity() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp).with_event_attributes(std::collections::BTreeMap::from([(
            "source_worker_id".into(),
            "background-worker".into(),
        )]));
        let reference = backend.create(NewTicket::new("Legacy comments")).unwrap();
        let tool = tool_by_name(backend.clone(), "TicketComment");
        let output = tool
            .execute(
                &json!({"ticket":reference.id,"body":"Body-only Worker comment"}).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&output.content.unwrap()).unwrap();
        let expected = json!({"ticket":reference.id,"event":"comment","ok":true});
        assert_eq!(value, expected);
        for input in [
            json!({"ticket":reference.id,"body":"Explicit empty extensions","mentions":[],"reply_to":null}),
            json!({"ticket":reference.id,"body":"Explicit null key","operation_key":null}),
        ] {
            let value = execute_ticket_command_value(
                backend.clone().into(),
                "TicketComment",
                input,
                Default::default(),
            )
            .await
            .unwrap();
            assert_eq!(value, expected);
        }
        let record = backend.show(reference.id.into()).unwrap();
        assert_eq!(record.events.len(), 4);
        assert!(crate::ticket_conversation_members(&record).is_empty());
        for event in record.events.iter().filter(|event| !event.is_initial) {
            assert_eq!(event.kind, TicketEventKind::Comment);
            assert!(crate::ticket_comment_author(event).is_none());
            assert!(event.attributes.get("operation_key").is_none());
            assert!(event.attributes.get("conversation_comment_input").is_none());
            assert_eq!(event.attributes["source_worker_id"], "background-worker");
        }
    }

    #[tokio::test]
    async fn conversation_comment_tool_rejects_spoofing_and_requires_key_only_for_extensions() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let reference = backend
            .create(NewTicket::new("Comment input boundary"))
            .unwrap();
        let before = backend.show(reference.id.clone().into()).unwrap();
        let tool = tool_by_name(backend.clone(), "TicketComment");
        for input in [
            json!({"ticket":reference.id,"body":"Text","mentions":[{"kind":"subject","subject_id":"producer"}]}),
            json!({"ticket":reference.id,"body":"Text","reply_to":before.events[0].event_ref}),
            json!({"ticket":reference.id,"body":"Text","operation_key":null,"mentions":[{"kind":"user","account_id":"reader"}]}),
            json!({"ticket":reference.id,"body":"Text","operation_key":"key","author":{"kind":"subject","subject_id":"spoofed"}}),
            json!({"ticket":reference.id,"body":"Text","operation_key":"key","mentions":[{"kind":"worker","worker_id":"worker"}]}),
            json!({"ticket":reference.id,"body":"Text","operation_key":"key","assignment_id":"not-conversation"}),
        ] {
            assert!(
                tool.execute(&input.to_string(), Default::default())
                    .await
                    .is_err()
            );
        }
        assert_eq!(backend.show(reference.id.into()).unwrap(), before);
        let schema = input_schema("TicketComment");
        assert_eq!(schema["additionalProperties"], false);
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("operation_key"))
        );
        assert!(
            !schema["properties"]
                .as_object()
                .unwrap()
                .contains_key("author")
        );
        assert!(
            input_schema("TicketPlan")["properties"]
                .get("operation_key")
                .is_none()
        );
    }

    #[test]
    fn post_mutation_reference_failures_are_outcome_unknown() {
        let temp = TempDir::new().unwrap();
        let backend = TicketToolBackend::new(backend(&temp));
        let error = model_ticket_reference(&backend, "missing", "TicketCaseUpdate").unwrap_err();
        assert!(matches!(
            error,
            ToolError::Internal(message)
                if message.contains("outcome unknown after mutation")
        ));
    }

    #[tokio::test]
    async fn retired_queue_tool_rejects_without_mutating_ticket() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let reference = backend.create(NewTicket::new("Retired queue")).unwrap();
        let before = backend.show(reference.id.clone().into()).unwrap();
        let error = execute_ticket_command_value(
            backend.clone().into(),
            "TicketQueue",
            json!({"ticket":reference.id}),
            Default::default(),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("retired"));
        assert_eq!(backend.show(reference.id.into()).unwrap(), before);
    }

    #[test]
    fn ticket_tool_name_partitions_are_explicit() {
        assert_eq!(
            TICKET_READ_ONLY_TOOL_NAMES,
            [
                "QueryTicket",
                "ShowTicket",
                "TicketDependencyCheck",
                "TicketDoctor",
                "TicketRelationQuery"
            ]
        );
        assert_eq!(
            TICKET_MUTATING_TOOL_NAMES,
            [
                "TicketCreate",
                "TicketEditItem",
                "TicketEditPost",
                "TicketComment",
                "TicketPlan",
                "TicketImplementationReport",
                "TicketMarkReady",
                "TicketIntakeReady",
                "TicketQueue",
                "TicketCaseUpdate",
                "TicketRelationRecord",
                "TicketRelationRemove"
            ]
        );
        for name in TICKET_READ_ONLY_TOOL_NAMES {
            assert!(TICKET_TOOL_NAMES.contains(&name));
            assert!(!TICKET_MUTATING_TOOL_NAMES.contains(&name));
        }
        for name in TICKET_MUTATING_TOOL_NAMES {
            assert!(TICKET_TOOL_NAMES.contains(&name));
            assert!(!TICKET_READ_ONLY_TOOL_NAMES.contains(&name));
        }
        assert_eq!(
            TICKET_READ_ONLY_TOOL_NAMES.len() + TICKET_MUTATING_TOOL_NAMES.len(),
            TICKET_TOOL_NAMES.len()
        );
    }

    #[test]
    fn tool_descriptions_include_configured_ticket_record_language_guidance() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp).with_record_language(Some("Japanese"));
        let description = tool_description_by_name(backend, "TicketComment");

        assert!(description.contains("Ticket record language: Japanese"));
    }

    #[test]
    fn tool_descriptions_omit_ticket_record_language_guidance_when_unset() {
        let temp = TempDir::new().unwrap();
        let description = tool_description_by_name(backend(&temp), "TicketComment");

        assert!(!description.contains("Ticket record language:"));
    }

    #[tokio::test]
    async fn ticket_tools_create_list_show_and_doctor() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let create = tool_by_name(backend.clone(), "TicketCreate");
        let list = tool_by_name(backend.clone(), "QueryTicket");
        let show = tool_by_name(backend.clone(), "ShowTicket");
        let doctor = tool_by_name(backend.clone(), "TicketDoctor");

        let created = create
            .execute(
                &json!({
                    "title": "Tool Created",
                    "body": "## Background\n\nCreated by tool.\n",
                    "targets": [
                        {
                            "repository_key": "main",
                            "ref_selector": "develop",
                            "access": "read_write"
                        },
                        {
                            "repository_key": "docs",
                            "access": "read_only"
                        }
                    ]
                })
                .to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        assert!(created.summary.contains("Created ticket"));
        let created_json: Value = serde_json::from_str(&created.content.unwrap()).unwrap();
        let id = created_json["id"].as_str().unwrap().to_string();
        let created_text = created_json.to_string();
        assert!(!created_text.contains("legacy_ticket"));
        assert!(!created_text.contains("needs_preflight"));
        assert!(!created_text.contains("action_required"));
        assert!(!created_text.contains("attention_required"));

        let listed = list
            .execute(&json!({ "state": "open" }).to_string(), Default::default())
            .await
            .unwrap();
        assert!(listed.summary.contains("Listed 1 ticket"));
        let listed_content = listed.content.unwrap();
        assert!(listed_content.contains("Tool Created"));
        assert!(!listed_content.contains("legacy_ticket"));
        assert!(!listed_content.contains("needs_preflight"));

        let shown = show
            .execute(
                &json!({ "id": id, "event_limit": 10 }).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        assert!(shown.summary.contains(&id));
        let shown_content = shown.content.unwrap();
        let shown_json: Value = serde_json::from_str(&shown_content).unwrap();
        assert_eq!(shown_json["meta"]["targets"][0]["repository_key"], "main");
        assert_eq!(shown_json["meta"]["targets"][0]["access"], "read_write");
        assert_eq!(shown_json["meta"]["targets"][1]["repository_key"], "docs");
        assert_eq!(shown_json["meta"]["targets"][1]["access"], "read_only");
        assert!(shown_content.contains("Created by tool"));
        assert!(!shown_content.contains("legacy_ticket"));
        assert!(!shown_content.contains("needs_preflight"));
        assert!(!shown_content.contains("action_required"));
        assert!(!shown_content.contains("attention_required"));

        let report = doctor
            .execute(&json!({}).to_string(), Default::default())
            .await
            .unwrap();
        assert!(report.summary.contains("0 error(s)"));
    }

    #[tokio::test]
    async fn ticket_list_tool_truncates_long_titles_and_hints() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let list = tool_by_name(backend.clone(), "QueryTicket");
        let mut ticket = NewTicket::new(format!(
            "Long Title {}",
            "x".repeat(LIST_TITLE_MAX_CHARS + 40)
        ));
        ticket.readiness = Some(format!(
            "Ready after review {}",
            "a".repeat(LIST_HINT_MAX_CHARS + 40)
        ));
        backend.create(ticket).unwrap();

        let listed = list
            .execute(&json!({}).to_string(), Default::default())
            .await
            .unwrap();
        let listed_json: Value = serde_json::from_str(&listed.content.unwrap()).unwrap();
        let title = listed_json["tickets"][0]["title"].as_str().unwrap();
        assert!(title.chars().count() <= LIST_TITLE_MAX_CHARS);
        assert!(title.ends_with("..."));
        let hint = listed_json["tickets"][0]["hints"][0].as_str().unwrap();
        assert!(hint.chars().count() <= "readiness:".chars().count() + LIST_HINT_MAX_CHARS);
        assert!(hint.ends_with("..."));
    }

    #[tokio::test]
    async fn ticket_list_tool_default_and_max_limits_are_bounded() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let list = tool_by_name(backend.clone(), "QueryTicket");
        for index in 0..(MAX_LIST_LIMIT + 5) {
            backend
                .create(NewTicket::new(format!("Ticket {index:03}")))
                .unwrap();
        }

        let default_list = list
            .execute(&json!({}).to_string(), Default::default())
            .await
            .unwrap();
        let default_json: Value = serde_json::from_str(&default_list.content.unwrap()).unwrap();
        assert_eq!(
            default_json["count"].as_u64(),
            Some((MAX_LIST_LIMIT + 5) as u64)
        );
        assert_eq!(
            default_json["returned"].as_u64(),
            Some(DEFAULT_LIST_LIMIT as u64)
        );
        assert_eq!(
            default_json["limit"].as_u64(),
            Some(DEFAULT_LIST_LIMIT as u64)
        );
        assert_eq!(default_json["truncated"].as_bool(), Some(true));
        assert_eq!(
            default_json["tickets"].as_array().unwrap().len(),
            DEFAULT_LIST_LIMIT
        );

        let high_limit = list
            .execute(
                &json!({ "limit": MAX_LIST_LIMIT + 500 }).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let high_json: Value = serde_json::from_str(&high_limit.content.unwrap()).unwrap();
        assert_eq!(high_json["returned"].as_u64(), Some(MAX_LIST_LIMIT as u64));
        assert_eq!(high_json["limit"].as_u64(), Some(MAX_LIST_LIMIT as u64));
        assert_eq!(high_json["truncated"].as_bool(), Some(true));
        assert_eq!(
            high_json["tickets"].as_array().unwrap().len(),
            MAX_LIST_LIMIT
        );
    }

    #[tokio::test]
    async fn ticket_list_tool_caps_all_and_closed_default_listing() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let list = tool_by_name(backend.clone(), "QueryTicket");
        for index in 0..(DEFAULT_LIST_LIMIT + 3) {
            let mut ticket = NewTicket::new(format!("Closed Ticket {index:03}"));
            ticket.workflow_state = Some(TicketState::Closed);
            backend.create(ticket).unwrap();
        }
        for index in 0..3 {
            backend
                .create(NewTicket::new(format!("Planning Ticket {index:03}")))
                .unwrap();
        }

        let active = list
            .execute(&json!({}).to_string(), Default::default())
            .await
            .unwrap();
        let active_json: Value = serde_json::from_str(&active.content.unwrap()).unwrap();
        assert_eq!(active_json["state_filter"], "active");
        assert_eq!(active_json["count"].as_u64(), Some(3));
        assert_eq!(active_json["returned"].as_u64(), Some(3));
        assert_eq!(active_json["truncated"].as_bool(), Some(false));

        let all = list
            .execute(&json!({ "state": "all" }).to_string(), Default::default())
            .await
            .unwrap();
        let all_json: Value = serde_json::from_str(&all.content.unwrap()).unwrap();
        assert_eq!(all_json["state_filter"], "all");
        assert_eq!(
            all_json["returned"].as_u64(),
            Some(DEFAULT_LIST_LIMIT as u64)
        );
        assert_eq!(all_json["truncated"].as_bool(), Some(true));

        let closed = list
            .execute(
                &json!({ "state": "closed" }).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let closed_json: Value = serde_json::from_str(&closed.content.unwrap()).unwrap();
        assert_eq!(closed_json["state_filter"], "closed");
        assert_eq!(
            closed_json["count"].as_u64(),
            Some((DEFAULT_LIST_LIMIT + 3) as u64)
        );
        assert_eq!(
            closed_json["returned"].as_u64(),
            Some(DEFAULT_LIST_LIMIT as u64)
        );
        assert_eq!(closed_json["truncated"].as_bool(), Some(true));
    }

    #[tokio::test]
    async fn ticket_list_tool_accepts_multi_state_list_and_rejects_mixed_filters() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let list = tool_by_name(backend.clone(), "QueryTicket");
        let planning = backend.create(NewTicket::new("Planning Ticket")).unwrap();
        let mut ready_input = NewTicket::new("Ready Ticket");
        ready_input.workflow_state = Some(TicketState::Open);
        let ready = backend.create(ready_input).unwrap();
        let mut closed_input = NewTicket::new("Closed Ticket");
        closed_input.workflow_state = Some(TicketState::Closed);
        let closed = backend.create(closed_input).unwrap();

        let listed = list
            .execute(
                &json!({ "states": ["open", "closed"] }).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let listed_json: Value = serde_json::from_str(&listed.content.unwrap()).unwrap();
        assert_eq!(listed_json["state_filter"], "open,closed");
        assert_eq!(listed_json["count"].as_u64(), Some(3));
        let listed_ids = listed_json["tickets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|ticket| ticket["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(listed_ids.contains(&planning.id.as_str()));
        assert!(listed_ids.contains(&closed.id.as_str()));
        assert!(listed_ids.contains(&ready.id.as_str()));

        let mixed = list
            .execute(
                &json!({ "state": "active", "states": ["open"] }).to_string(),
                Default::default(),
            )
            .await;
        assert!(mixed.is_err());

        let empty = list
            .execute(&json!({ "states": [] }).to_string(), Default::default())
            .await;
        assert!(empty.is_err());
    }

    #[tokio::test]
    async fn ticket_edit_item_tool_supports_exact_body_replacement() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let mut input = NewTicket::new("Tool Body Edit");
        input.body = MarkdownText::new("one\ntwo\none\n");
        let created = backend.create(input).unwrap();
        let edit = tool_by_name(backend.clone(), "TicketEditItem");

        let output = edit
            .execute(
                &json!({
                    "ticket": created.id.clone(),
                    "old_string": "one",
                    "new_string": "ONE",
                    "replace_all": true,
                    "author": "tool-test"
                })
                .to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&output.content.unwrap()).unwrap();
        assert_eq!(
            value["initial_post"]["body"]
                .as_str()
                .unwrap()
                .trim_start_matches('\n'),
            "ONE\ntwo\nONE\n"
        );

        let record = backend
            .show(TicketIdOrSlug::Id(created.id.clone()))
            .unwrap();
        assert_eq!(record.events.len(), 1);
        assert_eq!(record.events[0].kind, TicketEventKind::Comment);
        assert_eq!(record.events[0].body, record.document.body);
        assert!(record.events[0].edited_at.is_some());

        let error = edit
            .execute(
                &json!({
                    "ticket": created.id,
                    "old_string": "ONE"
                })
                .to_string(),
                Default::default(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("old_string and new_string"));
    }

    #[tokio::test]
    async fn ticket_tools_preserve_body_discussion_and_relations_without_plan_records() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let created = tool_by_name(backend.clone(), "TicketCreate")
            .execute(
                &json!({"title":"Relation Source", "body":"Deliver the API after its dependency."})
                    .to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let created: Value = serde_json::from_str(&created.content.unwrap()).unwrap();
        let source = backend
            .show(created["id"].as_str().unwrap().into())
            .unwrap()
            .meta;
        tool_by_name(backend.clone(), "TicketComment")
            .execute(
                &json!({"ticket":source.id, "body":"Keep the existing caller compatible."})
                    .to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let target = backend.create(NewTicket::new("Relation Target")).unwrap();
        let record = tool_by_name(backend.clone(), "TicketRelationRecord");
        let remove = tool_by_name(backend.clone(), "TicketRelationRemove");
        let query = tool_by_name(backend.clone(), "TicketRelationQuery");
        let show = tool_by_name(backend.clone(), "ShowTicket");

        let recorded = record
            .execute(
                &json!({
                    "ticket": source.id.clone(),
                    "kind": "depends_on",
                    "target": target.id.clone(),
                    "note": "target first",
                    "author": "test"
                })
                .to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        assert!(recorded.summary.contains("Recorded ticket relation"));
        let recorded_json: Value = serde_json::from_str(&recorded.content.unwrap()).unwrap();
        assert_eq!(recorded_json["kind"], "depends_on");
        assert_eq!(recorded_json["target"], target.id);

        let queried = query
            .execute(
                &json!({ "ticket": target.id.clone() }).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let queried_json: Value = serde_json::from_str(&queried.content.unwrap()).unwrap();
        assert_eq!(queried_json["count"], 1);
        assert_eq!(queried_json["relations"][0]["ticket_id"], source.id);

        let shown = show
            .execute(
                &json!({ "id": target.id.clone() }).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let shown_json: Value = serde_json::from_str(&shown.content.unwrap()).unwrap();
        assert_eq!(
            shown_json["relations"]["incoming"][0]["inverse_kind"],
            "dependency_of"
        );

        // Reopen real storage before reading the ordinary coordination context.
        let reopened = sqlite_backend(&temp);
        let context =
            assert_value_read_matches_tools(&reopened, "ShowTicket", json!({"id":source.id})).await;
        assert_eq!(
            context["initial_post"]["body"],
            "Deliver the API after its dependency."
        );
        assert!(context.get("body").is_none());
        assert_eq!(context["events"]["count"], 1);
        assert!(
            context["events"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| {
                    event["kind"] == "comment"
                        && event["body"] == "Keep the existing caller compatible."
                })
        );
        assert_eq!(context["relations"]["outgoing"][0]["kind"], "depends_on");
        assert_eq!(context["relations"]["outgoing"][0]["target"], target.id);
        assert_eq!(context["meta"]["state"], "open");

        let removed = remove
            .execute(
                &json!({
                    "ticket": source.id.clone(),
                    "kind": "depends_on",
                    "target": target.id.clone()
                })
                .to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        assert!(removed.summary.contains("Removed ticket relation"));
        let removed_json: Value = serde_json::from_str(&removed.content.unwrap()).unwrap();
        assert_eq!(removed_json["kind"], "depends_on");
        assert_eq!(removed_json["target"], target.id);

        let queried_after_remove = query
            .execute(
                &json!({ "ticket": source.id }).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let queried_after_remove_json: Value =
            serde_json::from_str(&queried_after_remove.content.unwrap()).unwrap();
        assert_eq!(queried_after_remove_json["count"], 0);

        let shown_after_remove = show
            .execute(&json!({ "id": target.id }).to_string(), Default::default())
            .await
            .unwrap();
        let shown_after_remove_json: Value =
            serde_json::from_str(&shown_after_remove.content.unwrap()).unwrap();
        assert_eq!(shown_after_remove_json["relations"]["incoming"], json!([]));
    }

    #[tokio::test]
    async fn ticket_intake_ready_records_summary_with_validated_target() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let mut input = NewTicket::new("Intake Workflow");
        input.targets = vec![write_target("main")];
        let created = backend.create(input).unwrap();
        tool_by_name(backend.clone(), "TicketIntakeReady")
            .execute(
                &json!({
                    "ticket": created.id.clone(),
                    "intake_summary": "Requirements and target are accepted.",
                    "reason": "intake_complete"
                })
                .to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let record = backend.show(TicketIdOrSlug::Id(created.id)).unwrap();
        assert_eq!(record.meta.workflow_state, TicketState::Open);
        assert_eq!(
            record.meta.targets[0].ref_selector.as_deref(),
            Some("develop")
        );
        assert_eq!(
            record
                .events
                .iter()
                .filter(|event| event.kind == TicketEventKind::IntakeSummary)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn ticket_mark_ready_tool_rejects_closed_ticket() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let mut input = NewTicket::new("Already Closed");
        input.workflow_state = Some(TicketState::Closed);
        let created = backend.create(input).unwrap();
        let intake_ready = tool_by_name(backend.clone(), "TicketMarkReady");

        let error = intake_ready
            .execute(
                &json!({
                    "ticket": created.id.clone(),
                    "intake_summary": "Should not rewrite closed case."
                })
                .to_string(),
                Default::default(),
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("stale ticket workflow state"));
        let record = backend.show(TicketIdOrSlug::Id(created.id)).unwrap();
        assert_eq!(record.meta.workflow_state, TicketState::Closed);
        assert!(!record.events.iter().any(|event| {
            event.kind == TicketEventKind::StateChanged
                && event.state_field.as_deref() == Some("state")
        }));
    }

    #[tokio::test]
    async fn ticket_show_requires_exactly_one_identifier() {
        let temp = TempDir::new().unwrap();
        let show = tool_by_name(backend(&temp), "ShowTicket");
        let error = show
            .execute(
                &json!({ "id": "a", "query": "b" }).to_string(),
                Default::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn ticket_create_uses_opaque_id_without_repository_local_writes() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let create = tool_by_name(backend.clone(), "TicketCreate");
        let output = create
            .execute(
                &json!({ "title": "Escape" }).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&output.content.unwrap()).unwrap();
        let id = value["id"].as_str().unwrap();
        assert!(!id.contains("escape"));
        assert!(!temp.path().join("escape").exists());
        assert!(!temp.path().join(".yoi").exists());
        assert!(!temp.path().join("tickets").exists());
        assert!(temp.path().join("tickets.db").is_file());
        assert_eq!(
            backend.list(crate::TicketListQuery::all()).unwrap().len(),
            1
        );
    }

    #[test]
    fn ticket_tool_definitions_have_expected_names_and_schemas() {
        let temp = TempDir::new().unwrap();
        let tools = ticket_tools(backend(&temp));
        let create_schema = tools
            .iter()
            .map(|definition| definition().0)
            .find(|meta| meta.name == "TicketCreate")
            .unwrap()
            .input_schema
            .to_string();
        assert!(!create_schema.contains("legacy_ticket"));
        assert!(!create_schema.contains("needs_preflight"));
        assert!(!create_schema.contains("action_required"));
        assert!(!create_schema.contains("attention_required"));
        let create_properties = input_schema("TicketCreate")["properties"]
            .as_object()
            .unwrap()
            .clone();
        assert!(create_properties.contains_key("targets"));
        assert!(!create_properties.contains_key("repository_key"));
        assert!(!create_properties.contains_key("assignee"));
        assert!(!create_properties.contains_key("ref_selector"));
        assert!(create_schema.contains("read_only"));
        assert!(create_schema.contains("read_write"));
        for removed in [
            "TicketOrchestrationPlanRecord",
            "TicketOrchestrationPlanQuery",
        ] {
            assert!(
                !tools
                    .iter()
                    .any(|definition| definition().0.name == removed)
            );
            assert!(!TICKET_ORCHESTRATION_TOOL_NAMES.contains(&removed));
            assert!(!TICKET_ORCHESTRATION_READ_ONLY_TOOL_NAMES.contains(&removed));
        }
        let relation_schema = input_schema("TicketRelationRecord");
        assert!(
            relation_schema["properties"]
                .as_object()
                .unwrap()
                .contains_key("target")
        );
        let query_schema = input_schema("TicketRelationQuery");
        assert!(
            query_schema["properties"]
                .as_object()
                .unwrap()
                .contains_key("kind")
        );
        let edit_schema = tools
            .iter()
            .map(|definition| definition().0)
            .find(|meta| meta.name == "TicketEditItem")
            .unwrap()
            .input_schema
            .to_string();
        assert!(edit_schema.contains("old_string"));
        assert!(edit_schema.contains("new_string"));
        assert!(edit_schema.contains("replace_all"));
        assert!(edit_schema.contains("targets"));
        assert!(
            !input_schema("TicketEditItem")["properties"]
                .as_object()
                .unwrap()
                .contains_key("target")
        );
        for name in [
            "TicketCreate",
            "TicketEditItem",
            "TicketEditPost",
            "TicketComment",
            "TicketPlan",
            "TicketImplementationReport",
            "TicketMarkReady",
            "TicketQueue",
            "TicketRelationRecord",
        ] {
            let schema = tools
                .iter()
                .map(|definition| definition().0)
                .find(|meta| meta.name == name)
                .unwrap()
                .input_schema;
            let properties = schema["properties"].as_object().unwrap();
            assert!(!properties.contains_key("author"), "{name} exposes author");
            assert!(
                !properties.contains_key("queued_by"),
                "{name} exposes queued_by"
            );
            if matches!(
                name,
                "TicketComment" | "TicketPlan" | "TicketImplementationReport"
            ) {
                assert!(!properties.contains_key("role"), "{name} exposes role");
            }
        }
        let names = tools
            .into_iter()
            .map(|definition| definition().0)
            .map(|meta| {
                assert_eq!(meta.input_schema["type"], "object");
                meta.name
            })
            .collect::<Vec<_>>();
        assert_eq!(names, TICKET_TOOL_NAMES);
    }

    #[test]
    fn individual_tool_definition_factory_is_callable() {
        let temp = TempDir::new().unwrap();
        let create = tool(tool_definition::<TicketCreateTool>(
            "TicketCreate",
            backend(&temp).into(),
        ));
        let _ = create;
    }
    #[test]
    fn case_tool_schema_exposes_common_cas_and_no_legacy_unguarded_mutation() {
        let temp = TempDir::new().unwrap();
        let definition = ticket_tools(backend(&temp))
            .into_iter()
            .find(|d| d().0.name == "TicketCaseUpdate")
            .unwrap();
        let (meta, _) = definition();
        let schema = &meta.input_schema;
        for field in [
            "ticket",
            "expected_content_digest",
            "expected_state",
            "expected_closure_operation_key",
            "operation_key",
            "action",
            "explanation",
        ] {
            assert!(
                schema["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|name| name == field),
                "missing {field}: {schema}"
            );
        }
        assert!(
            schema["properties"]
                .get("expected_closure_operation_key")
                .is_some()
        );
        assert!(!TICKET_TOOL_NAMES.contains(&"TicketWorkflowState"));
        assert!(!TICKET_TOOL_NAMES.contains(&"TicketClose"));
    }

    #[tokio::test]
    async fn case_tool_closes_replays_corrects_and_reopens_with_bounded_show_history() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let created = backend.create(NewTicket::new("Case via tool")).unwrap();
        let observed = backend.show(created.id.clone().into()).unwrap();
        let update = tool_by_name(backend.clone(), "TicketCaseUpdate");
        let input = json!({"ticket": created.id, "expected_content_digest": crate::ticket_content_digest(&observed), "expected_state": "open", "expected_closure_operation_key": null,
            "operation_key": "tool-close", "action": {"action":"close", "reason":"not_planned"}, "explanation": "Not pursuing this case.\n\nThis is not a failure milestone.", "references": [{"kind":"result", "target":"doc:decision"}]});
        update
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap();
        update
            .execute(&input.to_string(), Default::default())
            .await
            .unwrap();
        let closed = backend.show(created.id.clone().into()).unwrap();
        assert_eq!(closed.case_history.len(), 1);
        assert_eq!(
            closed.current_closure.as_ref().unwrap().reason,
            crate::TicketClosureReason::NotPlanned
        );
        let mut correction = input.clone();
        correction["expected_state"] = json!("closed");
        correction["expected_closure_operation_key"] = json!("tool-close");
        correction["operation_key"] = json!("tool-correct");
        correction["action"] = json!({"action":"correct_closure", "reason":"duplicate"});
        correction["explanation"] = json!("A long judgment ".repeat(1000));
        update
            .execute(&correction.to_string(), Default::default())
            .await
            .unwrap();
        let show = tool_by_name(backend.clone(), "ShowTicket");
        let output = show
            .execute(
                &json!({"id":created.id, "event_limit":1, "body_max_bytes":128}).to_string(),
                Default::default(),
            )
            .await
            .unwrap();
        let value: Value = serde_json::from_str(&output.content.unwrap()).unwrap();
        assert_eq!(value["closure_operation_key"], "tool-correct");
        assert_eq!(value["case_history"]["count"], 2);
        assert_eq!(value["case_history"]["items"].as_array().unwrap().len(), 1);
        assert!(value["current_closure"].get("explanation").is_none());
        assert!(
            value["case_history"]["items"][0]
                .get("explanation")
                .is_none()
        );
        assert_eq!(value["events"]["items"][0]["body_truncated"], true);
        assert!(value["content_digest"].as_str().unwrap().len() == 64);
        let mut reopen = correction;
        reopen["expected_closure_operation_key"] = json!("tool-correct");
        reopen["operation_key"] = json!("tool-reopen");
        reopen["action"] = json!({"action":"reopen"});
        reopen["explanation"] = json!("Reconsider");
        update
            .execute(&reopen.to_string(), Default::default())
            .await
            .unwrap();
        let reopened = backend.show(created.id.clone().into()).unwrap();
        assert_eq!(reopened.meta.workflow_state, TicketState::Open);
        assert_eq!(reopened.case_history.len(), 3);
        assert_eq!(
            reopened.closure_operation_key.as_deref(),
            Some("tool-correct")
        );
        assert!(
            update
                .execute(
                    &reopen.to_string().replace("tool-correct", "wrong-closure"),
                    Default::default()
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn show_views_deduplicate_bound_history_and_read_exact_unicode_posts() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let body = "long-requirement-".repeat(700);
        let mut input = NewTicket::new("Read projections");
        input.body = MarkdownText::new(body.clone());
        let reference = backend.create(input).unwrap();
        for index in 0..5 {
            backend
                .add_event(
                    reference.id.clone().into(),
                    NewTicketEvent::new(TicketEventKind::Comment, format!("comment-{index}")),
                )
                .unwrap();
        }
        let before = backend.show(reference.id.clone().into()).unwrap();
        let detail = ticket_json(&before, 20, 20, DEFAULT_BODY_MAX_BYTES);
        assert_eq!(detail.to_string().matches(&body).count(), 1);
        assert!(detail.get("body").is_none());
        assert!(
            detail["events"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|event| event["is_initial"] == false)
        );
        let mut larger = before.clone();
        larger.document.body = MarkdownText::new("prose".repeat(100_000));
        larger.events[0].body = larger.document.body.clone();
        larger
            .events
            .extend(vec![before.events.last().unwrap().clone(); 1000]);
        let small_summary = ticket_status_json(&before).to_string();
        let large_summary = ticket_status_json(&larger).to_string();
        assert_eq!(small_summary.len(), large_summary.len());
        eprintln!(
            "Ticket generic bytes: detail={}, summary={} (unchanged with 500KB body / 1000 extra events)",
            detail.to_string().len(),
            small_summary.len()
        );

        let show = tool_by_name(backend.clone(), "ShowTicket");
        let mut cursor = Value::Null;
        let mut seen = Vec::new();
        loop {
            let output = show.execute(&json!({"id": reference.id, "view": "history", "event_limit": 2, "event_cursor": cursor}).to_string(), Default::default()).await.unwrap();
            let page: Value = serde_json::from_str(&output.content.unwrap()).unwrap();
            assert_eq!(page.as_object().unwrap().len(), 3);
            for event in page["thread"]["items"].as_array().unwrap() {
                seen.push(event["event_ref"].as_str().unwrap().to_owned());
            }
            if cursor.is_null() {
                backend
                    .add_event(
                        reference.id.clone().into(),
                        NewTicketEvent::new(TicketEventKind::Comment, "newer append"),
                    )
                    .unwrap();
            }
            cursor = page["event_page"]["next_cursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        seen.sort();
        let mut expected: Vec<_> = before
            .events
            .iter()
            .filter(|event| !event.is_initial)
            .map(|event| event.event_ref.clone())
            .collect();
        expected.sort();
        assert_eq!(seen, expected);
        assert!(
            show.execute(
                &json!({"id": reference.id, "view":"history", "event_cursor":"guessed"})
                    .to_string(),
                Default::default()
            )
            .await
            .is_err()
        );

        let unicode = "全文🦀é\n".repeat(20_000);
        let post = &before.events[0];
        let edit = tool_by_name(backend.clone(), "TicketEditPost");
        let edit_args = json!({"ticket":reference.id, "event_ref":post.event_ref, "expected_body":post.body.as_str(), "body":unicode});
        edit.execute(&edit_args.to_string(), Default::default())
            .await
            .unwrap();
        let full = show.execute(&json!({"id":reference.id, "view":"post", "event_ref":post.event_ref, "body_max_bytes":1}).to_string(), Default::default()).await.unwrap();
        let full: Value = serde_json::from_str(&full.content.unwrap()).unwrap();
        assert_eq!(full["post"]["body"], unicode);
        assert_eq!(full["post"]["body_truncated"], false);
        assert_eq!(full["post"]["editable"], true);
        assert!(
            edit.execute(&edit_args.to_string(), Default::default())
                .await
                .is_err()
        );
        for args in [
            json!({"view":"post"}),
            json!({"view":"summary", "event_ref":post.event_ref}),
            json!({"view":"summary", "event_cursor":"x"}),
        ] {
            let mut args = args;
            args["id"] = json!(reference.id);
            assert!(
                show.execute(&args.to_string(), Default::default())
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn exact_post_read_rejects_oversize_instead_of_truncating_edit_input() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let mut input = NewTicket::new("Full-post limit");
        input.body = MarkdownText::new("x".repeat(1024 * 1024 + 1));
        let reference = backend.create(input).unwrap();
        let observed = backend.show(reference.id.clone().into()).unwrap();
        let event_ref = &observed
            .events
            .iter()
            .find(|event| event.is_initial)
            .unwrap()
            .event_ref;
        let show = tool_by_name(backend.clone(), "ShowTicket");
        let error = show
            .execute(
                &json!({"id":reference.id, "view":"post", "event_ref":event_ref}).to_string(),
                Default::default(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("1 MiB"));
        assert_eq!(backend.show(reference.id.into()).unwrap(), observed);
    }

    #[tokio::test]
    async fn case_tool_rejects_legacy_states_and_unrecognized_input_fields() {
        let temp = TempDir::new().unwrap();
        let backend = backend(&temp);
        let created = backend.create(NewTicket::new("Validation")).unwrap();
        let observed = backend.show(created.id.clone().into()).unwrap();
        let update = tool_by_name(backend.clone(), "TicketCaseUpdate");
        let input = json!({"ticket":created.id, "expected_content_digest":crate::ticket_content_digest(&observed), "expected_state":"open", "operation_key":"key", "action":{"action":"close", "reason":"unknown"}, "explanation":"Reason"});
        let mut legacy = input.clone();
        legacy["expected_state"] = json!("done");
        assert!(
            update
                .execute(&legacy.to_string(), Default::default())
                .await
                .is_err()
        );
        let mut unknown = input;
        unknown["from"] = json!("open");
        assert!(
            update
                .execute(&unknown.to_string(), Default::default())
                .await
                .is_err()
        );
        assert_eq!(backend.show(created.id.into()).unwrap(), observed);
    }
}
