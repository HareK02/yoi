//! Conversation membership is context, not Assignment, work or resource authority.
//! All identities come from current authenticated sources and local directories.
//! The original post input and its notification source commit in one transaction;
//! edits and exact operation replay do not create new delivery attempts.
use super::*;
use server_api::{
    TicketConversationCandidate, TicketConversationDirectory, TicketConversationDirectoryQuery,
};
use ticket::{
    TicketConversationComment, TicketConversationCommentReceipt, TicketConversationPrincipal,
};

fn permission(
    api: &WorkspaceApi,
    ticket: &str,
    operation: &str,
) -> server_api::authorization::OperationAuthorizationRequest {
    server_api::authorization::OperationAuthorizationRequest {
        operation: operation.into(),
        resource: server_api::authorization::PermissionResource::Ticket {
            workspace_id: api.workspace_id().into(),
            ticket_id: ticket.into(),
        },
    }
}

fn source(
    api: &WorkspaceApi,
    context: &server_api::ServerRequestContext,
    ticket: &str,
    operation: &str,
) -> ApiResult<TicketConversationPrincipal> {
    let headers =
        contract_request_headers(context).map_err(|error| Error::Config(error.message))?;
    if let Some(worker) = authenticated_ticket_worker_source(&headers, context)? {
        subject_authorization::authorize(api, &worker, &permission(api, ticket, operation))?;
        let subject_id = subject_authorization::current_body_subject(api, &worker)?
            .ok_or_else(|| Error::WorkspacePermissionDenied("Conversation publication requires the authenticated current Subject body, not a delegated Worker".into()))?;
        return Ok(TicketConversationPrincipal::Subject { subject_id });
    }
    let actor = context.actor.as_ref().ok_or_else(|| {
        Error::WorkspacePermissionDenied(
            "Conversation requires an authenticated User or Subject".into(),
        )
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
    Ok(TicketConversationPrincipal::User {
        account_id: actor.account_id.clone(),
    })
}

fn recipient(
    api: &WorkspaceApi,
    ticket: &str,
    principal: &TicketConversationPrincipal,
) -> ApiResult<()> {
    match principal {
        TicketConversationPrincipal::User { account_id } => {
            if !api
                .store
                .workspace_account_has_access(api.workspace_id(), account_id)?
            {
                return Err(Error::WorkspacePermissionDenied(
                    "Conversation recipient is unavailable in this Workspace".into(),
                )
                .into());
            }
        }
        TicketConversationPrincipal::Subject { subject_id } => {
            subject_authorization::authorize_subject_operation(
                api,
                subject_id,
                &permission(api, ticket, "ticket.read"),
            )?;
        }
    }
    Ok(())
}

pub(super) fn append_on_host(
    api: &WorkspaceApi,
    context: &server_api::ServerRequestContext,
    workspace: &str,
    reference: &str,
    mut comment: TicketConversationComment,
) -> ApiResult<TicketConversationCommentReceipt> {
    validate_workspace_scope(api, workspace)?;
    let ticket_id = resolve_workspace_ticket_reference(api, workspace, reference)?;
    // Never trust or retain an actor supplied by an HTTP client or model.
    comment.author = Some(source(api, context, &ticket_id, "ticket.event.add")?);
    for principal in &comment.mentions {
        recipient(api, &ticket_id, principal)?;
    }
    let inserted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_inserted = inserted.clone();
    let hook_api = api.clone();
    let hook_context = context.clone();
    let hook_comment = comment.clone();
    let backend = browser_ticket_backend(api)?.with_mutation_hook(Arc::new(move |conn, event| {
        let check = || -> ApiResult<()> {
            let author = source(
                &hook_api,
                &hook_context,
                &event.ticket_id,
                "ticket.event.add",
            )?;
            if Some(&author) != hook_comment.author.as_ref() {
                return Err(Error::WorkspacePermissionDenied(
                    "Subject publication source changed".into(),
                )
                .into());
            }
            for principal in &hook_comment.mentions {
                recipient(&hook_api, &event.ticket_id, principal)?;
            }
            Ok(())
        };
        check().map_err(|error| ticket::TicketError::Conflict(error.to_string()))?;
        ticket_conversation_delivery::capture(conn, event)?;
        hook_inserted.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }));
    let receipt = backend
        .conversation_comment(TicketIdOrSlug::Id(ticket_id), comment)
        .map_err(Error::from)?;
    if inserted.load(std::sync::atomic::Ordering::Relaxed) {
        // Saved post and source already committed. Delivery failure does not undo
        // publication, and replay must not interpret missing ACK as resend authority.
        for principal in &receipt.mentions {
            if let TicketConversationPrincipal::User { account_id } = principal {
                let _ = api.user_notification_changes.send(account_id.clone());
            }
        }
        ticket_conversation_delivery::dispatch_post(api, &receipt);
    }
    Ok(receipt)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DirectoryCursor {
    workspace_id: String,
    ticket_id: String,
    user_after: Option<String>,
    subject_after: Option<(String, String)>,
    users_done: bool,
    subjects_done: bool,
}

fn candidate(
    api: &WorkspaceApi,
    principal: TicketConversationPrincipal,
) -> ApiResult<TicketConversationCandidate> {
    let display_name = match &principal {
        TicketConversationPrincipal::User { account_id } => api.config_store.with_conn(|conn| {
            conn.query_row("SELECT COALESCE(NULLIF(display_name,''),handle) FROM accounts WHERE account_id=?1 AND kind='user'", [account_id], |row| row.get::<_,String>(0)).map_err(Into::into)
        })?,
        TicketConversationPrincipal::Subject { subject_id } => {
            open_subjektiv_store(api)?.subject(subject_id).map_err(subjektiv_store_error)?
                .ok_or_else(|| Error::WorkspacePermissionDenied("Conversation member is unavailable".into()))?.role.as_str().to_owned()
        }
    };
    Ok(TicketConversationCandidate::new(principal, display_name))
}

pub(super) fn directory_on_host(
    api: &WorkspaceApi,
    context: &server_api::ServerRequestContext,
    workspace: &str,
    reference: &str,
    query: TicketConversationDirectoryQuery,
    members_only: bool,
) -> ApiResult<TicketConversationDirectory> {
    validate_workspace_scope(api, workspace)?;
    let ticket_id = resolve_workspace_ticket_reference(api, workspace, reference)?;
    source(api, context, &ticket_id, "ticket.read")?;
    if members_only {
        let record = browser_ticket_backend(api)?
            .show(TicketIdOrSlug::Id(ticket_id.clone()))
            .map_err(Error::from)?;
        let candidates = ticket::ticket_conversation_members(&record)
            .into_iter()
            .filter(|principal| recipient(api, &ticket_id, principal).is_ok())
            .map(|principal| candidate(api, principal))
            .collect::<ApiResult<Vec<_>>>()?;
        return Ok(TicketConversationDirectory {
            candidates,
            next_cursor: None,
        });
    }
    let mut cursor = query
        .cursor
        .as_deref()
        .map(|value| {
            decode_subjektiv_cursor::<DirectoryCursor>("ticket-conversation-directory", value)
        })
        .transpose()?
        .unwrap_or_else(|| DirectoryCursor {
            workspace_id: workspace.into(),
            ticket_id: ticket_id.clone(),
            ..Default::default()
        });
    if cursor.workspace_id != workspace || cursor.ticket_id != ticket_id {
        return Err(
            Error::InvalidInput("Conversation directory cursor scope changed".into()).into(),
        );
    }
    let mut candidates = Vec::new();
    if !cursor.users_done {
        // Purpose-specific minimal directory: no owner flag, membership grant,
        // email, management CAS, or owner-only member-list response is exposed.
        let users = api.config_store.with_conn(|conn| {
            let mut statement = conn.prepare("SELECT a.account_id,COALESCE(NULLIF(a.display_name,''),a.handle) FROM workspaces w JOIN accounts a ON a.kind='user' AND (a.account_id=w.owner_account_id OR EXISTS(SELECT 1 FROM workspace_members m WHERE m.workspace_id=w.workspace_id AND m.account_id=a.account_id)) WHERE w.workspace_id=?1 AND w.state='active' AND (?2 IS NULL OR a.account_id>?2) AND NOT EXISTS(SELECT 1 FROM users u JOIN user_activations p ON p.user_id=u.user_id WHERE u.account_id=a.account_id) ORDER BY a.account_id LIMIT 51")?;
            Ok(statement.query_map(rusqlite::params![workspace, cursor.user_after], |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?)))?.collect::<std::result::Result<Vec<_>,_>>()?)
        })?;
        cursor.users_done = users.len() <= 50;
        for (account_id, display_name) in users.into_iter().take(50) {
            cursor.user_after = Some(account_id.clone());
            candidates.push(TicketConversationCandidate::new(
                TicketConversationPrincipal::User { account_id },
                display_name,
            ));
        }
    }
    if !cursor.subjects_done {
        let page = open_subjektiv_store(api)?
            .list_subjects_after(
                50,
                cursor
                    .subject_after
                    .as_ref()
                    .map(|(at, id)| (at.as_str(), id.as_str())),
            )
            .map_err(subjektiv_store_error)?;
        cursor.subjects_done = !page.has_more;
        for subject in page.items {
            cursor.subject_after = Some((subject.created_at, subject.id.clone()));
            let principal = TicketConversationPrincipal::Subject {
                subject_id: subject.id,
            };
            if recipient(api, &ticket_id, &principal).is_ok() {
                candidates.push(TicketConversationCandidate::new(
                    principal,
                    subject.role.as_str().to_owned(),
                ));
            }
        }
    }
    let next_cursor = if cursor.users_done && cursor.subjects_done {
        None
    } else {
        Some(encode_subjektiv_cursor(
            "ticket-conversation-directory",
            &cursor,
        )?)
    };
    Ok(TicketConversationDirectory {
        candidates,
        next_cursor,
    })
}

pub(super) fn project_post(api: &WorkspaceApi, post: &mut server_api::TicketEventDetail) {
    let label = |principal: &TicketConversationPrincipal| -> String {
        candidate(api, principal.clone())
            .map(|item| match item {
                TicketConversationCandidate::User { display_name, .. }
                | TicketConversationCandidate::Subject { display_name, .. } => display_name,
            })
            .unwrap_or_else(|_| match principal {
                TicketConversationPrincipal::User { .. } => "Unavailable User".into(),
                TicketConversationPrincipal::Subject { .. } => "Unavailable Subject".into(),
            })
    };
    if let Some(principal) = post
        .attributes
        .get("conversation_author")
        .and_then(|value| serde_json::from_str::<TicketConversationPrincipal>(value).ok())
    {
        post.author = Some(label(&principal));
    }
    if let Some(mentions) = post
        .attributes
        .get("mentions")
        .and_then(|value| serde_json::from_str::<Vec<TicketConversationPrincipal>>(value).ok())
    {
        let mentions: Vec<_> = mentions
            .into_iter()
            .map(|principal| {
                let mut value = serde_json::to_value(&principal).expect("serializable principal");
                value["display_name"] = label(&principal).into();
                value
            })
            .collect();
        post.attributes.insert(
            "mentions".into(),
            serde_json::to_string(&mentions).expect("serializable mention labels"),
        );
    }
}

pub(super) fn project_detail(api: &WorkspaceApi, detail: &mut TicketDetail) {
    project_post(api, &mut detail.initial_post);
    for post in &mut detail.events {
        project_post(api, post);
    }
}
