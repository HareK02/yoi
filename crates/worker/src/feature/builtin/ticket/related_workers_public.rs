//! Tool and WIP share a typed relation-only boundary. No attachment, execution,
//! control operation is composed with participation recording.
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
            "Append a retained Worker involvement record to this Ticket. Supply stable runtime_id/worker_id and operation_key. Backend authenticates the actor and validates Workspace identity; no live Runtime lookup is required. Exact retry retains the full input/key; an unknown response is not failure and must not prompt a new key. This does not start/stop/restore a Worker, change attachments, grant execution/control, approve an MR or conclude the Ticket."
        }
        "TicketRelatedWorkersQuery" => {
            "Read bounded retained Worker involvement records for this Ticket. These are not current execution/availability/management claims. Continue with next_cursor and unchanged Ticket/Workspace; limit is 1..100. Stopped/deleted Workers retain their records. No Runtime state is queried or synchronized."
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
    let send = |operation, origin| {
        Reply::tool(
            client.execute_server_operation(operation),
            origin,
            kind.name(),
            1024 * 1024,
        )
    };
    match kind {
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
            let request = ticket::TicketRelatedWorkerAddRequest {
                runtime_id: input.runtime_id,
                worker_id: input.worker_id,
                operation_key: input.operation_key,
            };
            authorize_ticket_target(client.as_ref(), "ticket.related_worker.add", &input.ticket)?;
            let reply = send(
                WorkspaceServerOperation::TicketRelatedWorkerAdd {
                    ticket_id: input.ticket,
                    request: server_api::TicketRelatedWorkerAddRequest(request.clone()),
                },
                Some(Origin::OperationKey(request.operation_key.clone())),
            )?;
            let response: server_api::TicketRelatedWorkerResponse = reply.decode(kind.name())?;
            let record = &response.record;
            if Some(record.workspace_id.as_str()) != client.workspace_id()
                || record.runtime_id != request.runtime_id
                || record.worker_id != request.worker_id
                || !matches!(
                    &record.provenance,
                    ticket::TicketRelatedWorkerProvenance::Added { operation_key }
                        if operation_key == &request.operation_key
                )
            {
                return Err(ticket::tool::backend_error(kind.name(), reply.invalid()));
            }
            serde_json::to_value(response)
        }
        Kind::Query => {
            let input: QueryInput = serde_json::from_value(input).map_err(parse)?;
            identity("ticket", &input.ticket)?;
            let limit = input.limit.unwrap_or(100);
            if !(1..=100).contains(&limit) {
                return Err(ToolError::InvalidArgument("limit must be 1..100".into()));
            }
            authorize_ticket_target(client.as_ref(), "ticket.related_worker.read", &input.ticket)?;
            let reply = send(
                WorkspaceServerOperation::TicketRelatedWorkersQuery {
                    ticket_id: input.ticket,
                    request: server_api::TicketRelatedWorkersQuery(
                        ticket::TicketRelatedWorkersQuery {
                            cursor: input.cursor,
                            limit: input.limit,
                        },
                    ),
                },
                None,
            )?;
            let page: server_api::TicketRelatedWorkersResponse = reply.decode(kind.name())?;
            reply
                .check_count(page.items.len(), limit)
                .map_err(|e| ticket::tool::backend_error(kind.name(), e))?;
            serde_json::to_value(page)
        }
    }
    .map_err(|error| ToolError::Internal(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wip::wip_to_json;
    use authorization_support::{AuthorizedClient, ticket};

    #[tokio::test]
    async fn add_tool_and_wip_require_the_requested_worker_and_added_key() {
        let input = json!({
            "ticket":"T-1", "runtime_id":"runtime", "worker_id":"worker", "operation_key":"original"
        });
        let args = ["runtime_id", "worker_id", "operation_key"]
            .map(|field| (field.into(), json_to_wip(&input[field]).unwrap()))
            .into_iter()
            .collect();
        let receipt = json!({
            "workspace_id":"workspace", "ticket_id":"internal1", "record_id":"related:1",
            "runtime_id":"runtime", "worker_id":"worker", "worker_resource_key":"W-1",
            "actor":"host", "at":"now", "provenance":{"kind":"added", "operation_key":"original"}
        });
        for (field, replacement) in [
            ("provenance", receipt["provenance"].clone()),
            ("provenance", json!({"kind":"historical"})),
            (
                "provenance",
                json!({"kind":"added", "operation_key":"PRIVATE"}),
            ),
            ("worker_id", json!("PRIVATE")),
            ("runtime_id", json!("PRIVATE")),
            ("workspace_id", json!("PRIVATE")),
        ] {
            let mut body = receipt.clone();
            body[field] = replacement;
            let matches = body == receipt;
            let client = AuthorizedClient::new(body);
            client.grant("ticket.related_worker.add", ticket("T-1"));
            let (_, tool) = definition(client.clone(), Kind::Add)();
            let handler = TicketItemWipHandler {
                tools: operation_map(
                    native_ticket_tools(client.clone(), TicketFeatureAccess::workflow())
                        .unwrap()
                        .into_iter()
                        .filter(|tool| tool.projection.surface == NativeTicketSurface::Item)
                        .collect(),
                ),
                ticket_reference: "T-1".into(),
                collection_route: "/tickets".into(),
                merge_request_route: "/merge-requests".into(),
                observations: Default::default(),
            };
            let direct = tool
                .execute(&input.to_string(), ToolExecutionContext::direct())
                .await;
            let native = handler
                .call(
                    "related_worker_add",
                    &args,
                    WipCallContext {
                        result_namespaces: Default::default(),
                        execution: ToolExecutionContext::direct(),
                        security_context: "worker".into(),
                    },
                )
                .await;
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0], requests[1]);
            if matches {
                let (Ok(output), Ok(result)) = (direct, native) else {
                    panic!("matching Added receipt rejected")
                };
                let value: Value =
                    serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
                assert_eq!(value, receipt);
                assert_eq!(wip_to_json(&result.value).unwrap()["data"], value);
                continue;
            }
            let (
                Err(ToolError::ExecutionFailure(output)),
                Err(WipOperationError::OutcomeUnknownWithFailure { message, failure }),
            ) = (direct, native)
            else {
                panic!("missing rejection for {field}")
            };
            assert!(!message.contains("PRIVATE"));
            for result in [output, failure] {
                let evidence: ticket::TicketResponseFailure =
                    serde_json::from_str(result.content.as_deref().unwrap()).unwrap();
                assert_eq!(evidence.cause, ticket::TicketResponseCause::InvalidSuccess);
                assert_eq!(evidence.stage, ticket::TicketResponseStage::SuccessResponse);
                assert_eq!(evidence.status, Some(200));
                assert_eq!(
                    evidence.operation,
                    Some(Origin::OperationKey("original".into()))
                );
                assert!(!result.summary.contains("PRIVATE"));
                assert!(result.attachments.is_empty());
            }
        }
    }
}
