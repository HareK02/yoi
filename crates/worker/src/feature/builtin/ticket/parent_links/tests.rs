//! Component boundary: production Tool/native conversion, runtime authorization and HTTP adapter;
//! the Workspace HTTP endpoint is a fixture, not evidence of server authorization or persistence.
use super::*;
use crate::worker::{WorkspaceClientError, WorkspaceResponse};
use authorization_support::{AuthorizedClient, ticket};
use server_api::authorization::PermissionResource;

#[derive(Debug)]
struct Client {
    authority: Arc<AuthorizedClient>,
    requests: Mutex<Vec<WorkspaceRequest>>,
    response: Value,
    status: u16,
}
impl Client {
    fn new(response: Value) -> Arc<Self> {
        Arc::new(Self {
            authority: AuthorizedClient::new(json!(null)),
            requests: Mutex::new(Vec::new()),
            response,
            status: 200,
        })
    }
    fn grant(&self, operation: &str, id: &str) {
        self.authority.grant(operation, ticket(id));
    }
    fn assert_set_requests(&self, child: &str, compared_parent: Option<&str>) {
        let requests = self.requests.lock().unwrap();
        let mut requests = requests.iter();
        for _ in 0..2 {
            if let Some(reference) = compared_parent {
                let lookup = requests.next().unwrap();
                assert_eq!(lookup.method, WorkspaceRequestMethod::Get);
                assert_eq!(
                    lookup.path,
                    format!("/api/w/workspace/tickets/{reference}/link-summary")
                );
            }
            let write = requests.next().unwrap();
            assert_eq!(write.method, WorkspaceRequestMethod::Put);
            assert_eq!(
                write.path,
                format!("/api/w/workspace/tickets/{child}/parent")
            );
        }
        assert!(requests.next().is_none());
    }
    fn writes(&self) -> Vec<WorkspaceRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == WorkspaceRequestMethod::Put)
            .cloned()
            .collect()
    }
}
impl WorkspaceClient for Client {
    fn workspace_id(&self) -> Option<&str> {
        Some("workspace")
    }
    fn kind(&self) -> &str {
        "parent-link-boundary-fixture"
    }
    fn is_available(&self) -> bool {
        true
    }
    fn execute(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, WorkspaceClientError> {
        if request.path == "/api/w/workspace/authorization/check" {
            return self.authority.execute(request);
        }
        let path = request.path.clone();
        let resolving =
            request.method == WorkspaceRequestMethod::Get && path.ends_with("/link-summary");
        self.requests.lock().unwrap().push(request);
        let response = if resolving {
            let reference = path
                .strip_suffix("/link-summary")
                .unwrap()
                .rsplit('/')
                .next()
                .unwrap();
            let (id, key) = parent_identity(reference);
            summary(id, key)
        } else {
            self.response.clone()
        };
        Ok(WorkspaceResponse {
            content_type: Some("application/json".into()),
            status: if resolving { 200 } else { self.status },
            body: response.to_string(),
        })
    }
}

fn parent_identity(reference: &str) -> (&'static str, &'static str) {
    match reference {
        "T-2" => ("internalold", "T-2"),
        "T-3" | "T-91234" => ("internalnew", "T-3"),
        _ => panic!("unexpected parent selector: {reference}"),
    }
}

// Resolve the fixture selectors independently of the link under test.
fn put_receipt(input: &Value, mut link: Value) -> Value {
    let parent = input["parent"].as_str().map(parent_identity);
    link["binding"] = json!({
        "child": input["ticket"],
        "child_id": "internalchild",
        "parent": input["parent"],
        "parent_id": parent.map(|(id, _)| id),
        "parent_key": parent.map(|(_, key)| key),
        "operation_key": input["operation_key"]
    });
    link
}

fn summary(id: &str, key: &str) -> Value {
    json!({
        "id": id,
        "resource_key": key,
        "title": "ordinary Ticket",
        "state": "closed",
        "closure_reason": "not_planned"
    })
}
fn link() -> Value {
    json!({
        "ticket_id": "internalchild",
        "observation": {"parent_ticket_id": "internalold", "last_operation_key": "before"},
        "parent": summary("internalold", "T-2")
    })
}
fn attached() -> Value {
    json!({
        "ticket_id": "internalchild",
        "observation": {"parent_ticket_id": "internalnew", "last_operation_key": "same-key"},
        "parent": summary("internalnew", "T-3")
    })
}
fn detached(key: Value) -> Value {
    json!({
        "ticket_id": "internalchild",
        "observation": {"parent_ticket_id": null, "last_operation_key": key},
        "parent": null
    })
}
fn set_input(parent: Value) -> Value {
    json!({
        "ticket": "internalchild",
        "expected": {"parent_ticket_id": "internalold", "last_operation_key": "before"},
        "parent": parent,
        "operation_key": "same-key"
    })
}
fn arguments(value: Value) -> BTreeMap<String, WipValue> {
    match json_to_wip(&value).unwrap_or_else(|_| panic!("invalid WIP fixture arguments: {value}")) {
        WipValue::Record(fields) => fields,
        _ => panic!("expected record"),
    }
}
fn handler(client: Arc<Client>) -> TicketItemWipHandler {
    TicketItemWipHandler {
        tools: operation_map(
            native_ticket_tools(client, TicketFeatureAccess::workflow())
                .unwrap()
                .into_iter()
                .filter(|tool| tool.projection.surface == NativeTicketSurface::Item)
                .collect(),
        ),
        ticket_reference: "internalchild".into(),
        collection_route: "/cases".into(),
        merge_request_route: String::new(),
        observations: Arc::new(Mutex::new(TicketObservationState::default())),
    }
}
fn context() -> WipCallContext {
    WipCallContext {
        result_namespaces: Default::default(),
        execution: ToolExecutionContext::direct(),
        security_context: "worker".into(),
    }
}
fn native_set(parent: Value) -> BTreeMap<String, WipValue> {
    arguments(json!({
        "expected": {
            "parent_ticket_id": {"$case": "value", "value": "internalold"},
            "last_operation_key": {"$case": "value", "value": "before"}
        },
        "parent": parent,
        "operation_key": "same-key"
    }))
}

#[test]
fn set_schema_and_json_require_explicit_nullable_observations_and_desired_parent() {
    let schema = ParentToolKind::Set.schema();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let input = set_input(Value::Null);
    assert!(serde_json::from_value::<SetInput>(input.clone()).is_ok());
    assert!(validator.is_valid(&input));
    for path in [
        "parent",
        "expected.parent_ticket_id",
        "expected.last_operation_key",
    ] {
        let mut missing = input.clone();
        if let Some(field) = path.strip_prefix("expected.") {
            missing["expected"].as_object_mut().unwrap().remove(field);
        } else {
            missing.as_object_mut().unwrap().remove(path);
        }
        assert!(
            serde_json::from_value::<SetInput>(missing.clone()).is_err(),
            "{path}"
        );
        assert!(!validator.is_valid(&missing), "schema must require {path}");
    }
    let nulls = json!({
        "ticket": "T-1",
        "expected": {"parent_ticket_id": null, "last_operation_key": null},
        "parent": null,
        "operation_key": "k"
    });
    assert!(serde_json::from_value::<SetInput>(nulls.clone()).is_ok());
    assert!(validator.is_valid(&nulls));
    let linked = set_input(json!("T-3"));
    assert!(serde_json::from_value::<SetInput>(linked.clone()).is_ok());
    assert!(validator.is_valid(&linked));
    for parent in [json!(42), json!(false), json!({}), json!([])] {
        let malformed = set_input(parent);
        assert!(serde_json::from_value::<SetInput>(malformed.clone()).is_err());
        assert!(!validator.is_valid(&malformed));
    }
    assert!(
        schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("parent"))
    );
    let observation = &schema["$defs"]["TicketParentObservation"];
    for field in ["parent_ticket_id", "last_operation_key"] {
        assert!(
            observation["required"]
                .as_array()
                .unwrap()
                .contains(&json!(field))
        );
    }
}

