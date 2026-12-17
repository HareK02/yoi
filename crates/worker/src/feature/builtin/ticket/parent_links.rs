//! Decomposition links reuse relation authority, not case or inherited grants.
//! Tool and WIP inputs converge here; the Backend owns atomic CAS, cycle checks and replay.
use super::*;

#[cfg(test)]
mod tests;

pub(super) const TOOL_NAMES: &[&str] = &["TicketParentSet", "TicketChildrenQuery"];

#[derive(Clone, Copy)]
pub(super) enum ParentToolKind {
    Set,
    Children,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetInput {
    /// Child Ticket reference. WIP binds this from the addressed item route.
    ticket: String,
    /// Exact observation from ShowTicket.parent_link; both nullable fields must be present.
    expected: ticket::TicketParentObservation,
    /// Desired parent reference, or explicit null to unlink. Never omit.
    #[serde(deserialize_with = "deserialize_required_parent")]
    #[schemars(required, schema_with = "nullable_string_schema")]
    parent: Option<String>,
    /// Stable exact-replay key; retain the full original selectors and input on retry.
    operation_key: String,
}

fn nullable_string_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    Option::<String>::json_schema(generator)
}

fn deserialize_required_parent<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ChildrenInput {
    /// Parent Ticket reference. WIP binds this from the addressed item route.
    ticket: String,
    /// Opaque cursor from this parent's previous page; keep filters and scope unchanged.
    cursor: Option<String>,
    /// Bounded direct children, 1..=100; defaults to 50. Not a recursive tree expansion.
    #[schemars(range(min = 1, max = 100))]
    limit: Option<usize>,
}

impl ParentToolKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Set => TOOL_NAMES[0],
            Self::Children => TOOL_NAMES[1],
        }
    }
    fn schema(self) -> Value {
        match self {
            Self::Set => json!(schemars::schema_for!(SetInput)),
            Self::Children => json!(schemars::schema_for!(ChildrenInput)),
        }
    }
}

pub(super) fn description(name: &str) -> &'static str {
    match name {
        "TicketParentSet" => {
            "Atomically set, replace or unlink this Ticket's parent. Reread ShowTicket.parent_link and supply its complete expected observation, including explicit nullable parent_ticket_id and last_operation_key; the retained key fences ABA even after unlink. parent must be a Ticket reference or explicit null. Exact replay retains the same operation_key, selectors and full input and returns a historical receipt, not a fresh observation. On stale/CAS conflict reread and reconcile; on unknown outcome reconcile saved authority and retry only the exact original request, never automatically mint a new key. Requires relation.read on child and desired parent metadata before mutation, independently of mutation grants. Setting requires relation.record on child and desired parent. Unlinking, or replacing an existing old parent with a different resolved canonical ID, additionally requires relation.remove on child and expected old parent when present. First attachment and the same canonical parent require no remove grant. Links do not grant resources, inherit authority, change case, start Workers or imply parent fulfillment."
        }
        "TicketChildrenQuery" => {
            "Read a bounded stable page of this Ticket's direct children, with case state and closure reason (closed is not necessarily success). Defaults to 50, maximum 100; has_more/next_cursor explicitly mark truncation. Continue with the opaque cursor and unchanged parent/scope/limit. Requires relation.read on the addressed parent and actual returned child Tickets; collection permission grants no linked-Ticket authority. No recursive expansion, inherited grants, case changes or execution rights."
        }
        _ => unreachable!("unknown parent link tool"),
    }
}

fn required(name: &str, value: &str) -> TicketResult<()> {
    if value.trim().is_empty() {
        return Err(TicketError::Conflict(format!("{name} must not be empty")));
    }
    Ok(())
}

