//! Host-bound implementation reports and receipt lookup.
#[cfg(test)]
mod authorization_tests;
#[cfg(test)]
mod tests;
use super::*;
use crate::worker::WorkspaceServerOperation;

pub(super) const TOOL_NAMES: &[&str] = &[
    "TicketImplementationResult",
    "TicketImplementationResultQuery",
];

#[derive(Clone, Copy)]
pub(super) enum ReportKind {
    ImplementationResult,
    ImplementationResultQuery,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ImplementationResultInput {
    ticket: String,
    kind: server_api::TicketImplementationResultKind,
    body: String,
    merge_request: Option<server_api::MergeRequestReviewSubject>,
}
#[derive(Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
enum ImplementationResultQuery {
    ById {
        ticket: String,
        result_id: String,
    },
    ByKey {
        ticket: String,
        operation_key: String,
    },
}

impl ReportKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::ImplementationResult => "TicketImplementationResult",
            Self::ImplementationResultQuery => "TicketImplementationResultQuery",
        }
    }
    fn schema(self) -> Value {
        match self {
            Self::ImplementationResult => json!(schemars::schema_for!(ImplementationResultInput)),
            Self::ImplementationResultQuery => {
                json!(schemars::schema_for!(ImplementationResultQuery))
            }
        }
    }
}
pub(super) fn description(name: &str) -> &'static str {
    match name {
        "TicketImplementationResult" => {
            "Report facts as the authenticated active Workspace Worker for this Ticket: an explicit handoff, result or blocker with kind, bounded body and optional retained MR/source evidence. Do not supply actor claims. The Host owns transport retry identity: retries of the same tool invocation and full input are idempotent; a new invocation is a new report. If the outcome is uncertain, reconcile saved evidence rather than blindly submitting a new invocation. Result and durable notification source commit together. No case closure, approval, Worker stop or integration occurs."
        }
        "TicketImplementationResultQuery" => {
            "Read one saved implementation result by Ticket and exactly one of result_id (notification/receipt) or the original Host operation_key (uncertain outcome). A failed lookup does not prove non-commit. Do not resubmit to check. Historical evidence is not a new request or approval; reread the current Ticket and MR before acting."
        }
        _ => unreachable!("unknown implementation report tool"),
    }
}
fn identity(name: &str, value: &str) -> Result<(), ToolError> {
    if value.trim().is_empty() || value.len() > 1024 || value.chars().any(char::is_control) {
        return Err(ToolError::InvalidArgument(format!(
            "{name} must be nonempty, control-free and at most 1024 bytes"
        )));
    }
    Ok(())
}

struct ReportTool {
    client: Arc<dyn WorkspaceClient>,
    kind: ReportKind,
}
// Internal command DTOs belong to the shared execution boundary, not a native schema.
enum Command {
    ImplementationResult(ImplementationResultInput),
    ImplementationResultQuery(ImplementationResultQuery),
}

impl Command {
    fn kind(&self) -> ReportKind {
        match self {
            Self::ImplementationResult(..) => ReportKind::ImplementationResult,
            Self::ImplementationResultQuery(..) => ReportKind::ImplementationResultQuery,
        }
    }
}

#[async_trait]
impl Tool for ReportTool {
    async fn execute(
        &self,
        input: &str,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let command = match self.kind {
            ReportKind::ImplementationResult => Command::ImplementationResult(
                serde_json::from_str(input)
                    .map_err(|error| ToolError::InvalidArgument(error.to_string()))?,
            ),
            ReportKind::ImplementationResultQuery => Command::ImplementationResultQuery(
                serde_json::from_str(input)
                    .map_err(|error| ToolError::InvalidArgument(error.to_string()))?,
            ),
        };
        execute_domain(self.client.clone(), command, ctx).await
    }
}

/// Preserve the regular Tool presentation for internal callers.
#[cfg(test)]
pub(super) async fn execute_native(
    client: Arc<dyn WorkspaceClient>,
    tool_name: &str,
    command: Value,
    ctx: ToolExecutionContext,
) -> Option<Result<ToolOutput, ToolError>> {
    execute_native_value(client, tool_name, command, ctx)
        .await
        .map(|result| result.map(|content| tool_output(tool_name, content)))
}