#[tokio::test]
async fn reparent_requires_record_on_child_new_and_remove_on_child_old_in_tool_and_wip() {
    let client = Client::new(put_receipt(&set_input(json!("T-3")), attached()));
    for operation in ["ticket.relation.record", "ticket.relation.remove"] {
        client.authority.grant(
            operation,
            PermissionResource::Workspace {
                workspace_id: "workspace".into(),
            },
        );
    }
    let (_, tool) = definition(client.clone(), ParentToolKind::Set)();
    let input = set_input(json!("T-3"));
    let wip = handler(client.clone());
    let args = native_set(json!({"$case":"value","value":"/cases/T-3"}));
    assert!(
        tool.execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
    );
    assert!(wip.call("parent_set", &args, context()).await.is_err());
    assert!(client.requests.lock().unwrap().is_empty());

    for id in ["internalchild", "T-3", "internalnew"] {
        client.grant("ticket.relation.read", id);
    }
    for id in ["internalchild", "T-3", "internalnew"] {
        client.grant("ticket.relation.record", id);
    }
    // Even record authority on all three endpoints cannot detach the old edge.
    client.grant("ticket.relation.record", "internalold");
    assert!(
        tool.execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
    );
    assert!(wip.call("parent_set", &args, context()).await.is_err());
    assert!(client.writes().is_empty());
    client.grant("ticket.relation.remove", "internalchild");
    assert!(
        tool.execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
    );
    assert!(wip.call("parent_set", &args, context()).await.is_err());
    assert!(client.writes().is_empty());
    client.grant("ticket.relation.remove", "internalold");
    let result = tool
        .execute(&input.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(result.content.as_deref().unwrap()).unwrap(),
        attached()
    );
    wip.call("parent_set", &args, context())
        .await
        .unwrap_or_else(|_| panic!("WIP parent_set rejected authorized mutation"));
    let writes = client.writes();
    assert_eq!(writes.len(), 2);
    for write in writes {
        assert_eq!(write.path, "/api/w/workspace/tickets/internalchild/parent");
        let actual: Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            actual,
            json!({"expected":input["expected"],"parent":"T-3","operation_key":"same-key"})
        );
    }
    client.authority.grants.lock().unwrap().clear();
    assert!(wip.call("parent_set", &args, context()).await.is_err());
    assert_eq!(client.writes().len(), 2);
}