/// Validate without normalizing selectors or keys: exact replay fingerprints the original input.
pub(super) fn validate_set(request: &ticket::TicketParentSetRequest) -> TicketResult<()> {
    required("operation_key", &request.operation_key)?;
    for (name, value) in [
        (
            "expected.parent_ticket_id",
            &request.expected.parent_ticket_id,
        ),
        (
            "expected.last_operation_key",
            &request.expected.last_operation_key,
        ),
        ("parent", &request.parent),
    ] {
        if let Some(value) = value {
            required(name, value)?;
        }
    }
    Ok(())
}

/// Resolve only immutable identity, never body, ancestors or a fresh CAS observation.
/// The original selectors stay on the wire for exact replay.
struct LinkIdentity {
    id: String,
    resource_key: String,
}

fn resolve_identity(
    client: Arc<dyn WorkspaceClient>,
    base: &str,
    reference: &TicketIdOrSlug,
) -> TicketResult<LinkIdentity> {
    authorize_ticket_item(client.as_ref(), "ticket.relation.read", reference)?;
    let reply = WorkspaceHttpTicketBackend::send(
        client,
        WorkspaceRequestMethod::Get,
        format!(
            "{base}/{}/link-summary",
            WorkspaceHttpTicketBackend::ticket_path(reference),
        ),
        None,
    )?;
    let summary: ticket::TicketLinkSummary = reply.parse()?;
    if summary.id.trim().is_empty()
        || !is_canonical_ticket_resource_key(&summary.resource_key)
        || matches!(reference, TicketIdOrSlug::Id(id) if id != &summary.id)
    {
        return Err(reply.invalid());
    }
    Ok(LinkIdentity {
        id: summary.id,
        resource_key: summary.resource_key,
    })
}

pub(super) struct SetTarget<'a> {
    child: &'a TicketIdOrSlug,
    compared_parent: Option<LinkIdentity>,
}

impl SetTarget<'_> {
    /// A replay is a historical receipt: compare identities, not mutable summary fields.
    pub(super) fn receipt(
        &self,
        reply: &Reply,
        request: &ticket::TicketParentSetRequest,
    ) -> TicketResult<ticket::TicketParentLink> {
        // A missing parent is not an explicit unlink receipt. The shared read
        // DTO alone would deserialize both as None.
        #[derive(Deserialize)]
        struct Receipt {
            ticket_id: String,
            observation: ticket::TicketParentObservation,
            #[serde(deserialize_with = "Deserialize::deserialize")]
            parent: Option<ticket::TicketLinkSummary>,
            binding: server_api::TicketParentBinding,
        }
        let link: Receipt = reply.parse()?;
        let binding = &link.binding;
        // Query selectors can be slugs even when they look like resource keys.
        let child = match self.child {
            TicketIdOrSlug::Id(id) if id != &binding.child_id => return Err(reply.invalid()),
            TicketIdOrSlug::Id(value)
            | TicketIdOrSlug::Slug(value)
            | TicketIdOrSlug::Query(value) => value,
        };
        if &binding.child != child
            || binding.parent != request.parent
            || binding.operation_key != request.operation_key
            || binding.child_id.trim().is_empty()
            || link.ticket_id != binding.child_id
        {
            return Err(reply.invalid());
        }
        let parent_id = match (&request.parent, &link.parent) {
            (None, None) if binding.parent_id.is_none() && binding.parent_key.is_none() => None,
            (Some(selector), Some(parent)) => {
                if selector == child
                    || parent.id.trim().is_empty()
                    || parent.id == link.ticket_id
                    || !is_canonical_ticket_resource_key(&parent.resource_key)
                    || binding.parent_id.as_ref() != Some(&parent.id)
                    || binding.parent_key.as_ref() != Some(&parent.resource_key)
                    || self.compared_parent.as_ref().is_some_and(|compared| {
                        compared.id != parent.id || compared.resource_key != parent.resource_key
                    })
                {
                    return Err(reply.invalid());
                }
                Some(parent.id.as_str())
            }
            _ => return Err(reply.invalid()),
        };
        let last_key = if request.expected.parent_ticket_id.as_deref() == parent_id {
            request.expected.last_operation_key.as_deref()
        } else {
            Some(request.operation_key.as_str())
        };
        if link.observation.parent_ticket_id.as_deref() != parent_id
            || link.observation.last_operation_key.as_deref() != last_key
        {
            return Err(reply.invalid());
        }
        Ok(ticket::TicketParentLink {
            ticket_id: link.ticket_id,
            observation: link.observation,
            parent: link.parent,
        })
    }
}

