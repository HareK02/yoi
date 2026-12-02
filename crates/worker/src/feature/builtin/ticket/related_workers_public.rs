//! Tool and WIP share a typed relation-only boundary. No attachment, execution,
//! control or handling operation is composed with participation recording.
use super::*;
use crate::worker::WorkspaceServerOperation;

pub(super) const TOOL_NAMES: &[&str] = &["TicketRelatedWorkerAdd", "TicketRelatedWorkersQuery"];
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Add,
    Query,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddInput {
    ticket: String,
    runtime_id: String,
    worker_id: String,
    operation_key: String,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct QueryInput {
    ticket: String,
    cursor: Option<String>,
    #[schemars(range(min = 1, max = 100))]
    limit: Option<usize>,
}
impl Kind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Add => TOOL_NAMES[0],
            Self::Query => TOOL_NAMES[1],
        }
    }
    fn schema(self) -> Value {
        match self {
            Self::Add => json!(schemars::schema_for!(AddInput)),
            Self::Query => json!(schemars::schema_for!(QueryInput)),
        }
    }
}
pub(super) fn description(name: &str) -> &'static str {
    match name {
        "TicketRelatedWorkerAdd" => {
            "Append a retained Worker involvement record to this Ticket. Supply stable runtime_id/worker_id and operation_key. Backend authenticates the actor and validates Workspace identity; no live Runtime lookup is required. Exact retry retains the full input/key; an unknown response is not failure and must not prompt a new key. Historical assignments retain their original provenance. This does not assign responsibility, start/stop/restore a Worker, change attachments, grant execution/control, approve an MR or conclude the Ticket."
        }
        "TicketRelatedWorkersQuery" => {
            "Read bounded retained Worker involvement records for this Ticket, including original assignment provenance. These are not current execution/availability/management claims. Continue with next_cursor and unchanged Ticket/Workspace; limit is 1..100. Stopped/deleted Workers retain their records. No Runtime state is queried or synchronized."
        }
        _ => unreachable!("unknown related Worker tool"),
    }
}
struct RelatedWorkerTool {
    client: Arc<dyn WorkspaceClient>,
    kind: Kind,
}
#[async_trait]
impl Tool for RelatedWorkerTool {
    async fn execute(
        &self,
        input: &str,
        _ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let value = serde_json::from_str(input)
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
        let value = execute(self.client.clone(), self.kind, value)?;
        Ok(ToolOutput {
            summary: self.kind.name().into(),
            content: Some(value.to_string()),
            attachments: vec![],
        })
    }
}
pub(super) fn definition(client: Arc<dyn WorkspaceClient>, kind: Kind) -> ToolDefinition {
    Arc::new(move || {
        (
            ToolMeta::new(kind.name())
                .description(description(kind.name()))
                .input_schema(kind.schema()),
            Arc::new(RelatedWorkerTool {
                client: client.clone(),
                kind,
            }) as Arc<dyn Tool>,
        )
    })
}
pub(super) async fn execute_native_value(
    client: Arc<dyn WorkspaceClient>,
    name: &str,
    input: Value,
    _ctx: ToolExecutionContext,
) -> Option<Result<Value, ToolError>> {
    let kind = match name {
        "TicketRelatedWorkerAdd" => Kind::Add,
        "TicketRelatedWorkersQuery" => Kind::Query,
        _ => return None,
    };
    Some(execute(client, kind, input))
}
fn identity(name: &str, value: &str) -> Result<(), ToolError> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(ToolError::InvalidArgument(format!(
            "{name} must be nonempty without controls"
        )));
    }
    Ok(())
}
fn execute(client: Arc<dyn WorkspaceClient>, kind: Kind, input: Value) -> Result<Value, ToolError> {
    let parse = |error: serde_json::Error| ToolError::InvalidArgument(error.to_string());
    let (ticket_id, operation) = match kind {
        Kind::Add => {
            let input: AddInput = serde_json::from_value(input).map_err(parse)?;
            for (name, value) in [
                ("ticket", &input.ticket),
                ("runtime_id", &input.runtime_id),
                ("worker_id", &input.worker_id),
                ("operation_key", &input.operation_key),
            ] {
                identity(name, value)?;
            }
            let ticket_id = input.ticket.clone();
            (
                ticket_id,
                WorkspaceServerOperation::TicketRelatedWorkerAdd {
                    ticket_id: input.ticket,
                    request: server_api::TicketRelatedWorkerAddRequest(
                        ticket::TicketRelatedWorkerAddRequest {
                            runtime_id: input.runtime_id,
                            worker_id: input.worker_id,
                            operation_key: input.operation_key,
                        },
                    ),
                },
            )
        }
        Kind::Query => {
            let input: QueryInput = serde_json::from_value(input).map_err(parse)?;
            identity("ticket", &input.ticket)?;
            if input.limit.is_some_and(|limit| !(1..=100).contains(&limit)) {
                return Err(ToolError::InvalidArgument("limit must be 1..100".into()));
            }
            let ticket_id = input.ticket.clone();
            (
                ticket_id,
                WorkspaceServerOperation::TicketRelatedWorkersQuery {
                    ticket_id: input.ticket,
                    request: server_api::TicketRelatedWorkersQuery(
                        ticket::TicketRelatedWorkersQuery {
                            cursor: input.cursor,
                            limit: input.limit,
                        },
                    ),
                },
            )
        }
    };
    assignment_tracking::authorize_ticket_target(
        client.as_ref(),
        match kind {
            Kind::Add => "ticket.related_worker.add",
            Kind::Query => "ticket.related_worker.read",
        },
        &ticket_id,
    )?;
    let response = client
        .execute_server_operation(operation)
        .map_err(|error| {
            ToolError::ExecutionFailed(format!("Related Worker request outcome unknown: {error}"))
        })?;
    if !response.is_success() {
        return Err(ToolError::ExecutionFailed(format!(
            "Related Worker request HTTP {}: {}",
            response.status,
            response.body.chars().take(1024).collect::<String>()
        )));
    }
    if response.body.len() > 1024 * 1024 {
        return Err(ToolError::ExecutionFailed(
            "Related Worker response exceeds 1 MiB".into(),
        ));
    }
    let decode = |error: serde_json::Error| {
        ToolError::ExecutionFailed(format!(
            "Invalid related Worker response; reconcile outcome before mutation: {error}"
        ))
    };
    match kind {
        Kind::Add => serde_json::to_value(
            serde_json::from_str::<server_api::TicketRelatedWorkerResponse>(&response.body)
                .map_err(decode)?,
        ),
        Kind::Query => {
            let page: server_api::TicketRelatedWorkersResponse =
                serde_json::from_str(&response.body).map_err(decode)?;
            if page.items.len() > 100 {
                return Err(ToolError::ExecutionFailed(
                    "Related Worker page exceeds 100 records".into(),
                ));
            }
            serde_json::to_value(page)
        }
    }
    .map_err(|error| ToolError::Internal(error.to_string()))
}