#[tokio::test]
async fn reparent_does_not_require_record_on_old_or_remove_on_new() {
    let client = Client::new(put_receipt(&set_input(json!("T-3")), attached()));
    for id in ["internalchild", "T-3", "internalnew"] {
        client.grant("ticket.relation.read", id);
    }
    for id in ["internalchild", "T-3", "internalnew"] {
        client.grant("ticket.relation.record", id);
    }
    for id in ["internalchild", "internalold"] {
        client.grant("ticket.relation.remove", id);
    }
    let (_, tool) = definition(client.clone(), ParentToolKind::Set)();
    tool.execute(
        &set_input(json!("T-3")).to_string(),
        ToolExecutionContext::direct(),
    )
    .await
    .unwrap();
    handler(client.clone())
        .call(
            "parent_set",
            &native_set(json!({"$case":"value","value":"/cases/T-3"})),
            context(),
        )
        .await
        .unwrap_or_else(|_| panic!("WIP parent_set rejected authorized parent reference"));
    assert_eq!(client.writes().len(), 2);
    let checks = client.authority.authorizations.lock().unwrap();
    assert!(!checks.iter().any(|check| {
        check.operation == "ticket.relation.record" && check.resource == ticket("internalold")
    }));
    assert!(!checks.iter().any(|check| {
        check.operation == "ticket.relation.remove" && check.resource == ticket("internalnew")
    }));
    assert!(checks.iter().all(|check| check.operation != "ticket.read"));
    assert!(!checks.iter().any(|check| {
        check.operation == "ticket.relation.read" && check.resource == ticket("internalold")
    }));
    drop(checks);
    client.assert_set_requests("internalchild", Some("T-3"));
}

#[tokio::test]
async fn same_parent_alias_is_compared_after_resolution_without_remove_or_wire_rewrite() {
    let client = Client::new(put_receipt(&set_input(json!("T-2")), link()));
    for id in ["internalchild", "T-2", "internalold"] {
        client.grant("ticket.relation.read", id);
        client.grant("ticket.relation.record", id);
    }
    let input = set_input(json!("T-2"));
    let (_, tool) = definition(client.clone(), ParentToolKind::Set)();
    tool.execute(&input.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
    handler(client.clone())
        .call(
            "parent_set",
            &native_set(json!({"$case":"value","value":"/cases/T-2"})),
            context(),
        )
        .await
        .unwrap_or_else(|_| panic!("WIP parent_set rejected authorized parent reference"));
    assert_eq!(client.writes().len(), 2);
    assert!(
        client
            .authority
            .authorizations
            .lock()
            .unwrap()
            .iter()
            .all(|check| {
                check.operation != "ticket.relation.remove" && check.operation != "ticket.read"
            })
    );
    client.assert_set_requests("internalchild", Some("T-2"));
    for write in client.writes() {
        let actual: Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            actual,
            json!({"expected":input["expected"],"parent":"T-2","operation_key":"same-key"})
        );
    }
}

#[tokio::test]
async fn initial_attach_needs_only_record_and_metadata_read_without_remove_or_body_lookup() {
    let client = Client::new(put_receipt(&set_input(json!("T-3")), attached()));
    let (_, tool) = definition(client.clone(), ParentToolKind::Set)();
    let mut input = set_input(json!("T-3"));
    input["expected"] = json!({"parent_ticket_id":null,"last_operation_key":null});
    let args = arguments(json!({
        "expected": {
            "parent_ticket_id": {"$case": "null"},
            "last_operation_key": {"$case": "null"}
        },
        "parent": {"$case": "value", "value": "/cases/T-3"},
        "operation_key": "same-key"
    }));
    for id in ["internalchild", "T-3"] {
        client.grant("ticket.relation.record", id);
    }
    let wip = handler(client.clone());
    // Record grants never imply metadata read. Missing either endpoint rejects before PUT.
    assert!(
        tool.execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
    );
    assert!(wip.call("parent_set", &args, context()).await.is_err());
    assert!(client.requests.lock().unwrap().is_empty());
    client.grant("ticket.relation.read", "internalchild");
    assert!(
        tool.execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
    );
    assert!(wip.call("parent_set", &args, context()).await.is_err());
    assert!(client.requests.lock().unwrap().is_empty());
    client.grant("ticket.relation.read", "T-3");
    tool.execute(&input.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
    wip.call("parent_set", &args, context())
        .await
        .unwrap_or_else(|_| panic!("WIP parent_set rejected authorized mutation"));
    assert_eq!(client.writes().len(), 2);
    client.assert_set_requests("internalchild", None);
    let checks = client.authority.authorizations.lock().unwrap();
    assert!(checks.iter().all(|check| matches!(
        check.operation.as_str(),
        "ticket.relation.record" | "ticket.relation.read"
    )));
    drop(checks);
    for write in client.writes() {
        let body: Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body,
            json!({"expected":input["expected"],"parent":"T-3","operation_key":"same-key"})
        );
    }
}

