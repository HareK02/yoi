//! Shared typed commands, below the independent Tool and native input contracts.
//!
//! Native validation produces normalized command fields, not a Tool invocation. Both adapters
//! enter the same authorization and Workspace request boundary; neither adapter retries dispatch.

use super::*;
mod failure;
mod review;
pub(super) use failure::Failure;

#[derive(Debug, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(super) enum Command {
    Query {
        #[serde(flatten)]
        query: server_api::MergeRequestListQuery,
    },
    Read {
        merge_request_id: String,
        view: Option<MergeRequestReadView>,
        after: Option<u64>,
        limit: Option<usize>,
    },
    WorkerSet {
        merge_request_id: String,
        #[serde(flatten)]
        request: server_api::SetMergeRequestWorkerRequest,
    },
    Complete {
        merge_request_id: String,
        #[serde(flatten)]
        request: server_api::CompleteMergeRequestRequest,
    },
    Comment {
        merge_request_id: String,
        operation_id: String,
        expected_owner_operation_id: String,
        body: String,
    },
    Open {
        ticket: String,
        repository_key: String,
        selector_from: String,
        selector_to: String,
        #[serde(default)]
        summary: String,
    },
    Review {
        decision: ReviewDecisionInput,
        #[serde(default)]
        body: String,
        #[serde(default)]
        findings: Vec<ReviewFindingInput>,
    },
}

impl Command {
    /// Tool-mode parsing remains governed by its own DTOs and schemars declarations.
    pub(super) fn from_tool(kind: Kind, input: &str) -> Result<Self, ToolError> {
        Ok(match kind {
            Kind::Query => Self::Query {
                query: parse(input)?,
            },
            Kind::Show => {
                let v: ShowMergeRequestInput = parse(input)?;
                Self::Read {
                    merge_request_id: v.merge_request_id,
                    view: v.view,
                    after: v.after,
                    limit: v.limit,
                }
            }
            Kind::WorkerSet => {
                let v: SetMergeRequestWorkerInput = parse(input)?;
                Self::WorkerSet {
                    merge_request_id: v.merge_request_id,
                    request: v.request,
                }
            }
            Kind::Complete => {
                let v: CompleteMergeRequestInput = parse(input)?;
                Self::Complete {
                    merge_request_id: v.merge_request_id,
                    request: v.request,
                }
            }
            Kind::Comment => {
                let v: CommentMergeRequestInput = parse(input)?;
                Self::Comment {
                    merge_request_id: v.merge_request_id,
                    operation_id: v.operation_id,
                    expected_owner_operation_id: v.expected_owner_operation_id,
                    body: v.body,
                }
            }
            Kind::Open => {
                let v: OpenMergeRequestInput = parse(input)?;
                Self::Open {
                    ticket: v.ticket,
                    repository_key: v.repository_key,
                    selector_from: v.selector_from,
                    selector_to: v.selector_to,
                    summary: v.summary,
                }
            }
            Kind::Review => {
                let v: ReviewMergeRequestInput = parse(input)?;
                Self::Review {
                    decision: v.decision,
                    body: v.body,
                    findings: v.findings,
                }
            }
        })
    }

    pub(super) fn kind(&self) -> Kind {
        match self {
            Self::Query { .. } => Kind::Query,
            Self::Read { .. } => Kind::Show,
            Self::WorkerSet { .. } => Kind::WorkerSet,
            Self::Comment { .. } => Kind::Comment,
            Self::Complete { .. } => Kind::Complete,
            Self::Open { .. } => Kind::Open,
            Self::Review { .. } => Kind::Review,
        }
    }
}

/// Ordinary Tool output serializes the shared domain value only at this presentation boundary.
pub(super) fn execute(
    client: Arc<dyn WorkspaceClient>,
    command: Command,
) -> Result<ToolOutput, ToolError> {
    let kind = command.kind();
    let value = execute_value(client, command).map_err(Failure::into_tool)?;
    Ok(ToolOutput {
        summary: kind.name().into(),
        content: Some(value.to_string()),
        attachments: vec![],
    })
}