pub(super) fn authorize_set<'a>(
    client: Arc<dyn WorkspaceClient>,
    base: &str,
    child: &'a TicketIdOrSlug,
    request: &ticket::TicketParentSetRequest,
) -> TicketResult<SetTarget<'a>> {
    let mut references = vec![("ticket.relation.read", child.clone())];
    authorize_ticket_item(client.as_ref(), "ticket.relation.read", child)?;
    let desired = if let Some(parent) = &request.parent {
        let parent = TicketIdOrSlug::from(parent.as_str());
        for reference in [child, &parent] {
            authorize_ticket_item(client.as_ref(), "ticket.relation.record", reference)?;
            references.push(("ticket.relation.record", reference.clone()));
        }
        // The receipt exposes desired-parent metadata. Mutation authority is not read
        // authority, so reject before PUT instead of denying after a successful write.
        authorize_ticket_item(client.as_ref(), "ticket.relation.read", &parent)?;
        references.push(("ticket.relation.read", parent.clone()));
        if request.expected.parent_ticket_id.is_some() {
            Some(resolve_identity(client.clone(), base, &parent)?)
        } else {
            // First attachment has no old edge to remove. No identity/body lookup is
            // needed to decide its grants; Host authorization resolves the references.
            None
        }
    } else {
        None
    };
    let remove = request.parent.is_none()
        || (request.expected.parent_ticket_id.is_some()
            && request.expected.parent_ticket_id.as_ref() != desired.as_ref().map(|p| &p.id));
    if remove {
        authorize_ticket_item(client.as_ref(), "ticket.relation.remove", child)?;
        references.push(("ticket.relation.remove", child.clone()));
        if let Some(old) = &request.expected.parent_ticket_id {
            let old = TicketIdOrSlug::from(old.as_str());
            authorize_ticket_item(client.as_ref(), "ticket.relation.remove", &old)?;
            references.push(("ticket.relation.remove", old));
        }
    }
    // Recheck the explicit resources immediately before the write. The resolved desired
    // ID is additionally guarded when comparison required a metadata lookup. Do not
    // rewrite any wire selector, observation or replay key with resolved identity.
    for (operation, reference) in references {
        authorize_ticket_item(client.as_ref(), operation, &reference)?;
    }
    if let Some(desired) = &desired {
        let desired = TicketIdOrSlug::Id(desired.id.clone());
        authorize_ticket_item(client.as_ref(), "ticket.relation.record", &desired)?;
        authorize_ticket_item(client.as_ref(), "ticket.relation.read", &desired)?;
    }
    Ok(SetTarget {
        child,
        compared_parent: desired,
    })
}

pub(super) fn children_endpoint(
    base: &str,
    id: &TicketIdOrSlug,
    request: &ticket::TicketChildrenRequest,
) -> TicketResult<String> {
    let limit = request.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(TicketError::Conflict("limit must be in 1..=100".into()));
    }
    let mut endpoint = format!(
        "{base}/{}/children?limit={limit}",
        WorkspaceHttpTicketBackend::ticket_path(id),
    );
    if let Some(cursor) = &request.cursor {
        required("cursor", cursor)?;
        endpoint.push_str("&cursor=");
        endpoint.push_str(&WorkspaceHttpTicketBackend::ticket_path(
            &TicketIdOrSlug::Id(cursor.clone()),
        ));
    }
    Ok(endpoint)
}