#[tokio::test]
async fn unlink_needs_metadata_read_on_child_and_remove_on_child_old_only() {
    let input = set_input(Value::Null);
    let client = Client::new(put_receipt(&input, detached(json!("same-key"))));
    let (_, tool) = definition(client.clone(), ParentToolKind::Set)();
    let args = native_set(json!({"$case":"null"}));
    let wip = handler(client.clone());
    for id in ["internalchild", "internalold"] {
        client.grant("ticket.relation.remove", id);
    }
    assert!(
        tool.execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
    );
    assert!(wip.call("parent_set", &args, context()).await.is_err());
    assert!(client.requests.lock().unwrap().is_empty());
    client.grant("ticket.relation.read", "internalchild");
    tool.execute(&input.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
    wip.call("parent_set", &args, context())
        .await
        .unwrap_or_else(|_| panic!("WIP parent_set rejected authorized mutation"));
    assert_eq!(client.writes().len(), 2);
    client.assert_set_requests("internalchild", None);
    let checks = client.authority.authorizations.lock().unwrap();
    assert!(checks.iter().all(|check| matches!(
        check.operation.as_str(),
        "ticket.relation.remove" | "ticket.relation.read"
    )));
    assert!(!checks.iter().any(|check| {
        check.operation == "ticket.relation.read" && check.resource == ticket("internalold")
    }));
}

async fn check_receipt(input: Value, link: Value, valid: bool) {
    check_put(&input, put_receipt(&input, link), valid).await;
}

// Exercise the same synthetic PUT receipt through both public entry points.
async fn check_put(input: &Value, mut response: Value, valid: bool) {
    let client = Client::new(response.clone());
    let child = input["ticket"].as_str().unwrap();
    let parent = input["parent"].as_str();
    let old = input["expected"]["parent_ticket_id"].as_str();
    let compared_parent = old.and(parent);
    client.grant("ticket.relation.read", child);
    client.grant("ticket.relation.record", child);
    client.grant("ticket.relation.remove", child);
    client.grant("ticket.relation.remove", "internalold");
    for endpoint in parent
        .into_iter()
        .chain(compared_parent.map(|reference| parent_identity(reference).0))
    {
        client.grant("ticket.relation.read", endpoint);
        client.grant("ticket.relation.record", endpoint);
    }
    let nullable = |value: &Value| match value.as_str() {
        Some(value) => json!({"$case":"value", "value":value}),
        None => json!({"$case":"null"}),
    };
    let args = arguments(json!({
        "expected": {
            "parent_ticket_id": nullable(&input["expected"]["parent_ticket_id"]),
            "last_operation_key": nullable(&input["expected"]["last_operation_key"])
        },
        "parent": nullable(&json!(parent.map(|id| format!("/cases/{id}")))),
        "operation_key": input["operation_key"]
    }));
    let (_, tool) = definition(client.clone(), ParentToolKind::Set)();
    let direct = tool
        .execute(&input.to_string(), ToolExecutionContext::direct())
        .await;
    // Count Host requests separately from the optional relation.remove comparison GET.
    let checks = match (old, parent) {
        (None, None) => 4,
        (Some(_), None) => 6,
        (None, Some(_)) => 8,
        (Some(id), Some(reference)) if id == parent_identity(reference).0 => 11,
        (Some(_), Some(_)) => 15,
    };
    assert_eq!(
        client.authority.authorizations.lock().unwrap().len(),
        checks
    );
    let mut wip = handler(client.clone());
    wip.ticket_reference = child.into();
    let native = wip.call("parent_set", &args, context()).await;
    assert_eq!(
        client.authority.authorizations.lock().unwrap().len(),
        2 * checks
    );
    client.assert_set_requests(child, compared_parent);
    let writes = client.writes();
    assert_eq!(writes[0], writes[1]);
    let body: Value = serde_json::from_str(writes[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({
            "expected": input["expected"],
            "parent": input["parent"],
            "operation_key": input["operation_key"]
        })
    );
    if valid {
        response.as_object_mut().unwrap().remove("binding").unwrap();
        let output = direct.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(output.content.as_deref().unwrap()).unwrap(),
            response
        );
        let Ok(output) = native else {
            panic!("valid WIP receipt rejected")
        };
        let WipValue::Record(fields) = output.value else {
            panic!("missing WIP envelope")
        };
        assert_eq!(fields.get("data"), Some(&json_to_wip(&response).unwrap()));
        return;
    }
    let Err(ToolError::ExecutionFailure(output)) = direct else {
        panic!("missing Tool failure")
    };
    let Err(WipOperationError::OutcomeUnknownWithFailure { message, failure }) = native else {
        panic!("missing WIP failure")
    };
    assert!(!message.contains("PRIVATE"));
    for result in [output, failure] {
        let content = result.content.as_deref().unwrap();
        assert!(!result.summary.contains("PRIVATE") && !content.contains("PRIVATE"));
        assert!(result.attachments.is_empty());
        assert_eq!(
            serde_json::from_str::<Value>(content).unwrap(),
            json!(ticket::TicketResponseFailure {
                stage: ticket::TicketResponseStage::SuccessResponse,
                status: Some(200),
                cause: ticket::TicketResponseCause::InvalidSuccess,
                operation: Some(Origin::OperationKey("same-key".into())),
            })
        );
    }
}

#[tokio::test]
async fn initial_attach_by_key_or_numeric_slug_binds_resolved_child_and_parent_in_tool_and_wip() {
    let initial = |child: &str, parent: &str| {
        let mut input = set_input(json!(parent));
        input["ticket"] = json!(child);
        input["expected"] = detached(Value::Null)["observation"].clone();
        input
    };
    for child in ["T-1", "T-95678"] {
        for parent in ["T-3", "T-91234"] {
            check_receipt(initial(child, parent), attached(), true).await;
        }
    }

    let input = initial("T-95678", "T-91234");
    let mut wrong_child = attached();
    wrong_child["ticket_id"] = json!("PRIVATE-other-child");
    check_receipt(input.clone(), wrong_child, false).await;
    let mut wrong_parent = link();
    wrong_parent["observation"]["last_operation_key"] = json!("same-key");
    wrong_parent["parent"]["title"] = json!("PRIVATE-other-parent");
    check_receipt(input, wrong_parent, false).await;
}

#[tokio::test]
async fn first_attach_requires_exact_selectors_and_consistent_binding_without_lookups() {
    let mut input = set_input(json!("T-91234"));
    input["ticket"] = json!("T-95678");
    input["expected"] = detached(Value::Null)["observation"].clone();
    check_put(&input, attached(), false).await;
    for (field, wrong) in [
        ("child", "T-1"),
        ("child_id", "PRIVATE-other-child"),
        ("parent", "T-3"),
        ("parent_id", "internalold"),
        ("parent_key", "T-2"),
        ("operation_key", "PRIVATE-other-operation"),
    ] {
        let mut response = put_receipt(&input, attached());
        response["binding"][field] = json!(wrong);
        check_put(&input, response, false).await;
    }
    for id in [" ", "internalchild"] {
        let mut response = put_receipt(&input, attached());
        response["binding"]["parent_id"] = json!(id);
        response["parent"]["id"] = json!(id);
        response["observation"]["parent_ticket_id"] = json!(id);
        check_put(&input, response, false).await;
    }
    let mut response = put_receipt(&input, attached());
    response["parent"]["resource_key"] = json!("PRIVATE-not-a-key");
    response["binding"]["parent_key"] = json!("PRIVATE-not-a-key");
    check_put(&input, response, false).await;
}

#[tokio::test]
async fn replacement_binding_must_match_both_id_and_key_used_for_remove_decision() {
    let input = set_input(json!("T-91234"));
    check_receipt(input.clone(), attached(), true).await;
    let mut response = put_receipt(&input, attached());
    response["parent"]["resource_key"] = json!("T-91234");
    response["binding"]["parent_key"] = json!("T-91234");
    check_put(&input, response, false).await;
    let mut response = put_receipt(&input, attached());
    response["binding"]["parent_id"] = json!("PRIVATE-other-id");
    response["parent"]["id"] = json!("PRIVATE-other-id");
    response["observation"]["parent_ticket_id"] = json!("PRIVATE-other-id");
    check_put(&input, response, false).await;
}

#[tokio::test]
async fn unlink_binding_requires_explicit_nulls_and_noop_binds_requested_key() {
    let input = set_input(Value::Null);
    for field in ["parent", "parent_id", "parent_key"] {
        let mut response = put_receipt(&input, detached(json!("same-key")));
        response["binding"][field] = json!("T-2");
        check_put(&input, response.clone(), false).await;
        response["binding"].as_object_mut().unwrap().remove(field);
        check_put(&input, response, false).await;
    }
    let input = set_input(json!("T-2"));
    let mut response = put_receipt(&input, link());
    response["binding"]["operation_key"] = json!("before");
    check_put(&input, response, false).await;
}

#[tokio::test]
async fn parent_receipt_binds_both_identities_and_observation_before_projection() {
    let mut input = set_input(json!("T-3"));
    input["ticket"] = json!("T-1");
    let mut historical = attached();
    historical["parent"]["title"] = json!("title at write time");
    check_receipt(input.clone(), historical, true).await;
    for (path, bad) in [
        ("/ticket_id", json!("PRIVATE-child")),
        ("/observation/parent_ticket_id", json!("internalold")),
        ("/observation/last_operation_key", json!("before")),
        ("/observation/last_operation_key", Value::Null),
        ("/parent/id", json!("internalold")),
        ("/parent/resource_key", json!("T-2")),
        ("/parent", Value::Null),
    ] {
        let mut bad_link = attached();
        bad_link["parent"]["title"] = json!("PRIVATE-title");
        *bad_link.pointer_mut(path).unwrap() = bad;
        check_receipt(input.clone(), bad_link, false).await;
    }
    let mut other = link();
    other["parent"]["title"] = json!("PRIVATE-old-parent");
    check_receipt(input.clone(), other.clone(), false).await;
    other["observation"]["last_operation_key"] = json!("same-key");
    check_receipt(set_input(Value::Null), other.clone(), false).await;
    input["expected"] = detached(Value::Null)["observation"].clone();
    other["parent"]["resource_key"] = json!("T-3");
    check_receipt(input, other, false).await;
}

#[tokio::test]
async fn only_changed_parent_advances_key_including_unlink_and_parentless_noop() {
    let input = set_input(json!("T-2"));
    check_receipt(input.clone(), link(), true).await;
    let mut advanced = link();
    advanced["observation"]["last_operation_key"] = json!("same-key");
    check_receipt(input, advanced, false).await;
    let mut input = set_input(Value::Null);
    check_receipt(input.clone(), detached(json!("same-key")), true).await;
    check_receipt(input.clone(), detached(json!("before")), false).await;
    let mut missing = detached(json!("same-key"));
    missing.as_object_mut().unwrap().remove("parent");
    check_receipt(input.clone(), missing, false).await;
    for key in [Value::Null, json!("previous-unlink")] {
        let receipt = detached(key);
        input["expected"] = receipt["observation"].clone();
        check_receipt(input.clone(), receipt, true).await;
        check_receipt(input.clone(), detached(json!("same-key")), false).await;
    }
}

#[tokio::test]
async fn children_transport_bounds_and_opaque_cursor_are_identical_on_tool_and_wip() {
    let page = json!({
        "parent_ticket_id": "internalchild",
        "items": [summary("internalold", "T-2")],
        "next_cursor": "next/+&=opaque",
        "has_more": true
    });
    let client = Client::new(page.clone());
    let (_, tool) = definition(client.clone(), ParentToolKind::Children)();
    let input = json!({"ticket":"internalchild","cursor":"page/+&=opaque","limit":1});
    assert!(
        tool.execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
    );
    assert!(client.requests.lock().unwrap().is_empty());
    client.grant("ticket.relation.read", "internalchild");
    // Parent access alone cannot disclose an unauthorized child.
    assert!(
        tool.execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .is_err()
    );
    client.grant("ticket.relation.read", "internalold");
    let result = tool
        .execute(&input.to_string(), ToolExecutionContext::direct())
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(result.content.as_deref().unwrap()).unwrap(),
        page
    );
    let projected = results::project("children_query", page, Some("internalchild"), "/cases", "")
        .unwrap_or_else(|_| panic!("WIP children_query projection failed"));
    let WipValue::Record(fields) = projected else {
        panic!("children page")
    };
    assert_eq!(
        fields.get("entry"),
        Some(&WipValue::String("/cases/internalchild".into()))
    );
    assert_eq!(
        fields.get("next_cursor"),
        Some(&WipValue::String("next/+&=opaque".into()))
    );
    assert_eq!(fields.get("has_more"), Some(&WipValue::Boolean(true)));
    let Some(WipValue::List(items)) = fields.get("items") else {
        panic!("children")
    };
    let WipValue::Record(child) = &items[0] else {
        panic!("child")
    };
    assert_eq!(
        child.get("entry"),
        Some(&WipValue::String("/cases/T-2".into()))
    );
    let wip = handler(client.clone());
    wip.call(
        "children_query",
        &arguments(json!({"page":{"cursor":"page/+&=opaque","limit":1}})),
        context(),
    )
    .await
    .unwrap_or_else(|_| panic!("WIP children_query rejected authorized page request"));
    assert!(wip.observations.lock().unwrap().content_digests.is_empty());
    let requests = client.requests.lock().unwrap();
    assert!(requests.iter().all(|r| r.method == WorkspaceRequestMethod::Get
        && r.path == "/api/w/workspace/tickets/internalchild/children?limit=1&cursor=page%2F%2B%26%3Dopaque"));
    drop(requests);
    for limit in [0, 101] {
        let before = client.requests.lock().unwrap().len();
        assert!(
            tool.execute(
                &json!({"ticket":"internalchild","limit":limit}).to_string(),
                ToolExecutionContext::direct(),
            )
            .await
            .is_err()
        );
        assert_eq!(client.requests.lock().unwrap().len(), before);
    }
    let backend = WorkspaceHttpTicketBackend::new(client.clone());
    backend
        .query_ticket_children(
            TicketIdOrSlug::from("internalchild"),
            ticket::TicketChildrenRequest {
                cursor: None,
                limit: None,
            },
        )
        .unwrap();
    assert!(
        client
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .path
            .ends_with("/children?limit=50")
    );
}

