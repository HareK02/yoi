//! Ticket Feature and native WIP projection connected to the Workspace API.
//!
//! The `ticket` crate owns the Ticket domain and regular Tools; the Backend owns Workspace state,
//! relationships, and audit. This module connects a scoped Workspace client to the enabled Tools.
//! Shared WIP references and unknown outcomes follow [`crate::wip`].
//!
//! # Route-bound subjects
//!
//! The native projection exposes `/tickets` and one immediate child segment. Items accept canonical
//! `T-*`, legacy migrated `O-*` aliases, or canonical internal IDs; deeper suffixes are rejected.
//! Item subjects come exclusively from the route; related targets remain explicit typed inputs.
//! The `native` module owns the native action contracts, descriptor and input conversion. Enabled domain
//! actions retain the Feature access flags and operation-specific Host authorization;
//! neither native presence nor Feature activation grants Backend authority. The Tool and native
//! input boundaries converge on shared domain execution without inspecting each other's schemas.
//!
//! # Independent judgments and lifecycle
//!
//! Case judgments, classification, delivery evidence, and Worker
//! lifecycle retain their separate Backend contracts. Case updates compare content, state, and
//! the explicitly observed nullable closure key; they require no universal MR approval and create
//! none. Reopening does not restore execution rights. Dependencies remain diagnostics, not blanket start gates.
//! Classification mutations use stable tag IDs, tag-operation CAS, or full membership-set CAS,
//! never display names, case state, or the editable content digest as classification authority.
//!
//! # Bounded responses and observation invalidation
//!
//! Query/create/read separate typed subject and relationship Entries from bounded domain data.
//! The result boundary owns this contract; it does not eagerly expand or observe related Objects.
//! Successful item-read response hashes feed route validators; canonical/internal aliases share an
//! observation group. Mutation receipts are not complete representations, so updates discard
//! observation hashes. Related targets are also invalidated; no mutation
//! counter is created. These local observations replace neither Backend item/state CAS nor current
//! authorization.
//!
//! Fetching canonical references after mutations uses failure classes acknowledging that writes may
//! already have succeeded. HTTP failures at that stage are not misclassified as "unexecuted".
//! Optional native arguments distinguish omission from the explicitly declared nullable union;
//! defaults and business validation belong to the shared domain executor. Refresh v1 observations
//! to obtain v2 contracts; never reinterpret or automatically replay an old mutation.

pub(crate) mod permission_declaration;

mod authorization_attempt;
#[cfg(test)]
mod authorization_mapping_tests;
#[cfg(test)]
mod authorization_support;
mod identity_search;
mod implementation_reports;
fn authorize_ticket_target(
    client: &dyn WorkspaceClient,
    operation: &str,
    ticket_id: &str,
) -> Result<(), ToolError> {
    let workspace_id = client
        .workspace_id()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            ToolError::InvalidArgument(
                "Ticket authorization requires Backend Workspace identity".into(),
            )
        })?;
    client
        .authorize_operation(
            operation,
            &server_api::authorization::PermissionResource::Ticket {
                workspace_id: workspace_id.into(),
                ticket_id: ticket_id.into(),
            },
        )
        .map_err(map_ticket_authorization_error)
}
mod native;
mod notification_diagnostics;
mod response;
use response::Reply;
use ticket::TicketOperationRef as Origin;
mod parent_links;
mod related_workers_public;
mod results;
#[cfg(test)]
mod surface_tests;
mod tags;

use crate::feature::contracts::{
    TICKET_SERVICE_ID, TICKET_SERVICE_VERSION, TicketHandoff, TicketService,
};

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use ticket::{
    NewTicket, NewTicketEvent, NewTicketRelation, Result as TicketResult, Ticket, TicketBackend,
    TicketBackendOperation, TicketBackendOperationResult, TicketDoctorReport, TicketError,
    TicketIdOrSlug, TicketIntakeSummary, TicketListQuery, TicketRef, TicketRelation,
    TicketRelationKind, TicketRelationView, TicketState, TicketStateChange, TicketSummary,
    tool::{TICKET_TOOL_NAMES, TicketToolBackend, ticket_tool_description, ticket_tools},
};
use wip_protocol::{
    Documentation, INTERFACE_FORMAT_V1, InterfaceDescriptor, Object, OperationDeclaration,
    ProtocolError, ProtocolErrorCode, Value as WipValue,
};

use crate::feature::{
    FeatureDescriptor, FeatureInstallContext, FeatureInstallError, FeatureInstructionContribution,
    FeatureInstructionDeclaration, FeatureInstructionId, FeatureModule, ServiceDeclaration,
    ServiceId, ToolContribution, ToolDeclaration, ToolDefinition,
};
use crate::wip::{
    WipCallContext, WipDynamicItem, WipDynamicItemResolver, WipDynamicMount, WipMountError,
    WipMountRegistry, WipNamespaceRoute, WipOperationError, WipOperationHandler,
    WipOperationOutput, WipProjection, WipProjectionKind, json_to_wip,
};
use crate::worker::{WorkspaceClient, WorkspaceRequest, WorkspaceRequestMethod};
use agen::tool::{Tool, ToolError, ToolExecutionContext, ToolMeta, ToolOutput};

use super::resource_projection::{
    project_ticket_detail, project_ticket_history, project_ticket_post, project_ticket_query,
    project_ticket_status,
};
use ticket::tool::ShowTicketView;

#[derive(Clone, Copy)]
enum WorkspaceTicketReadKind {
    Query,
    Show,
}

