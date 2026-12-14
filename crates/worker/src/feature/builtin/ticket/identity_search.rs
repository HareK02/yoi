use super::*;
use crate::worker::WorkspaceServerOperation;
use server_api::{
    WorkspaceIdentityPage, WorkspaceIdentityQuery, authorization::PermissionResource,
};

pub(super) const NAME: &str = "WorkspaceIdentitySearch";
pub(super) const DESCRIPTION: &str = "Search Workspace Users and Subjects by display name or stable ID (not just Ticket participants). Requires current Subject body and Workspace ticket.identity.search. Query is limited to 256 UTF-8 bytes without controls. Pass next_cursor as cursor with unchanged filters until null. Confirm ambiguous names; copy only the chosen item's identity into TicketComment.mentions with a stable operation_key. Discovery does not establish Ticket eligibility, assign work or grant access.";

struct Search(Arc<dyn WorkspaceClient>);

pub(super) fn definition(client: Arc<dyn WorkspaceClient>) -> ToolDefinition {
    Arc::new(move || {
        (
            ToolMeta::new(NAME)
                .description(DESCRIPTION)
                .input_schema(json!(schemars::schema_for!(WorkspaceIdentityQuery))),
            Arc::new(Search(client.clone())) as Arc<dyn Tool>,
        )
    })
}

#[async_trait]
impl Tool for Search {
    async fn execute(&self, input: &str, _: ToolExecutionContext) -> Result<ToolOutput, ToolError> {
        let query = serde_json::from_str(input)
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
        let page = search(self.0.clone(), query).await?;
        Ok(ToolOutput {
            summary: NAME.into(),
            content: Some(page.to_string()),
            attachments: vec![],
        })
    }
}

pub(super) async fn search(
    client: Arc<dyn WorkspaceClient>,
    query: WorkspaceIdentityQuery,
) -> Result<Value, ToolError> {
    let limit = query
        .page_size()
        .map_err(|msg| ToolError::InvalidArgument(msg.into()))?;
    let unavailable = || ToolError::ExecutionFailed("Workspace directory unavailable".into());
    let denied = || ToolError::StructuredConflict {
        code: "host_authorization_denied".into(),
        message: "Workspace identity search not authorized".into(),
    };
    let workspace_id = client
        .workspace_id()
        .filter(|s| !s.is_empty())
        .ok_or_else(unavailable)?
        .to_owned();
    // Both the preflight and the generated Backend request use blocking transports.
    let response = tokio::task::spawn_blocking(move || {
        client
            .authorize_operation(
                "ticket.identity.search",
                &PermissionResource::Workspace { workspace_id },
            )
            .map_err(|e| {
                if e.is_authorization_denial() {
                    denied()
                } else {
                    unavailable()
                }
            })?;
        client
            .execute_server_operation(WorkspaceServerOperation::IdentitySearch(query))
            .map_err(|_| unavailable())
    })
    .await
    .map_err(|_| unavailable())??;
    match response.status {
        200 if response.body.len() <= 64 * 1024 => (),
        400 => {
            return Err(ToolError::InvalidArgument(
                "Invalid directory request or cursor".into(),
            ));
        }
        401 | 403 => return Err(denied()),
        _ => return Err(unavailable()),
    }
    let page: WorkspaceIdentityPage =
        serde_json::from_str(&response.body).map_err(|_| unavailable())?;
    if page.items.len() > limit
        || page
            .next_cursor
            .as_ref()
            .is_some_and(|c| c.is_empty() || c.len() > 4096 || page.items.is_empty())
    {
        return Err(unavailable());
    }
    serde_json::to_value(page).map_err(|_| unavailable())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::{WorkspaceClientError, WorkspaceResponse};

    #[derive(Debug)]
    struct Directory(u16);
    impl WorkspaceClient for Directory {
        fn workspace_id(&self) -> Option<&str> {
            Some("workspace")
        }
        fn kind(&self) -> &str {
            "directory-test"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn execute(
            &self,
            request: WorkspaceRequest,
        ) -> Result<WorkspaceResponse, WorkspaceClientError> {
            if request.path.ends_with("/authorization/check") {
                let auth: server_api::authorization::OperationAuthorizationRequest =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                assert_eq!(auth.operation, "ticket.identity.search");
                assert_eq!(
                    auth.resource,
                    PermissionResource::Workspace {
                        workspace_id: "workspace".into()
                    }
                );
                return Ok(WorkspaceResponse {
                    content_type: Some("application/json".into()),
                    status: 200,
                    body: json!({"scope":auth.resource}).to_string(),
                });
            }
            assert_eq!(request.path, "/api/w/workspace/identities/search");
            let query: WorkspaceIdentityQuery =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            let items = if query.query.is_some() {
                json!([])
            } else {
                json!([
                    {"display_name":"Same","identity":{"kind":"user","account_id":"a"}},
                    {"display_name":"Same","identity":{"kind":"subject","subject_id":"s"}}
                ])
            };
            Ok(WorkspaceResponse {
                content_type: Some("application/json".into()),
                status: self.0,
                body: if self.0 == 200 {
                    json!({"items":items,"next_cursor":null}).to_string()
                } else {
                    "private diagnostic".into()
                },
            })
        }
    }

    #[tokio::test]
    async fn identity_search_exposes_closed_input_and_never_reports_denial_or_failure_as_empty() {
        let (meta, tool) = definition(Arc::new(Directory(200)))();
        assert_eq!(meta.input_schema["additionalProperties"], false);
        for field in ["limit", "cursor", "query", "kind"] {
            assert!(meta.input_schema["properties"].get(field).is_some());
        }
        for invalid in [
            json!({"workspace_id":"other"}),
            json!({"limit":51}),
            json!({"limit":0}),
            json!({"kind":"worker"}),
        ] {
            assert!(matches!(
                tool.execute(&invalid.to_string(), ToolExecutionContext::direct())
                    .await,
                Err(ToolError::InvalidArgument(_))
            ));
        }
        for (input, count) in [("{}", 2), (r#"{"query":"missing"}"#, 0)] {
            let output = tool
                .execute(input, ToolExecutionContext::direct())
                .await
                .unwrap();
            let value: Value = serde_json::from_str(&output.content.unwrap()).unwrap();
            let rows = value["items"].as_array().unwrap();
            assert_eq!(rows.len(), count);
            for item in rows {
                serde_json::from_value::<ticket::TicketConversationPrincipal>(
                    item["identity"].clone(),
                )
                .unwrap();
            }
        }
        for status in [403, 503] {
            let (_, tool) = definition(Arc::new(Directory(status)))();
            let error = tool
                .execute("{}", ToolExecutionContext::direct())
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("private"));
            assert_eq!(
                matches!(error, ToolError::StructuredConflict { .. }),
                status == 403
            );
        }
    }
}