/// Return the shared domain projection before Tool presentation serialization.
pub(super) async fn execute_native_value(
    client: Arc<dyn WorkspaceClient>,
    tool_name: &str,
    command: Value,
    ctx: ToolExecutionContext,
) -> Option<Result<Value, ToolError>> {
    let parse = |error: serde_json::Error| ToolError::InvalidArgument(error.to_string());
    let command = match tool_name {
        "TicketImplementationResult" => {
            serde_json::from_value(command).map(Command::ImplementationResult)
        }
        "TicketImplementationResultQuery" => {
            serde_json::from_value(command).map(Command::ImplementationResultQuery)
        }
        _ => return None,
    };
    Some(match command {
        Ok(command) => execute_value(client, command, ctx).await,
        Err(error) => Err(parse(error)),
    })
}

async fn execute_domain(
    client: Arc<dyn WorkspaceClient>,
    command: Command,
    ctx: ToolExecutionContext,
) -> Result<ToolOutput, ToolError> {
    let name = command.kind().name();
    execute_value(client, command, ctx)
        .await
        .map(|content| tool_output(name, content))
}

fn tool_output(name: &str, content: Value) -> ToolOutput {
    ToolOutput {
        summary: name.into(),
        content: Some(content.to_string()),
        attachments: vec![],
    }
}

async fn execute_value(
    client: Arc<dyn WorkspaceClient>,
    command: Command,
    ctx: ToolExecutionContext,
) -> Result<Value, ToolError> {
    client
        .workspace_id()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            ToolError::InvalidArgument(
                "Implementation report tools require Backend Workspace identity; no local fallback"
                    .into(),
            )
        })?;
    let origin;
    let operation = match command {
        Command::ImplementationResult(input) => {
            identity("ticket", &input.ticket)?;
            // Retry identity belongs to the Host, never model input. Missing trusted
            // context must fail closed rather than minting a replacement identity.
            identity("tool call_id", &ctx.call_id)?;
            let operation_key = format!(
                "ticket-implementation-result:{}:{}",
                input.ticket, ctx.call_id
            );
            identity("operation_key", &operation_key)?;
            origin = Origin::OperationKey(operation_key.clone());
            if input.body.trim().is_empty() || input.body.len() > 16384 || input.body.contains('\0')
            {
                return Err(ToolError::InvalidArgument(
                    "Result body must be nonblank, NUL-free and at most 16384 bytes".into(),
                ));
            }
            if let Some(mr) = &input.merge_request {
                identity("merge_request_id", &mr.merge_request_id)?;
                identity("subject_ref", &mr.subject_ref)?;
            }
            authorize_ticket_target(
                client.as_ref(),
                "ticket.implementation_result.write",
                &input.ticket,
            )?;
            WorkspaceServerOperation::TicketImplementationResult {
                ticket_id: input.ticket,
                request: server_api::TicketImplementationResultRequest {
                    operation_key,
                    kind: input.kind,
                    body: input.body,
                    merge_request: input.merge_request,
                },
            }
        }
        Command::ImplementationResultQuery(input) => {
            let ticket = match &input {
                ImplementationResultQuery::ById { ticket, .. }
                | ImplementationResultQuery::ByKey { ticket, .. } => ticket,
            };
            identity("ticket", ticket)?;
            authorize_ticket_target(client.as_ref(), "ticket.implementation_result.read", ticket)?;
            match input {
                ImplementationResultQuery::ById { ticket, result_id } => {
                    identity("result_id", &result_id)?;
                    origin = Origin::ResultId(result_id.clone());
                    WorkspaceServerOperation::TicketImplementationResultGet {
                        ticket_id: ticket,
                        result_id,
                    }
                }
                ImplementationResultQuery::ByKey {
                    ticket,
                    operation_key,
                } => {
                    identity("operation_key", &operation_key)?;
                    origin = Origin::OperationKey(operation_key.clone());
                    WorkspaceServerOperation::TicketImplementationResultLookup {
                        ticket_id: ticket,
                        query: server_api::TicketImplementationResultLookup { operation_key },
                    }
                }
            }
        }
    };
    let name = "Ticket implementation report";
    let reply = Reply::tool(
        client.execute_server_operation(operation.clone()),
        Some(origin),
        name,
        1024 * 1024,
    )?;
    let receipt = reply.decode::<server_api::TicketImplementationResultReceipt>(name)?;
    let matches = match operation {
        WorkspaceServerOperation::TicketImplementationResult { request, .. } => {
            request == receipt.request
        }
        WorkspaceServerOperation::TicketImplementationResultGet { result_id, .. } => {
            receipt.result_id == result_id
        }
        WorkspaceServerOperation::TicketImplementationResultLookup { query, .. } => {
            receipt.request.operation_key == query.operation_key
        }
        _ => unreachable!("only implementation reports"),
    };
    if !matches
        || identity("result_id", &receipt.result_id).is_err()
        || identity("operation_key", &receipt.request.operation_key).is_err()
        || receipt.ticket_id.trim().is_empty()
        || receipt.created_at.trim().is_empty()
    {
        return Err(ticket::tool::backend_error(name, reply.invalid()));
    }
    let content =
        serde_json::to_value(receipt).map_err(|error| ToolError::Internal(error.to_string()))?;
    Ok(content)
}