impl WorkspaceTicketReadKind {
    fn name(self) -> &'static str {
        match self {
            Self::Query => "QueryTicket",
            Self::Show => "ShowTicket",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Query => {
                "Query authoritative Workspace Tickets with bounded typed filters (including direct parent or parentless roots), stable snippets, evidence summaries, and cursor metadata. Parent decomposition does not imply state, dependency or inherited authority."
            }
            Self::Show => {
                "Read one authoritative Workspace Ticket. Use view=summary for current state/CAS, targets, and MR evidence without prose/history; detail (default) for canonical initial_post and bounded discussion; history with event_cursor for only thread/page metadata; post with an observed event_ref for the exact full post. Reconcile keyed comments by operation_key and event_ref across pages; absence is inconclusive. Use notification_source_event_ids with NotificationDiagnostics under current authority. A saved comment does not prove acceptance or processing. Never use truncated text for edit CAS or guess event IDs. Read targets before choosing a repository; a null selector remains unspecified. Read parent_link in detail for its exact nullable CAS observation before TicketParentSet; direct children use TicketChildrenQuery. Parent links grant no inherited authority. Summary alone is not approval or completion authority."
            }
        }
    }

    fn schema(self) -> Value {
        match self {
            Self::Query => serde_json::to_value(schemars::schema_for!(WorkspaceQueryTicketInput))
                .expect("QueryTicket schema serializes"),
            Self::Show => serde_json::to_value(schemars::schema_for!(WorkspaceShowTicketInput))
                .expect("ShowTicket schema serializes"),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WorkspaceTicketEvidenceFilter {
    MergeRequest,
    Commit,
    ApprovedReview,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WorkspaceTicketReviewFilter {
    None,
    Unknown,
    Pending,
    Approved,
    RequestChanges,
    UnresolvedChanges,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WorkspaceTicketAttentionFilter {
    UnresolvedReview,
    MissingCommit,
    Blocked,
    Unblocked,
    AwaitingReview,
    UnresolvedChanges,
    StaleAfterRescope,
    MissingEvidence,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WorkspaceTicketRelationFilter {
    DependsOn,
    Blocks,
    Related,
    Supersedes,
    DuplicateOf,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WorkspaceTicketSort {
    Relevance,
    UpdatedDesc,
    CreatedDesc,
    Priority,
    Title,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkspaceQueryTicketInput {
    /// Exact current closed-case reason; reopened/history-only reasons do not match.
    closure_reason: Option<ticket::TicketClosureReason>,
    /// Full-text match over Ticket title, item body, and bounded thread excerpts.
    query: Option<String>,
    /// Exact case states (open or closed). Empty means every state.
    #[serde(default)]
    states: Vec<TicketState>,
    /// Exact typed event kinds that must occur in the bounded thread window.
    #[serde(default)]
    event_kinds: Vec<String>,
    /// Required evidence kinds: merge_request, commit, or approved_review.
    #[serde(default)]
    evidence: Vec<WorkspaceTicketEvidenceFilter>,
    /// Current authoritative Merge Request review status: none, pending, approved,
    /// request_changes, or unresolved_changes.
    review_status: Option<WorkspaceTicketReviewFilter>,
    /// Attention filters include unresolved_review, missing_commit,
    /// blocked, unblocked, awaiting_review, unresolved_changes,
    /// stale_after_rescope, and missing_evidence.
    #[serde(default)]
    attention: Vec<WorkspaceTicketAttentionFilter>,
    /// Related Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    related_ticket_id: Option<String>,
    relation_kind: Option<WorkspaceTicketRelationFilter>,
    /// Work decomposition: no filter when omitted; kind none selects roots, parent selects direct children.
    parent: Option<ticket::TicketParentFilter>,
    /// All stable tag IDs must be attached (AND); at most 100 unique IDs.
    #[serde(default)]
    #[schemars(length(max = 100))]
    tag_ids: Vec<String>,
    /// At least one stable tag ID must be attached (OR), unless empty.
    #[serde(default)]
    #[schemars(length(max = 100))]
    tag_ids_any: Vec<String>,
    /// None of these stable tag IDs may be attached (NOT).
    #[serde(default)]
    #[schemars(length(max = 100))]
    tag_ids_none: Vec<String>,
    updated_after: Option<String>,
    updated_before: Option<String>,
    /// relevance (default when query is present), updated_desc, created_desc,
    /// priority, or title.
    sort: Option<WorkspaceTicketSort>,
    /// Page size; bounded by the Backend to 1..=100.
    limit: Option<usize>,
    /// Opaque cursor returned by a prior QueryTicket page.
    cursor: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
struct WorkspaceShowTicketInput {
    /// summary omits prose/history; detail is default; history returns only a thread page; post returns the exact full post up to 1 MiB (larger posts fail, never truncate).
    #[serde(default)]
    view: ShowTicketView,
    /// Exact observed event_ref, required only for view=post. Never a display ordinal.
    event_ref: Option<String>,
    /// Ticket reference. Prefer `T-*`; canonical internal ids remain accepted for compatibility.
    id: String,
    /// Most-recent thread entries to return, bounded by the Backend to 1..=100.
    event_limit: Option<usize>,
    /// Opaque event cursor returned by a prior ShowTicket page.
    event_cursor: Option<String>,
}

#[derive(Clone)]
struct WorkspaceTicketReadTool {
    client: Arc<dyn WorkspaceClient>,
    kind: WorkspaceTicketReadKind,
}

#[async_trait]
impl Tool for WorkspaceTicketReadTool {
    async fn execute(
        &self,
        input: &str,
        _context: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let command = match self.kind {
            WorkspaceTicketReadKind::Query => WorkspaceTicketReadCommand::Query(
                serde_json::from_str(input)
                    .map_err(|e| ToolError::InvalidArgument(e.to_string()))?,
            ),
            WorkspaceTicketReadKind::Show => WorkspaceTicketReadCommand::Show(
                serde_json::from_str(input)
                    .map_err(|e| ToolError::InvalidArgument(e.to_string()))?,
            ),
        };
        self.execute_domain(command)
    }
}

enum WorkspaceTicketReadCommand {
    Query(WorkspaceQueryTicketInput),
    Show(WorkspaceShowTicketInput),
}
impl WorkspaceTicketReadTool {
    fn execute_domain(&self, command: WorkspaceTicketReadCommand) -> Result<ToolOutput, ToolError> {
        let value = self.execute_value(command)?;
        Ok(ToolOutput {
            summary: self.kind.name().to_string(),
            content: Some(
                serde_json::to_string(&value)
                    .map_err(|error| ToolError::Internal(error.to_string()))?,
            ),
            attachments: Vec::new(),
        })
    }

    fn execute_value(&self, command: WorkspaceTicketReadCommand) -> Result<Value, ToolError> {
        let workspace_id = self.client.workspace_id().ok_or_else(|| {
            ToolError::InvalidArgument("Workspace Ticket reads require workspace identity".into())
        })?;
        let mut view = ShowTicketView::Detail;
        let mut method = WorkspaceRequestMethod::Post;
        let (path, body, target) = match command {
            WorkspaceTicketReadCommand::Query(input) => {
                if let Some(ticket::TicketParentFilter::Parent { ticket }) = &input.parent {
                    authorize_ticket_item(
                        self.client.as_ref(),
                        "ticket.relation.query",
                        &TicketIdOrSlug::from(ticket.as_str()),
                    )
                    .map_err(|error| ticket::tool::backend_error("QueryTicket", error))?;
                }
                for (name, ids) in [
                    ("tag_ids", &input.tag_ids),
                    ("tag_ids_any", &input.tag_ids_any),
                    ("tag_ids_none", &input.tag_ids_none),
                ] {
                    tags::validate_ids(name, ids)?;
                }
                (
                    format!("/api/w/{workspace_id}/tickets/query"),
                    serde_json::to_value(input)
                        .map_err(|error| ToolError::ExecutionFailed(error.to_string()))?,
                    None,
                )
            }
            WorkspaceTicketReadCommand::Show(input) => {
                if input.id.trim().is_empty() {
                    return Err(ToolError::InvalidArgument(
                        "ShowTicket.id must not be empty".into(),
                    ));
                }
                view = input.view;
                view.validate(input.event_cursor.as_deref(), input.event_ref.as_deref())
                    .map_err(ToolError::InvalidArgument)?;
                let id =
                    WorkspaceHttpTicketBackend::ticket_path(&TicketIdOrSlug::from(input.id.trim()));
                if let Some(event_ref) = input.event_ref {
                    method = WorkspaceRequestMethod::Get;
                    let event_ref =
                        WorkspaceHttpTicketBackend::ticket_path(&TicketIdOrSlug::from(event_ref));
                    (
                        format!("/api/w/{workspace_id}/tickets/{id}/posts/{event_ref}"),
                        Value::Null,
                        Some(TicketIdOrSlug::from(input.id.trim())),
                    )
                } else {
                    let path = format!("/api/w/{workspace_id}/tickets/{id}/show");
                    let body = json!({
                        "event_limit": if view == ShowTicketView::Summary { Some(1) } else { input.event_limit },
                        "event_cursor": input.event_cursor,
                    });
                    (path, body, Some(TicketIdOrSlug::from(input.id.trim())))
                }
            }
        };
        match target {
            Some(id) => {
                authorize_ticket_item(self.client.as_ref(), "ticket.read", &id)
                    .map_err(|error| ticket::tool::backend_error("ShowTicket", error))?;
                authorize_ticket_item(self.client.as_ref(), "ticket.relation.read", &id)
            }
            None => authorize_ticket_operation(self.client.as_ref(), "ticket.query"),
        }
        .map_err(|error| ticket::tool::backend_error("Ticket read", error))?;
        let result = self
            .client
            .execute(if method == WorkspaceRequestMethod::Get {
                WorkspaceRequest::get(path)
            } else {
                WorkspaceRequest::json(
                    method,
                    path,
                    serde_json::to_string(&body)
                        .map_err(|error| ToolError::Internal(error.to_string()))?,
                )
            });
        let reply = Reply::tool(result, None, self.kind.name(), 8 * 1024 * 1024)?;
        let response_value: Value = reply.decode(self.kind.name())?;
        let invalid = |_: String| ticket::tool::backend_error(self.kind.name(), reply.invalid());
        match self.kind {
            WorkspaceTicketReadKind::Query => {
                serde_json::to_value(&project_ticket_query(response_value).map_err(invalid)?)
            }
            WorkspaceTicketReadKind::Show => match view {
                ShowTicketView::Detail => {
                    return parent_links::project_detail(
                        self.client.as_ref(),
                        response_value,
                        &reply,
                    );
                }
                ShowTicketView::Summary => {
                    serde_json::to_value(&project_ticket_status(response_value).map_err(invalid)?)
                }
                ShowTicketView::History => {
                    serde_json::to_value(&project_ticket_history(response_value).map_err(invalid)?)
                }
                ShowTicketView::Post => serde_json::to_value(
                    &json!({"post": project_ticket_post(response_value).map_err(invalid)?}),
                ),
            },
        }
        .map_err(|error| ToolError::Internal(error.to_string()))
    }
}

fn workspace_ticket_read_definition(
    client: Arc<dyn WorkspaceClient>,
    kind: WorkspaceTicketReadKind,
) -> ToolDefinition {
    Arc::new(move || {
        let meta = ToolMeta::new(kind.name())
            .description(kind.description())
            .input_schema(kind.schema());
        let tool: Arc<dyn Tool> = Arc::new(WorkspaceTicketReadTool {
            client: client.clone(),
            kind,
        });
        (meta, tool)
    })
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WorkspaceTicketCaseUpdateInput {
    /// Ticket reference. Prefer T-*; WIP binds this from the item route.
    ticket: String,
    /// Stable key for exact replay of this case judgment.
    operation_key: String,
    /// SHA-256 of the current editable Ticket content from ShowTicket.
    expected_content_digest: String,
    expected_state: ticket::TicketState,
    /// Explicitly observed null for never closed, or current closure operation key.
    #[serde(deserialize_with = "deserialize_observed_closure_key")]
    expected_closure_operation_key: Option<String>,
    action: ticket::TicketCaseAction,
    /// Required explanation of the judgment, independent of Repository/MR evidence.
    explanation: String,
    #[serde(default)]
    references: Vec<ticket::TicketReference>,
}

fn deserialize_observed_closure_key<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}

const TICKET_CASE_UPDATE_DESCRIPTION: &str = "Record an authorized Ticket close, reopen, or closure-correction judgment with an explicit observed closure key, item/state CAS, and replay key. Open means the case remains to be handled, not ready/queued/inprogress; Closed does not imply success. Repository, Merge Request and approval evidence are not prerequisites. Return without conclusion need not call this tool. Backend checks actor authority, not real judgment of natural-language satisfaction; actor identity is injected by the server. This does not start/stop Workers, restore execution rights, grant resources, approve or integrate Merge Requests. Acceptance identifies the original operation_key, not the current state. Reconcile via ShowTicket closure_history under current authority; never resend to check an outcome.";

#[derive(Clone, Copy)]
enum WorkspaceTicketDecisionKind {
    CaseUpdate,
}

impl WorkspaceTicketDecisionKind {
    fn name(self) -> &'static str {
        "TicketCaseUpdate"
    }
    fn description(self) -> &'static str {
        TICKET_CASE_UPDATE_DESCRIPTION
    }
    fn schema(self) -> Value {
        let mut schema = json!(schemars::schema_for!(WorkspaceTicketCaseUpdateInput));
        // Observation must be present even when it is explicitly null. Keep the
        // Option's nullable wire schema instead of treating it as a String.
        let required = schema["required"]
            .as_array_mut()
            .expect("object schema required fields");
        if !required
            .iter()
            .any(|field| field == "expected_closure_operation_key")
        {
            required.push(json!("expected_closure_operation_key"));
        }
        schema
    }
}

#[derive(Clone)]
struct WorkspaceTicketDecisionTool {
    client: Arc<dyn WorkspaceClient>,
    kind: WorkspaceTicketDecisionKind,
}

#[async_trait]
impl Tool for WorkspaceTicketDecisionTool {
    async fn execute(&self, input: &str, _: ToolExecutionContext) -> Result<ToolOutput, ToolError> {
        let value =
            serde_json::from_str(input).map_err(|e| ToolError::InvalidArgument(e.to_string()))?;
        self.execute_domain(value)
    }
}
impl WorkspaceTicketDecisionTool {
    fn execute_domain(
        &self,
        value: WorkspaceTicketCaseUpdateInput,
    ) -> Result<ToolOutput, ToolError> {
        let value = self.execute_value(value, None)?;
        Ok(ToolOutput {
            summary: self.kind.name().into(),
            content: Some(
                serde_json::to_string(&value)
                    .map_err(|error| ToolError::Internal(error.to_string()))?,
            ),
            attachments: Vec::new(),
        })
    }

    fn execute_value(
        &self,
        value: WorkspaceTicketCaseUpdateInput,
        observations: Option<TicketObservations>,
    ) -> Result<Value, ToolError> {
        self.client.workspace_id().ok_or_else(|| {
            ToolError::InvalidArgument("Ticket decisions require Workspace identity".into())
        })?;
        for (name, value) in [
            ("ticket", value.ticket.as_str()),
            ("operation_key", value.operation_key.as_str()),
            (
                "expected_content_digest",
                value.expected_content_digest.as_str(),
            ),
            ("explanation", value.explanation.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(ToolError::InvalidArgument(format!(
                    "{name} must not be empty"
                )));
            }
        }
        if value
            .expected_closure_operation_key
            .as_deref()
            .is_some_and(|key| key.trim().is_empty())
        {
            return Err(ToolError::InvalidArgument(
                "expected_closure_operation_key must be null or nonempty".into(),
            ));
        }
        match &value.action {
            ticket::TicketCaseAction::Close { reason }
            | ticket::TicketCaseAction::CorrectClosure { reason }
                if matches!(reason, ticket::TicketClosureReason::Other(text) if text.trim().is_empty()) =>
            {
                return Err(ToolError::InvalidArgument(
                    "other closure reason must not be empty".into(),
                ));
            }
            _ => {}
        }
        let mut body =
            serde_json::to_value(&value).map_err(|error| ToolError::Internal(error.to_string()))?;
        body.as_object_mut()
            .expect("typed Ticket input is an object")
            .remove("ticket");
        // Actor identity is transport-bound, never a model-visible author/role input.
        let request = serde_json::from_value(body)
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
        let result = WorkspaceHttpTicketBackend::new(self.client.clone()).submit_case(
            &value.ticket,
            request,
            observations,
        );
        let observation = match result {
            Ok(record) => {
                json!({"status":"observed", "state":record.meta.workflow_state, "closure_operation_key":record.closure_operation_key})
            }
            Err(TicketError::CaseAccepted { observation, .. }) => match *observation {
                TicketError::AuthorizationDenied(_) => {
                    json!({"status":"unavailable","stage":"authorization","cause":"host_authorization_denied"})
                }
                TicketError::AuthorizationUnconfirmed(_) => {
                    json!({"status":"unavailable","stage":"authorization","cause":"host_authorization_unconfirmed"})
                }
                TicketError::Response(failure) => {
                    json!({"status":"unavailable","stage":"record","failure":failure})
                }
                _ => json!({"status":"unavailable","stage":"record","cause":"invalid_record"}),
            },
            Err(error) => return Err(ticket::tool::backend_error("TicketCaseUpdate", error)),
        };
        Ok(
            json!({"ticket":value.ticket,"accepted":true,"operation_key":value.operation_key,"current_observation":observation}),
        )
    }
}

fn workspace_ticket_decision_definition(
    client: Arc<dyn WorkspaceClient>,
    kind: WorkspaceTicketDecisionKind,
) -> ToolDefinition {
    Arc::new(move || {
        (
            ToolMeta::new(kind.name())
                .description(kind.description())
                .input_schema(kind.schema()),
            Arc::new(WorkspaceTicketDecisionTool {
                client: client.clone(),
                kind,
            }) as Arc<dyn Tool>,
        )
    })
}

fn workspace_ticket_tool_description(name: &str) -> String {
    match name {
        "TicketCaseUpdate" => TICKET_CASE_UPDATE_DESCRIPTION.into(),
        identity_search::NAME => identity_search::DESCRIPTION.into(),
        "NotificationDiagnostics" => notification_diagnostics::DESCRIPTION.into(),
        name if related_workers_public::TOOL_NAMES.contains(&name) => {
            related_workers_public::description(name).into()
        }
        name if implementation_reports::TOOL_NAMES.contains(&name) => {
            implementation_reports::description(name).into()
        }
        name if tags::TAG_TOOL_NAMES.contains(&name) => tags::description(name).into(),
        name if parent_links::TOOL_NAMES.contains(&name) => parent_links::description(name).into(),
        _ => ticket_tool_description(name, None),
    }
}

const FEATURE_ID: &str = "ticket";
const FEATURE_NAME: &str = "Ticket tools";
const FEATURE_DESCRIPTION: &str = "Intent-led Ticket reads and authorized decisions through the Workspace API; no universal MR/approval gate, and no Backend judgment of natural-language satisfaction.";
const TICKET_WORKFLOW_INSTRUCTION_ID: &str = "ticket.workflow";
const TICKET_WORKFLOW_PROMPT_REF: &str = "common.tickets";
fn is_canonical_ticket_resource_key(resource_key: &str) -> bool {
    resource_key.strip_prefix("T-").is_some_and(|sequence| {
        !sequence.is_empty() && sequence.bytes().all(|byte| byte.is_ascii_digit())
    })
}

struct WorkspaceTicketService {
    backend: WorkspaceHttpTicketBackend,
    access: TicketFeatureAccess,
}

fn ticket_handoff_from_record(ticket: Ticket) -> Result<TicketHandoff, TicketError> {
    let resource_key = ticket
        .meta
        .resource_key
        .filter(|key| is_canonical_ticket_resource_key(key))
        .ok_or_else(|| TicketError::Conflict("ticket resource key is unavailable".into()))?;
    Ok(TicketHandoff {
        id: ticket.meta.id,
        resource_key,
        workflow_state: ticket.meta.workflow_state,
    })
}

impl TicketService for WorkspaceTicketService {
    fn ticket_handoff(&self, ticket_ref: &str) -> Result<TicketHandoff, TicketError> {
        ticket_handoff_from_record(self.backend.show_unprojected(ticket_ref)?)
    }

    fn create(&self, input: NewTicket) -> TicketResult<TicketRef> {
        // Services retain the same Profile ceiling as Tools and WIP. Host
        // permission cannot turn a read-only Feature surface into an author.
        if !self.access.authoring {
            return Err(TicketError::Conflict(
                "Ticket creation is disabled by the Profile authoring policy".into(),
            ));
        }
        self.backend.create(input)
    }
}

fn ticket_workflow_instruction() -> FeatureInstructionDeclaration {
    FeatureInstructionDeclaration::new(
        FeatureInstructionId::builtin(TICKET_WORKFLOW_INSTRUCTION_ID),
        TICKET_WORKFLOW_PROMPT_REF,
        "Typed Ticket workflow guidance",
    )
    .expect("static Ticket workflow instruction declaration is valid")
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TicketFeatureAccess {
    pub authoring: bool,
    pub thread: bool,
    pub intake: bool,
    pub workflow: bool,
    /// Read-only coordination surface, not a Host authorization grant.
    pub coordination_read: bool,
}

impl TicketFeatureAccess {
    pub const fn read_only() -> Self {
        Self {
            authoring: false,
            thread: false,
            intake: false,
            workflow: false,
            coordination_read: false,
        }
    }

    pub const fn workspace_authoring() -> Self {
        Self {
            authoring: true,
            thread: true,
            intake: false,
            workflow: false,
            coordination_read: false,
        }
    }

    pub const fn intake() -> Self {
        Self {
            authoring: true,
            thread: true,
            intake: true,
            workflow: false,
            coordination_read: false,
        }
    }

    pub const fn workflow() -> Self {
        Self {
            authoring: false,
            thread: true,
            intake: false,
            workflow: true,
            coordination_read: false,
        }
    }

    pub const fn work_report() -> Self {
        Self {
            authoring: false,
            thread: true,
            intake: false,
            workflow: false,
            coordination_read: false,
        }
    }

    pub const fn review() -> Self {
        Self {
            authoring: false,
            thread: false,
            intake: false,
            workflow: false,
            coordination_read: false,
        }
    }

    fn reads_coordination(self) -> bool {
        self.coordination_read || self.authoring || self.workflow
    }

    pub fn tool_names(self) -> Vec<&'static str> {
        TICKET_TOOL_NAMES
            .iter()
            .copied()
            .filter(|name| self.allows_tool(name))
            .chain(tags::TAG_TOOL_NAMES.iter().copied().filter(|name| {
                *name == "WorkspaceTagList" || self.authoring || self.workflow || self.thread
            }))
            .chain(
                implementation_reports::TOOL_NAMES
                    .iter()
                    .copied()
                    .filter(|name| {
                        *name == "TicketImplementationResultQuery"
                            || self.authoring
                            || self.workflow
                            || self.thread
                    }),
            )
            .chain(
                related_workers_public::TOOL_NAMES
                    .iter()
                    .copied()
                    .filter(|name| {
                        *name == "TicketRelatedWorkersQuery" || self.authoring || self.workflow
                    }),
            )
            .chain(
                std::iter::once(identity_search::NAME).filter(|_| self.authoring || self.workflow),
            )
            .chain(
                std::iter::once(notification_diagnostics::NAME)
                    .filter(|_| self.reads_coordination()),
            )
            .chain(
                parent_links::TOOL_NAMES.iter().copied().filter(|name| {
                    *name == "TicketChildrenQuery" || self.authoring || self.workflow
                }),
            )
            .collect()
    }

    fn allows_tool(self, name: &str) -> bool {
        // Feature access flags control case-decision publication in both modes.
        // The Backend verifies actor/Workspace identity and CAS/replay.
        READ_ONLY_TOOL_NAMES.contains(&name)
            || (name == "TicketCaseUpdate" && (self.authoring || self.thread || self.workflow))
            || (self.authoring && AUTHORING_TOOL_NAMES.contains(&name))
            || (self.thread && THREAD_TOOL_NAMES.contains(&name))
            || (self.workflow && WORKFLOW_ADDITIONAL_TOOL_NAMES.contains(&name))
    }
}

const READ_ONLY_TOOL_NAMES: &[&str] = &[
    "QueryTicket",
    "ShowTicket",
    "WorkspaceTagList",
    "TicketImplementationResultQuery",
    "TicketRelatedWorkersQuery",
    "TicketChildrenQuery",
];

const AUTHORING_TOOL_NAMES: &[&str] = &[
    "TicketCreate",
    "TicketEditItem",
    "TicketEditPost",
    "TicketCaseUpdate",
    "TicketRelationRecord",
    "TicketRelationRemove",
];

const THREAD_TOOL_NAMES: &[&str] = &["TicketComment", "TicketImplementationResult"];

#[cfg(test)]
const WORKSPACE_AUTHORING_TOOL_NAMES: &[&str] = &[
    "TicketCreate",
    "TicketEditItem",
    "TicketEditPost",
    "QueryTicket",
    "ShowTicket",
    "TicketComment",
    "TicketCaseUpdate",
    "TicketRelationRecord",
    "TicketRelationRemove",
    "WorkspaceTagList",
    "WorkspaceTagCreate",
    "WorkspaceTagRename",
    "WorkspaceTagDelete",
    "TicketTagsSet",
    "TicketImplementationResult",
    "TicketImplementationResultQuery",
    "TicketRelatedWorkerAdd",
    "TicketRelatedWorkersQuery",
    "WorkspaceIdentitySearch",
    "NotificationDiagnostics",
    "TicketParentSet",
    "TicketChildrenQuery",
];

#[cfg(test)]
const WORKFLOW_TOOL_NAMES: &[&str] = &[
    "QueryTicket",
    "ShowTicket",
    "TicketComment",
    "TicketCaseUpdate",
    "TicketDependencyCheck",
    "TicketRelationRecord",
    "TicketRelationRemove",
    "WorkspaceTagList",
    "WorkspaceTagCreate",
    "WorkspaceTagRename",
    "WorkspaceTagDelete",
    "TicketTagsSet",
    "TicketImplementationResult",
    "TicketImplementationResultQuery",
    "TicketRelatedWorkerAdd",
    "TicketRelatedWorkersQuery",
    "WorkspaceIdentitySearch",
    "NotificationDiagnostics",
    "TicketParentSet",
    "TicketChildrenQuery",
];

const WORKFLOW_ADDITIONAL_TOOL_NAMES: &[&str] = &[
    "TicketCaseUpdate",
    "TicketDependencyCheck",
    "TicketRelationRecord",
    "TicketRelationRemove",
];

#[derive(Clone, Debug)]
pub struct TicketFeature {
    workspace_client: Arc<dyn WorkspaceClient>,
    access: TicketFeatureAccess,
}

impl TicketFeature {
    pub fn new(workspace_client: Arc<dyn WorkspaceClient>, access: TicketFeatureAccess) -> Self {
        Self {
            workspace_client,
            access,
        }
    }

    pub fn access(&self) -> TicketFeatureAccess {
        self.access
    }

    fn enabled_tool_names(&self) -> Vec<&'static str> {
        self.access.tool_names()
    }

    fn workspace_client(&self) -> Arc<dyn WorkspaceClient> {
        self.workspace_client.clone()
    }
}

impl FeatureModule for TicketFeature {
    fn declare_permissions(
        &self,
        registrar: &mut crate::feature::permissions::FeaturePermissionRegistrar<'_>,
    ) -> Result<(), FeatureInstallError> {
        permission_declaration::DECLARATION.declare(registrar)
    }

    fn descriptor(&self) -> FeatureDescriptor {
        let mut descriptor = FeatureDescriptor::builtin(FEATURE_ID, FEATURE_NAME)
            .with_description(FEATURE_DESCRIPTION)
            .with_instruction(ticket_workflow_instruction())
            .with_provided_service(ServiceDeclaration::new(
                ServiceId::builtin(TICKET_SERVICE_ID),
                TICKET_SERVICE_VERSION,
                "Current typed Ticket authority",
            ));
        let enabled_tool_names = self.enabled_tool_names();
        for name in enabled_tool_names {
            descriptor = descriptor.with_tool(ToolDeclaration::new(
                name,
                workspace_ticket_tool_description(name),
            ));
        }
        descriptor
    }

    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        let workspace_client = self.workspace_client();
        // Installation only registers local surfaces. Protected operations recheck
        // current Host authority at each backend access, including after restore.
        let ticket_service: Arc<dyn TicketService> = Arc::new(WorkspaceTicketService {
            backend: WorkspaceHttpTicketBackend::new(workspace_client.clone()),
            access: self.access,
        });
        context.services().provide(
            ServiceDeclaration::new(
                ServiceId::builtin(TICKET_SERVICE_ID),
                TICKET_SERVICE_VERSION,
                "Current typed Ticket authority",
            ),
            ticket_service,
        )?;
        context
            .instructions()
            .register(FeatureInstructionContribution::new(
                ticket_workflow_instruction(),
            ))?;
        let mut tools = context.tools();
        for definition in enabled_ticket_definitions(workspace_client, self.access) {
            let (meta, _) = definition();
            let name = meta.name.clone();
            tools.register(ToolContribution::new(name, definition))?;
        }
        Ok(())
    }
}

/// Collection operations use Workspace authority; provider actor, Ticket identity,
/// CAS and replay checks remain independent. No decision is cached across calls.
fn authorize_ticket_operation(client: &dyn WorkspaceClient, operation: &str) -> TicketResult<()> {
    let workspace_id = client
        .workspace_id()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            TicketError::Conflict("Ticket authorization requires Workspace identity".into())
        })?;
    client
        .authorize_operation(
            operation,
            &server_api::authorization::PermissionResource::Workspace {
                workspace_id: workspace_id.to_owned(),
            },
        )
        .map_err(|error| {
            if error.is_authorization_denial() {
                TicketError::AuthorizationDenied(error.to_string())
            } else {
                TicketError::AuthorizationUnconfirmed(error.to_string())
            }
        })
}

fn authorize_ticket_item(
    client: &dyn WorkspaceClient,
    operation: &str,
    id: &TicketIdOrSlug,
) -> TicketResult<()> {
    let ticket_id = match id {
        TicketIdOrSlug::Id(value) | TicketIdOrSlug::Slug(value) | TicketIdOrSlug::Query(value) => {
            value
        }
    };
    authorize_ticket_target(client, operation, ticket_id).map_err(|error| match error {
        ToolError::StructuredConflict { code, message } if code == "host_authorization_denied" => {
            TicketError::AuthorizationDenied(message)
        }
        other => TicketError::AuthorizationUnconfirmed(other.to_string()),
    })
}

#[derive(Clone, Debug)]
struct WorkspaceHttpTicketBackend {
    client: Arc<dyn WorkspaceClient>,
}

impl WorkspaceHttpTicketBackend {
    fn new(client: Arc<dyn WorkspaceClient>) -> Self {
        Self { client }
    }

    fn invoke(
        &self,
        operation: TicketBackendOperation,
    ) -> TicketResult<TicketBackendOperationResult> {
        self.invoke_observed(operation, None)
    }

    fn invoke_observed(
        &self,
        operation: TicketBackendOperation,
        observations: Option<TicketObservations>,
    ) -> TicketResult<TicketBackendOperationResult> {
        let client = self.client.clone();
        let workspace_id = self.client.workspace_id().unwrap_or_default().to_string();
        if tokio::runtime::Handle::try_current().is_ok() {
            return std::thread::spawn(move || {
                Self::invoke_client(client, workspace_id, operation, observations)
            })
            .join()
            .map_err(|_| {
                TicketError::Conflict("ticket REST request thread panicked".to_string())
            })?;
        }
        Self::invoke_client(client, workspace_id, operation, observations)
    }

    fn show_unprojected(&self, ticket_ref: &str) -> TicketResult<Ticket> {
        let client = self.client.clone();
        let workspace_id = self.client.workspace_id().unwrap_or_default().to_string();
        let id = TicketIdOrSlug::from(ticket_ref);
        let ticket_path = Self::ticket_path(&id);
        let request = move || {
            authorize_ticket_item(client.as_ref(), "ticket.read", &id)?;
            Self::request_unprojected(
                client,
                WorkspaceRequestMethod::Get,
                format!("/api/w/{workspace_id}/tickets/{ticket_path}/record"),
                None,
            )
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            return std::thread::spawn(request).join().map_err(|_| {
                TicketError::Conflict("ticket REST request thread panicked".to_string())
            })?;
        }
        request()
    }

    fn ticket_path(id: &TicketIdOrSlug) -> String {
        let value = match id {
            TicketIdOrSlug::Id(value)
            | TicketIdOrSlug::Slug(value)
            | TicketIdOrSlug::Query(value) => value,
        };
        let mut encoded = String::with_capacity(value.len());
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                encoded.push(byte as char);
            } else {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
        encoded
    }

    fn request<T: serde::de::DeserializeOwned>(
        client: Arc<dyn WorkspaceClient>,
        method: WorkspaceRequestMethod,
        endpoint: String,
        body: Option<serde_json::Value>,
    ) -> TicketResult<T> {
        let reply = Self::send(client, method, endpoint, body)?;
        let decode = || {
            let mut value = serde_json::from_str(&reply.body)?;
            Self::canonicalize_ticket_references(&mut value);
            serde_json::from_value(value)
        };
        decode().map_err(|_| reply.invalid())
    }

    fn request_unprojected<T: serde::de::DeserializeOwned>(
        client: Arc<dyn WorkspaceClient>,
        method: WorkspaceRequestMethod,
        endpoint: String,
        body: Option<Value>,
    ) -> TicketResult<T> {
        let reply = Self::send(client, method, endpoint, body)?;
        serde_json::from_str(&reply.body).map_err(|_| reply.invalid())
    }

    fn send(
        client: Arc<dyn WorkspaceClient>,
        method: WorkspaceRequestMethod,
        endpoint: String,
        body: Option<Value>,
    ) -> TicketResult<Reply> {
        let (request, origin) = Self::prepare(method, endpoint, body);
        Reply::json_ok(client.execute(request), origin)
    }

    fn prepare(
        method: WorkspaceRequestMethod,
        endpoint: String,
        body: Option<Value>,
    ) -> (WorkspaceRequest, Option<Origin>) {
        let origin = body
            .as_ref()
            .and_then(|v| v.get("operation_key"))
            .and_then(Value::as_str)
            .map(|key| Origin::OperationKey(key.to_owned()));
        let request = match body {
            Some(body) => WorkspaceRequest::json(method, endpoint, body.to_string()),
            None => WorkspaceRequest {
                method,
                path: endpoint,
                body: None,
            },
        };
        (request, origin)
    }

    fn canonicalize_ticket_references(value: &mut Value) {
        match value {
            Value::Array(values) => {
                for value in values {
                    Self::canonicalize_ticket_references(value);
                }
            }
            Value::Object(object) => {
                for value in object.values_mut() {
                    Self::canonicalize_ticket_references(value);
                }
                if let Some(resource_key) = object
                    .get("resource_key")
                    .and_then(Value::as_str)
                    .filter(|key| is_canonical_ticket_resource_key(key))
                    .map(ToOwned::to_owned)
                    && object.contains_key("id")
                {
                    object.insert("id".to_string(), Value::String(resource_key));
                }
            }
            _ => {}
        }
    }

    fn resolve_ticket_resource_key(
        client: Arc<dyn WorkspaceClient>,
        base: &str,
        reference: &TicketIdOrSlug,
    ) -> TicketResult<String> {
        authorize_ticket_item(client.as_ref(), "ticket.read", reference)?;
        let response: Value = Self::request(
            client,
            WorkspaceRequestMethod::Get,
            format!("{base}/{}", Self::ticket_path(reference)),
            None,
        )?;
        response
            .get("resource_key")
            .or_else(|| {
                response
                    .get("meta")
                    .and_then(|meta| meta.get("resource_key"))
            })
            .and_then(Value::as_str)
            .filter(|key| is_canonical_ticket_resource_key(key))
            .map(ToOwned::to_owned)
            .ok_or_else(|| TicketError::Conflict("required Ticket key is unavailable".to_string()))
    }

    fn request_unit(
        client: Arc<dyn WorkspaceClient>,
        method: WorkspaceRequestMethod,
        endpoint: String,
        body: Option<serde_json::Value>,
    ) -> TicketResult<TicketBackendOperationResult> {
        let (request, origin) = Self::prepare(method, endpoint, body);
        Reply::no_content(client.execute(request), origin)?;
        Ok(TicketBackendOperationResult::Unit)
    }

    fn invoke_client(
        client: Arc<dyn WorkspaceClient>,
        workspace_id: String,
        operation: TicketBackendOperation,
        observations: Option<TicketObservations>,
    ) -> TicketResult<TicketBackendOperationResult> {
        let base = format!("/api/w/{workspace_id}/tickets");
        match operation {
            TicketBackendOperation::ParentLink { id } => {
                authorize_ticket_item(client.as_ref(), "ticket.relation.read", &id)?;
                let link: ticket::TicketParentLink = Self::request_unprojected(
                    client.clone(),
                    WorkspaceRequestMethod::Get,
                    format!("{base}/{}/parent", Self::ticket_path(&id)),
                    None,
                )?;
                parent_links::authorize_link(client.as_ref(), &link)?;
                Ok(TicketBackendOperationResult::ParentLink(link))
            }
            TicketBackendOperation::SetParentLink { id, request } => {
                parent_links::validate_set(&request)?;
                let target = parent_links::authorize_set(client.clone(), &base, &id, &request)?;
                let reply = Self::send(
                    client,
                    WorkspaceRequestMethod::Put,
                    format!("{base}/{}/parent", Self::ticket_path(&id)),
                    Some(json!(request)),
                )?;
                let link = target.receipt(&reply, &request)?;
                Ok(TicketBackendOperationResult::ParentLink(link))
            }
            TicketBackendOperation::ChildrenPage { id, request } => {
                let endpoint = parent_links::children_endpoint(&base, &id, &request)?;
                authorize_ticket_item(client.as_ref(), "ticket.relation.read", &id)?;
                let reply =
                    Self::send(client.clone(), WorkspaceRequestMethod::Get, endpoint, None)?;
                let page: ticket::TicketChildrenPage = reply.parse()?;
                reply.check_count(page.items.len(), request.limit.unwrap_or(50))?;
                authorize_ticket_item(
                    client.as_ref(),
                    "ticket.relation.read",
                    &TicketIdOrSlug::from(page.parent_ticket_id.as_str()),
                )?;
                for child in &page.items {
                    authorize_ticket_item(
                        client.as_ref(),
                        "ticket.relation.read",
                        &TicketIdOrSlug::from(child.id.as_str()),
                    )?;
                }
                Ok(TicketBackendOperationResult::ChildrenPage(page))
            }
            TicketBackendOperation::ListWorkspaceTags { request } => {
                authorize_ticket_operation(client.as_ref(), "ticket.tag.list")?;
                let mut endpoint = format!(
                    "/api/w/{workspace_id}/ticket-tags?limit={}",
                    request.limit.unwrap_or(200).min(200)
                );
                if let Some(after) = request.after {
                    endpoint.push_str("&after=");
                    endpoint.push_str(&Self::ticket_path(&TicketIdOrSlug::Id(after)));
                }
                let reply = Self::send(client, WorkspaceRequestMethod::Get, endpoint, None)?;
                let tags: Vec<ticket::WorkspaceTag> = reply.parse()?;
                reply.check_count(tags.len(), request.limit.unwrap_or(200).min(200))?;
                Ok(TicketBackendOperationResult::WorkspaceTags(tags))
            }
            TicketBackendOperation::MutateWorkspaceTag { request } => {
                let operation = match &request.action {
                    ticket::WorkspaceTagAction::Create { .. } => "ticket.tag.create",
                    ticket::WorkspaceTagAction::Rename { .. } => "ticket.tag.rename",
                    ticket::WorkspaceTagAction::Delete { .. } => "ticket.tag.delete",
                };
                authorize_ticket_operation(client.as_ref(), operation)?;
                let reply = Self::send(
                    client,
                    WorkspaceRequestMethod::Post,
                    format!("/api/w/{workspace_id}/ticket-tags"),
                    Some(json!(request)),
                )?;
                let tag: ticket::WorkspaceTag = reply.parse()?;
                let matches = match request.action {
                    ticket::WorkspaceTagAction::Create { name } => {
                        !tag.deleted && tag.name == name.trim()
                    }
                    ticket::WorkspaceTagAction::Rename { tag_id, name, .. } => {
                        !tag.deleted && tag.id == tag_id && tag.name == name.trim()
                    }
                    ticket::WorkspaceTagAction::Delete { tag_id, .. } => {
                        tag.deleted && tag.id == tag_id
                    }
                };
                if !matches
                    || tag.id.is_empty()
                    || tag.workspace_id != workspace_id
                    || tag.last_operation_key != request.operation_key
                {
                    return Err(reply.invalid());
                }
                Ok(TicketBackendOperationResult::WorkspaceTag(tag))
            }
            TicketBackendOperation::SetTicketTags { id, request } => {
                authorize_ticket_item(client.as_ref(), "ticket.tags.set", &id)?;
                let reply = Self::send(
                    client,
                    WorkspaceRequestMethod::Put,
                    format!("{base}/{}/tags", Self::ticket_path(&id)),
                    Some(json!(request)),
                )?;
                let tags: Vec<ticket::WorkspaceTag> = reply.parse()?;
                reply.check_count(tags.len(), 100)?;
                let mut desired = request.tag_ids;
                desired.sort();
                if tags
                    .iter()
                    .any(|tag| tag.workspace_id != workspace_id || tag.deleted)
                    || tags.iter().map(|tag| &tag.id).ne(desired.iter())
                {
                    return Err(reply.invalid());
                }
                Ok(TicketBackendOperationResult::WorkspaceTags(tags))
            }
            TicketBackendOperation::DefaultIntakeReadyStateChangeBody { from } => {
                authorize_ticket_operation(client.as_ref(), "ticket.intake.default_body")?;
                let value = Self::request::<String>(
                    client,
                    WorkspaceRequestMethod::Post,
                    format!("{base}/default-intake-ready-body"),
                    Some(serde_json::json!({ "from": from })),
                )?;
                Ok(TicketBackendOperationResult::Text(value))
            }
            TicketBackendOperation::List { filter } => {
                authorize_ticket_operation(client.as_ref(), "ticket.list")?;
                let state = match filter.state {
                    ticket::TicketStateSelector::Active => "active".to_string(),
                    ticket::TicketStateSelector::All => "all".to_string(),
                    ticket::TicketStateSelector::States(states) => states
                        .into_iter()
                        .map(|state| state.as_str().to_string())
                        .collect::<Vec<_>>()
                        .join(","),
                };
                let tickets = Self::request(
                    client,
                    WorkspaceRequestMethod::Get,
                    format!("{base}/search?state={state}"),
                    None,
                )?;
                Ok(TicketBackendOperationResult::Tickets(tickets))
            }
            TicketBackendOperation::Show { id } => {
                authorize_ticket_item(client.as_ref(), "ticket.read", &id)?;
                let ticket: Ticket = Self::request(
                    client,
                    WorkspaceRequestMethod::Get,
                    format!("{base}/{}/record", Self::ticket_path(&id)),
                    None,
                )?;
                if !ticket
                    .meta
                    .resource_key
                    .as_deref()
                    .is_some_and(is_canonical_ticket_resource_key)
                {
                    return Err(TicketError::Conflict(
                        "required Ticket key is unavailable".to_string(),
                    ));
                }
                Ok(TicketBackendOperationResult::Ticket(ticket))
            }
            TicketBackendOperation::Create { input } => {
                if input.workflow_state == Some(TicketState::Closed) {
                    return Err(TicketError::Conflict(
                        "Tickets must be created open; closing requires a case judgment".into(),
                    ));
                }
                authorize_ticket_operation(client.as_ref(), "ticket.create")?;
                let ticket = Self::request(
                    client,
                    WorkspaceRequestMethod::Post,
                    base,
                    Some(serde_json::to_value(input).map_err(|error| {
                        TicketError::Conflict(format!("serialize Ticket create: {error}"))
                    })?),
                )?;
                Ok(TicketBackendOperationResult::TicketRef(ticket))
            }
            TicketBackendOperation::EditItem { id, edit } => {
                authorize_ticket_item(client.as_ref(), "ticket.edit_item", &id)?;
                let ticket = Self::request(
                    client,
                    WorkspaceRequestMethod::Patch,
                    format!("{base}/{}/item", Self::ticket_path(&id)),
                    Some(serde_json::to_value(edit).map_err(|error| {
                        TicketError::Conflict(format!("serialize Ticket edit: {error}"))
                    })?),
                )?;
                Ok(TicketBackendOperationResult::Ticket(ticket))
            }
            TicketBackendOperation::EditPost { id, edit } => {
                authorize_ticket_item(client.as_ref(), "ticket.edit_post", &id)?;
                let (previous, current): (Ticket, Ticket) = Self::request(
                    client,
                    WorkspaceRequestMethod::Patch,
                    format!("{base}/{}/posts", Self::ticket_path(&id)),
                    Some(serde_json::to_value(edit).map_err(|error| {
                        TicketError::Conflict(format!("serialize Ticket post edit: {error}"))
                    })?),
                )?;
                Ok(TicketBackendOperationResult::TicketSnapshots { previous, current })
            }
            TicketBackendOperation::DependencyCheck { id } => {
                authorize_ticket_item(client.as_ref(), "ticket.dependency.check", &id)?;
                let check = Self::request(
                    client,
                    WorkspaceRequestMethod::Get,
                    format!("{base}/{}/dependency-check", Self::ticket_path(&id)),
                    None,
                )?;
                Ok(TicketBackendOperationResult::DependencyCheck(check))
            }
            TicketBackendOperation::ConversationComment { id, comment } => {
                authorize_ticket_item(client.as_ref(), "ticket.event.add", &id)?;
                let body = json!({"operation_key":comment.operation_key,"body":comment.body,"mentions":comment.mentions,"reply_to":comment.reply_to});
                let reply = Reply::json_ok(
                    client.execute(WorkspaceRequest::json(
                        WorkspaceRequestMethod::Post,
                        format!("{base}/{}/conversation-comments", Self::ticket_path(&id)),
                        body.to_string(),
                    )),
                    Some(Origin::OperationKey(comment.operation_key.clone())),
                )?;
                let receipt: ticket::TicketConversationCommentReceipt = reply.parse()?;
                if receipt.operation_key != comment.operation_key
                    || receipt.body != comment.body
                    || receipt.mentions != comment.mentions
                    || receipt.reply_to != comment.reply_to
                    || receipt.event_ref.trim().is_empty()
                    || receipt.ticket_id.trim().is_empty()
                {
                    return Err(reply.invalid());
                }
                Ok(TicketBackendOperationResult::ConversationComment(receipt))
            }
            TicketBackendOperation::AddEvent { id, event } => {
                authorize_ticket_item(client.as_ref(), "ticket.event.add", &id)?;
                Self::request_unit(
                    client,
                    WorkspaceRequestMethod::Post,
                    format!("{base}/{}/thread-events", Self::ticket_path(&id)),
                    Some(serde_json::to_value(event).map_err(|error| {
                        TicketError::Conflict(format!("serialize Ticket event: {error}"))
                    })?),
                )
            }
            TicketBackendOperation::AddStateChanged { .. } => Err(TicketError::Conflict(
                "Case changes require an explicit TicketCaseUpdate judgment".into(),
            )),
            TicketBackendOperation::AddIntakeSummary { id, summary } => {
                authorize_ticket_item(client.as_ref(), "ticket.intake_summary.add", &id)?;
                Self::request_unit(
                    client,
                    WorkspaceRequestMethod::Post,
                    format!("{base}/{}/intake-summaries", Self::ticket_path(&id)),
                    Some(serde_json::to_value(summary).map_err(|error| {
                        TicketError::Conflict(format!("serialize Ticket intake summary: {error}"))
                    })?),
                )
            }
            TicketBackendOperation::UpdateCase { ticket, request } => {
                let id = TicketIdOrSlug::from(ticket.as_str());
                authorize_ticket_item(client.as_ref(), "ticket.case.update", &id)?;
                let mut body = serde_json::to_value(&request).map_err(|error| {
                    TicketError::Conflict(format!("serialize Ticket case judgment: {error}"))
                })?;
                // Domain callers cannot supply HTTP actor authority either.
                body.as_object_mut()
                    .expect("typed case update is an object")
                    .remove("author");
                // Retain the pre-write read grant check, but do not fetch the
                // thread (or perform a separate diagnostic identity lookup).
                authorize_ticket_item(client.as_ref(), "ticket.read", &id)?;
                let encoded_ticket = Self::ticket_path(&id);
                authorize_ticket_item(client.as_ref(), "ticket.case.update", &id)?;
                let summary = response::case_summary(
                    client.execute(WorkspaceRequest::json(
                        WorkspaceRequestMethod::Post,
                        format!("/workspaces/{workspace_id}/tickets/{encoded_ticket}/case"),
                        body.to_string(),
                    )),
                    &request.operation_key,
                    &ticket,
                )?;
                // Invalidate the actual WIP target at acceptance, even when the
                // first use of an alias is a write and the later read is denied.
                // The public receipt must keep only the caller's selector.
                if let Some(observations) = observations {
                    update_ticket_observation(
                        &observations,
                        Some(&ticket),
                        summary.resource_key.as_deref(),
                        None,
                    );
                }
                // A fresh read is independent evidence, never the mutation receipt.
                let observe = || {
                    authorize_ticket_item(client.as_ref(), "ticket.read", &id)?;
                    let reply = Reply::json_ok(
                        client.execute(WorkspaceRequest::get(format!(
                            "{base}/{encoded_ticket}/record"
                        ))),
                        None,
                    )?;
                    let mut record: Ticket = reply.parse()?;
                    if record.meta.id != summary.id
                        || record.meta.resource_key != summary.resource_key
                    {
                        return Err(reply.invalid());
                    }
                    if let Some(key) = &record.meta.resource_key {
                        record.meta.id = key.clone();
                    }
                    Ok(TicketBackendOperationResult::Ticket(record))
                };
                observe().map_err(|observation| TicketError::CaseAccepted {
                    operation_key: request.operation_key,
                    observation: Box::new(observation),
                })
            }
            TicketBackendOperation::MarkReady { .. }
            | TicketBackendOperation::QueueReady { .. } => Err(TicketError::Conflict(
                "Unsupported Workspace Ticket operation".into(),
            )),
            TicketBackendOperation::AddTicketRelation { id, relation } => {
                let target_id = TicketIdOrSlug::from(relation.target.as_str());
                authorize_ticket_item(client.as_ref(), "ticket.relation.record", &id)?;
                authorize_ticket_item(client.as_ref(), "ticket.relation.record", &target_id)?;
                let source_resource_key =
                    Self::resolve_ticket_resource_key(client.clone(), &base, &id)?;
                let target_resource_key = Self::resolve_ticket_resource_key(
                    client.clone(),
                    &base,
                    &TicketIdOrSlug::Id(relation.target.clone()),
                )?;
                authorize_ticket_item(client.as_ref(), "ticket.relation.record", &id)?;
                authorize_ticket_item(client.as_ref(), "ticket.relation.record", &target_id)?;
                let mut relation: TicketRelation = Self::request(
                    client,
                    WorkspaceRequestMethod::Post,
                    format!("{base}/{}/relations", Self::ticket_path(&id)),
                    Some(serde_json::to_value(relation).map_err(|error| {
                        TicketError::Conflict(format!("serialize Ticket relation: {error}"))
                    })?),
                )?;
                relation.ticket_id = source_resource_key;
                relation.target = target_resource_key;
                relation.author = "workspace".to_string();
                Ok(TicketBackendOperationResult::Relation(relation))
            }
            TicketBackendOperation::RemoveTicketRelation { id, kind, target } => {
                let target_id = target.clone();
                authorize_ticket_item(client.as_ref(), "ticket.relation.remove", &id)?;
                authorize_ticket_item(client.as_ref(), "ticket.relation.remove", &target_id)?;
                let source_resource_key =
                    Self::resolve_ticket_resource_key(client.clone(), &base, &id)?;
                let target_resource_key =
                    Self::resolve_ticket_resource_key(client.clone(), &base, &target)?;
                let target = match target {
                    TicketIdOrSlug::Id(value)
                    | TicketIdOrSlug::Slug(value)
                    | TicketIdOrSlug::Query(value) => value,
                };
                authorize_ticket_item(client.as_ref(), "ticket.relation.remove", &id)?;
                authorize_ticket_item(client.as_ref(), "ticket.relation.remove", &target_id)?;
                let mut relation: TicketRelation = Self::request(
                    client,
                    WorkspaceRequestMethod::Delete,
                    format!("{base}/{}/relations", Self::ticket_path(&id)),
                    Some(serde_json::json!({ "kind": kind, "target": target })),
                )?;
                relation.ticket_id = source_resource_key;
                relation.target = target_resource_key;
                relation.author = "workspace".to_string();
                Ok(TicketBackendOperationResult::Relation(relation))
            }
            TicketBackendOperation::QueryTicketRelations { ticket, kind } => {
                match &ticket {
                    Some(id) => authorize_ticket_item(client.as_ref(), "ticket.relation.query", id),
                    None => authorize_ticket_operation(client.as_ref(), "ticket.relation.query"),
                }?;
                let relations = Self::request(
                    client,
                    WorkspaceRequestMethod::Post,
                    format!("{base}/relations/search"),
                    Some(serde_json::json!({ "ticket": ticket, "kind": kind })),
                )?;
                Ok(TicketBackendOperationResult::Relations(relations))
            }
            TicketBackendOperation::RelationView { id } => {
                authorize_ticket_item(client.as_ref(), "ticket.relation.read", &id)?;
                let view = Self::request(
                    client,
                    WorkspaceRequestMethod::Get,
                    format!("{base}/{}/relation-view", Self::ticket_path(&id)),
                    None,
                )?;
                Ok(TicketBackendOperationResult::RelationView(view))
            }
            TicketBackendOperation::Doctor => {
                authorize_ticket_operation(client.as_ref(), "ticket.doctor")?;
                let report = Self::request(
                    client,
                    WorkspaceRequestMethod::Get,
                    format!("{base}/doctor"),
                    None,
                )?;
                Ok(TicketBackendOperationResult::DoctorReport(report))
            }
        }
    }
}

macro_rules! expect_ticket_result {
    ($expr:expr, $variant:path) => {
        match $expr? {
            $variant(value) => Ok(value),
            other => Err(TicketError::Conflict(format!(
                "unexpected ticket backend response: {other:?}"
            ))),
        }
    };
}

impl WorkspaceHttpTicketBackend {
    fn submit_case(
        &self,
        ticket: &str,
        request: ticket::TicketCaseUpdate,
        observations: Option<TicketObservations>,
    ) -> TicketResult<Ticket> {
        expect_ticket_result!(
            self.invoke_observed(
                TicketBackendOperation::UpdateCase {
                    ticket: ticket.to_owned(),
                    request
                },
                observations
            ),
            TicketBackendOperationResult::Ticket
        )
    }
}

impl TicketBackend for WorkspaceHttpTicketBackend {
    fn get_ticket_parent(&self, id: TicketIdOrSlug) -> TicketResult<ticket::TicketParentLink> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::ParentLink { id }),
            TicketBackendOperationResult::ParentLink
        )
    }

    fn set_ticket_parent(
        &self,
        id: TicketIdOrSlug,
        request: ticket::TicketParentSetRequest,
    ) -> TicketResult<ticket::TicketParentLink> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::SetParentLink { id, request }),
            TicketBackendOperationResult::ParentLink
        )
    }

    fn query_ticket_children(
        &self,
        id: TicketIdOrSlug,
        request: ticket::TicketChildrenRequest,
    ) -> TicketResult<ticket::TicketChildrenPage> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::ChildrenPage { id, request }),
            TicketBackendOperationResult::ChildrenPage
        )
    }

    fn edit_post_with_snapshots(
        &self,
        id: TicketIdOrSlug,
        edit: ticket::TicketPostEdit,
    ) -> TicketResult<(Ticket, Ticket)> {
        match self.invoke(TicketBackendOperation::EditPost { id, edit })? {
            TicketBackendOperationResult::TicketSnapshots { previous, current } => {
                Ok((previous, current))
            }
            other => Err(TicketError::Conflict(format!(
                "unexpected ticket post response: {other:?}"
            ))),
        }
    }

    fn list_workspace_tags(
        &self,
        request: ticket::TagListRequest,
    ) -> TicketResult<Vec<ticket::WorkspaceTag>> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::ListWorkspaceTags { request }),
            TicketBackendOperationResult::WorkspaceTags
        )
    }
    fn mutate_workspace_tag(
        &self,
        request: ticket::WorkspaceTagMutation,
    ) -> TicketResult<ticket::WorkspaceTag> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::MutateWorkspaceTag { request }),
            TicketBackendOperationResult::WorkspaceTag
        )
    }
    fn set_ticket_tags(
        &self,
        id: TicketIdOrSlug,
        request: ticket::TicketTagSetRequest,
    ) -> TicketResult<Vec<ticket::WorkspaceTag>> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::SetTicketTags { id, request }),
            TicketBackendOperationResult::WorkspaceTags
        )
    }

    fn default_intake_ready_state_change_body(&self, from: &str) -> String {
        match self.invoke(TicketBackendOperation::DefaultIntakeReadyStateChangeBody {
            from: from.to_string(),
        }) {
            Ok(TicketBackendOperationResult::Text(value)) => value,
            Ok(other) => format!("unexpected ticket backend response: {other:?}"),
            Err(error) => error.to_string(),
        }
    }

    fn list(&self, filter: TicketListQuery) -> TicketResult<Vec<TicketSummary>> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::List { filter }),
            TicketBackendOperationResult::Tickets
        )
    }

    fn show(&self, id: TicketIdOrSlug) -> TicketResult<Ticket> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::Show { id }),
            TicketBackendOperationResult::Ticket
        )
    }

    fn create(&self, input: NewTicket) -> TicketResult<TicketRef> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::Create { input }),
            TicketBackendOperationResult::TicketRef
        )
    }

    fn edit_item(&self, id: TicketIdOrSlug, edit: ticket::TicketItemEdit) -> TicketResult<Ticket> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::EditItem { id, edit }),
            TicketBackendOperationResult::Ticket
        )
    }

    fn dependency_check(&self, id: TicketIdOrSlug) -> TicketResult<ticket::TicketDependencyCheck> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::DependencyCheck { id }),
            TicketBackendOperationResult::DependencyCheck
        )
    }

    fn add_event(&self, id: TicketIdOrSlug, event: NewTicketEvent) -> TicketResult<()> {
        match self.invoke(TicketBackendOperation::AddEvent { id, event })? {
            TicketBackendOperationResult::Unit => Ok(()),
            other => Err(TicketError::Conflict(format!(
                "unexpected ticket backend response: {other:?}"
            ))),
        }
    }

    fn conversation_comment(
        &self,
        id: TicketIdOrSlug,
        comment: ticket::TicketConversationComment,
    ) -> TicketResult<ticket::TicketConversationCommentReceipt> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::ConversationComment { id, comment }),
            TicketBackendOperationResult::ConversationComment
        )
    }

    fn add_state_changed(&self, id: TicketIdOrSlug, change: TicketStateChange) -> TicketResult<()> {
        match self.invoke(TicketBackendOperation::AddStateChanged { id, change })? {
            TicketBackendOperationResult::Unit => Ok(()),
            other => Err(TicketError::Conflict(format!(
                "unexpected ticket backend response: {other:?}"
            ))),
        }
    }

    fn add_intake_summary(
        &self,
        id: TicketIdOrSlug,
        summary: TicketIntakeSummary,
    ) -> TicketResult<()> {
        match self.invoke(TicketBackendOperation::AddIntakeSummary { id, summary })? {
            TicketBackendOperationResult::Unit => Ok(()),
            other => Err(TicketError::Conflict(format!(
                "unexpected ticket backend response: {other:?}"
            ))),
        }
    }

    fn update_case(&self, ticket: &str, request: ticket::TicketCaseUpdate) -> TicketResult<Ticket> {
        self.submit_case(ticket, request, None)
    }

    // Local TicketBackend requires these methods. Neither operation is exposed by the Workspace API.
    fn mark_ready(
        &self,
        _id: TicketIdOrSlug,
        _request: ticket::TicketMarkReady,
    ) -> ticket::Result<Ticket> {
        Err(TicketError::Conflict(
            "Unsupported Workspace Ticket operation".into(),
        ))
    }

    fn queue_ready(
        &self,
        _id: TicketIdOrSlug,
        _queued_by: &str,
    ) -> ticket::Result<ticket::TicketQueueOutcome> {
        Err(TicketError::Conflict(
            "Unsupported Workspace Ticket operation".into(),
        ))
    }

    fn add_ticket_relation(
        &self,
        id: TicketIdOrSlug,
        relation: NewTicketRelation,
    ) -> TicketResult<TicketRelation> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::AddTicketRelation { id, relation }),
            TicketBackendOperationResult::Relation
        )
    }

    fn remove_ticket_relation(
        &self,
        id: TicketIdOrSlug,
        kind: TicketRelationKind,
        target: TicketIdOrSlug,
    ) -> TicketResult<TicketRelation> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::RemoveTicketRelation { id, kind, target }),
            TicketBackendOperationResult::Relation
        )
    }

    fn query_ticket_relations(
        &self,
        ticket: Option<TicketIdOrSlug>,
        kind: Option<TicketRelationKind>,
    ) -> TicketResult<Vec<TicketRelation>> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::QueryTicketRelations { ticket, kind }),
            TicketBackendOperationResult::Relations
        )
    }

    fn relation_view(&self, id: TicketIdOrSlug) -> TicketResult<TicketRelationView> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::RelationView { id }),
            TicketBackendOperationResult::RelationView
        )
    }

    fn doctor(&self) -> TicketResult<TicketDoctorReport> {
        expect_ticket_result!(
            self.invoke(TicketBackendOperation::Doctor),
            TicketBackendOperationResult::DoctorReport
        )
    }
}

