//! Post ownership is independent of Ticket requirement-authoring authority.
//! The Host resolves stable identities before storage and before display-name projection;
//! missing legacy authors and delegated Workers never inherit another principal's posts.
use super::*;
use ticket::TicketConversationPrincipal;

pub(crate) struct Editor {
    legacy: String,
    conversation: Option<String>,
}

fn principal_author(principal: &TicketConversationPrincipal) -> String {
    match principal {
        TicketConversationPrincipal::User { account_id } => format!("user:{account_id}"),
        TicketConversationPrincipal::Subject { subject_id } => format!("subject:{subject_id}"),
    }
}

impl Editor {
    pub(super) fn authenticated(
        api: &WorkspaceApi,
        context: Option<&server_api::ServerRequestContext>,
        source: Option<&WorkerMutationSource>,
        ticket_id: &str,
    ) -> ApiResult<Self> {
        if let Some(source) = source {
            subject_authorization::authorize(
                api,
                source,
                &server_api::authorization::OperationAuthorizationRequest {
                    operation: "ticket.edit_post".into(),
                    resource: server_api::authorization::PermissionResource::Ticket {
                        workspace_id: api.workspace_id().into(),
                        ticket_id: ticket_id.into(),
                    },
                },
            )?;
            return Ok(Self {
                legacy: format!("worker:{}/{}", source.runtime_id, source.worker_id),
                conversation: subject_authorization::current_body_subject(api, source)?
                    .map(|id| format!("subject:{id}")),
            });
        }
        let context = context.ok_or_else(|| {
            Error::WorkspacePermissionDenied("Post edits require an authenticated editor".into())
        })?;
        let actor = context.actor.as_ref().ok_or_else(|| {
            Error::WorkspacePermissionDenied("Post edits require an authenticated editor".into())
        })?;
        if !api
            .store
            .workspace_account_has_access(api.workspace_id(), &actor.account_id)?
        {
            return Err(Error::WorkspacePermissionDenied(
                "Current Workspace membership required".into(),
            )
            .into());
        }
        Ok(Self::for_user(actor)?)
    }

    // The store caller must establish current Workspace access before use.
    pub(crate) fn for_user(actor: &RequestActor) -> Result<Self> {
        Ok(Self {
            legacy: ticket_user_author(actor)?,
            conversation: Some(format!("user:{}", actor.account_id)),
        })
    }

    fn author_for(&self, post: &server_api::TicketEventDetail) -> Option<&str> {
        if !post.is_initial && post.attributes.contains_key("conversation_author") {
            self.conversation.as_deref()
        } else {
            Some(&self.legacy)
        }
    }

    pub(super) fn can_edit(&self, post: &server_api::TicketEventDetail) -> bool {
        if post.kind != "comment" {
            return false;
        }
        if post.is_initial {
            return true;
        }
        let owner = if let Some(value) = post.attributes.get("conversation_author") {
            serde_json::from_str::<TicketConversationPrincipal>(value)
                .ok()
                .map(|principal| principal_author(&principal))
        } else {
            post.author.clone()
        };
        owner
            .as_deref()
            .is_some_and(|owner| self.author_for(post) == Some(owner))
    }

    pub(crate) fn authorize(&self, post: &ticket::TicketEvent) -> Result<String> {
        if post.kind != ticket::TicketEventKind::Comment {
            return Err(Error::Ticket(ticket::TicketError::Conflict(
                "only comment posts can be edited".into(),
            ))
            .into());
        }
        let detail = crate::authority::ticket_event_detail(0, post);
        if !self.can_edit(&detail) {
            return Err(Error::WorkspacePermissionDenied(
                "Only the original author may edit a discussion comment".into(),
            )
            .into());
        }
        Ok(self
            .author_for(&detail)
            .expect("authorized editor identity")
            .to_owned())
    }
}

pub(crate) fn project<'a>(
    editor: Option<&Editor>,
    posts: impl Iterator<Item = &'a mut server_api::TicketEventDetail>,
) {
    for post in posts {
        post.editable = editor.is_some_and(|editor| editor.can_edit(post));
    }
}

// A failed load can be specific to one Ticket. Only disclose that failure to
// a current reader/editor. Resolve identity without reloading the broken body;
// never use this check as authorization for a write.
fn can_disclose_read_failure(
    api: &WorkspaceApi,
    context: Option<&server_api::ServerRequestContext>,
    source: Option<&WorkerMutationSource>,
    id: &TicketIdOrSlug,
) -> bool {
    let Some(source) = source else {
        return context
            .and_then(|ctx| ctx.actor.as_ref())
            .is_some_and(|actor| {
                matches!(
                    api.store
                        .workspace_account_has_access(api.workspace_id(), &actor.account_id),
                    Ok(true)
                )
            });
    };
    let reference = match id {
        TicketIdOrSlug::Id(value) | TicketIdOrSlug::Slug(value) | TicketIdOrSlug::Query(value) => {
            value
        }
    };
    let Ok(ticket_id) = resolve_workspace_ticket_reference(api, api.workspace_id(), reference)
    else {
        return false;
    };
    ["ticket.read", "ticket.edit_post"]
        .into_iter()
        .all(|operation| {
            matches!(
                subject_authorization::authorize_scope(
                    api,
                    source,
                    &server_api::authorization::OperationAuthorizationRequest {
                        operation: operation.into(),
                        resource: server_api::authorization::PermissionResource::Ticket {
                            workspace_id: api.workspace_id().into(),
                            ticket_id: ticket_id.clone(),
                        },
                    },
                ),
                Ok(Some(_))
            )
        })
}

pub(super) fn preimage_error(
    api: &WorkspaceApi,
    context: Option<&server_api::ServerRequestContext>,
    source: Option<&WorkerMutationSource>,
    id: &TicketIdOrSlug,
    event_ref: &str,
    error: ticket::TicketError,
) -> ApiError {
    if matches!(
        error,
        ticket::TicketError::NotFound(_) | ticket::TicketError::Ambiguous { .. }
    ) || !can_disclose_read_failure(api, context, source, id)
    {
        return Error::Ticket(ticket::TicketError::NotFound(event_ref.to_owned())).into();
    }
    preimage_unavailable()
}

pub(super) fn preimage_unavailable() -> ApiError {
    read_failure(
        "ticket_post_preimage_unavailable",
        "Could not read the Ticket before editing; this edit was not attempted.",
        Error::Store,
    )
}

pub(super) fn projection_error(error: ApiError) -> ApiError {
    // A successful transaction can also be a no-op. A later read is not a receipt.
    read_failure(
        "ticket_post_projection_unavailable",
        "Edit transaction succeeded but Ticket detail is unavailable. Read the same post with current access; do not edit again to verify. Later edits may obscure this result.",
        if api_error_status(&error.error) == StatusCode::FORBIDDEN {
            Error::WorkspacePermissionDenied
        } else {
            Error::Store
        },
    )
}

fn read_failure(
    code: &'static str,
    explanation: &'static str,
    classify: fn(String) -> Error,
) -> ApiError {
    // The HTTP failure log already records the status and safe diagnostic.
    ApiError::with_diagnostics(
        classify(explanation.into()),
        vec![settings_diagnostic(
            code,
            HostDiagnosticSeverity::Error,
            explanation,
        )],
    )
}
