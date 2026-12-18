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

// Shared with Ticket candidates. Only the visible account label is searchable;
// a private field must not even influence whether a row matches.
fn directory_users(
    api: &WorkspaceApi,
    workspace: &str,
    query: &str,
    after: Option<&str>,
    limit: usize,
) -> ApiResult<Vec<(String, String)>> {
    Ok(api.config_store.with_conn(|conn| {
        let mut statement = conn.prepare(
            "SELECT a.account_id, COALESCE(NULLIF(a.display_name,''),a.handle)
             FROM workspaces w JOIN accounts a ON a.kind='user' AND (
                 a.account_id=w.owner_account_id OR EXISTS (
                     SELECT 1 FROM workspace_members m WHERE m.workspace_id=w.workspace_id AND m.account_id=a.account_id))
             WHERE w.workspace_id=?1 AND w.state='active' AND a.account_id>?2
               AND NOT EXISTS (SELECT 1 FROM users u JOIN user_activations p ON p.user_id=u.user_id WHERE u.account_id=a.account_id)
               AND (instr(lower(COALESCE(NULLIF(a.display_name,''),a.handle)),lower(?3)) OR instr(lower(a.account_id),lower(?3)))
             ORDER BY a.account_id LIMIT ?4")?;
        Ok(statement.query_map(rusqlite::params![workspace, after.unwrap_or_default(), query, limit], |row| {
            Ok((row.get(0)?,row.get(1)?))
        })?.collect::<std::result::Result<Vec<_>,_>>()?)
    })?)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchCursor {
    workspace: String,
    query: String,
    kind: Option<server_api::WorkspaceIdentityKind>,
    after: TicketConversationPrincipal,
}

// Workspace discovery has its own read grant. Eligibility for a particular
// post is neither disclosed nor cached here; append_on_host checks it at use.
pub(super) fn search_on_host(
    api: &WorkspaceApi,
    context: &server_api::ServerRequestContext,
    workspace: &str,
    request: server_api::WorkspaceIdentityQuery,
) -> ApiResult<server_api::WorkspaceIdentityPage> {
    use server_api::{WorkspaceIdentity, WorkspaceIdentityKind as Kind, WorkspaceIdentityPage};
    use ticket::TicketConversationPrincipal::{Subject, User};
    const CURSOR: &str = "workspace-identities";
    validate_workspace_scope(api, workspace)?;
    let headers =
        contract_request_headers(context).map_err(|error| Error::Config(error.message))?;
    let denied = || Error::WorkspacePermissionDenied("Current Subject body required".into());
    let worker = authenticated_ticket_worker_source(&headers, context)?.ok_or_else(denied)?;
    subject_authorization::authorize(
        api,
        &worker,
        &server_api::authorization::OperationAuthorizationRequest {
            operation: "ticket.identity.search".into(),
            resource: server_api::authorization::PermissionResource::Workspace {
                workspace_id: workspace.into(),
            },
        },
    )?;
    subject_authorization::current_body_subject(api, &worker)?.ok_or_else(denied)?;

    let limit = request
        .page_size()
        .map_err(|msg| Error::InvalidInput(msg.into()))?;
    let query = request.query.unwrap_or_default();
    let kind = request.kind;
    let after = if let Some(token) = request.cursor {
        let invalid = || Error::InvalidInput("Invalid directory cursor or filters".into());
        let cursor =
            decode_subjektiv_cursor::<SearchCursor>(CURSOR, &token).map_err(|_| invalid())?;
        if cursor.workspace != workspace
            || cursor.query != query
            || cursor.kind != kind
            || matches!(
                (&cursor.after, kind),
                (User { .. }, Some(Kind::Subject)) | (Subject { .. }, Some(Kind::User))
            )
        {
            return Err(invalid().into());
        }
        Some(cursor.after)
    } else {
        None
    };

    // One lookahead across both stores, ordered by (kind, stable ID). The
    // cursor always refers to a returned row, never an undisclosed candidate.
    let mut items = Vec::new();
    let unavailable = |_| Error::Config("Workspace directory unavailable".into());
    if kind != Some(Kind::Subject) && !matches!(after, Some(Subject { .. })) {
        let start = match &after {
            Some(User { account_id }) => Some(account_id.as_str()),
            _ => None,
        };
        let users =
            directory_users(api, workspace, &query, start, limit + 1).map_err(unavailable)?;
        items.extend(
            users
                .into_iter()
                .map(|(account_id, display_name)| WorkspaceIdentity {
                    display_name,
                    identity: User { account_id },
                }),
        );
    }
    if kind != Some(Kind::User) && items.len() <= limit {
        let start = match &after {
            Some(Subject { subject_id }) => Some(subject_id.as_str()),
            _ => None,
        };
        let subjects = open_subjektiv_store(api)?
            .search_active_subjects(&query, start, limit + 1 - items.len())
            .map_err(|_| Error::Config("Workspace directory unavailable".into()))?;
        items.extend(
            subjects
                .into_iter()
                .map(|(subject_id, display_name)| WorkspaceIdentity {
                    display_name,
                    identity: Subject { subject_id },
                }),
        );
    }
    let next_cursor = if items.len() > limit {
        items.truncate(limit);
        Some(encode_subjektiv_cursor(
            CURSOR,
            &SearchCursor {
                workspace: workspace.into(),
                query,
                kind,
                after: items[limit - 1].identity.clone(),
            },
        )?)
    } else {
        None
    };
    Ok(WorkspaceIdentityPage { items, next_cursor })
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
        let users = directory_users(api, workspace, "", cursor.user_after.as_deref(), 51)?;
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

pub(super) fn project_post(
    api: &WorkspaceApi,
    ticket_id: &str,
    post: &mut server_api::TicketEventDetail,
) {
    project_post_labels(api.workspace_id(), ticket_id, post, |principal| {
        recipient(api, ticket_id, principal).ok()?;
        candidate(api, principal.clone())
            .ok()
            .map(|item| match item {
                TicketConversationCandidate::User { display_name, .. }
                | TicketConversationCandidate::Subject { display_name, .. } => display_name,
            })
    });
}

pub(crate) fn post_principals(
    post: &server_api::TicketEventDetail,
) -> impl Iterator<Item = TicketConversationPrincipal> {
    let author = post
        .attributes
        .get("conversation_author")
        .and_then(|value| serde_json::from_str(value).ok());
    let mentions = post
        .attributes
        .get("mentions")
        .and_then(|value| serde_json::from_str::<Vec<TicketConversationPrincipal>>(value).ok());
    author.into_iter().chain(mentions.into_iter().flatten())
}

/// Render already authorized post facts. The label authority decides whether a
/// current name is visible; loss of that name never suppresses the saved post.
pub(crate) fn project_post_labels(
    workspace_id: &str,
    ticket_id: &str,
    post: &mut server_api::TicketEventDetail,
    mut visible_label: impl FnMut(&TicketConversationPrincipal) -> Option<String>,
) {
    post.attributes.remove("notification_source_event_ids");
    let mut label = |principal: &TicketConversationPrincipal| -> String {
        visible_label(principal).unwrap_or_else(|| match principal {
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
        let ids = mentions
            .iter()
            .map(|principal| {
                ticket_conversation_delivery::source_event_id(
                    workspace_id,
                    ticket_id,
                    &post.event_ref,
                    principal,
                )
            })
            .collect::<Result<Vec<_>>>();
        if let Ok(ids) = ids
            && !ids.is_empty()
        {
            post.attributes.insert(
                "notification_source_event_ids".into(),
                serde_json::to_string(&ids).expect("serializable lookup coordinates"),
            );
        }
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
    project_post(api, &detail.id, &mut detail.initial_post);
    for post in &mut detail.events {
        project_post(api, &detail.id, post);
    }
}