/// The single domain dispatch boundary. Decode the documented Workspace JSON response once;
/// native consumers never recover domain references by reparsing a formatted ToolOutput.
/// Backend authorization precedes every data request.
pub(super) fn execute_value(
    client: Arc<dyn WorkspaceClient>,
    command: Command,
) -> Result<Value, Failure> {
    let kind = command.kind();
    let executor = Executor { client };
    let ws = executor
        .client
        .workspace_id()
        .ok_or(Failure::BeforeDispatch {
            denied: false,
            message: "Merge Request operations require Workspace identity",
        })?;
    match command {
        Command::Query { query } => executor.query_merge_requests(ws, query),
        Command::Read {
            merge_request_id,
            view,
            after,
            limit,
        } => {
            nonempty_named("merge_request_id", &merge_request_id)?;
            if limit.is_some_and(|limit| !(1..=200).contains(&limit)) {
                return Err(
                    ToolError::InvalidArgument("limit must be between 1 and 200".into()).into(),
                );
            }
            let view = view.unwrap_or_else(|| {
                if after.is_some() || limit.is_some() {
                    MergeRequestReadView::Detail
                } else {
                    MergeRequestReadView::Summary
                }
            });
            if matches!(view, MergeRequestReadView::Summary) && (after.is_some() || limit.is_some())
            {
                return Err(
                    ToolError::InvalidArgument("after/limit require view=detail".into()).into(),
                );
            }
            executor.show_merge_request(ws, &merge_request_id, view, after, limit)
        }
        Command::WorkerSet {
            merge_request_id,
            request,
        } => {
            nonempty_named("merge_request_id", &merge_request_id)?;
            nonempty_named("operation_id", &request.operation_id)?;
            if let Some(expected) = &request.expected_operation_id {
                nonempty_named("expected_operation_id", expected)?;
            }
            if let Some(worker) = &request.worker {
                nonempty_named("runtime_id", &worker.runtime_id)?;
                nonempty_named("worker_id", &worker.worker_id)?;
            }
            executor.authorize(
                "merge_request.assign",
                PermissionResource::MergeRequest {
                    workspace_id: ws.into(),
                    merge_request_id: merge_request_id.clone(),
                },
            )?;
            executor.send::<server_api::MergeRequestWorkerAssignedEvent>(
                kind,
                WorkspaceRequest::json(
                    WorkspaceRequestMethod::Put,
                    format!(
                        "/api/w/{ws}/merge-requests/{}/worker",
                        encode_path_segment(&merge_request_id)
                    ),
                    json!(request).to_string(),
                ),
                |event| {
                    event.operation_id == request.operation_id
                        && event.previous_operation_id == request.expected_operation_id
                        && event.worker == request.worker
                },
            )
        }
        Command::Complete {
            merge_request_id,
            request,
        } => {
            nonempty_named("merge_request_id", &merge_request_id)?;
            for (name, value) in [
                ("operation_id", &request.operation_id),
                (
                    "expected_owner_operation_id",
                    &request.expected_owner_operation_id,
                ),
                ("approval_event_id", &request.approval_event_id),
                ("expected_source_ref", &request.expected_source_ref),
            ] {
                nonempty_named(name, value)?;
            }
            executor.authorize(
                "merge_request.complete",
                PermissionResource::MergeRequest {
                    workspace_id: ws.into(),
                    merge_request_id: merge_request_id.clone(),
                },
            )?;
            executor.send::<server_api::MergeEvent>(
                kind,
                WorkspaceRequest::json(
                    WorkspaceRequestMethod::Post,
                    format!(
                        "/api/w/{ws}/merge-requests/{}/complete",
                        encode_path_segment(&merge_request_id)
                    ),
                    json!(request).to_string(),
                ),
                |event| {
                    // The public receipt does not contain the server's owner fence.
                    event.operation_id == request.operation_id
                        && event.approval_event_id == request.approval_event_id
                        && event.approved_source_ref == request.expected_source_ref
                },
            )
        }
        Command::Comment {
            merge_request_id,
            operation_id,
            expected_owner_operation_id,
            body,
        } => {
            nonempty_named("merge_request_id", &merge_request_id)?;
            nonempty_named("operation_id", &operation_id)?;
            nonempty_named("expected_owner_operation_id", &expected_owner_operation_id)?;
            if body.trim().is_empty() {
                return Err(ToolError::InvalidArgument("body must be nonempty".into()).into());
            }
            executor.authorize(
                "merge_request.comment",
                PermissionResource::MergeRequest {
                    workspace_id: ws.into(),
                    merge_request_id: merge_request_id.clone(),
                },
            )?;
            executor.send::<server_api::MergeRequestCommentEvent>(
                kind,
                WorkspaceRequest::json(
                    WorkspaceRequestMethod::Post,
                    format!("/api/w/{ws}/merge-requests/{}/comments", encode_path_segment(&merge_request_id)),
                    json!({"operation_id":operation_id,"expected_owner_operation_id":expected_owner_operation_id,"body":body}).to_string(),
                ),
                |event| {
                    event.operation_id.as_deref() == Some(operation_id.as_str())
                        && event.owner_operation_id.as_deref() == Some(expected_owner_operation_id.as_str())
                        && event.body == body
                },
            )
        }
        Command::Open {
            ticket,
            repository_key,
            selector_from,
            selector_to,
            summary,
        } => {
            nonempty(&ticket)?;
            executor.authorize(
                "merge_request.open",
                PermissionResource::Ticket {
                    workspace_id: ws.into(),
                    ticket_id: ticket.clone(),
                },
            )?;
            executor.send::<server_api::PublicMergeRequest>(
                kind,
                WorkspaceRequest::json(
                    WorkspaceRequestMethod::Post,
                    format!("/api/w/{ws}/tickets/{}/merge-request", encode_path_segment(&ticket)),
                    json!({"repository_key":repository_key,"selector_from":selector_from,"selector_to":selector_to,"summary":summary}).to_string(),
                ),
                |mr| {
                    mr.workspace_id == ws
                        && is_merge_request_route_reference(&mr.merge_request_id)
                        && mr.repository_key == repository_key
                        && mr.selector_from.as_deref() == Some(selector_from.as_str())
                        && mr.selector_to == selector_to
                },
            )
        }
        Command::Review {
            decision,
            body,
            findings,
        } => {
            let ctx =
                executor
                    .client
                    .reviewer_context()
                    .ok_or_else(|| Failure::BeforeDispatch {
                        denied: true,
                        message: "Review submit requires injected Reviewer capability",
                    })?;
            executor.authorize(
                "merge_request.review",
                PermissionResource::MergeRequest {
                    workspace_id: ws.into(),
                    merge_request_id: ctx.merge_request_id.clone(),
                },
            )?;
            let decision = match decision {
                ReviewDecisionInput::Approve => server_api::ReviewDecision::Approve,
                ReviewDecisionInput::RequestChanges => server_api::ReviewDecision::RequestChanges,
            };
            let path = format!(
                "/api/w/{}/merge-requests/{}/reviews",
                encode_path_segment(ws),
                encode_path_segment(&ctx.merge_request_id)
            );
            let input = json!({"decision": decision,"body":body,"findings":findings.into_iter().map(|f|json!({"severity":f.severity,"code":f.code,"path":f.path,"line":f.line,"body":f.body})).collect::<Vec<_>>()});
            let request =
                WorkspaceRequest::json(WorkspaceRequestMethod::Post, path, input.to_string());
            review::submit(
                executor.client.as_ref(),
                ws,
                &ctx.merge_request_id,
                request,
                decision,
            )
            .map_err(Failure::from)
        }
    }
}