pub(super) fn authorize_link(
    client: &dyn WorkspaceClient,
    link: &ticket::TicketParentLink,
) -> TicketResult<()> {
    authorize_ticket_item(
        client,
        "ticket.relation.read",
        &TicketIdOrSlug::from(link.ticket_id.as_str()),
    )?;
    if let Some(parent) = &link.parent {
        authorize_ticket_item(
            client,
            "ticket.relation.read",
            &TicketIdOrSlug::from(parent.id.as_str()),
        )?;
    }
    Ok(())
}

pub(super) fn project_detail(
    client: &dyn WorkspaceClient,
    value: Value,
    reply: &Reply,
) -> Result<Value, ToolError> {
    let invalid = || ticket::tool::backend_error("ShowTicket", reply.invalid());
    let parent_link: ticket::TicketParentLink =
        serde_json::from_value(value.get("parent_link").cloned().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
    authorize_link(client, &parent_link)
        .map_err(|error| ticket::tool::backend_error("Ticket parent link", error))?;
    let detail = project_ticket_detail(value).map_err(|_| invalid())?;
    serde_json::to_value(detail).map_err(|error| ToolError::Internal(error.to_string()))
}

#[derive(Clone)]
struct ParentTool {
    client: Arc<dyn WorkspaceClient>,
    kind: ParentToolKind,
}

#[async_trait]
impl Tool for ParentTool {
    async fn execute(&self, input: &str, _: ToolExecutionContext) -> Result<ToolOutput, ToolError> {
        let value = serde_json::from_str(input)
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
        let result = execute_value(self.client.clone(), self.kind.name(), value)
            .expect("registered parent tool")?;
        Ok(ToolOutput {
            summary: self.kind.name().into(),
            content: Some(result.to_string()),
            attachments: Vec::new(),
        })
    }
}

pub(super) fn execute_value(
    client: Arc<dyn WorkspaceClient>,
    name: &str,
    input: Value,
) -> Option<Result<Value, ToolError>> {
    if !TOOL_NAMES.contains(&name) {
        return None;
    }
    Some((|| {
        let backend = WorkspaceHttpTicketBackend::new(client);
        let parse = |error: serde_json::Error| ToolError::InvalidArgument(error.to_string());
        let failure = |error: TicketError| ticket::tool::backend_error(name, error);
        let invalid = |error: TicketError| ToolError::InvalidArgument(error.to_string());
        match name {
            "TicketParentSet" => {
                let input: SetInput = serde_json::from_value(input).map_err(parse)?;
                required("ticket", &input.ticket).map_err(invalid)?;
                let request = ticket::TicketParentSetRequest {
                    expected: input.expected,
                    parent: input.parent,
                    operation_key: input.operation_key,
                };
                validate_set(&request).map_err(invalid)?;
                let result = backend
                    .set_ticket_parent(TicketIdOrSlug::from(input.ticket.as_str()), request)
                    .map_err(failure)?;
                Ok(json!(result))
            }
            "TicketChildrenQuery" => {
                let input: ChildrenInput = serde_json::from_value(input).map_err(parse)?;
                required("ticket", &input.ticket).map_err(invalid)?;
                let request = ticket::TicketChildrenRequest {
                    cursor: input.cursor,
                    limit: input.limit,
                };
                let id = TicketIdOrSlug::from(input.ticket.as_str());
                children_endpoint("", &id, &request).map_err(invalid)?;
                let result = backend
                    .query_ticket_children(id, request)
                    .map_err(failure)?;
                Ok(json!(result))
            }
            _ => unreachable!(),
        }
    })())
}

pub(super) fn definition(client: Arc<dyn WorkspaceClient>, kind: ParentToolKind) -> ToolDefinition {
    Arc::new(move || {
        (
            ToolMeta::new(kind.name())
                .description(description(kind.name()))
                .input_schema(kind.schema()),
            Arc::new(ParentTool {
                client: client.clone(),
                kind,
            }) as Arc<dyn Tool>,
        )
    })
}