const TICKET_COLLECTION_INTERFACE: &str = "yoi.ticket/collection/v2";
const TICKET_ITEM_INTERFACE: &str = "yoi.ticket/item/v2";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NativeTicketSurface {
    Collection,
    Item,
}

#[derive(Clone, Copy, Debug)]
struct NativeTicketOperation {
    operation: &'static str,
    surface: NativeTicketSurface,
    identity_field: Option<&'static str>,
    mutating: bool,
}

fn native_ticket_operation(tool_name: &str) -> Option<NativeTicketOperation> {
    let operation = match tool_name {
        "TicketParentSet" => NativeTicketOperation {
            operation: "parent_set",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        "TicketChildrenQuery" => NativeTicketOperation {
            operation: "children_query",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: false,
        },
        "WorkspaceTagList" => NativeTicketOperation {
            operation: "tag_list",
            surface: NativeTicketSurface::Collection,
            identity_field: None,
            mutating: false,
        },
        "WorkspaceTagCreate" => NativeTicketOperation {
            operation: "tag_create",
            surface: NativeTicketSurface::Collection,
            identity_field: None,
            mutating: true,
        },
        "WorkspaceTagRename" => NativeTicketOperation {
            operation: "tag_rename",
            surface: NativeTicketSurface::Collection,
            identity_field: None,
            mutating: true,
        },
        "WorkspaceTagDelete" => NativeTicketOperation {
            operation: "tag_delete",
            surface: NativeTicketSurface::Collection,
            identity_field: None,
            mutating: true,
        },
        "TicketTagsSet" => NativeTicketOperation {
            operation: "tags_set",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        "QueryTicket" => NativeTicketOperation {
            operation: "query",
            surface: NativeTicketSurface::Collection,
            identity_field: None,
            mutating: false,
        },
        "TicketCreate" => NativeTicketOperation {
            operation: "create",
            surface: NativeTicketSurface::Collection,
            identity_field: None,
            mutating: true,
        },
        "ShowTicket" => NativeTicketOperation {
            operation: "read",
            surface: NativeTicketSurface::Item,
            identity_field: Some("id"),
            mutating: false,
        },
        "TicketEditItem" => NativeTicketOperation {
            operation: "edit",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        "TicketEditPost" => NativeTicketOperation {
            operation: "edit_post",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        "TicketComment" => NativeTicketOperation {
            operation: "comment",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        "TicketRelatedWorkerAdd" => NativeTicketOperation {
            operation: "related_worker_add",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        "TicketRelatedWorkersQuery" => NativeTicketOperation {
            operation: "related_workers_query",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: false,
        },
        identity_search::NAME => NativeTicketOperation {
            operation: "identity_search",
            surface: NativeTicketSurface::Collection,
            identity_field: None,
            mutating: false,
        },
        "NotificationDiagnostics" => NativeTicketOperation {
            operation: "notification_diagnostics",
            surface: NativeTicketSurface::Collection,
            identity_field: None,
            mutating: false,
        },
        "TicketImplementationResult" => NativeTicketOperation {
            operation: "implementation_result",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        "TicketImplementationResultQuery" => NativeTicketOperation {
            operation: "implementation_result_query",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: false,
        },
        "TicketCaseUpdate" => NativeTicketOperation {
            operation: "case_update",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        "TicketDependencyCheck" => NativeTicketOperation {
            operation: "dependency_check",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: false,
        },
        "TicketRelationRecord" => NativeTicketOperation {
            operation: "record_relation",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        "TicketRelationRemove" => NativeTicketOperation {
            operation: "remove_relation",
            surface: NativeTicketSurface::Item,
            identity_field: Some("ticket"),
            mutating: true,
        },
        _ => return None,
    };
    Some(operation)
}

#[derive(Clone)]
struct NativeTicketTool {
    name: String,
    client: Arc<dyn WorkspaceClient>,
    projection: NativeTicketOperation,
}

pub(crate) fn enabled_ticket_definitions(
    client: Arc<dyn WorkspaceClient>,
    access: TicketFeatureAccess,
) -> Vec<ToolDefinition> {
    let backend = TicketToolBackend::new(WorkspaceHttpTicketBackend::new(client.clone()));
    let allowed = access.tool_names();
    let mut definitions: Vec<ToolDefinition> = ticket_tools(backend)
        .into_iter()
        .filter_map(|definition| {
            let (meta, _) = definition();
            if !allowed.iter().any(|allowed| *allowed == meta.name) {
                return None;
            }
            Some(match meta.name.as_str() {
                "QueryTicket" => {
                    workspace_ticket_read_definition(client.clone(), WorkspaceTicketReadKind::Query)
                }
                "ShowTicket" => {
                    workspace_ticket_read_definition(client.clone(), WorkspaceTicketReadKind::Show)
                }
                "TicketCaseUpdate" => workspace_ticket_decision_definition(
                    client.clone(),
                    WorkspaceTicketDecisionKind::CaseUpdate,
                ),
                _ => definition,
            })
        })
        .collect();
    for kind in [
        tags::TagToolKind::List,
        tags::TagToolKind::Create,
        tags::TagToolKind::Rename,
        tags::TagToolKind::Delete,
        tags::TagToolKind::Set,
    ] {
        if allowed.contains(&kind.name()) {
            definitions.push(tags::definition(client.clone(), kind));
        }
    }
    for kind in [
        implementation_reports::ReportKind::ImplementationResult,
        implementation_reports::ReportKind::ImplementationResultQuery,
    ] {
        if allowed.contains(&kind.name()) {
            definitions.push(implementation_reports::definition(client.clone(), kind));
        }
    }
    for kind in [
        related_workers_public::Kind::Add,
        related_workers_public::Kind::Query,
    ] {
        if allowed.contains(&kind.name()) {
            definitions.push(related_workers_public::definition(client.clone(), kind));
        }
    }
    if allowed.contains(&identity_search::NAME) {
        definitions.push(identity_search::definition(client.clone()));
    }
    if allowed.contains(&notification_diagnostics::NAME) {
        definitions.push(notification_diagnostics::definition(client.clone()));
    }
    for kind in [
        parent_links::ParentToolKind::Set,
        parent_links::ParentToolKind::Children,
    ] {
        if allowed.contains(&kind.name()) {
            definitions.push(parent_links::definition(client.clone(), kind));
        }
    }
    definitions
}

fn native_ticket_tools(
    client: Arc<dyn WorkspaceClient>,
    access: TicketFeatureAccess,
) -> Result<Vec<NativeTicketTool>, WipMountError> {
    access
        .tool_names()
        .iter()
        .map(|name| {
            let projection =
                native_ticket_operation(name).ok_or_else(|| WipMountError::InvalidProjection {
                    route: "/tickets".into(),
                    message: format!("enabled Ticket action '{name}' has no native contract"),
                })?;
            let _ = native::contract(projection.operation);
            Ok(NativeTicketTool {
                name: (*name).into(),
                client: client.clone(),
                projection,
            })
        })
        .collect()
}

#[derive(Default)]
struct TicketObservationState {
    content_digests: HashMap<String, String>,
    aliases_by_canonical: HashMap<String, BTreeSet<String>>,
}

type TicketObservations = Arc<Mutex<TicketObservationState>>;

/// Mount the enabled Ticket Feature surface as native collection and route-bound
/// item objects. Only tools already enabled for this Worker are projected and
/// claimed from the WIP compatibility surface.
pub fn mount_workspace_http_ticket_wip(
    registry: &mut WipMountRegistry,
    client: Arc<dyn WorkspaceClient>,
    access: TicketFeatureAccess,
    namespace_route: &WipNamespaceRoute,
) -> Result<(), WipMountError> {
    let collection_route = namespace_route.root().to_string();
    let tools = native_ticket_tools(client, access)?;
    let merge_request_route = registry
        .namespace_root("merge-request")
        .unwrap_or("")
        .to_string();
    let claimed_tools = tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    let collection_tools = tools
        .iter()
        .filter(|tool| tool.projection.surface == NativeTicketSurface::Collection)
        .cloned()
        .collect::<Vec<_>>();
    let item_tools = tools
        .iter()
        .filter(|tool| tool.projection.surface == NativeTicketSurface::Item)
        .cloned()
        .collect::<Vec<_>>();
    let observations = Arc::new(Mutex::new(TicketObservationState::default()));

    let roots = crate::feature::builtin::native_contract::ReferenceRoots {
        ticket: &collection_route,
        merge_request: &merge_request_route,
    };
    let collection_descriptor = ticket_descriptor(
        &collection_tools,
        &roots,
        "Search and create authoritative Workspace Tickets",
        "Search results remain bounded and separate typed Entries from domain data. Operations are exactly the Ticket tools enabled for this Worker.",
    )?;
    registry.mount(WipProjection {
        route: collection_route.clone(),
        capability: "ticket:collection".into(),
        kind: WipProjectionKind::Native,
        object: Object {
            name: collection_route
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .into(),
            documentation: wip_protocol::Documentation {
                summary: "Authoritative Ticket collection through scoped Backend authority".into(),
                details: String::new(),
            },
            interfaces: vec![crate::wip::root_reference(TICKET_COLLECTION_INTERFACE)],
            r#ref: Some("ticket:collection".into()),
            validator: Some(route_validator(&collection_route, "collection")),
        },
        interface: crate::wip::root_reference(TICKET_COLLECTION_INTERFACE),
        interface_validator: Some(descriptor_validator(&collection_descriptor)),
        descriptor: collection_descriptor,
        handler: Arc::new(TicketCollectionWipHandler {
            tools: operation_map(collection_tools),
            collection_route: collection_route.clone(),
            merge_request_route: merge_request_route.clone(),
            observations: Arc::clone(&observations),
        }),
    })?;

    let item_descriptor = ticket_descriptor(
        &item_tools,
        &roots,
        "Read and operate on the Ticket bound to this object route",
        "The subject Ticket identity comes exclusively from the target route. Separate relation and dependency targets remain explicit operation inputs.",
    )?;
    registry.mount_dynamic(WipDynamicMount {
        collection_route: collection_route.clone(),
        capability: "ticket:item".into(),
        interface: crate::wip::root_reference(TICKET_ITEM_INTERFACE),
        interface_validator: Some(descriptor_validator(&item_descriptor)),
        descriptor: item_descriptor,
        resolver: Arc::new(TicketItemResolver {
            tools: operation_map(item_tools),
            collection_route: collection_route.clone(),
            merge_request_route: merge_request_route.clone(),
            observations,
        }),
    })?;
    registry.replace_compatibility_tools(&collection_route, claimed_tools)?;
    registry.publish_result_namespace(namespace_route)?;
    Ok(())
}

fn operation_map(tools: Vec<NativeTicketTool>) -> HashMap<String, NativeTicketTool> {
    tools
        .into_iter()
        .map(|tool| (tool.projection.operation.to_string(), tool))
        .collect()
}

struct TicketCollectionWipHandler {
    tools: HashMap<String, NativeTicketTool>,
    collection_route: String,
    merge_request_route: String,
    observations: TicketObservations,
}

#[async_trait]
impl WipOperationHandler for TicketCollectionWipHandler {
    async fn call(
        &self,
        operation: &str,
        arguments: &BTreeMap<String, WipValue>,
        context: WipCallContext,
    ) -> Result<WipOperationOutput, WipOperationError> {
        let tool = self.tools.get(operation).ok_or_else(operation_not_found)?;
        let input = native::input(
            operation,
            arguments,
            None,
            tool.projection.identity_field,
            &self.collection_route,
            &self.merge_request_route,
        )?;
        let result_namespaces = context.result_namespaces.clone();
        let response = execute_native_ticket_tool(tool, input, context).await?;
        if operation == "create" {
            record_ticket_observation(&self.observations, None, &response, true);
        }
        Ok(WipOperationOutput::native(results::project(
            operation,
            response,
            None,
            &self.collection_route,
            result_namespaces.root("merge-request").unwrap_or_default(),
        )?))
    }
}

struct TicketItemResolver {
    tools: HashMap<String, NativeTicketTool>,
    collection_route: String,
    merge_request_route: String,
    observations: TicketObservations,
}

impl WipDynamicItemResolver for TicketItemResolver {
    fn resolve(&self, item_reference: &str) -> Option<WipDynamicItem> {
        if !is_ticket_route_reference(item_reference) {
            return None;
        }
        let content_digest = self
            .observations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .content_digests
            .get(item_reference)
            .cloned();
        let route = format!("{}/{}", self.collection_route, item_reference);
        Some(WipDynamicItem {
            object: Object {
                name: item_reference.into(),
                documentation: wip_protocol::Documentation {
                    summary: "Authoritative Ticket bound to this object route".into(),
                    details: String::new(),
                },
                interfaces: vec![crate::wip::root_reference(TICKET_ITEM_INTERFACE)],
                r#ref: Some(format!("ticket:{item_reference}")),
                validator: content_digest
                    .as_deref()
                    .map(|digest| route_validator(&route, digest)),
            },
            handler: Arc::new(TicketItemWipHandler {
                tools: self.tools.clone(),
                ticket_reference: item_reference.into(),
                collection_route: self.collection_route.clone(),
                merge_request_route: self.merge_request_route.clone(),
                observations: Arc::clone(&self.observations),
            }),
        })
    }
}

struct TicketItemWipHandler {
    tools: HashMap<String, NativeTicketTool>,
    ticket_reference: String,
    collection_route: String,
    merge_request_route: String,
    observations: TicketObservations,
}

#[async_trait]
impl WipOperationHandler for TicketItemWipHandler {
    async fn call(
        &self,
        operation: &str,
        arguments: &BTreeMap<String, WipValue>,
        context: WipCallContext,
    ) -> Result<WipOperationOutput, WipOperationError> {
        let tool = self.tools.get(operation).ok_or_else(operation_not_found)?;
        let input = native::input(
            operation,
            arguments,
            Some(&self.ticket_reference),
            tool.projection.identity_field,
            &self.collection_route,
            &self.merge_request_route,
        )?;
        let result_namespaces = context.result_namespaces.clone();
        let response = execute_native_ticket_tool_observed(
            tool,
            input,
            context,
            Some(self.observations.clone()),
        )
        .await?;
        if operation == "parent_set" {
            // Old-parent CAS IDs may not have a locally observed canonical alias. A receipt
            // is not a fresh representation; conservatively invalidate rather than leave a
            // previously read parent/children view attested by a stale route validator.
            self.observations
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .content_digests
                .clear();
        }
        // Partial pages and classification receipts are not full item observations.
        // Case already invalidated the canonical key, which is intentionally
        // absent from the public output for alias-based writes.
        if !matches!(operation, "tags_set" | "children_query" | "case_update") {
            record_ticket_observation(
                &self.observations,
                Some(&self.ticket_reference),
                &response,
                tool.projection.mutating,
            );
        }
        if tool.projection.mutating && operation != "tags_set" {
            record_affected_ticket_mutations(&self.observations, &self.ticket_reference, &response);
        }
        Ok(WipOperationOutput::native(results::project(
            operation,
            response,
            Some(&self.ticket_reference),
            &self.collection_route,
            result_namespaces.root("merge-request").unwrap_or_default(),
        )?))
    }
}

async fn execute_native_ticket_tool(
    tool: &NativeTicketTool,
    input: Value,
    context: WipCallContext,
) -> Result<Value, WipOperationError> {
    execute_native_ticket_tool_observed(tool, input, context, None).await
}

async fn execute_native_ticket_tool_observed(
    tool: &NativeTicketTool,
    input: Value,
    context: WipCallContext,
    observations: Option<TicketObservations>,
) -> Result<Value, WipOperationError> {
    let attempt = authorization_attempt::Attempt::new(tool.client.clone());
    let scoped = NativeTicketTool {
        name: tool.name.clone(),
        client: attempt.clone(),
        projection: tool.projection,
    };
    attempt.finish(execute_native_ticket_tool_inner(&scoped, input, context, observations).await)
}

async fn execute_native_ticket_tool_inner(
    tool: &NativeTicketTool,
    input: Value,
    context: WipCallContext,
    observations: Option<TicketObservations>,
) -> Result<Value, WipOperationError> {
    if let Some(value) = parent_links::execute_value(tool.client.clone(), &tool.name, input.clone())
    {
        return value.map_err(map_ticket_tool_error);
    }
    if let Some(value) = related_workers_public::execute_native_value(
        tool.client.clone(),
        &tool.name,
        input.clone(),
        context.execution.clone(),
    )
    .await
    {
        return value.map_err(map_ticket_tool_error);
    }
    if let Some(value) = implementation_reports::execute_native_value(
        tool.client.clone(),
        &tool.name,
        input.clone(),
        context.execution.clone(),
    )
    .await
    {
        return value.map_err(map_ticket_tool_error);
    }
    if tool.name == identity_search::NAME {
        let query = serde_json::from_value(input).map_err(|error| {
            map_ticket_tool_error(ToolError::InvalidArgument(error.to_string()))
        })?;
        return identity_search::search(tool.client.clone(), query)
            .await
            .map_err(map_ticket_tool_error);
    }
    if let Some(value) = notification_diagnostics::execute_native_value(
        tool.client.clone(),
        &tool.name,
        input.clone(),
        context.execution.clone(),
    )
    .await
    {
        return value.map_err(map_ticket_tool_error);
    }
    // Classification values contain no independently published object references.
    if let Some(output) = tags::execute_native(
        tool.client.clone(),
        &tool.name,
        input.clone(),
        context.execution.clone(),
    )
    .await
    {
        return ticket_tool_output_json(output.map_err(map_ticket_tool_error)?);
    }
    let value = match tool.name.as_str() {
        "QueryTicket" | "ShowTicket" => {
            let (kind, command) = if tool.name == "QueryTicket" {
                (
                    WorkspaceTicketReadKind::Query,
                    WorkspaceTicketReadCommand::Query(serde_json::from_value(input).map_err(
                        |error| {
                            map_ticket_tool_error(ToolError::InvalidArgument(error.to_string()))
                        },
                    )?),
                )
            } else {
                (
                    WorkspaceTicketReadKind::Show,
                    WorkspaceTicketReadCommand::Show(serde_json::from_value(input).map_err(
                        |error| {
                            map_ticket_tool_error(ToolError::InvalidArgument(error.to_string()))
                        },
                    )?),
                )
            };
            WorkspaceTicketReadTool {
                client: tool.client.clone(),
                kind,
            }
            .execute_value(command)
            .map_err(map_ticket_tool_error)?
        }
        "TicketCaseUpdate" => WorkspaceTicketDecisionTool {
            client: tool.client.clone(),
            kind: WorkspaceTicketDecisionKind::CaseUpdate,
        }
        .execute_value(
            serde_json::from_value(input).map_err(|error| {
                map_ticket_tool_error(ToolError::InvalidArgument(error.to_string()))
            })?,
            observations,
        )
        .map_err(map_ticket_tool_error)?,
        _ => ticket::tool::execute_ticket_command_value(
            TicketToolBackend::new(WorkspaceHttpTicketBackend::new(tool.client.clone())),
            &tool.name,
            input,
            context.execution,
        )
        .await
        .map_err(map_ticket_tool_error)?,
    };
    Ok(value)
}

#[cfg(test)]
async fn execute_ticket_domain(
    client: Arc<dyn WorkspaceClient>,
    name: &str,
    command: Value,
    context: ToolExecutionContext,
) -> Result<ToolOutput, ToolError> {
    if let Some(result) = parent_links::execute_value(client.clone(), name, command.clone()) {
        return result.map(|value| ToolOutput {
            summary: name.into(),
            content: Some(value.to_string()),
            attachments: Vec::new(),
        });
    }
    if name == "QueryTicket" || name == "ShowTicket" {
        let kind = if name == "QueryTicket" {
            WorkspaceTicketReadKind::Query
        } else {
            WorkspaceTicketReadKind::Show
        };
        let command = if name == "QueryTicket" {
            WorkspaceTicketReadCommand::Query(
                serde_json::from_value(command)
                    .map_err(|e| ToolError::InvalidArgument(e.to_string()))?,
            )
        } else {
            WorkspaceTicketReadCommand::Show(
                serde_json::from_value(command)
                    .map_err(|e| ToolError::InvalidArgument(e.to_string()))?,
            )
        };
        return WorkspaceTicketReadTool { client, kind }.execute_domain(command);
    }
    if name == "TicketCaseUpdate" {
        let command = serde_json::from_value(command)
            .map_err(|e| ToolError::InvalidArgument(e.to_string()))?;
        return WorkspaceTicketDecisionTool {
            client,
            kind: WorkspaceTicketDecisionKind::CaseUpdate,
        }
        .execute_domain(command);
    }
    if let Some(result) = implementation_reports::execute_native(
        client.clone(),
        name,
        command.clone(),
        context.clone(),
    )
    .await
    {
        return result;
    }
    if let Some(result) =
        tags::execute_native(client.clone(), name, command.clone(), context.clone()).await
    {
        return result;
    }
    if let Some(result) = notification_diagnostics::execute_native(
        client.clone(),
        name,
        command.clone(),
        context.clone(),
    )
    .await
    {
        return result;
    }
    ticket::tool::execute_ticket_command(
        TicketToolBackend::new(WorkspaceHttpTicketBackend::new(client)),
        name,
        command,
        context,
    )
    .await
}

// Preserve a typed Host denial across the Tool adapter; never infer it from error prose.
fn map_ticket_authorization_error(error: crate::worker::WorkspaceClientError) -> ToolError {
    if error.is_authorization_denial() {
        ToolError::StructuredConflict {
            code: "host_authorization_denied".into(),
            message: error.to_string(),
        }
    } else {
        ToolError::StructuredConflict {
            code: "host_authorization_unconfirmed".into(),
            message: error.to_string(),
        }
    }
}

#[cfg(test)]
#[test]
fn typed_host_denial_mapping_does_not_classify_unavailable_or_malformed_as_denied() {
    use workdir::authorization::{
        HostAuthorizationClassification as C, HostAuthorizationFailure as F,
        HostAuthorizationReason as R,
    };
    for (classification, reason) in [
        (C::Denied, R::HostDenied),
        (C::Unavailable, R::HostUnavailable),
        (C::InvalidResponse, R::ResponseInvalid),
    ] {
        let error = crate::worker::WorkspaceClientError::AuthorizationFailed(F::local(
            classification,
            reason,
        ));
        let mapped = map_ticket_tool_error(map_ticket_authorization_error(error));
        if classification == C::Denied {
            assert!(matches!(
                mapped,
                WipOperationError::Protocol(ProtocolError {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                })
            ));
        } else {
            assert!(matches!(mapped, WipOperationError::OutcomeUnknown(_)));
        }
    }
    // An untyped failure mentioning a denial is not an attestation.
    assert!(matches!(
        map_ticket_tool_error(map_ticket_authorization_error(
            crate::worker::WorkspaceClientError::Request("host_authorization_denied".into())
        )),
        WipOperationError::OutcomeUnknown(_)
    ));
}

fn map_ticket_tool_error(error: ToolError) -> WipOperationError {
    match error {
        ToolError::InvalidArgument(message) => protocol_failure(
            ProtocolErrorCode::InvalidArguments,
            format!("Ticket domain rejection: {message}"),
        ),
        ToolError::ExecutionFailure(output) => {
            use ticket::TicketResponseCause as Cause;
            // Decode only our closed ToolOutput content schema. The summary is presentation,
            // never the source of a protocol disposition.
            let Some(evidence) = output
                .content
                .as_deref()
                .and_then(|s| serde_json::from_str::<ticket::TicketResponseFailure>(s).ok())
            else {
                return WipOperationError::outcome_unknown_with_failure(
                    "Unclassified Ticket failure",
                    output,
                );
            };
            let code = match evidence.cause {
                Cause::Conflict | Cause::InvalidRequest => ProtocolErrorCode::InvalidArguments,
                Cause::NotFound => ProtocolErrorCode::NotFound,
                _ => {
                    return WipOperationError::outcome_unknown_with_failure(
                        output.summary.clone(),
                        output,
                    );
                }
            };
            WipOperationError::protocol_with_failure(
                ProtocolError {
                    code,
                    message: output.summary.clone(),
                },
                output,
            )
        }
        ToolError::Cancelled(output) => WipOperationError::Cancelled(output),
        ToolError::Interrupted(output) => WipOperationError::Interrupted(output),
        ToolError::StructuredConflict { code, message } if code == "host_authorization_denied" => {
            protocol_failure(ProtocolErrorCode::PermissionDenied, message)
        }
        ToolError::StructuredConflict { code, message }
            if code == "host_authorization_unconfirmed" =>
        {
            WipOperationError::OutcomeUnknown(message)
        }
        ToolError::StructuredConflict { code, message } => protocol_failure(
            ProtocolErrorCode::InvalidArguments,
            format!("{code}: {message}"),
        ),
        ToolError::ExecutionFailed(message) => WipOperationError::OutcomeUnknown(message),
        ToolError::Internal(message) => WipOperationError::OutcomeUnknown(message),
    }
}

fn ticket_tool_output_json(output: ToolOutput) -> Result<Value, WipOperationError> {
    match output.content {
        Some(content) => serde_json::from_str(&content)
            .map_err(|error| WipOperationError::OutcomeUnknown(error.to_string())),
        None => Ok(json!({"summary": output.summary, "ok": true})),
    }
}

fn ticket_reference(response: &Value) -> Option<&str> {
    response
        .get("ticket")
        .or_else(|| response.get("ticket_id"))
        .or_else(|| response.get("id"))
        .or_else(|| response.get("meta").and_then(|meta| meta.get("id")))
        .and_then(Value::as_str)
        .filter(|reference| is_canonical_ticket_resource_key(reference))
}

fn record_ticket_observation(
    observations: &TicketObservations,
    bound_reference: Option<&str>,
    response: &Value,
    mutation: bool,
) {
    update_ticket_observation(
        observations,
        bound_reference,
        ticket_reference(response),
        (!mutation).then_some(response),
    );
}

fn update_ticket_observation(
    observations: &TicketObservations,
    bound_reference: Option<&str>,
    canonical: Option<&str>,
    representation: Option<&Value>,
) {
    let observed_canonical = canonical.map(ToOwned::to_owned);
    let mut state = observations
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let existing_bound_group = bound_reference.and_then(|reference| {
        state
            .aliases_by_canonical
            .iter()
            .find(|(_, aliases)| aliases.contains(reference))
            .map(|(canonical, _)| canonical.clone())
    });
    let existing_canonical_group = observed_canonical.as_deref().and_then(|reference| {
        state
            .aliases_by_canonical
            .iter()
            .find(|(_, aliases)| aliases.contains(reference))
            .map(|(canonical, _)| canonical.clone())
    });
    let Some(group_key) = observed_canonical
        .clone()
        .or(existing_canonical_group.clone())
        .or(existing_bound_group.clone())
        .or_else(|| bound_reference.map(ToOwned::to_owned))
    else {
        return;
    };

    let mut aliases = BTreeSet::from([group_key.clone()]);
    for prior_group in [existing_bound_group, existing_canonical_group]
        .into_iter()
        .flatten()
        .chain(std::iter::once(group_key.clone()))
        .collect::<BTreeSet<_>>()
    {
        if let Some(existing) = state.aliases_by_canonical.remove(&prior_group) {
            aliases.extend(existing);
        }
    }
    if let Some(canonical) = observed_canonical {
        aliases.insert(canonical);
    }
    if let Some(reference) = bound_reference {
        aliases.insert(reference.to_string());
    }

    // Mutation receipts are not full representations. Forget the observed
    // content rather than manufacturing a local change counter.
    for alias in &aliases {
        if let Some(response) = representation {
            let bytes = Sha256::digest(response.to_string().as_bytes());
            let digest = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            state.content_digests.insert(alias.clone(), digest);
        } else {
            state.content_digests.remove(alias);
        }
    }
    state.aliases_by_canonical.insert(group_key, aliases);
}

fn record_affected_ticket_mutations(
    observations: &TicketObservations,
    bound_reference: &str,
    response: &Value,
) {
    let mut subject_references = BTreeSet::from([bound_reference.to_string()]);
    if let Some(reference) = ticket_reference(response) {
        subject_references.insert(reference.to_string());
    }
    let mut affected = BTreeSet::new();
    if let Some(target) = response
        .get("target")
        .and_then(Value::as_str)
        .filter(|reference| is_ticket_route_reference(reference))
    {
        affected.insert(target.to_string());
    }
    for reference in affected.difference(&subject_references) {
        record_ticket_observation(observations, Some(reference), &Value::Null, true);
    }
}

fn is_ticket_route_reference(reference: &str) -> bool {
    is_canonical_ticket_resource_key(reference)
        || reference.strip_prefix("O-").is_some_and(|sequence| {
            !sequence.is_empty() && sequence.bytes().all(|byte| byte.is_ascii_digit())
        })
        || (reference.len() >= 8
            && reference.len() <= 128
            && reference.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

fn route_validator(route: &str, content_digest: &str) -> Vec<u8> {
    let mut digest = Sha256::new();
    digest.update(route.as_bytes());
    digest.update([0]);
    digest.update(content_digest.as_bytes());
    digest.finalize().to_vec()
}

fn descriptor_validator(descriptor: &InterfaceDescriptor) -> Vec<u8> {
    let mut digest = Sha256::new();
    digest.update(format!("{descriptor:?}").as_bytes());
    digest.finalize().to_vec()
}

fn ticket_descriptor(
    tools: &[NativeTicketTool],
    roots: &crate::feature::builtin::native_contract::ReferenceRoots<'_>,
    summary: &str,
    details: &str,
) -> Result<InterfaceDescriptor, WipMountError> {
    let operations = tools
        .iter()
        .map(|tool| ticket_operation_declaration(tool, roots))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(InterfaceDescriptor {
        format: INTERFACE_FORMAT_V1.into(),
        documentation: Documentation {
            summary: summary.into(),
            details: details.into(),
        },
        types: Vec::new(),
        operations,
    })
}

fn ticket_operation_declaration(
    tool: &NativeTicketTool,
    roots: &crate::feature::builtin::native_contract::ReferenceRoots<'_>,
) -> Result<OperationDeclaration, WipMountError> {
    let mut declaration = native::contract(tool.projection.operation).declaration(roots);
    if let Some(returns) = results::declaration(
        tool.projection.operation,
        tool.projection.surface == NativeTicketSurface::Item,
    ) {
        declaration.returns = returns;
    }
    Ok(declaration)
}

fn protocol_failure(code: ProtocolErrorCode, message: impl Into<String>) -> WipOperationError {
    WipOperationError::Protocol(ProtocolError {
        code,
        message: message.into(),
    })
}

fn operation_not_found() -> WipOperationError {
    protocol_failure(
        ProtocolErrorCode::OperationNotFound,
        "operation is not published by this Ticket interface",
    )
}

pub fn ticket_tools_feature(
    workspace_client: Arc<dyn WorkspaceClient>,
    access: TicketFeatureAccess,
) -> TicketFeature {
    TicketFeature::new(workspace_client, access)
}

#[cfg(test)]
mod tests {
    mod case_response_tests {
        include!("ticket/case_response_tests.rs");
    }
    mod authorization_attempt_tests {
        include!("ticket/authorization_attempt_tests.rs");
    }

    fn native_status_matches(
        error: WipOperationError,
        status: u16,
        code: ProtocolErrorCode,
    ) -> bool {
        match error {
            WipOperationError::OutcomeUnknownWithFailure { .. } => matches!(status, 401 | 403),
            WipOperationError::ProtocolWithFailure {
                error: ProtocolError { code: actual, .. },
                ..
            } => !matches!(status, 401 | 403) && actual == code,
            _ => false,
        }
    }

    use super::*;
    use crate::feature::{FeatureRegistryBuilder, FeatureRuntimeKind};
    use crate::hook::HookRegistryBuilder;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[derive(Debug)]
    struct DecisionClient {
        requests: Mutex<Vec<WorkspaceRequest>>,
        response: crate::worker::WorkspaceResponse,
    }

    impl WorkspaceClient for DecisionClient {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace")
        }
        fn kind(&self) -> &str {
            "test-decisions"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<crate::worker::WorkspaceResponse, crate::worker::WorkspaceClientError> {
            if request.path.ends_with("/authorization/check") {
                return Ok(crate::worker::WorkspaceResponse {
                    content_type: Some("application/json".into()),
                    status: 200,
                    body: "{}".into(),
                });
            }
            let mut response = self.response.clone();
            // Reject the mutation independently of the successful record read.
            if request.method == WorkspaceRequestMethod::Get {
                response.status = 200;
            } else if request.path.ends_with("/case") {
                response.body = if response.status == 200 {
                    let record: Value = serde_json::from_str(&response.body).unwrap();
                    case_response(&request, &record["meta"]).to_string()
                } else {
                    public_error(response.status)
                };
            }
            self.requests.lock().unwrap().push(request);
            Ok(response)
        }
    }

    fn case_response(request: &WorkspaceRequest, meta: &Value) -> Value {
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let mut summary = meta.clone();
        summary["binding"] = json!({
            "ticket":request.path.rsplit('/').nth(1).unwrap(),
            "operation_key":body["operation_key"],
            "id":meta["id"], "resource_key":meta["resource_key"]
        });
        summary
    }

    fn decision_client(status: u16, state: TicketState) -> Arc<DecisionClient> {
        let temp = tempfile::tempdir().unwrap();
        let db =
            ticket::SqliteTicketBackend::open(temp.path().join("tickets.db"), "workspace").unwrap();
        let created = db.create(NewTicket::new("Decision")).unwrap();
        let mut record = db.show(TicketIdOrSlug::Id(created.id)).unwrap();
        record.meta.resource_key = Some("T-739".into());
        record.meta.workflow_state = state;
        Arc::new(DecisionClient {
            requests: Mutex::new(Vec::new()),
            response: crate::worker::WorkspaceResponse {
                content_type: Some("application/json".into()),
                status,
                body: serde_json::to_string(&record).unwrap(),
            },
        })
    }

    fn public_error(status: u16) -> String {
        let (title, code) = match status {
            409 => ("Conflict", "ticket_conflict"),
            404 => ("Not Found", "ticket_not_found"),
            _ => ("Forbidden", "ticket_actor_required"),
        };
        json!({"error":title,"message":"private; unrelated HTTP status 401","diagnostics":[{"code":code,"severity":"error","message":"provider-private-detail"}]}).to_string()
    }

    fn decision_input() -> Value {
        json!({
            "ticket": "T-739", "operation_key": "case-1",
            "expected_content_digest": "digest-1", "expected_state": "open",
            "expected_closure_operation_key": null,
            "action": {"action": "close", "reason": "not_planned"},
            "explanation": "No repository changes are needed"
        })
    }

    #[tokio::test]
    async fn public_cause_not_backend_prose_determines_tool_and_wip_outcomes() {
        for (status, code) in [
            (403, ProtocolErrorCode::PermissionDenied),
            (404, ProtocolErrorCode::NotFound),
            (409, ProtocolErrorCode::InvalidArguments),
        ] {
            let client = decision_client(status, TicketState::Open);
            let (_, tool) = workspace_ticket_decision_definition(
                client.clone(),
                WorkspaceTicketDecisionKind::CaseUpdate,
            )();
            let error = tool
                .execute(
                    &decision_input().to_string(),
                    ToolExecutionContext::direct(),
                )
                .await
                .unwrap_err();
            let ToolError::ExecutionFailure(output) = &error else {
                panic!("missing structured evidence")
            };
            let evidence: ticket::TicketResponseFailure =
                serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
            assert_eq!(
                evidence.operation,
                Some(Origin::OperationKey("case-1".into()))
            );
            assert_eq!(evidence.stage, ticket::TicketResponseStage::ErrorResponse);
            assert_eq!(evidence.status, Some(status));
            let text = error.to_string();
            assert!(text.contains("case-1") && !text.contains("private"));
            assert!(native_status_matches(
                map_ticket_tool_error(error),
                status,
                code
            ));

            // Unit-returning mutations and read tools share the same formatter.
            let rejection = Arc::new(DecisionClient {
                requests: Mutex::new(Vec::new()),
                response: crate::worker::WorkspaceResponse {
                    content_type: Some("application/json".into()),
                    status,
                    body: public_error(status),
                },
            });
            let error = WorkspaceHttpTicketBackend::request_unit(
                rejection.clone(),
                WorkspaceRequestMethod::Post,
                "/test".into(),
                None,
            )
            .unwrap_err();
            assert!(error.to_string().contains(&format!("HTTP status {status}")));
            let (_, read) =
                workspace_ticket_read_definition(rejection, WorkspaceTicketReadKind::Show)();
            let error = read
                .execute(r#"{"id":"T-739"}"#, ToolExecutionContext::direct())
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("private"));

            let tools =
                native_ticket_tools(client.clone(), TicketFeatureAccess::workspace_authoring())
                    .unwrap();
            let error = execute_native_ticket_tool(
                tools
                    .iter()
                    .find(|tool| tool.name == "TicketCaseUpdate")
                    .unwrap(),
                decision_input(),
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: ToolExecutionContext::direct(),
                    security_context: String::new(),
                },
            )
            .await
            .unwrap_err();
            let output = match &error {
                WipOperationError::ProtocolWithFailure { failure, .. }
                | WipOperationError::OutcomeUnknownWithFailure { failure, .. } => failure,
                _ => panic!("missing native evidence"),
            };
            assert_eq!(
                serde_json::from_str::<ticket::TicketResponseFailure>(
                    output.content.as_deref().unwrap()
                )
                .unwrap(),
                evidence
            );
            assert!(native_status_matches(error, status, code));
        }
    }

    #[test]
    fn invalid_business_responses_do_not_attest_non_execution() {
        use crate::worker::WorkspaceResponse;
        for (status, media, body, cause) in [
            (
                404,
                "application/json",
                "private".into(),
                "invalid_envelope",
            ),
            (409, "text/html", public_error(409), "invalid_envelope"),
            (409, "application/json", "x".repeat(65537), "oversized"),
            (
                404,
                "application/json",
                json!({"error":"Not Found","message":"private"}).to_string(),
                "not_disclosed",
            ),
            (409, "application/json", public_error(404), "other_public"),
        ] {
            let result = Reply::receive(
                Ok(WorkspaceResponse {
                    status,
                    content_type: Some(media.into()),
                    body,
                }),
                None,
            );
            let error = ticket::tool::backend_error("test", result.err().unwrap());
            assert!(error.to_string().contains(cause) && !error.to_string().contains("private"));
            assert!(matches!(
                map_ticket_tool_error(error),
                WipOperationError::OutcomeUnknownWithFailure { .. }
            ));
        }
    }

    #[test]
    fn case_tool_availability_is_profile_controlled_in_both_interfaces() {
        for (access, allowed) in [
            (TicketFeatureAccess::read_only(), false),
            (TicketFeatureAccess::review(), false),
            (TicketFeatureAccess::workspace_authoring(), true),
            (TicketFeatureAccess::work_report(), true),
            (TicketFeatureAccess::workflow(), true),
        ] {
            assert_eq!(access.tool_names().contains(&"TicketCaseUpdate"), allowed);
            let tools =
                native_ticket_tools(decision_client(200, TicketState::Open), access).unwrap();
            assert_eq!(
                tools.iter().any(|tool| tool.name == "TicketCaseUpdate"),
                allowed
            );
        }
    }

    fn case_request_body(requests: &[WorkspaceRequest]) -> Value {
        let [post, after] = requests else {
            panic!("expected only case update then observation")
        };
        assert_eq!(after.method, WorkspaceRequestMethod::Get);
        assert_eq!(after.path, "/api/w/workspace/tickets/T-739/record");
        assert_eq!(post.method, WorkspaceRequestMethod::Post);
        assert_eq!(post.path, "/workspaces/workspace/tickets/T-739/case");
        serde_json::from_str(post.body.as_deref().unwrap()).unwrap()
    }

    #[test]
    fn case_backend_sends_explicit_judgment_without_domain_author_claim() {
        let client = decision_client(200, TicketState::Closed);
        let backend = WorkspaceHttpTicketBackend::new(client.clone());
        let mut input = decision_input();
        input.as_object_mut().unwrap().remove("ticket");
        input["author"] = json!("self-reported-orchestrator");
        backend
            .update_case("T-739", serde_json::from_value(input.clone()).unwrap())
            .unwrap();
        let body = case_request_body(&client.requests.lock().unwrap());
        input.as_object_mut().unwrap().remove("author");
        input["references"] = json!([]);
        assert_eq!(body, input);
    }

    #[test]
    fn case_backend_rejects_creation_closed_and_untyped_state_change_without_dispatch() {
        let client = decision_client(200, TicketState::Open);
        let backend = WorkspaceHttpTicketBackend::new(client.clone());
        let mut input = NewTicket::new("No bypass");
        input.workflow_state = Some(TicketState::Closed);
        assert!(
            backend
                .create(input)
                .unwrap_err()
                .to_string()
                .contains("created open")
        );
        let change = TicketStateChange::new("open", "closed", "Decision", "Explanation");
        assert!(
            backend
                .add_state_changed(TicketIdOrSlug::from("T-739"), change)
                .is_err()
        );
        assert!(client.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn post_edit_backend_transports_atomic_snapshots_and_propagates_conflicts() {
        let record: Ticket =
            serde_json::from_str(&decision_client(200, TicketState::Open).response.body).unwrap();
        let input = json!({
            "event_ref": "post-reference",
            "expected_body": "Observed post",
            "body": "Updated post",
            "author": "standalone"
        });
        for status in [200, 409] {
            let client = Arc::new(DecisionClient {
                requests: Mutex::new(Vec::new()),
                response: crate::worker::WorkspaceResponse {
                    content_type: Some("application/json".into()),
                    status,
                    body: serde_json::to_string(&(record.clone(), record.clone())).unwrap(),
                },
            });
            let backend = WorkspaceHttpTicketBackend::new(client.clone());
            let result = backend.edit_post_with_snapshots(
                TicketIdOrSlug::from("T-739"),
                serde_json::from_value(input.clone()).unwrap(),
            );
            if status == 200 {
                let (previous, current) = result.unwrap();
                assert_eq!(previous.meta.id, "T-739");
                assert_eq!(current.meta.id, "T-739");
            } else {
                assert!(result.unwrap_err().to_string().contains("409"));
            }
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, WorkspaceRequestMethod::Patch);
            assert_eq!(requests[0].path, "/api/w/workspace/tickets/T-739/posts");
            assert_eq!(
                serde_json::from_str::<Value>(requests[0].body.as_deref().unwrap()).unwrap(),
                input,
            );
        }
    }

    pub(super) fn target_detail_fixture(targets: Value) -> Value {
        json!({
            "resource_key": "T-739", "title": "Work location", "body": "Requirements",
            "body_truncated": false, "content_digest": "observed-content", "targets": targets,
            "related_workers": {"workspace_id":"workspace","ticket_id":"internal739","items":[],"next_cursor":null},
            "parent_link": {"ticket_id":"internal739","observation":{"parent_ticket_id":null,"last_operation_key":null},"parent":null},
            "initial_post": {
                "sequence": 0, "event_ref": "initial", "is_initial": true,
                "kind": "comment", "body": "Requirements", "body_truncated": false,
                "body_digest": "a".repeat(64), "editable": true,
                "author": null, "at": null, "edited_at": null, "edited_by": null
            },
            "state": "open", "closure_operation_key": null, "current_closure": null,
            "closure_history": [],             "tags": [], "events": [],             "implementation_reports": [], "merge_requests": []
        })
    }

    #[tokio::test]
    async fn orchestrator_show_and_native_read_preserve_ordered_targets() {
        for targets in [
            json!([]),
            json!([
                {"repository_key": "main", "ref_selector": "develop", "access": "read_write"},
                {"repository_key": "docs", "ref_selector": null, "access": "read_only"},
                {"repository_key": "archive", "ref_selector": "refs/tags/v1", "access": "read_only"}
            ]),
        ] {
            let client = Arc::new(DecisionClient {
                requests: Mutex::new(Vec::new()),
                response: crate::worker::WorkspaceResponse {
                    content_type: Some("application/json".into()),
                    status: 200,
                    body: target_detail_fixture(targets.clone()).to_string(),
                },
            });
            let definitions =
                enabled_ticket_definitions(client.clone(), TicketFeatureAccess::workflow());
            let definition = definitions
                .into_iter()
                .find(|definition| definition().0.name == "ShowTicket")
                .unwrap();
            let (_, tool) = definition();
            let output = tool
                .execute(
                    r#"{"id":"T-739","event_limit":1}"#,
                    ToolExecutionContext::direct(),
                )
                .await
                .unwrap();
            assert_eq!(
                ticket_tool_output_json(output)
                    .unwrap_or_else(|_| panic!("Ticket read returned invalid JSON"))["targets"],
                targets
            );

            let native =
                native_ticket_tools(client.clone(), TicketFeatureAccess::workflow()).unwrap();
            let read = native
                .into_iter()
                .find(|tool| tool.projection.operation == "read")
                .unwrap();
            let output = execute_ticket_domain(
                read.client.clone(),
                &read.name,
                json!({"id":"T-739","event_cursor":"10"}),
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
            assert_eq!(
                ticket_tool_output_json(output)
                    .unwrap_or_else(|_| panic!("Ticket read returned invalid JSON"))["targets"],
                targets
            );
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(
                requests
                    .iter()
                    .all(|request| request.path == "/api/w/workspace/tickets/T-739/show")
            );
        }
    }

    #[tokio::test]
    async fn show_views_share_tool_and_route_bound_wip_wiring() {
        for view in ["summary", "detail", "history", "post"] {
            let mut detail = target_detail_fixture(
                json!([{"repository_key":"main", "ref_selector":null, "access":"read_write"}]),
            );
            let unicode = "全文🦀é\n".repeat(20_000);
            detail["event_page"] = json!({"next_cursor":"opaque-before", "has_more":true});
            let mut post = detail["initial_post"].clone();
            post["event_ref"] = json!("persisted:id/with unicode界");
            post["body"] = json!(unicode);
            let response = if view == "post" { post.clone() } else { detail };
            let client = Arc::new(DecisionClient {
                requests: Mutex::new(Vec::new()),
                response: crate::worker::WorkspaceResponse {
                    status: 200,
                    content_type: Some("application/json".into()),
                    body: response.to_string(),
                },
            });
            let (meta, tool) =
                workspace_ticket_read_definition(client.clone(), WorkspaceTicketReadKind::Show)();
            assert!(meta.input_schema["properties"]["view"].is_object());
            assert!(meta.input_schema["properties"]["event_ref"].is_object());
            let mut input = json!({"id":"T-739", "view":view});
            if view == "post" {
                input["event_ref"] = post["event_ref"].clone();
            }
            if view == "history" {
                input["event_cursor"] = json!("opaque-before");
            }
            let direct = ticket_tool_output_json(
                tool.execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .unwrap(),
            )
            .unwrap_or_else(|_| panic!("Ticket {view} returned invalid JSON"));
            let tools =
                native_ticket_tools(client.clone(), TicketFeatureAccess::read_only()).unwrap();
            let descriptor = ticket_descriptor(
                &tools,
                &crate::feature::builtin::native_contract::ReferenceRoots {
                    ticket: "/tickets",
                    merge_request: "/merge-requests",
                },
                "Ticket",
                "bound",
            )
            .unwrap();
            let read = descriptor
                .operations
                .iter()
                .find(|op| op.name == "read")
                .unwrap();
            assert!(read.parameters.iter().any(|param| param.name == "view"));
            assert!(
                read.parameters
                    .iter()
                    .any(|param| param.name == "event_ref")
            );
            assert!(!read.parameters.iter().any(|param| param.name == "id"));
            let resolver = TicketItemResolver {
                tools: operation_map(tools),
                collection_route: "/tickets".into(),
                merge_request_route: "/merge-requests".into(),
                observations: Arc::new(Mutex::new(TicketObservationState::default())),
            };
            input.as_object_mut().unwrap().remove("id");
            if view == "history" {
                input.as_object_mut().unwrap().remove("event_cursor");
                input["page"] = json!({"cursor":"opaque-before"});
            }
            let arguments = input
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), json_to_wip(value).unwrap()))
                .collect();
            let bound = resolver.resolve("T-739").unwrap();
            let output = bound
                .handler
                .call(
                    "read",
                    &arguments,
                    WipCallContext {
                        execution: ToolExecutionContext::direct(),
                        security_context: "reader".into(),
                        result_namespaces: Default::default(),
                    },
                )
                .await
                .unwrap_or_else(|_| panic!("WIP {view} failed"));
            assert_eq!(
                crate::wip::wip_to_json(&output.value).unwrap()["data"],
                direct
            );
            match view {
                "post" => {
                    assert_eq!(direct["post"]["body"], unicode);
                    assert_eq!(direct["post"]["body_truncated"], false);
                }
                "history" => {
                    assert_eq!(direct.as_object().unwrap().len(), 3);
                }
                "summary" => {
                    assert!(direct.get("initial_post").is_none());
                    assert_eq!(direct["content_digest"], "observed-content");
                }
                _ => {
                    assert_eq!(direct["initial_post"]["body"], "Requirements");
                }
            }
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].method, requests[1].method);
            assert_eq!(requests[0].path, requests[1].path);
            assert_eq!(requests[0].body, requests[1].body);
            if view == "post" {
                assert_eq!(requests[0].method, WorkspaceRequestMethod::Get);
                assert_eq!(
                    requests[0].path,
                    "/api/w/workspace/tickets/T-739/posts/persisted%3Aid%2Fwith%20unicode%E7%95%8C"
                );
                assert!(requests[0].body.is_none());
            } else {
                let body: Value =
                    serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
                assert!(body.get("view").is_none());
                assert!(body.get("event_ref").is_none());
                if view == "summary" {
                    assert_eq!(body["event_limit"], 1);
                }
                if view == "history" {
                    assert_eq!(body["event_cursor"], "opaque-before");
                }
            }
        }
    }

    #[tokio::test]
    async fn show_rejects_missing_or_malformed_targets_instead_of_reporting_unassigned() {
        for malformed in [
            None,
            Some(Value::Null),
            Some(json!({})),
            Some(json!([{"repository_key":"main","access":"write"}])),
        ] {
            let mut detail = target_detail_fixture(json!([]));
            if let Some(value) = malformed {
                detail["targets"] = value;
            } else {
                detail.as_object_mut().unwrap().remove("targets");
            }
            let client = Arc::new(DecisionClient {
                requests: Mutex::new(Vec::new()),
                response: crate::worker::WorkspaceResponse {
                    content_type: Some("application/json".into()),
                    status: 200,
                    body: detail.to_string(),
                },
            });
            let (_, tool) =
                workspace_ticket_read_definition(client, WorkspaceTicketReadKind::Show)();
            let error = tool
                .execute(r#"{"id":"T-739"}"#, ToolExecutionContext::direct())
                .await
                .unwrap_err();
            let ToolError::ExecutionFailure(output) = error else {
                panic!("missing structured failure")
            };
            assert_eq!(
                serde_json::from_str::<ticket::TicketResponseFailure>(
                    output.content.as_deref().unwrap()
                )
                .unwrap()
                .cause,
                ticket::TicketResponseCause::InvalidSuccess
            );
        }
    }

    #[test]
    fn query_schema_allows_only_open_and_closed_case_states() {
        let client = decision_client(200, TicketState::Open);
        let (meta, _) = workspace_ticket_read_definition(client, WorkspaceTicketReadKind::Query)();
        let validator = jsonschema::validator_for(&meta.input_schema).unwrap();
        assert!(validator.is_valid(&json!({"states":["open", "closed"]})));
        for state in [
            "planning",
            "ready",
            "queued",
            "inprogress",
            "in_progress",
            "done",
        ] {
            assert!(!validator.is_valid(&json!({"states":[state]})));
            assert!(
                serde_json::from_value::<WorkspaceQueryTicketInput>(json!({"states":[state]}))
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn case_update_forwards_all_judgments_and_replays_without_actor_or_repo_requirements() {
        for (action, state, closure_key) in [
            (
                json!({"action":"close", "reason":"completed"}),
                "open",
                Value::Null,
            ),
            (
                json!({"action":"close", "reason":"not_planned"}),
                "open",
                Value::Null,
            ),
            (
                json!({"action":"close", "reason":"duplicate"}),
                "open",
                Value::Null,
            ),
            (
                json!({"action":"close", "reason":"unknown"}),
                "open",
                Value::Null,
            ),
            (json!({"action":"reopen"}), "closed", json!("closed-1")),
            (
                json!({"action":"correct_closure", "reason":{"other":"Changed judgment"}}),
                "closed",
                json!("closed-1"),
            ),
        ] {
            let client = decision_client(200, TicketState::Closed);
            let (meta, tool) = workspace_ticket_decision_definition(
                client.clone(),
                WorkspaceTicketDecisionKind::CaseUpdate,
            )();
            assert_eq!(meta.name, "TicketCaseUpdate");
            let mut input = decision_input();
            input["action"] = action;
            input["expected_state"] = json!(state);
            input["expected_closure_operation_key"] = closure_key;
            input["references"] = json!([{"kind":"result", "target":"notes"}]);
            assert!(
                jsonschema::validator_for(&meta.input_schema)
                    .unwrap()
                    .is_valid(&input)
            );
            for _ in 0..2 {
                let output = tool
                    .execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .unwrap();
                let projected: Value =
                    serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
                assert_eq!(projected["accepted"], true);
                assert_eq!(projected["operation_key"], "case-1");
                assert_eq!(projected["current_observation"]["state"], "closed");
            }
            let mut expected = input.as_object().unwrap().clone();
            expected.remove("ticket");
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            for attempt in requests.chunks_exact(2) {
                assert_eq!(case_request_body(attempt), Value::Object(expected.clone()));
            }
        }
    }

    #[tokio::test]
    async fn case_update_requires_observed_nullable_closure_cas_and_rejects_malformed_or_actor_claims()
     {
        let client = decision_client(200, TicketState::Closed);
        let (meta, tool) = workspace_ticket_decision_definition(
            client.clone(),
            WorkspaceTicketDecisionKind::CaseUpdate,
        )();
        let validator = jsonschema::validator_for(&meta.input_schema).unwrap();
        let valid = decision_input();
        assert!(validator.is_valid(&valid));
        for field in [
            "ticket",
            "operation_key",
            "expected_content_digest",
            "expected_state",
            "expected_closure_operation_key",
            "action",
            "explanation",
        ] {
            let mut invalid = valid.clone();
            invalid.as_object_mut().unwrap().remove(field);
            assert!(
                !validator.is_valid(&invalid),
                "required schema field {field}"
            );
            assert!(
                tool.execute(&invalid.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err(),
                "required decode field {field}"
            );
        }
        for (field, value) in [
            ("expected_state", json!("done")),
            ("expected_state", json!("queued")),
            ("expected_closure_operation_key", json!(42)),
            ("action", json!({"action":"close"})),
            ("action", json!({"action":"close", "reason":"success"})),
            ("action", json!({"action":"reopen", "reason":"completed"})),
            ("actor", json!("orchestrator")),
            ("author", json!("coder")),
            ("role", json!("coder")),
            ("merge_request_ids", json!([])),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = value;
            assert!(!validator.is_valid(&invalid), "schema accepts {invalid}");
            assert!(
                tool.execute(&invalid.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err(),
                "decoder accepts {invalid}"
            );
        }
        for field in [
            "ticket",
            "operation_key",
            "expected_content_digest",
            "explanation",
            "expected_closure_operation_key",
        ] {
            let mut invalid = valid.clone();
            invalid[field] = json!("  ");
            assert!(
                tool.execute(&invalid.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err()
            );
        }
        let mut invalid = valid;
        invalid["action"] = json!({"action":"close", "reason":{"other":" "}});
        assert!(
            tool.execute(&invalid.to_string(), ToolExecutionContext::direct())
                .await
                .is_err()
        );
        assert!(client.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn case_update_preserves_backend_cas_and_authority_rejections() {
        for (status, code) in [
            (403, ProtocolErrorCode::PermissionDenied),
            (409, ProtocolErrorCode::InvalidArguments),
        ] {
            let client = decision_client(status, TicketState::Open);
            let tools =
                native_ticket_tools(client.clone(), TicketFeatureAccess::work_report()).unwrap();
            let tool = tools
                .iter()
                .find(|tool| tool.name == "TicketCaseUpdate")
                .unwrap();
            let error = execute_native_ticket_tool(
                tool,
                decision_input(),
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: ToolExecutionContext::direct(),
                    security_context: "self-reported-coder".into(),
                },
            )
            .await
            .expect_err("Backend rejection must be preserved");
            assert!(native_status_matches(error, status, code));
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].path.ends_with("/T-739/case"));
        }
    }

    fn case_arguments(expected: &Value) -> BTreeMap<String, WipValue> {
        let input = json!({
            "operation_key":expected["operation_key"],
            "observed":{"content_digest":expected["expected_content_digest"],"state":expected["expected_state"],"closure_key":{"$case":"null"}},
            "action":{"$case":"close","value":{"reason":{"$case":"not_planned"}}},
            "explanation":expected["explanation"]
        });
        input
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.clone(), json_to_wip(value).unwrap()))
            .collect()
    }

    #[tokio::test]
    async fn native_case_update_binds_subject_requires_closure_observation_and_stales_only_its_ticket()
     {
        let client = decision_client(200, TicketState::Closed);
        let tools =
            native_ticket_tools(client.clone(), TicketFeatureAccess::work_report()).unwrap();
        let descriptor = ticket_descriptor(
            &tools,
            &crate::feature::builtin::native_contract::ReferenceRoots {
                ticket: "/tickets",
                merge_request: "/merge-requests",
            },
            "Ticket",
            "bound",
        )
        .unwrap();
        let case_update = descriptor
            .operations
            .iter()
            .find(|op| op.name == "case_update")
            .unwrap();
        assert!(
            !case_update
                .parameters
                .iter()
                .any(|p| p.name == "ticket" || p.name == "actor" || p.name == "author")
        );
        for field in ["operation_key", "observed", "action", "explanation"] {
            assert!(
                case_update
                    .parameters
                    .iter()
                    .any(|p| p.name == field && p.required)
            );
        }
        let summary = &case_update.documentation.summary;
        assert!(summary.contains("Only completed asserts fulfillment"));
        assert!(summary.contains("never automatically replay"));
        let resolver = TicketItemResolver {
            tools: operation_map(tools),
            collection_route: "/tickets".into(),
            merge_request_route: "/merge-requests".into(),
            observations: Arc::new(Mutex::new(TicketObservationState::default())),
        };
        record_ticket_observation(
            &resolver.observations,
            Some("T-739"),
            &json!({"ticket":"T-739", "body":"observed requirements"}),
            false,
        );
        let bound = resolver.resolve("T-739").unwrap();
        let before = bound.object.validator;
        let other = resolver.resolve("T-740").unwrap().object.validator;
        let expected = decision_input();
        let arguments = case_arguments(&expected);
        bound
            .handler
            .call(
                "case_update",
                &arguments,
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: ToolExecutionContext::direct(),
                    security_context: "coder".into(),
                },
            )
            .await
            .unwrap_or_else(|_| panic!("WIP case update rejected"));
        assert_ne!(before, resolver.resolve("T-739").unwrap().object.validator);
        assert_eq!(other, resolver.resolve("T-740").unwrap().object.validator);
        let body = case_request_body(&client.requests.lock().unwrap());
        let mut expected = expected;
        expected.as_object_mut().unwrap().remove("ticket");
        expected["references"] = json!([]);
        assert_eq!(body, expected);
    }

    #[tokio::test]
    async fn case_update_never_falls_back_without_workspace_authority() {
        let client = crate::worker::unavailable_workspace_client(None, "no Workspace configured");
        let (_, tool) =
            workspace_ticket_decision_definition(client, WorkspaceTicketDecisionKind::CaseUpdate)();
        let error = tool
            .execute(
                &decision_input().to_string(),
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Workspace identity"));
    }

    #[test]
    fn native_ticket_projection_matches_role_inventory_and_binds_item_identity() {
        let client: Arc<dyn WorkspaceClient> = Arc::new(
            crate::worker::TestWorkspaceHttpClient::new("workspace", "http://backend"),
        );
        let authoring =
            native_ticket_tools(client.clone(), TicketFeatureAccess::workspace_authoring())
                .unwrap();
        let authoring_operations = authoring
            .iter()
            .map(|tool| tool.projection.operation)
            .collect::<Vec<_>>();
        assert_eq!(
            authoring_operations,
            WORKSPACE_AUTHORING_TOOL_NAMES
                .iter()
                .map(|name| native_ticket_operation(name).unwrap().operation)
                .collect::<Vec<_>>()
        );
        let item = ticket_descriptor(
            &authoring
                .iter()
                .filter(|tool| tool.projection.surface == NativeTicketSurface::Item)
                .cloned()
                .collect::<Vec<_>>(),
            &crate::feature::builtin::native_contract::ReferenceRoots {
                ticket: "/tickets",
                merge_request: "/merge-requests",
            },
            "items",
            "route bound",
        )
        .unwrap();
        assert!(item.operations.iter().all(|operation| {
            operation
                .parameters
                .iter()
                .all(|parameter| parameter.name != "ticket" && parameter.name != "id")
        }));
        let relation = item
            .operations
            .iter()
            .find(|operation| operation.name == "record_relation")
            .unwrap();
        assert!(
            relation
                .parameters
                .iter()
                .any(|parameter| parameter.name == "target")
        );

        let workflow =
            native_ticket_tools(client.clone(), TicketFeatureAccess::workflow()).unwrap();
        assert_eq!(
            workflow
                .iter()
                .map(|tool| tool.projection.operation)
                .collect::<Vec<_>>(),
            WORKFLOW_TOOL_NAMES
                .iter()
                .map(|name| native_ticket_operation(name).unwrap().operation)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            native_ticket_tools(client, TicketFeatureAccess::review())
                .unwrap()
                .iter()
                .map(|tool| tool.projection.operation)
                .collect::<Vec<_>>(),
            READ_ONLY_TOOL_NAMES
                .iter()
                .map(|name| native_ticket_operation(name).unwrap().operation)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn native_ticket_mount_uses_host_route_and_rejects_non_ticket_children() {
        let mut registry = WipMountRegistry::new();
        let namespace_route = registry.allocate_namespace("ticket", "tickets").unwrap();
        mount_workspace_http_ticket_wip(
            &mut registry,
            Arc::new(crate::worker::TestWorkspaceHttpClient::new(
                "workspace",
                "http://backend",
            )),
            TicketFeatureAccess::review(),
            &namespace_route,
        )
        .unwrap();
        assert_eq!(registry.routes().collect::<Vec<_>>(), ["/tickets"]);
        assert!(
            registry
                .allocate_namespace("ticket", "../invalid-route")
                .is_err()
        );

        let observations = Arc::new(Mutex::new(TicketObservationState::default()));
        let resolver = TicketItemResolver {
            tools: HashMap::new(),
            collection_route: "/tickets".into(),
            merge_request_route: "/merge-requests".into(),
            observations,
        };
        assert!(resolver.resolve("T-42").is_some());
        assert!(resolver.resolve("00001TICKET").is_some());
        assert!(resolver.resolve("O-42").is_some());
        assert!(resolver.resolve("T-42/nested").is_none());
    }

    #[test]
    fn native_ticket_input_preserves_presence_and_route_identity() {
        let arguments = json_to_wip(&json!({"content":{"title":"New"}})).unwrap();
        let WipValue::Record(arguments) = arguments else {
            unreachable!()
        };
        let input = native::input(
            "create",
            &arguments,
            None,
            None,
            "/tickets",
            "/merge-requests",
        )
        .unwrap_or_else(|_| panic!("native content"));
        assert!(input.get("body").is_none());
        let arguments = BTreeMap::from([
            ("ticket".into(), WipValue::String("T-99".into())),
            ("body".into(), WipValue::String("text".into())),
        ]);
        assert!(
            native::input(
                "comment",
                &arguments,
                Some("T-42"),
                Some("ticket"),
                "/tickets",
                "/merge-requests",
            )
            .is_err()
        );
        let arguments = BTreeMap::from([("body".into(), WipValue::String("text".into()))]);
        let input = native::input(
            "comment",
            &arguments,
            Some("T-42"),
            Some("ticket"),
            "/tickets",
            "/merge-requests",
        )
        .unwrap_or_else(|_| panic!("native comment"));
        assert_eq!(input["ticket"], "T-42");
    }

    #[test]
    fn ticket_alias_validators_refresh_together_after_mutation() {
        let observations = Arc::new(Mutex::new(TicketObservationState::default()));
        let resolver = TicketItemResolver {
            tools: HashMap::new(),
            collection_route: "/tickets".into(),
            merge_request_route: "/merge-requests".into(),
            observations: Arc::clone(&observations),
        };
        let unobserved_internal = resolver.resolve("00001TICKET").unwrap().object.validator;
        record_ticket_observation(
            &observations,
            Some("00001TICKET"),
            &json!({"ticket": "00001TICKET", "ok": true}),
            true,
        );
        assert_eq!(
            unobserved_internal,
            resolver.resolve("00001TICKET").unwrap().object.validator,
            "an unobserved route stays unvalidated after mutation"
        );

        record_ticket_observation(
            &observations,
            Some("00001TICKET"),
            &json!({"ticket": "T-42", "content_digest": "rev-1"}),
            false,
        );
        let canonical_v1 = resolver.resolve("T-42").unwrap().object.validator;
        let internal_v1 = resolver.resolve("00001TICKET").unwrap().object.validator;
        record_ticket_observation(
            &observations,
            Some("T-42"),
            &json!({"ticket": "T-42", "updated_at": "rev-2"}),
            true,
        );
        assert_ne!(
            canonical_v1,
            resolver.resolve("T-42").unwrap().object.validator
        );
        assert_ne!(
            internal_v1,
            resolver.resolve("00001TICKET").unwrap().object.validator
        );
    }

    #[test]
    fn ticket_observation_digest_is_content_based_and_repeated_mutations_only_invalidate() {
        let observations = Arc::new(Mutex::new(TicketObservationState::default()));
        let resolver = TicketItemResolver {
            tools: HashMap::new(),
            collection_route: "/tickets".into(),
            merge_request_route: "/merge-requests".into(),
            observations: Arc::clone(&observations),
        };
        let response = json!({"ticket": "T-42", "body": "actual content", "state": "open"});
        assert!(resolver.resolve("T-42").unwrap().object.validator.is_none());
        record_ticket_observation(&observations, Some("T-42"), &response, false);
        let observed = resolver.resolve("T-42").unwrap().object.validator;
        assert!(observed.is_some());
        record_ticket_observation(&observations, Some("T-42"), &response, false);
        assert_eq!(resolver.resolve("T-42").unwrap().object.validator, observed);
        for _ in 0..2 {
            record_ticket_observation(
                &observations,
                Some("T-42"),
                &json!({"operation_key": "same-replay"}),
                true,
            );
            assert!(resolver.resolve("T-42").unwrap().object.validator.is_none());
        }
        record_ticket_observation(&observations, Some("T-42"), &response, false);
        assert_eq!(resolver.resolve("T-42").unwrap().object.validator, observed);
    }

    #[test]
    fn related_ticket_mutation_invalidates_inverse_target_but_not_unrelated_tickets() {
        let observations = Arc::new(Mutex::new(TicketObservationState::default()));
        for ticket in ["T-42", "T-43", "T-44"] {
            record_ticket_observation(
                &observations,
                Some(ticket),
                &json!({"ticket": ticket, "content_digest": "rev-1"}),
                false,
            );
        }
        let resolver = TicketItemResolver {
            tools: HashMap::new(),
            collection_route: "/tickets".into(),
            merge_request_route: "/merge-requests".into(),
            observations: Arc::clone(&observations),
        };
        let target_v1 = resolver.resolve("T-43").unwrap().object.validator;
        let unrelated_v1 = resolver.resolve("T-44").unwrap().object.validator;
        record_affected_ticket_mutations(
            &observations,
            "T-42",
            &json!({
                "ticket": "T-42",
                "target": "T-43"
            }),
        );
        assert_ne!(
            target_v1,
            resolver.resolve("T-43").unwrap().object.validator
        );
        assert_eq!(
            unrelated_v1,
            resolver.resolve("T-44").unwrap().object.validator
        );
    }

    #[test]
    fn untyped_errors_are_never_domain_verdicts() {
        // Unrelated statuses in Backend detail do not override the primary status.
        assert!(matches!(
            map_ticket_tool_error(ToolError::ExecutionFailed(
                "Backend request failed with HTTP status 403: denied; HTTP status 409 is unrelated"
                    .into()
            )),
            WipOperationError::OutcomeUnknown(_)
        ));
        assert!(matches!(
            map_ticket_tool_error(ToolError::ExecutionFailed(
                "Backend request failed with HTTP status 409: stale; HTTP status 403 is unrelated"
                    .into()
            )),
            WipOperationError::OutcomeUnknown(_)
        ));
        assert!(matches!(
            map_ticket_tool_error(ToolError::ExecutionFailed("transport disconnected".into())),
            WipOperationError::OutcomeUnknown(_)
        ));
        assert!(matches!(
            map_ticket_tool_error(ToolError::Internal(
                "TicketCaseUpdate outcome unknown after mutation: HTTP status 404".into()
            )),
            WipOperationError::OutcomeUnknown(_)
        ));
    }

    #[test]
    fn production_source_has_no_local_ticket_feature_backend() {
        let production = include_str!("ticket.rs")
            .split_once("#[cfg(test)]\nmod tests")
            .map(|(production, _)| production)
            .expect("Ticket feature test module marker");
        for forbidden in [
            "TicketFeatureBackend",
            "LocalTicketBackend",
            "for_workspace",
            ".yoi/tickets",
        ] {
            assert!(
                !production.contains(forbidden),
                "repository-local Ticket feature returned through {forbidden}"
            );
        }
    }

    fn workspace_feature(access: TicketFeatureAccess) -> TicketFeature {
        let client: Arc<dyn WorkspaceClient> = Arc::new(CreateAuthorizationClient {
            workspace: Some("workspace"),
            allowed: true,
            backend_status: 200,
            requests: Default::default(),
        });
        ticket_tools_feature(client, access)
    }

    #[test]
    fn workspace_ticket_backend_canonicalizes_model_facing_ticket_ids() {
        let mut value = serde_json::json!({
            "id": "00001INTERNAL",
            "resource_key": "T-42",
            "nested": {
                "id": "00002INTERNAL",
                "resource_key": "T-43"
            },
            "body": "user-authored 00003BODY stays unchanged"
        });
        WorkspaceHttpTicketBackend::canonicalize_ticket_references(&mut value);
        assert_eq!(value["id"], "T-42");
        assert_eq!(value["nested"]["id"], "T-43");
        assert_eq!(value["body"], "user-authored 00003BODY stays unchanged");
    }

    #[test]
    fn workspace_ticket_reads_expose_bounded_query_and_show_contracts_without_legacy_aliases() {
        let client: Arc<dyn WorkspaceClient> = Arc::new(
            crate::worker::TestWorkspaceHttpClient::new("workspace", "http://backend"),
        );
        let (query, _) =
            workspace_ticket_read_definition(client.clone(), WorkspaceTicketReadKind::Query)();
        assert_eq!(query.name, "QueryTicket");
        assert!(query.input_schema["properties"]["evidence"].is_object());
        assert!(query.input_schema["properties"]["attention"].is_object());
        assert!(query.input_schema["properties"]["cursor"].is_object());
        let query_schema = serde_json::to_string(&query.input_schema).unwrap();
        assert!(!query_schema.contains("done_not_closed"));
        for name in ["assigned_principal", "handling_status"] {
            assert!(query.input_schema["properties"].get(name).is_none());
            assert!(
                serde_json::from_value::<WorkspaceQueryTicketInput>(json!({(name):null})).is_err()
            );
        }
        assert!(query_schema.contains("request_changes"));
        assert!(query_schema.contains("created_desc"));
        assert!(
            query_schema.len() < 8_000,
            "QueryTicket schema grew unexpectedly"
        );
        let (show, _) = workspace_ticket_read_definition(client, WorkspaceTicketReadKind::Show)();
        assert_eq!(show.name, "ShowTicket");
        assert!(show.input_schema["properties"]["event_limit"].is_object());
        let tool_names = TicketFeatureAccess::workspace_authoring().tool_names();
        assert_eq!(tool_names, WORKSPACE_AUTHORING_TOOL_NAMES);
        let workflow_names = TicketFeatureAccess::workflow().tool_names();
        assert_eq!(workflow_names, WORKFLOW_TOOL_NAMES);
        assert_eq!(
            TicketFeatureAccess::review().tool_names(),
            READ_ONLY_TOOL_NAMES
        );
        assert!(tool_names.contains(&"QueryTicket"));
        assert!(tool_names.contains(&"ShowTicket"));
        assert!(!tool_names.contains(&"TicketList"));
        assert!(!tool_names.contains(&"TicketShow"));
    }

    #[test]
    fn descriptor_declares_ticket_tools() {
        let feature = workspace_feature(TicketFeatureAccess::workspace_authoring());
        let descriptor = feature.descriptor();
        assert_eq!(descriptor.id.to_string(), "builtin:ticket");
        assert_eq!(descriptor.runtime, FeatureRuntimeKind::Builtin);
        assert_eq!(descriptor.tools.len(), WORKSPACE_AUTHORING_TOOL_NAMES.len());
        assert_eq!(
            descriptor
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            WORKSPACE_AUTHORING_TOOL_NAMES
        );
    }

    #[test]
    fn read_only_descriptor_declares_only_state_tools() {
        let feature = workspace_feature(TicketFeatureAccess::read_only());
        let descriptor = feature.descriptor();
        assert_eq!(feature.access(), TicketFeatureAccess::read_only());
        assert_eq!(descriptor.tools.len(), READ_ONLY_TOOL_NAMES.len());
        assert_eq!(
            descriptor
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            READ_ONLY_TOOL_NAMES
        );
    }

    #[test]
    fn workflow_descriptor_declares_workflow_tools() {
        let feature = workspace_feature(TicketFeatureAccess::workflow());
        let descriptor = feature.descriptor();
        assert_eq!(feature.access(), TicketFeatureAccess::workflow());
        assert_eq!(
            descriptor
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            WORKFLOW_TOOL_NAMES
        );
    }

    #[test]
    fn additive_ticket_capabilities_expose_expected_tool_surfaces() {
        let workspace_authoring = workspace_feature(TicketFeatureAccess::workspace_authoring());
        let workspace_descriptor = workspace_authoring.descriptor();
        let workspace_tools = workspace_descriptor
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert!(workspace_tools.contains(&"TicketCreate"));
        assert!(workspace_tools.contains(&"TicketEditItem"));
        assert!(workspace_tools.contains(&"TicketEditPost"));
        assert!(!workspace_tools.contains(&"TicketQueue"));
        assert!(workspace_tools.contains(&"TicketCaseUpdate"));

        let orchestration = workspace_feature(TicketFeatureAccess::workflow());
        let orchestration_descriptor = orchestration.descriptor();
        let orchestration_tools = orchestration_descriptor
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert!(orchestration_tools.contains(&"TicketCaseUpdate"));
        assert!(orchestration_tools.contains(&"TicketDependencyCheck"));
        assert!(orchestration_tools.contains(&"TicketRelationRecord"));
        assert!(!orchestration_tools.contains(&"TicketAssignmentAnswer"));
        assert!(!orchestration_tools.contains(&"TicketOrchestrationPlanRecord"));
        assert!(!orchestration_tools.contains(&"TicketOrchestrationPlanQuery"));
        assert!(!orchestration_tools.contains(&"TicketEditItem"));
        assert!(!orchestration_tools.contains(&"TicketEditPost"));
        assert!(!orchestration_tools.contains(&"TicketQueue"));

        let work_report = workspace_feature(TicketFeatureAccess::work_report());
        let work_report_descriptor = work_report.descriptor();
        let work_report_tools = work_report_descriptor
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert!(work_report_tools.contains(&"TicketComment"));
        assert!(work_report_tools.contains(&"TicketCaseUpdate"));

        let review = workspace_feature(TicketFeatureAccess::review());
        let review_descriptor = review.descriptor();
        let review_tools = review_descriptor
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        assert!(!review_tools.contains(&"TicketCaseUpdate"));
    }

    #[test]
    fn normal_and_wip_catalogs_exclude_retired_ticket_workflow_operations() {
        let client: Arc<dyn WorkspaceClient> = Arc::new(
            crate::worker::TestWorkspaceHttpClient::new("workspace", "http://unused"),
        );
        let retired = [
            "TicketOrchestratorAssign",
            "TicketAssignmentAnswer",
            "TicketOrchestratorClear",
            "TicketAssignmentsQuery",
            "TicketAssignmentDiagnostics",
            "TicketAssignmentTrackingQuery",
            "TicketAssignmentTrackingHistory",
            "TicketAssignmentTrackingUpdate",
            "orchestrator_assign",
            "assignment_answer",
            "orchestrator_clear",
            "assignments_query",
            "assignment_diagnostics",
            "assignment_tracking_query",
            "assignment_tracking_history",
            "assignment_tracking_update",
            "TicketMarkReady",
            "TicketIntakeReady",
            "TicketQueue",
            "QueueReady",
            "queue",
            "queue_ready",
            "TicketWorkflowState",
            "CompleteTicket",
            "TicketClose",
        ];
        for access in [
            TicketFeatureAccess::workspace_authoring(),
            TicketFeatureAccess::intake(),
            TicketFeatureAccess::workflow(),
            TicketFeatureAccess::work_report(),
            TicketFeatureAccess::read_only(),
            TicketFeatureAccess {
                authoring: true,
                thread: true,
                intake: true,
                workflow: true,
                coordination_read: false,
            },
        ] {
            let normal = enabled_ticket_definitions(client.clone(), access);
            let native = native_ticket_tools(client.clone(), access).unwrap();
            for name in retired {
                assert!(
                    normal.iter().all(|definition| definition().0.name != name),
                    "{name}"
                );
                assert!(
                    native
                        .iter()
                        .all(|tool| tool.name != name && tool.projection.operation != name),
                    "{name}"
                );
                assert!(native_ticket_operation(name).is_none(), "{name}");
            }
            assert_eq!(
                normal
                    .iter()
                    .any(|definition| definition().0.name == "TicketEditPost"),
                access.authoring,
            );
            assert_eq!(
                native
                    .iter()
                    .any(|tool| tool.projection.operation == "edit_post"),
                access.authoring,
            );
            if access.authoring || access.thread || access.workflow {
                assert!(
                    normal
                        .iter()
                        .any(|definition| definition().0.name == "TicketCaseUpdate")
                );
                assert!(
                    native
                        .iter()
                        .any(|tool| tool.projection.operation == "case_update")
                );
            }
        }
    }

    #[test]
    fn read_only_installation_does_not_expose_mutating_tools() {
        let mut pending_tools = Vec::new();
        let mut hooks = HookRegistryBuilder::default();
        let report = FeatureRegistryBuilder::new()
            .with_module(workspace_feature(TicketFeatureAccess::read_only()))
            .install_into_pending(&mut pending_tools, &mut hooks);

        assert_eq!(pending_tools.len(), READ_ONLY_TOOL_NAMES.len());
        assert_eq!(report.reports[0].installed_tools, READ_ONLY_TOOL_NAMES);
        let pending_names = pending_tools
            .iter()
            .map(|definition| definition().0.name)
            .collect::<Vec<_>>();
        assert_eq!(pending_names, READ_ONLY_TOOL_NAMES);
        for name in ticket::tool::TICKET_MUTATING_TOOL_NAMES {
            assert!(
                !report.reports[0]
                    .installed_tools
                    .iter()
                    .any(|tool| tool == name)
            );
            assert!(!pending_names.iter().any(|tool| tool == name));
        }
    }

    #[test]
    fn workspace_authoring_installation_exposes_authoring_tools() {
        let mut pending_tools = Vec::new();
        let mut hooks = HookRegistryBuilder::default();
        let report = FeatureRegistryBuilder::new()
            .with_module(workspace_feature(TicketFeatureAccess::workspace_authoring()))
            .install_into_pending(&mut pending_tools, &mut hooks);

        assert_eq!(pending_tools.len(), WORKSPACE_AUTHORING_TOOL_NAMES.len());
        let installed = report.reports[0]
            .installed_tools
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(installed, WORKSPACE_AUTHORING_TOOL_NAMES);
        assert!(installed.iter().any(|tool| *tool == "TicketCreate"));
        assert!(installed.iter().any(|tool| *tool == "TicketEditItem"));
        assert!(!installed.iter().any(|tool| *tool == "TicketQueue"));
        assert!(!installed.iter().any(|tool| *tool == "TicketMarkReady"));
        assert!(!installed.iter().any(|tool| *tool == "TicketIntakeReady"));
        assert!(installed.iter().any(|tool| *tool == "TicketCaseUpdate"));
        assert!(
            !installed
                .iter()
                .any(|tool| *tool == "TicketOrchestrationPlanRecord")
        );
    }

    #[test]
    fn workspace_only_ticket_feature_preserves_unrelated_stale_repository_trees() {
        let ancestor = tempfile::tempdir().unwrap();
        let repository = ancestor.path().join("repository");
        std::fs::create_dir_all(repository.join(".yoi/tickets/broken")).unwrap();
        std::fs::create_dir_all(ancestor.path().join(".yoi")).unwrap();
        std::fs::write(
            ancestor.path().join(".yoi/workspace.toml"),
            "not valid toml",
        )
        .unwrap();
        std::fs::write(
            repository.join(".yoi/tickets/broken/item.md"),
            "not a Ticket",
        )
        .unwrap();

        // TicketFeature accepts only an injected Workspace client and access policy;
        // there is deliberately no repository/cwd path to pass to this installation.
        let mut pending_tools = Vec::new();
        let mut hooks = HookRegistryBuilder::default();
        let report = FeatureRegistryBuilder::new()
            .with_module(workspace_feature(TicketFeatureAccess::workspace_authoring()))
            .install_into_pending(&mut pending_tools, &mut hooks);

        assert_eq!(pending_tools.len(), WORKSPACE_AUTHORING_TOOL_NAMES.len());
        assert_eq!(
            report.reports[0].installed_tools,
            WORKSPACE_AUTHORING_TOOL_NAMES
        );
        assert!(report.reports[0].diagnostics.is_empty());
        assert_eq!(
            std::fs::read_to_string(ancestor.path().join(".yoi/workspace.toml")).unwrap(),
            "not valid toml"
        );
        assert_eq!(
            std::fs::read_to_string(repository.join(".yoi/tickets/broken/item.md")).unwrap(),
            "not a Ticket"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn workspace_http_backend_invoke_is_safe_inside_async_context() {
        let backend = WorkspaceHttpTicketBackend::new(Arc::new(
            crate::worker::TestWorkspaceHttpClient::new("workspace-a", "not-a-url"),
        ));

        let error = backend
            .invoke(TicketBackendOperation::DefaultIntakeReadyStateChangeBody {
                from: "open".to_string(),
            })
            .unwrap_err();

        assert!(
            matches!(error, TicketError::AuthorizationUnconfirmed(_)),
            "{error}"
        );
    }

    fn permit_ticket_authorization(listener: &TcpListener, operation: &str) {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut buffer = [0_u8; 8192];
        let len = stream.read(&mut buffer).unwrap();
        let request = String::from_utf8_lossy(&buffer[..len]);
        assert!(
            request.starts_with("POST /api/w/workspace-a/authorization/check HTTP/1.1"),
            "{request}"
        );
        assert!(
            request.contains(&format!("\"operation\":\"{operation}\"")),
            "{request}"
        );
        assert!(request.contains("\"workspace_id\":\"workspace-a\""));
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
    }

    #[test]
    fn workspace_http_backend_posts_ticket_event_subresource() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            permit_ticket_authorization(&listener, "ticket.event.add");
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 8192];
            let size = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..size]);
            assert!(
                request
                    .starts_with("POST /api/w/workspace-a/tickets/01TEST/thread-events HTTP/1.1")
            );
            assert!(!request.contains("\"operation\""));
            assert!(request.contains("\"kind\":\"comment\""));
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let client = Arc::new(crate::worker::TestWorkspaceHttpClient::new(
            "workspace-a",
            format!("http://{address}"),
        ));
        let backend = WorkspaceHttpTicketBackend::new(client);

        backend
            .add_event(
                TicketIdOrSlug::Id("01TEST".to_string()),
                NewTicketEvent::new(ticket::TicketEventKind::Comment, "REST comment"),
            )
            .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn workspace_http_backend_records_relation_with_authoritative_keys() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            permit_ticket_authorization(&listener, "ticket.relation.record");
            permit_ticket_authorization(&listener, "ticket.relation.record");
            for (expected_path, resource_key) in [
                ("GET /api/w/workspace-a/tickets/01SOURCE HTTP/1.1", "T-1"),
                ("GET /api/w/workspace-a/tickets/01TARGET HTTP/1.1", "T-2"),
            ] {
                permit_ticket_authorization(&listener, "ticket.read");
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0_u8; 8192];
                let len = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..len]);
                assert!(request.starts_with(expected_path));
                let body = serde_json::json!({"meta": {"resource_key": resource_key}}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(), body
                )
                .unwrap();
            }

            permit_ticket_authorization(&listener, "ticket.relation.record");
            permit_ticket_authorization(&listener, "ticket.relation.record");
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 8192];
            let len = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..len]);
            assert!(
                request.starts_with("POST /api/w/workspace-a/tickets/01SOURCE/relations HTTP/1.1")
            );
            let body = serde_json::to_string(&TicketRelation {
                ticket_id: "01SOURCE".to_string(),
                kind: TicketRelationKind::DependsOn,
                target: "01TARGET".to_string(),
                note: None,
                author: "worker-internal".to_string(),
                at: "2026-08-06T00:00:00Z".to_string(),
            })
            .unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        let backend = WorkspaceHttpTicketBackend::new(Arc::new(
            crate::worker::TestWorkspaceHttpClient::new("workspace-a", format!("http://{addr}")),
        ));

        let relation = backend
            .add_ticket_relation(
                TicketIdOrSlug::Id("01SOURCE".to_string()),
                NewTicketRelation {
                    kind: TicketRelationKind::DependsOn,
                    target: "01TARGET".to_string(),
                    note: None,
                    author: None,
                },
            )
            .unwrap();

        server.join().unwrap();
        assert_eq!(relation.ticket_id, "T-1");
        assert_eq!(relation.target, "T-2");
        assert_eq!(relation.author, "workspace");
    }

    #[test]
    fn workspace_http_backend_deletes_exact_ticket_relation() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            permit_ticket_authorization(&listener, "ticket.relation.remove");
            permit_ticket_authorization(&listener, "ticket.relation.remove");
            for (expected_path, resource_key) in [
                ("GET /api/w/workspace-a/tickets/01SOURCE HTTP/1.1", "T-1"),
                ("GET /api/w/workspace-a/tickets/01TARGET HTTP/1.1", "T-2"),
            ] {
                permit_ticket_authorization(&listener, "ticket.read");
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0_u8; 8192];
                let len = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..len]);
                assert!(request.starts_with(expected_path));
                let response_body = serde_json::json!({
                    "meta": {"resource_key": resource_key}
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    response_body.len(),
                    response_body
                )
                .unwrap();
            }

            permit_ticket_authorization(&listener, "ticket.relation.remove");
            permit_ticket_authorization(&listener, "ticket.relation.remove");
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 8192];
            let len = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..len]);
            assert!(
                request
                    .starts_with("DELETE /api/w/workspace-a/tickets/01SOURCE/relations HTTP/1.1")
            );
            assert!(request.contains("\"kind\":\"depends_on\""));
            assert!(request.contains("\"target\":\"01TARGET\""));
            let response_body = serde_json::to_string(&TicketRelation {
                ticket_id: "01SOURCE".to_string(),
                kind: TicketRelationKind::DependsOn,
                target: "01TARGET".to_string(),
                note: Some("obsolete".to_string()),
                author: "tester".to_string(),
                at: "2026-08-06T00:00:00Z".to_string(),
            })
            .unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .unwrap();
        });

        let backend = WorkspaceHttpTicketBackend::new(Arc::new(
            crate::worker::TestWorkspaceHttpClient::new("workspace-a", base_url),
        ));
        let removed = backend
            .remove_ticket_relation(
                TicketIdOrSlug::Id("01SOURCE".to_string()),
                TicketRelationKind::DependsOn,
                TicketIdOrSlug::Id("01TARGET".to_string()),
            )
            .unwrap();

        server.join().unwrap();
        assert_eq!(removed.ticket_id, "T-1");
        assert_eq!(removed.target, "T-2");
    }

    #[test]
    fn workspace_ticket_service_preserves_internal_identity_for_handoff() {
        let temp = tempfile::tempdir().unwrap();
        let sqlite =
            ticket::SqliteTicketBackend::open(temp.path().join("tickets.db"), "workspace-test")
                .unwrap();
        let created = sqlite.create(NewTicket::new("Ticket handoff")).unwrap();
        let mut ticket = sqlite.show(TicketIdOrSlug::Id(created.id.clone())).unwrap();
        ticket.meta.resource_key = Some("T-548".to_string());
        ticket.meta.workflow_state = TicketState::Open;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let response_body = serde_json::to_string(&ticket).unwrap();
        let server = thread::spawn(move || {
            permit_ticket_authorization(&listener, "ticket.read");
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 8192];
            let len = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..len]);
            assert!(request.starts_with("GET /api/w/workspace-a/tickets/T-548/record HTTP/1.1"));
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .unwrap();
        });

        let service = WorkspaceTicketService {
            access: TicketFeatureAccess::read_only(),
            backend: WorkspaceHttpTicketBackend::new(Arc::new(
                crate::worker::TestWorkspaceHttpClient::new("workspace-a", base_url),
            )),
        };
        let handoff = service.ticket_handoff("T-548").unwrap();

        server.join().unwrap();
        assert_eq!(handoff.id, created.id);
        assert_eq!(handoff.resource_key, "T-548");
        assert_eq!(handoff.workflow_state, TicketState::Open);
    }

    #[test]
    fn ticket_handoff_accepts_only_canonical_ticket_resource_keys() {
        assert!(is_canonical_ticket_resource_key("T-482"));
        for invalid in ["", "00001KZVNXFNK", "T-", "T-key", "O-482"] {
            assert!(!is_canonical_ticket_resource_key(invalid));
        }
    }

    // This suite keeps the real Feature/Tool/WIP/backend-dispatch code; only the
    // Host transport is replaced. Host grant/storage behavior is tested at Server.
    #[derive(Debug)]
    struct CreateAuthorizationClient {
        workspace: Option<&'static str>,
        allowed: bool,
        backend_status: u16,
        requests: Mutex<Vec<WorkspaceRequest>>,
    }

    impl WorkspaceClient for CreateAuthorizationClient {
        fn workspace_id(&self) -> Option<&str> {
            self.workspace
        }
        fn kind(&self) -> &str {
            "create-authorization-fixture"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<crate::worker::WorkspaceResponse, crate::worker::WorkspaceClientError> {
            let authorization = request.path.ends_with("/authorization/check");
            let permitted = self.allowed;
            if authorization {
                assert_eq!(request.method, WorkspaceRequestMethod::Post);
                let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                assert_eq!(
                    body,
                    json!({"operation":"ticket.create", "resource":{"kind":"workspace","workspace_id":"workspace"}})
                );
            } else {
                assert_eq!(request.path, "/api/w/workspace/tickets");
            }
            self.requests.lock().unwrap().push(request);
            if authorization && !permitted {
                return Ok(crate::worker::test_host_authorization_response(
                    403,
                    String::new(),
                ));
            }
            Ok(crate::worker::WorkspaceResponse {
                content_type: Some("application/json".into()),
                status: if authorization {
                    if permitted { 200 } else { 403 }
                } else {
                    self.backend_status
                },
                body: if authorization {
                    if permitted {
                        "{}".into()
                    } else {
                        authorization_support::denial_body("Ticket permission revoked")
                    }
                } else if self.backend_status != 200 {
                    authorization_support::denial_body("backend create denied")
                } else {
                    serde_json::to_string(&TicketRef {
                        id: "created-1".into(),
                        resource_key: Some("T-1".into()),
                        slug: "created".into(),
                        status: ticket::TicketStatus::Open,
                    })
                    .unwrap()
                },
            })
        }
    }

    #[tokio::test]
    async fn create_authorization_guards_tool_wip_installed_service_and_backend_without_local_root()
    {
        for (allowed, backend_status) in [(false, 200), (true, 200), (true, 403)] {
            for surface in ["tool", "wip", "service", "backend"] {
                let client = Arc::new(CreateAuthorizationClient {
                    workspace: Some("workspace"),
                    allowed,
                    backend_status,
                    requests: Default::default(),
                });
                let result = match surface {
                    "backend" => WorkspaceHttpTicketBackend::new(client.clone())
                        .create(NewTicket::new("Create"))
                        .map(|_| ())
                        .map_err(|error| error.to_string()),
                    "service" => {
                        let report = FeatureRegistryBuilder::new()
                            .with_module(ticket_tools_feature(
                                client.clone(),
                                TicketFeatureAccess::workspace_authoring(),
                            ))
                            .install_into_pending(
                                &mut Vec::new(),
                                &mut HookRegistryBuilder::default(),
                            );
                        assert!(!report.has_errors(), "{}", report.error_message());
                        let service = report
                            .services
                            .service::<dyn TicketService>(&ServiceId::builtin(TICKET_SERVICE_ID))
                            .unwrap();
                        service
                            .create(NewTicket::new("Create"))
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    }
                    "tool" => {
                        let tools = enabled_ticket_definitions(
                            client.clone(),
                            TicketFeatureAccess::workspace_authoring(),
                        );
                        let (_, tool) = tools
                            .into_iter()
                            .find(|definition| definition().0.name == "TicketCreate")
                            .unwrap()();
                        tool.execute(r#"{"title":"Create"}"#, ToolExecutionContext::direct())
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    }
                    _ => {
                        let tools = native_ticket_tools(
                            client.clone(),
                            TicketFeatureAccess::workspace_authoring(),
                        )
                        .unwrap();
                        let handler = TicketCollectionWipHandler {
                            tools: operation_map(tools),
                            collection_route: "/tickets".into(),
                            merge_request_route: "/merge-requests".into(),
                            observations: Arc::new(Mutex::new(TicketObservationState::default())),
                        };
                        handler
                            .call(
                                "create",
                                &BTreeMap::from([(
                                    "content".into(),
                                    json_to_wip(&json!({"title":"Create"})).unwrap(),
                                )]),
                                WipCallContext {
                                    result_namespaces: Default::default(),
                                    execution: ToolExecutionContext::direct(),
                                    security_context: "test".into(),
                                },
                            )
                            .await
                            .map(|_| ())
                            .map_err(|error| match error {
                                WipOperationError::Protocol(ProtocolError {
                                    code: ProtocolErrorCode::PermissionDenied,
                                    message,
                                    ..
                                }) => message,
                                WipOperationError::OutcomeUnknownWithFailure {
                                    message, ..
                                } if allowed && backend_status == 403 => message,
                                _ => panic!("a pre-dispatch typed denial is not outcome-unknown"),
                            })
                    }
                };
                assert_eq!(
                    result.is_ok(),
                    allowed && backend_status == 200,
                    "{surface}: {result:?}"
                );
                if allowed && backend_status == 403 {
                    let error = result.unwrap_err();
                    assert!(error.contains("HTTP status 403"), "{surface}: {error}");
                    assert!(
                        !error.contains("backend create denied"),
                        "{surface}: {error}"
                    );
                }
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests.len(), 1 + usize::from(allowed), "{surface}");
                assert!(requests[0].path.ends_with("/authorization/check"));
                assert_eq!(
                    requests
                        .iter()
                        .filter(|request| request.path.ends_with("/tickets"))
                        .count(),
                    usize::from(allowed)
                );
            }
        }
    }

    #[test]
    fn direct_ticket_install_registers_tools_and_services_without_activation_or_data_access() {
        assert!(!manifest::FeatureConfig::default().ticket.enabled);
        for allowed in [false, true] {
            let client = Arc::new(CreateAuthorizationClient {
                workspace: Some("workspace"),
                allowed,
                backend_status: 200,
                requests: Default::default(),
            });
            let mut tools = Vec::new();
            let report = FeatureRegistryBuilder::new()
                .with_module(ticket_tools_feature(
                    client.clone(),
                    TicketFeatureAccess::workspace_authoring(),
                ))
                .install_into_pending(&mut tools, &mut HookRegistryBuilder::default());
            assert!(!report.has_errors(), "{}", report.error_message());
            assert!(tools.iter().any(|tool| tool().0.name == "TicketCreate"));
            assert!(!report.installed_instruction_contributions().is_empty());
            assert!(!report.services.providers().is_empty());
            assert!(client.requests.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn restored_ticket_keeps_tools_and_services_but_rejects_revoked_operation() {
        let client = Arc::new(CreateAuthorizationClient {
            workspace: Some("workspace"),
            allowed: false,
            backend_status: 200,
            requests: Default::default(),
        });
        let mut tools = Vec::new();
        let report = FeatureRegistryBuilder::new()
            .with_module(ticket_tools_feature(
                client.clone(),
                TicketFeatureAccess::workspace_authoring(),
            ))
            .with_installation(crate::feature::FeatureInstallation::Restore)
            .install_into_pending(&mut tools, &mut HookRegistryBuilder::default());
        assert!(!report.has_errors(), "{}", report.error_message());
        assert!(tools.iter().any(|tool| tool().0.name == "TicketCreate"));
        assert!(!report.installed_instruction_contributions().is_empty());
        assert!(client.requests.lock().unwrap().is_empty());
        let service = report
            .services
            .service::<dyn TicketService>(&ServiceId::builtin(TICKET_SERVICE_ID))
            .unwrap();
        let error = service
            .create(NewTicket::new("Revoked operation"))
            .unwrap_err();
        assert!(
            error.to_string().contains("host_authorization_denied"),
            "{error}"
        );
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1, "denial must precede the backend effect");
        assert!(requests[0].path.ends_with("/authorization/check"));
        let body: Value = serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["operation"], "ticket.create");
    }

    #[test]
    fn installed_ticket_service_readonly_profile_cannot_create_with_host_permission() {
        let client = Arc::new(CreateAuthorizationClient {
            workspace: Some("workspace"),
            allowed: true,
            backend_status: 200,
            requests: Default::default(),
        });
        let mut tools = Vec::new();
        let report = FeatureRegistryBuilder::new()
            .with_module(ticket_tools_feature(
                client.clone(),
                TicketFeatureAccess::read_only(),
            ))
            .install_into_pending(&mut tools, &mut HookRegistryBuilder::default());
        assert!(!report.has_errors(), "{}", report.error_message());
        assert!(!tools.iter().any(|tool| tool().0.name == "TicketCreate"));
        let service = report
            .services
            .service::<dyn TicketService>(&ServiceId::builtin(TICKET_SERVICE_ID))
            .unwrap();
        assert!(
            service
                .create(NewTicket::new("No profile bypass"))
                .unwrap_err()
                .to_string()
                .contains("Profile authoring policy")
        );
        assert!(
            client.requests.lock().unwrap().is_empty(),
            "no activation, authorization or create effect"
        );
    }

    #[test]
    fn legacy_handoff_only_service_does_not_gain_creation() {
        struct LegacyService;
        impl TicketService for LegacyService {
            fn ticket_handoff(&self, _: &str) -> Result<TicketHandoff, TicketError> {
                unreachable!("creation must not call handoff")
            }
        }
        assert!(
            LegacyService
                .create(NewTicket::new("No implicit creation"))
                .unwrap_err()
                .to_string()
                .contains("unavailable")
        );
    }

    #[test]
    fn create_without_workspace_identity_fails_before_transport_and_backend_denial_is_preserved() {
        for (workspace, allowed, backend_status, expected_calls) in
            [(None, true, 200, 0), (Some("workspace"), true, 403, 2)]
        {
            let client = Arc::new(CreateAuthorizationClient {
                workspace,
                allowed,
                backend_status,
                requests: Default::default(),
            });
            let result =
                WorkspaceHttpTicketBackend::new(client.clone()).create(NewTicket::new("Create"));
            assert!(result.is_err());
            assert_eq!(client.requests.lock().unwrap().len(), expected_calls);
        }
    }

    #[test]
    fn workspace_http_backend_executes_ticket_create_operation() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut authorization, _) = listener.accept().unwrap();
            authorization
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut buffer = [0_u8; 8192];
            let len = authorization.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..len]);
            assert!(request.starts_with("POST /api/w/workspace-a/authorization/check HTTP/1.1"));
            assert!(request.contains("\"operation\":\"ticket.create\""));
            assert!(request.contains("\"workspace_id\":\"workspace-a\""));
            write!(authorization, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
            drop(authorization);
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 8192];
            let len = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..len]);
            assert!(request.starts_with("POST /api/w/workspace-a/tickets HTTP/1.1"));
            assert!(!request.contains("\"operation\""));
            assert!(request.contains("\"title\":\"HTTP ticket\""));
            let response_body = serde_json::to_string(&TicketRef {
                id: "01TEST".to_string(),
                resource_key: None,
                slug: "http-ticket".to_string(),
                status: ticket::TicketStatus::Open,
            })
            .unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            )
            .unwrap();
        });

        let backend = WorkspaceHttpTicketBackend::new(Arc::new(
            crate::worker::TestWorkspaceHttpClient::new("workspace-a", base_url),
        ));
        let created = backend.create(NewTicket::new("HTTP ticket")).unwrap();

        server.join().unwrap();
        assert_eq!(created.id, "01TEST");
        assert_eq!(created.slug, "http-ticket");
    }
    /// Connection suite: real Feature/Task/Tool/WIP/service/backend adapters and
    /// WorkspaceClient authorization transport; only the remote Host is replaced.
    /// The fixture evaluates exact shared permission containment and persists allowed
    /// creates in an isolated SQLite backend. Signed source/grant validation belongs
    /// to the Server suite, not to this in-process Host fixture.
    #[derive(Debug)]
    struct ScopedTicketHost {
        permissions: Mutex<Vec<server_api::authorization::ScopedPermission>>,
        requests: Mutex<Vec<WorkspaceRequest>>,
        store: ticket::SqliteTicketBackend,
        _root: tempfile::TempDir,
    }

    impl ScopedTicketHost {
        fn new(permissions: Vec<server_api::authorization::ScopedPermission>) -> Arc<Self> {
            let root = tempfile::tempdir().unwrap();
            Arc::new(Self {
                store: ticket::SqliteTicketBackend::open(
                    root.path().join("tickets.db"),
                    "workspace",
                )
                .unwrap(),
                _root: root,
                permissions: Mutex::new(permissions),
                requests: Mutex::new(Vec::new()),
            })
        }
        fn downstream_count(&self) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| !request.path.ends_with("/authorization/check"))
                .count()
        }
    }

    fn ticket_permission(
        operation: &str,
        workspace_id: &str,
    ) -> server_api::authorization::ScopedPermission {
        server_api::authorization::ScopedPermission {
            operation: operation.into(),
            resource: server_api::authorization::PermissionResource::Workspace {
                workspace_id: workspace_id.into(),
            },
        }
    }

    impl WorkspaceClient for ScopedTicketHost {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace")
        }
        fn kind(&self) -> &str {
            "scoped-ticket-host-fixture"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<crate::worker::WorkspaceResponse, crate::worker::WorkspaceClientError> {
            self.requests.lock().unwrap().push(request.clone());
            if request.path.ends_with("/authorization/check") {
                let needed: server_api::authorization::OperationAuthorizationRequest =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                needed.validate().unwrap();
                let needed = server_api::authorization::ScopedPermission {
                    operation: needed.operation,
                    resource: needed.resource,
                };
                let scope = self
                    .permissions
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|permission| permission.covers(&needed))
                    .map(|permission| permission.resource.clone());
                return Ok(crate::worker::test_host_authorization_response(
                    if scope.is_some() { 200 } else { 403 },
                    json!({"scope":scope}).to_string(),
                ));
            }
            assert_eq!(
                request.path, "/api/w/workspace/tickets",
                "unexpected protected downstream request"
            );
            assert_eq!(request.method, WorkspaceRequestMethod::Post);
            let created = self
                .store
                .create(serde_json::from_str(request.body.as_deref().unwrap()).unwrap())
                .unwrap();
            Ok(crate::worker::WorkspaceResponse {
                content_type: Some("application/json".into()),
                status: 200,
                body: serde_json::to_string(&created).unwrap(),
            })
        }
    }

    #[tokio::test]
    async fn task_and_ticket_install_with_create_only_then_deny_revoked_and_out_of_scope_without_downstream()
     {
        for surface in ["tool", "wip", "service", "backend"] {
            let client =
                ScopedTicketHost::new(vec![ticket_permission("ticket.create", "workspace")]);
            let mut tools = Vec::new();
            let report = FeatureRegistryBuilder::new()
                .with_module(super::super::task::task_tools_feature())
                .with_module(ticket_tools_feature(
                    client.clone(),
                    TicketFeatureAccess::workspace_authoring(),
                ))
                .install_into_pending(&mut tools, &mut HookRegistryBuilder::default());
            assert!(!report.has_errors(), "{}", report.error_message());
            assert!(
                client.requests.lock().unwrap().is_empty(),
                "registration has no protected access"
            );
            let (_, task) = tools
                .iter()
                .find(|definition| definition().0.name == "TaskCreate")
                .unwrap()();
            task.execute(
                r#"{"subject":"local", "description":"session only"}"#,
                ToolExecutionContext::direct(),
            )
            .await
            .unwrap();
            assert!(
                client.requests.lock().unwrap().is_empty(),
                "local task needs no Host grant"
            );
            let service = report
                .services
                .service::<dyn TicketService>(&ServiceId::builtin(TICKET_SERVICE_ID))
                .unwrap();
            // The same bound adapters survive policy replacement; they must not cache success.
            for phase in ["allowed", "revoked", "out_of_scope", "legacy_feature_only"] {
                if phase != "allowed" {
                    *client.permissions.lock().unwrap() = match phase {
                        "out_of_scope" => {
                            vec![ticket_permission("ticket.create", "another-workspace")]
                        }
                        "legacy_feature_only" => {
                            vec![server_api::authorization::ScopedPermission {
                                operation: "ticket".into(),
                                resource: server_api::authorization::PermissionResource::Feature,
                            }]
                        }
                        _ => Vec::new(),
                    };
                }
                let before = client.downstream_count();
                let result = match surface {
                    "tool" => {
                        let (_, tool) = tools
                            .iter()
                            .find(|definition| definition().0.name == "TicketCreate")
                            .unwrap()();
                        tool.execute(
                            r#"{"title":"Authorized create"}"#,
                            ToolExecutionContext::direct(),
                        )
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                    }
                    "wip" => {
                        let handler = TicketCollectionWipHandler {
                            tools: operation_map(
                                native_ticket_tools(
                                    client.clone(),
                                    TicketFeatureAccess::workspace_authoring(),
                                )
                                .unwrap(),
                            ),
                            collection_route: "/tickets".into(),
                            merge_request_route: "/merge-requests".into(),
                            observations: Arc::new(Mutex::new(TicketObservationState::default())),
                        };
                        handler
                            .call(
                                "create",
                                &BTreeMap::from([(
                                    "content".into(),
                                    json_to_wip(&json!({"title":"Authorized create"})).unwrap(),
                                )]),
                                WipCallContext {
                                    result_namespaces: Default::default(),
                                    execution: ToolExecutionContext::direct(),
                                    security_context: "test".into(),
                                },
                            )
                            .await
                            .map(|_| ())
                            .map_err(|error| match error {
                                WipOperationError::Protocol(ProtocolError {
                                    code: ProtocolErrorCode::PermissionDenied,
                                    message,
                                    ..
                                }) => message,
                                _ => {
                                    panic!("definitive authorization denial is not outcome-unknown")
                                }
                            })
                    }
                    "service" => service
                        .create(NewTicket::new("Authorized create"))
                        .map(|_| ())
                        .map_err(|e| e.to_string()),
                    _ => WorkspaceHttpTicketBackend::new(client.clone())
                        .create(NewTicket::new("Authorized create"))
                        .map(|_| ())
                        .map_err(|e| e.to_string()),
                };
                assert_eq!(
                    result.is_ok(),
                    phase == "allowed",
                    "{surface}/{phase}: {result:?}"
                );
                assert_eq!(
                    client.downstream_count() - before,
                    usize::from(phase == "allowed"),
                    "{surface}/{phase}"
                );
                assert_eq!(
                    client.store.list(TicketListQuery::all()).unwrap().len(),
                    1,
                    "only the allowed call persisted a Ticket"
                );
            }
        }
    }

    #[test]
    fn all_backend_operations_deny_before_any_protected_request() {
        let id = TicketIdOrSlug::from("T-739");
        let mut case = decision_input();
        case.as_object_mut().unwrap().remove("ticket");
        let mut operations = vec![
            (
                "ticket.tag.list",
                TicketBackendOperation::ListWorkspaceTags {
                    request: ticket::TagListRequest {
                        after: None,
                        limit: None,
                    },
                },
            ),
            (
                "ticket.tags.set",
                TicketBackendOperation::SetTicketTags {
                    id: id.clone(),
                    request: ticket::TicketTagSetRequest {
                        operation_key: "set".into(),
                        expected_tag_ids: vec![],
                        tag_ids: vec![],
                    },
                },
            ),
            (
                "ticket.intake.default_body",
                TicketBackendOperation::DefaultIntakeReadyStateChangeBody {
                    from: "open".into(),
                },
            ),
            (
                "ticket.list",
                TicketBackendOperation::List {
                    filter: TicketListQuery::all(),
                },
            ),
            (
                "ticket.read",
                TicketBackendOperation::Show { id: id.clone() },
            ),
            (
                "ticket.create",
                TicketBackendOperation::Create {
                    input: NewTicket::new("Denied"),
                },
            ),
            (
                "ticket.edit_item",
                TicketBackendOperation::EditItem {
                    id: id.clone(),
                    edit: ticket::TicketItemEdit {
                        title: Some("Denied".into()),
                        ..Default::default()
                    },
                },
            ),
            (
                "ticket.edit_post",
                TicketBackendOperation::EditPost {
                    id: id.clone(),
                    edit: ticket::TicketPostEdit {
                        event_ref: "post".into(),
                        expected_body: "old".into(),
                        body: "new".into(),
                        author: "not-authority".into(),
                    },
                },
            ),
            (
                "ticket.dependency.check",
                TicketBackendOperation::DependencyCheck { id: id.clone() },
            ),
            (
                "ticket.event.add",
                TicketBackendOperation::AddEvent {
                    id: id.clone(),
                    event: NewTicketEvent::new(ticket::TicketEventKind::Comment, "Denied"),
                },
            ),
            (
                "ticket.intake_summary.add",
                TicketBackendOperation::AddIntakeSummary {
                    id: id.clone(),
                    summary: TicketIntakeSummary::new("Denied"),
                },
            ),
            (
                "ticket.case.update",
                TicketBackendOperation::UpdateCase {
                    ticket: "T-739".into(),
                    request: serde_json::from_value(case).unwrap(),
                },
            ),
            (
                "ticket.relation.record",
                TicketBackendOperation::AddTicketRelation {
                    id: id.clone(),
                    relation: NewTicketRelation {
                        kind: TicketRelationKind::Related,
                        target: "T-740".into(),
                        note: None,
                        author: None,
                    },
                },
            ),
            (
                "ticket.relation.remove",
                TicketBackendOperation::RemoveTicketRelation {
                    id: id.clone(),
                    kind: TicketRelationKind::Related,
                    target: TicketIdOrSlug::from("T-740"),
                },
            ),
            (
                "ticket.relation.query",
                TicketBackendOperation::QueryTicketRelations {
                    ticket: None,
                    kind: None,
                },
            ),
            (
                "ticket.relation.read",
                TicketBackendOperation::RelationView { id: id.clone() },
            ),
            ("ticket.doctor", TicketBackendOperation::Doctor),
        ];
        for (name, action) in [
            (
                "ticket.tag.create",
                ticket::WorkspaceTagAction::Create { name: "tag".into() },
            ),
            (
                "ticket.tag.rename",
                ticket::WorkspaceTagAction::Rename {
                    tag_id: "tag".into(),
                    expected_last_operation_key: "old".into(),
                    name: "new".into(),
                },
            ),
            (
                "ticket.tag.delete",
                ticket::WorkspaceTagAction::Delete {
                    tag_id: "tag".into(),
                    expected_last_operation_key: "old".into(),
                },
            ),
        ] {
            operations.push((
                name,
                TicketBackendOperation::MutateWorkspaceTag {
                    request: ticket::WorkspaceTagMutation {
                        operation_key: "tag-op".into(),
                        action,
                    },
                },
            ));
        }
        for (name, operation) in operations {
            let client = ScopedTicketHost::new(vec![]);
            let error = WorkspaceHttpTicketBackend::new(client.clone())
                .invoke(operation)
                .unwrap_err();
            assert!(
                error.to_string().contains("host_authorization_denied"),
                "{name}: {error}"
            );
            assert_eq!(client.downstream_count(), 0, "{name}");
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1, "{name}");
            let check: Value = serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
            assert_eq!(check["operation"], name);
            let collection = matches!(
                name,
                "ticket.tag.list"
                    | "ticket.intake.default_body"
                    | "ticket.list"
                    | "ticket.create"
                    | "ticket.relation.query"
                    | "ticket.doctor"
                    | "ticket.tag.create"
                    | "ticket.tag.rename"
                    | "ticket.tag.delete"
            );
            assert_eq!(
                check["resource"],
                if collection {
                    json!({"kind":"workspace", "workspace_id":"workspace"})
                } else {
                    json!({"kind":"ticket", "workspace_id":"workspace", "ticket_id":"T-739"})
                }
            );
        }
    }

    #[tokio::test]
    async fn ticket_read_tools_native_wip_and_handoff_service_deny_before_read() {
        for kind in [
            WorkspaceTicketReadKind::Query,
            WorkspaceTicketReadKind::Show,
        ] {
            let client = ScopedTicketHost::new(vec![]);
            let (_, tool) = workspace_ticket_read_definition(client.clone(), kind)();
            let input = match kind {
                WorkspaceTicketReadKind::Query => "{}",
                WorkspaceTicketReadKind::Show => r#"{"id":"T-739"}"#,
            };
            assert!(
                tool.execute(input, ToolExecutionContext::direct())
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("host_authorization_denied")
            );
            assert_eq!(client.downstream_count(), 0);
        }
        let client = ScopedTicketHost::new(vec![]);
        let service = WorkspaceTicketService {
            backend: WorkspaceHttpTicketBackend::new(client.clone()),
            access: TicketFeatureAccess::read_only(),
        };
        assert!(
            service
                .ticket_handoff("T-739")
                .unwrap_err()
                .to_string()
                .contains("host_authorization_denied")
        );
        assert_eq!(client.downstream_count(), 0);
        let handler = TicketItemWipHandler {
            tools: operation_map(
                native_ticket_tools(client.clone(), TicketFeatureAccess::read_only()).unwrap(),
            ),
            ticket_reference: "T-739".into(),
            collection_route: "/tickets".into(),
            merge_request_route: "/merge-requests".into(),
            observations: Arc::new(Mutex::new(TicketObservationState::default())),
        };
        let error = handler
            .call(
                "read",
                &BTreeMap::new(),
                WipCallContext {
                    result_namespaces: Default::default(),
                    execution: ToolExecutionContext::direct(),
                    security_context: "test".into(),
                },
            )
            .await
            .err()
            .expect("native read must reject before accessing Ticket data");
        assert!(matches!(
            error,
            WipOperationError::Protocol(ProtocolError {
                code: ProtocolErrorCode::PermissionDenied,
                ..
            })
        ));
        assert_eq!(client.downstream_count(), 0);
    }
    #[test]
    fn ticket_specific_grants_do_not_cross_tickets_or_allow_relationship_target_access() {
        let mut wrong_ticket = ticket_permission("ticket.read", "workspace");
        wrong_ticket.resource = server_api::authorization::PermissionResource::Ticket {
            workspace_id: "workspace".into(),
            ticket_id: "T-740".into(),
        };
        for permission in [ticket_permission("ticket.read", "workspace"), wrong_ticket] {
            let client = ScopedTicketHost::new(vec![permission]);
            assert!(
                WorkspaceHttpTicketBackend::new(client.clone())
                    .show(TicketIdOrSlug::from("T-739"))
                    .unwrap_err()
                    .to_string()
                    .contains("host_authorization_denied")
            );
            assert_eq!(client.downstream_count(), 0);
        }
        let mut source_grant = ticket_permission("ticket.relation.record", "workspace");
        source_grant.resource = server_api::authorization::PermissionResource::Ticket {
            workspace_id: "workspace".into(),
            ticket_id: "T-739".into(),
        };
        let client = ScopedTicketHost::new(vec![source_grant]);
        assert!(
            WorkspaceHttpTicketBackend::new(client.clone())
                .add_ticket_relation(
                    TicketIdOrSlug::from("T-739"),
                    NewTicketRelation {
                        kind: TicketRelationKind::Related,
                        target: "T-740".into(),
                        note: None,
                        author: None
                    }
                )
                .unwrap_err()
                .to_string()
                .contains("host_authorization_denied")
        );
        assert_eq!(
            client.downstream_count(),
            0,
            "deny target before reading either record"
        );
        let requests = client.requests.lock().unwrap();
        let targets: Vec<Value> = requests
            .iter()
            .map(|request| {
                serde_json::from_str::<Value>(request.body.as_deref().unwrap()).unwrap()["resource"]
                    ["ticket_id"]
                    .clone()
            })
            .collect();
        assert_eq!(targets, vec![json!("T-739"), json!("T-740")]);
    }

    #[derive(Debug)]
    struct MidCallRevocationHost {
        case: bool,
        provider_requests: Mutex<Vec<WorkspaceRequest>>,
        record: Value,
    }
    impl WorkspaceClient for MidCallRevocationHost {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace")
        }
        fn kind(&self) -> &str {
            "mid-call-revocation-fixture"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<crate::worker::WorkspaceResponse, crate::worker::WorkspaceClientError> {
            if request.path.ends_with("/authorization/check") {
                let check: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                assert_eq!(check["resource"]["kind"], "ticket");
                let operation = check["operation"].as_str().unwrap();
                let requests = self.provider_requests.lock().unwrap();
                let revoked = if self.case {
                    requests.iter().any(|r| r.path.ends_with("/case")) && operation == "ticket.read"
                } else {
                    requests.len() >= 2 && operation == "ticket.relation.record"
                };
                return Ok(crate::worker::test_host_authorization_response(
                    if revoked { 403 } else { 200 },
                    "{}".into(),
                ));
            }
            let body = if self.case && request.path.ends_with("/case") {
                assert_eq!(request.method, WorkspaceRequestMethod::Post);
                case_response(&request, &self.record["meta"]).to_string()
            } else {
                assert_eq!(request.method, WorkspaceRequestMethod::Get);
                json!({"resource_key":"T-739"}).to_string()
            };
            self.provider_requests.lock().unwrap().push(request);
            Ok(crate::worker::WorkspaceResponse {
                content_type: Some("application/json".into()),
                status: 200,
                body,
            })
        }
    }

    #[test]
    fn permission_revoked_during_operation_prevents_next_access_without_disguising_prior_effect() {
        for case in [false, true] {
            let client = Arc::new(MidCallRevocationHost {
                case,
                provider_requests: Default::default(),
                record: serde_json::from_str(
                    &decision_client(200, TicketState::Closed).response.body,
                )
                .unwrap(),
            });
            let backend = WorkspaceHttpTicketBackend::new(client.clone());
            let error = if case {
                let mut request = decision_input();
                request.as_object_mut().unwrap().remove("ticket");
                backend
                    .update_case("T-739", serde_json::from_value(request).unwrap())
                    .unwrap_err()
            } else {
                backend
                    .add_ticket_relation(
                        TicketIdOrSlug::from("T-739"),
                        NewTicketRelation {
                            kind: TicketRelationKind::Related,
                            target: "T-740".into(),
                            note: None,
                            author: None,
                        },
                    )
                    .unwrap_err()
            };
            assert!(
                error.to_string().contains("host_authorization_denied"),
                "{error}"
            );
            let requests = client.provider_requests.lock().unwrap();
            if case {
                assert_eq!(
                    requests.len(),
                    1,
                    "no prefetch or post-write record read after denial"
                );
                assert!(requests[0].path.ends_with("/T-739/case"));
                assert!(matches!(error, TicketError::CaseAccepted { .. }));
            } else {
                assert_eq!(
                    requests.len(),
                    2,
                    "two permitted reads, no relationship effect after revocation"
                );
                assert!(
                    requests
                        .iter()
                        .all(|request| request.method == WorkspaceRequestMethod::Get)
                );
            }
        }
    }
}