#[test]
fn children_read_checks_returned_parent_identity_not_only_requested_alias() {
    let client = Client::new(json!({
        "parent_ticket_id": "internalchild", "items": [], "next_cursor": null, "has_more": false
    }));
    client.grant("ticket.relation.read", "T-1");
    let backend = WorkspaceHttpTicketBackend::new(client.clone());
    let page = ticket::TicketChildrenRequest {
        cursor: None,
        limit: Some(1),
    };
    assert!(
        backend
            .query_ticket_children(TicketIdOrSlug::from("T-1"), page.clone())
            .is_err()
    );
    client.grant("ticket.relation.read", "internalchild");
    backend
        .query_ticket_children(TicketIdOrSlug::from("T-1"), page)
        .unwrap();
}

#[test]
fn children_adapter_rejects_oversized_server_page_without_silent_truncation() {
    let client = Client::new(json!({
        "parent_ticket_id": "T-1",
        "items": [summary("T-2", "T-2"), summary("T-3", "T-3")],
        "next_cursor": null,
        "has_more": false
    }));
    client.grant("ticket.relation.read", "T-1");
    let error = WorkspaceHttpTicketBackend::new(client)
        .query_ticket_children(
            TicketIdOrSlug::from("T-1"),
            ticket::TicketChildrenRequest {
                cursor: None,
                limit: Some(1),
            },
        )
        .unwrap_err();
    assert!(matches!(
        error,
        TicketError::Response(ticket::TicketResponseFailure {
            cause: ticket::TicketResponseCause::Oversized,
            ..
        })
    ));
}