pub(super) fn definition(client: Arc<dyn WorkspaceClient>, kind: ReportKind) -> ToolDefinition {
    Arc::new(move || {
        (
            ToolMeta::new(kind.name())
                .description(description(kind.name()))
                .input_schema(kind.schema()),
            Arc::new(ReportTool {
                client: client.clone(),
                kind,
            }) as Arc<dyn Tool>,
        )
    })
}

#[cfg(test)]
mod native_command_tests {
    use super::*;
    use authorization_support::{AuthorizedClient, ticket};

    #[tokio::test]
    async fn internal_commands_share_exact_authorization_requests_and_host_retry_identity() {
        for (kind, input, response) in super::tests::cases() {
            let operation = match kind {
                ReportKind::ImplementationResult => "ticket.implementation_result.write",
                ReportKind::ImplementationResultQuery => "ticket.implementation_result.read",
            };
            let mut response = response;
            response["request"]["operation_key"] =
                json!("ticket-implementation-result:T-743:host-call");
            let client = AuthorizedClient::new(response);
            let ctx = ToolExecutionContext::new("host-call", "batch", 0);
            assert!(
                execute_native(client.clone(), kind.name(), input.clone(), ctx.clone())
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(client.requests.lock().unwrap().is_empty());
            client.grant(operation, ticket("T-743"));
            let (_, tool) = definition(client.clone(), kind)();
            let ordinary = tool.execute(&input.to_string(), ctx.clone()).await.unwrap();
            let native = execute_native(client.clone(), kind.name(), input.clone(), ctx.clone())
                .await
                .unwrap()
                .unwrap();
            let value =
                execute_native_value(client.clone(), kind.name(), input.clone(), ctx.clone())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(
                value,
                serde_json::from_str::<Value>(ordinary.content.as_deref().unwrap()).unwrap()
            );
            assert!(value.get("backend_private_field").is_none());
            assert_eq!(native.content, ordinary.content);
            assert_eq!(native.summary, ordinary.summary);
            assert_eq!(ordinary.summary, kind.name());
            assert!(native.attachments.is_empty());
            assert_eq!(client.requests.lock().unwrap().len(), 3);
            {
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests[1], requests[2]);
                assert_eq!(
                    requests[0],
                    requests[1],
                    "{} must preserve the exact request including CAS and replay identities",
                    kind.name()
                );
                if matches!(kind, ReportKind::ImplementationResult) {
                    let body: Value =
                        serde_json::from_str(requests[1].body.as_deref().unwrap()).unwrap();
                    assert_eq!(
                        body["operation_key"],
                        "ticket-implementation-result:T-743:host-call"
                    );
                }
            }
            let mut other = input.clone();
            other["ticket"] = json!("T-other");
            assert!(
                execute_native_value(client.clone(), kind.name(), other, ctx.clone())
                    .await
                    .unwrap()
                    .is_err()
            );
            client.grants.lock().unwrap().clear();
            assert!(
                execute_native_value(client.clone(), kind.name(), input, ctx)
                    .await
                    .unwrap()
                    .is_err()
            );
            assert_eq!(client.requests.lock().unwrap().len(), 3);
            assert!(
                execute_native_value(
                    client.clone(),
                    "Unknown",
                    Value::Null,
                    ToolExecutionContext::direct()
                )
                .await
                .is_none()
            );
        }
    }

    #[tokio::test]
    async fn result_rejects_missing_host_identity() {
        let client = AuthorizedClient::new(json!({}));
        let result = json!({"ticket":"T-743", "kind":"result", "body":"Done"});
        assert!(matches!(
            execute_native(
                client.clone(),
                "TicketImplementationResult",
                result,
                ToolExecutionContext::new("", "batch", 0)
            )
            .await
            .unwrap(),
            Err(ToolError::InvalidArgument(_))
        ));
        assert!(client.requests.lock().unwrap().is_empty());
        assert!(client.authorizations.lock().unwrap().is_empty());
    }
}