struct Executor {
    client: Arc<dyn WorkspaceClient>,
}

impl Executor {
    fn authorize(&self, operation: &str, resource: PermissionResource) -> Result<(), Failure> {
        self.client
            .authorize_operation(operation, &resource)
            .map_err(|error| Failure::authorization(error.is_authorization_denial()))
    }

    fn send<T: serde::de::DeserializeOwned + serde::Serialize>(
        &self,
        kind: Kind,
        request: WorkspaceRequest,
        matches_request: impl FnOnce(&T) -> bool,
    ) -> Result<Value, Failure> {
        let response = self
            .client
            .execute(request)
            .map_err(|_| Failure::transport(kind))?;
        failure::decode(kind, response, matches_request)
    }

    fn query_merge_requests(
        &self,
        workspace_id: &str,
        query: server_api::MergeRequestListQuery,
    ) -> Result<Value, Failure> {
        if query.limit.is_some_and(|limit| !(1..=100).contains(&limit)) {
            return Err(
                ToolError::InvalidArgument("limit must be between 1 and 100".into()).into(),
            );
        }
        let fields = serde_json::to_value(&query)
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
        let mut parameters = Vec::new();
        for (key, value) in fields.as_object().expect("query is a record") {
            if value.is_null() {
                continue;
            }
            let value = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            nonempty_named(key, &value)?;
            parameters.push(format!("{key}={}", encode_path_segment(&value)));
        }
        self.authorize(
            "merge_request.query",
            PermissionResource::Workspace {
                workspace_id: workspace_id.into(),
            },
        )?;
        self.send::<server_api::MergeRequestListResponse>(
            Kind::Query,
            WorkspaceRequest::get(format!(
                "/api/w/{workspace_id}/merge-requests?{}",
                parameters.join("&")
            )),
            |_| true,
        )
    }

    fn show_merge_request(
        &self,
        workspace_id: &str,
        merge_request_id: &str,
        view: MergeRequestReadView,
        after: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Value, Failure> {
        self.authorize(
            "merge_request.read",
            PermissionResource::MergeRequest {
                workspace_id: workspace_id.into(),
                merge_request_id: merge_request_id.into(),
            },
        )?;
        let segment = encode_path_segment(merge_request_id);
        let mut path = format!("/api/w/{workspace_id}/merge-requests/{segment}");
        let (requested_view, wire_view) = match view {
            MergeRequestReadView::Summary => ("summary", server_api::MergeRequestReadView::Summary),
            MergeRequestReadView::Detail => ("detail", server_api::MergeRequestReadView::Detail),
        };
        let mut query = vec![format!("view={requested_view}")];
        if let Some(after) = after {
            query.push(format!("after={after}"));
        }
        if let Some(limit) = limit {
            query.push(format!("limit={limit}"));
        }
        if !query.is_empty() {
            path.push('?');
            path.push_str(&query.join("&"));
        }
        self.send::<server_api::MergeRequestDetailResponse>(
            Kind::Show,
            WorkspaceRequest::get(path),
            |response| {
                response.merge_request.workspace_id == workspace_id
                    && response.merge_request.merge_request_id == merge_request_id
                    && response.view == wire_view
            },
        )
    }
}