#[test]
fn native_parent_refs_are_scoped_and_observation_null_is_not_omission() {
    for parent in ["T-3", "/tickets/T-3", "/cases/T-3/children", "/cases/O-no"] {
        assert!(
            native::input(
                "parent_set",
                &native_set(json!({"$case":"value","value":parent})),
                Some("T-1"),
                Some("ticket"),
                "/cases",
                "",
            )
            .is_err()
        );
    }
    let args = native_set(json!({"$case":"null"}));
    let command = native::input(
        "parent_set",
        &args,
        Some("T-1"),
        Some("ticket"),
        "/cases",
        "",
    )
    .unwrap_or_else(|_| panic!("native parent_set rejected explicit null parent"));
    assert_eq!(command["parent"], Value::Null);
    for field in ["parent_ticket_id", "last_operation_key"] {
        let mut args = args.clone();
        if let Some(WipValue::Record(expected)) = args.get_mut("expected") {
            expected.remove(field);
        }
        assert!(
            native::input(
                "parent_set",
                &args,
                Some("T-1"),
                Some("ticket"),
                "/cases",
                "",
            )
            .is_err()
        );
    }
    let filtered = native::input(
        "query",
        &arguments(json!({"filter":{"parent":{"$case":"parent","value":{"ticket":"/cases/T-3"}}}})),
        None,
        None,
        "/cases",
        "",
    )
    .unwrap_or_else(|_| panic!("native query rejected scoped parent filter"));
    assert_eq!(filtered["parent"], json!({"kind":"parent","ticket":"T-3"}));
    let roots = native::input(
        "query",
        &arguments(json!({"filter":{"parent":{"$case":"none"}}})),
        None,
        None,
        "/cases",
        "",
    )
    .unwrap_or_else(|_| panic!("native query rejected root-only parent filter"));
    assert_eq!(roots["parent"], json!({"kind":"none"}));
}

#[test]
fn parent_read_preserves_cas_ids_and_requires_actual_parent_resource() {
    let client = Client::new(link());
    client.grant("ticket.relation.read", "internalchild");
    let backend = WorkspaceHttpTicketBackend::new(client.clone());
    assert!(
        backend
            .get_ticket_parent(TicketIdOrSlug::from("internalchild"))
            .is_err()
    );
    client.grant("ticket.relation.read", "internalold");
    let result = backend
        .get_ticket_parent(TicketIdOrSlug::from("internalchild"))
        .unwrap();
    assert_eq!(
        result.observation.parent_ticket_id.as_deref(),
        Some("internalold")
    );
    assert_eq!(result.parent.unwrap().id, "internalold");
    assert!(
        client
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.path.ends_with("/internalchild/parent"))
    );
}

#[tokio::test]
async fn show_and_wip_read_expose_parent_observation_and_lazy_navigation() {
    let mut detail = super::super::tests::target_detail_fixture(json!([]));
    detail["resource_key"] = json!("T-1");
    detail["parent_link"] = link();
    detail["related_workers"]["ticket_id"] = json!("internalchild");
    let client = Client::new(detail);
    client.grant("ticket.read", "internalchild");
    client.grant("ticket.relation.read", "internalchild");
    let (_, tool) =
        workspace_ticket_read_definition(client.clone(), WorkspaceTicketReadKind::Show)();
    assert!(
        tool.execute(r#"{"id":"internalchild"}"#, ToolExecutionContext::direct())
            .await
            .is_err()
    );
    client.grant("ticket.relation.read", "internalold");
    let output = tool
        .execute(r#"{"id":"internalchild"}"#, ToolExecutionContext::direct())
        .await
        .unwrap();
    let value: Value = serde_json::from_str(output.content.as_deref().unwrap()).unwrap();
    assert_eq!(value["parent_link"], link());
    assert_eq!(
        value["parent_link"]["parent"]["closure_reason"],
        "not_planned"
    );
    handler(client.clone())
        .call("read", &BTreeMap::new(), context())
        .await
        .unwrap_or_else(|_| panic!("WIP read rejected authorized parent metadata"));
    let projected = results::project("read", value, Some("internalchild"), "/cases", "")
        .unwrap_or_else(|_| panic!("WIP read projection failed for parent metadata"));
    let WipValue::Record(fields) = projected else {
        panic!("envelope")
    };
    let Some(WipValue::Record(links)) = fields.get("links") else {
        panic!("links")
    };
    let Some(WipValue::List(tickets)) = links.get("tickets") else {
        panic!("tickets")
    };
    assert!(tickets.iter().any(|item| {
        matches!(
            item,
            WipValue::Record(fields)
                if fields.get("entry") == Some(&WipValue::String("/cases/T-2".into()))
        )
    }));
    // Navigation does not eagerly read the parent.
    assert!(
        client
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.path.ends_with("/internalchild/show"))
    );
}

#[tokio::test]
async fn show_rejects_missing_null_or_malformed_parent_link_without_inventing_observation() {
    for parent_link in [
        None,
        Some(Value::Null),
        Some(json!({
            "ticket_id": "internalchild",
            "observation": {"parent_ticket_id": null},
            "parent": null
        })),
    ] {
        let mut detail = super::super::tests::target_detail_fixture(json!([]));
        detail.as_object_mut().unwrap().remove("parent_link");
        if let Some(parent_link) = parent_link {
            detail["parent_link"] = parent_link;
        } else {
            detail.as_object_mut().unwrap().remove("parent_link");
        }
        let client = Client::new(detail);
        client.grant("ticket.read", "internalchild");
        client.grant("ticket.relation.read", "internalchild");
        let (_, tool) =
            workspace_ticket_read_definition(client.clone(), WorkspaceTicketReadKind::Show)();
        let error = tool
            .execute(r#"{"id":"internalchild"}"#, ToolExecutionContext::direct())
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
        assert!(
            handler(client)
                .call("read", &BTreeMap::new(), context())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn parent_query_filter_is_forwarded_unchanged_and_requires_target_not_collection_only() {
    for parent in [
        json!({"kind":"none"}),
        json!({"kind":"parent","ticket":"T-3"}),
    ] {
        let client = Client::new(json!({
            "items": [], "page": {"next_cursor": null, "has_more": false}
        }));
        client.authority.grant(
            "ticket.query",
            PermissionResource::Workspace {
                workspace_id: "workspace".into(),
            },
        );
        let (_, tool) =
            workspace_ticket_read_definition(client.clone(), WorkspaceTicketReadKind::Query)();
        let input = json!({"parent":parent,"cursor":"opaque/+&","limit":7});
        if parent["kind"] == "parent" {
            assert!(
                tool.execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err()
            );
            assert!(client.requests.lock().unwrap().is_empty());
            client.grant("ticket.relation.query", "T-3");
        }
        tool.execute(&input.to_string(), ToolExecutionContext::direct())
            .await
            .unwrap();
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/api/w/workspace/tickets/query");
        let body: Value = serde_json::from_str(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["parent"], parent);
        assert_eq!(body["cursor"], "opaque/+&");
        assert_eq!(body["limit"], 7);
    }
}

#[tokio::test]
async fn failed_parent_write_never_refreshes_cas_or_retries_as_a_new_operation() {
    for status in [409, 503] {
        let client = Arc::new(Client {
            authority: AuthorizedClient::new(json!(null)),
            requests: Mutex::new(Vec::new()),
            response: json!({"message":"reconcile current parent"}),
            status,
        });
        for id in ["internalchild", "internalold"] {
            client.grant("ticket.relation.remove", id);
        }
        client.grant("ticket.relation.read", "internalchild");
        let (_, tool) = definition(client.clone(), ParentToolKind::Set)();
        let input = set_input(Value::Null);
        for attempt in 1..=2 {
            assert!(
                tool.execute(&input.to_string(), ToolExecutionContext::direct())
                    .await
                    .is_err()
            );
            assert_eq!(client.writes().len(), attempt); // no hidden mutation retry
        }
        let writes = client.writes();
        assert_eq!(writes[0], writes[1]);
        let body: Value = serde_json::from_str(writes[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(body["expected"], input["expected"]);
        assert_eq!(body["operation_key"], "same-key");
    }
}
