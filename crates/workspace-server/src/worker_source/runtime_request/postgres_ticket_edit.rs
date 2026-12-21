//! Edit preimages, history facts and outbox entries share the Ticket writer transaction.

use server_api::{
    RequestActor, TicketDetail, TicketEventDetail, TicketPostEditRequest, TicketShowRequest,
};
use ticket::{
    MarkdownText, Ticket, TicketError, TicketItemEdit, TicketPostEdit, TicketTargetsEdit,
};
use tokio_postgres::Transaction;
use uuid::Uuid;

use super::{
    PostgresCatalog, TicketWritePreimage, lock_ticket,
    read::{self, TicketCore},
    record_changed, require_workspace_access, unavailable, validate_targets,
};
use crate::{
    Error, Result,
    server::{
        check_ticket_post_body_size,
        ticket_post_edit::{self, Editor},
        ticket_user_author,
    },
};

pub(super) fn project_editable(actor: &RequestActor, detail: &mut TicketDetail) -> Result<()> {
    // This isolated catalog has no configured Browser origin for mutations.
    let editor = (!matches!(
        actor.auth_method,
        server_api::ActorAuthMethod::BrowserSession
    ))
    .then(|| Editor::for_user(actor))
    .transpose()?;
    ticket_post_edit::project(
        editor.as_ref(),
        std::iter::once(&mut detail.initial_post).chain(detail.events.iter_mut()),
    );
    Ok(())
}

async fn detail(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
    core: TicketCore,
) -> Result<TicketDetail> {
    let mut detail = core.into_detail(TicketShowRequest::default())?;
    read::project_post_identities(tx, workspace, &mut detail).await?;
    project_editable(actor, &mut detail)?;
    Ok(detail)
}

impl PostgresCatalog {
    pub(crate) async fn edit_ticket_item(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        edit: TicketItemEdit,
    ) -> Result<Ticket> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                Ok(edit_item(tx, workspace, actor, reference, edit)
                    .await?
                    .into_ticket())
            })
            .await
    }

    pub(crate) async fn edit_ticket_detail(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        edit: TicketItemEdit,
    ) -> Result<TicketDetail> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let core = edit_item(tx, workspace, actor, reference, edit).await?;
                detail(tx, workspace, actor, core).await
            })
            .await
    }

    pub(crate) async fn edit_ticket_post(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        edit: TicketPostEdit,
    ) -> Result<(Ticket, Ticket)> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let previous = lock_ticket(
                    tx,
                    workspace,
                    reference,
                    TicketWritePreimage::RecordPost {
                        event_ref: &edit.event_ref,
                    },
                )
                .await?;
                let current = edit_post(
                    tx,
                    workspace,
                    reference,
                    &Editor::for_user(actor)?,
                    &previous,
                    &edit.event_ref,
                    PostPreimage::Body(edit.expected_body),
                    edit.body,
                )
                .await?;
                let previous = previous.into_ticket();
                Ok((
                    previous.clone(),
                    current.map_or(previous, TicketCore::into_ticket),
                ))
            })
            .await
    }

    pub(crate) async fn edit_ticket_post_detail(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        event_ref: &str,
        request: TicketPostEditRequest,
    ) -> Result<TicketDetail> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                check_ticket_post_body_size(&request.body, "Ticket post exceeds the edit limit")?;
                let previous =
                    lock_ticket(tx, workspace, reference, TicketWritePreimage::Scoped).await?;
                let current = edit_post(
                    tx,
                    workspace,
                    reference,
                    &Editor::for_user(actor)?,
                    &previous,
                    event_ref,
                    PostPreimage::Digest(request.expected_body_digest),
                    request.body.into(),
                )
                .await?;
                detail(tx, workspace, actor, current.unwrap_or(previous)).await
            })
            .await
    }

    pub(crate) async fn read_ticket_post(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        event_ref: &str,
    ) -> Result<TicketEventDetail> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let core = read::load_core(tx, workspace, reference).await?;
                let post = find_post(&core, event_ref)?;
                check_ticket_post_body_size(
                    post.body.as_str(),
                    "Ticket post exceeds the full-post read limit",
                )?;
                let sequence = if post.is_initial {
                    0
                } else {
                    // Full post routes count the initial post as sequence zero.
                    core.events
                        .iter()
                        .position(|event| event.event_ref == event_ref)
                        .expect("post was found")
                        + 1
                };
                let mut result = crate::authority::ticket_event_detail(sequence, &post);
                result.body = Some(post.body.as_str().into());
                result.body_truncated = false;
                read::project_posts(tx, workspace, &core.id, &mut [&mut result]).await?;
                let editor = (!matches!(
                    actor.auth_method,
                    server_api::ActorAuthMethod::BrowserSession
                ))
                .then(|| Editor::for_user(actor))
                .transpose()?;
                ticket_post_edit::project(editor.as_ref(), std::iter::once(&mut result));
                Ok(result)
            })
            .await
    }
}

async fn edit_item(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
    reference: &str,
    mut edit: TicketItemEdit,
) -> Result<TicketCore> {
    let author = ticket_user_author(actor)?;
    edit.author = Some(author.clone());
    edit.validate()?;
    let targets = match &edit.targets {
        Some(TicketTargetsEdit::Set { targets }) => {
            validate_targets(tx, workspace, targets).await?;
            Some(targets.as_slice())
        }
        Some(TicketTargetsEdit::Clear) => Some(&[][..]),
        None => None,
    };
    let previous = lock_ticket(tx, workspace, reference, TicketWritePreimage::Item).await?;
    let id = &previous.id;
    let body = edit.apply_body(&previous.initial_post.body)?;
    let title = edit
        .title
        .as_deref()
        .filter(|title| *title != previous.title);
    let body = body
        .as_ref()
        .filter(|body| body.as_str() != previous.initial_post.body);
    let targets = targets.filter(|targets| *targets != previous.targets);
    if title.is_none() && body.is_none() && targets.is_none() {
        return Ok(previous);
    }
    let at = now();
    if let Some(title) = title {
        validate_text(title)?;
        tx.execute(
            "UPDATE typed_tickets SET title=$3 WHERE workspace_id=$1 AND ticket_id=$2",
            &[&workspace, id, &title],
        )
        .await
        .map_err(unavailable)?;
    }
    if let Some(body) = body {
        update_post(
            tx,
            workspace,
            id,
            &previous.initial_post.event_ref,
            body,
            &at,
            &author,
        )
        .await?;
    }
    if let Some(targets) = targets {
        tx.execute(
            "DELETE FROM typed_ticket_targets WHERE workspace_id=$1 AND ticket_id=$2",
            &[&workspace, id],
        )
        .await
        .map_err(unavailable)?;
        for (index, target) in (0_i64..).zip(targets) {
            let access = target.access.as_str();
            if let Some(selector) = &target.ref_selector {
                validate_text(selector)?;
            }
            tx.execute("INSERT INTO typed_ticket_targets(workspace_id,ticket_id,ordinal,repository_key,ref_selector,access) VALUES ($1,$2,$3,$4,$5,$6)", &[&workspace,id,&index,&target.repository_key,&target.ref_selector,&access]).await.map_err(unavailable)?;
        }
    }
    let current = finish_edit(
        tx,
        workspace,
        reference,
        id,
        &author,
        &at,
        Change::Item {
            title: title.is_some(),
            body: body.map(|_| previous.initial_post.event_ref.as_str()),
            targets: targets.is_some(),
        },
    )
    .await?;
    Ok(current)
}

fn find_post(core: &TicketCore, event_ref: &str) -> Result<ticket::TicketEvent> {
    let initial = core.initial_post.event_ref == event_ref;
    let stored = if initial {
        Some(&core.initial_post)
    } else {
        core.events
            .iter()
            .find(|event| event.event_ref == event_ref)
    };
    stored
        .cloned()
        .map(|event| event.into_domain(initial))
        .ok_or_else(|| TicketError::NotFound(event_ref.into()).into())
}

enum PostPreimage {
    Body(MarkdownText),
    Digest(String),
}

async fn edit_post(
    tx: &Transaction<'_>,
    workspace: &str,
    reference: &str,
    editor: &Editor,
    previous: &TicketCore,
    event_ref: &str,
    preimage: PostPreimage,
    body: MarkdownText,
) -> Result<Option<TicketCore>> {
    let post = find_post(previous, event_ref)?;
    let author = editor.authorize(&post)?;
    let stale = match preimage {
        PostPreimage::Body(expected) if post.body != expected => Some("stale Ticket post body"),
        PostPreimage::Digest(expected)
            if crate::authority::ticket_post_body_digest(post.body.as_str()) != expected =>
        {
            Some("stale Ticket post body digest")
        }
        _ => None,
    };
    if let Some(stale) = stale {
        return Err(TicketError::Conflict(stale.into()).into());
    }
    if post.body == body {
        return Ok(None);
    }
    let at = now();
    let id = &previous.id;
    update_post(tx, workspace, id, event_ref, &body, &at, &author).await?;
    let change = if post.is_initial {
        Change::Item {
            title: false,
            body: Some(event_ref),
            targets: false,
        }
    } else {
        Change::Comment(event_ref)
    };
    Ok(Some(
        finish_edit(tx, workspace, reference, id, &author, &at, change).await?,
    ))
}

async fn update_post(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
    event_ref: &str,
    body: &MarkdownText,
    at: &str,
    editor: &str,
) -> Result<()> {
    let body = body.as_str();
    validate_text(body)?;
    let changed = tx.execute("UPDATE typed_ticket_events SET body=$4, edited_at=$5, edited_by=$6 WHERE workspace_id=$1 AND ticket_id=$2 AND event_ref=$3 AND kind='comment' AND NOT archived", &[&workspace,&id,&event_ref,&body,&at,&editor]).await.map_err(unavailable)?;
    if changed != 1 {
        return Err(TicketError::Conflict("stale Ticket post body".into()).into());
    }
    Ok(())
}

enum Change<'a> {
    Item {
        title: bool,
        body: Option<&'a str>,
        targets: bool,
    },
    Comment(&'a str),
}

async fn finish_edit(
    tx: &Transaction<'_>,
    workspace: &str,
    reference: &str,
    id: &str,
    author: &str,
    at: &str,
    change: Change<'_>,
) -> Result<TicketCore> {
    let (kind, title, source, targets) = match change {
        Change::Item {
            title,
            body,
            targets,
        } => ("content_edit", title, body, targets),
        Change::Comment(source) => ("comment_edit", false, Some(source), false),
    };
    let body = source.is_some();
    let change_id = Uuid::new_v4().simple().to_string();
    tx.execute(
        "UPDATE typed_tickets SET updated_at=$3 WHERE workspace_id=$1 AND ticket_id=$2",
        &[&workspace, &id, &at],
    )
    .await
    .map_err(unavailable)?;
    tx.execute("INSERT INTO typed_ticket_content_changes (change_id,workspace_id,ticket_id,kind,actor,at,title_changed,body_changed,targets_changed,source_event_ref) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)", &[&change_id,&workspace,&id,&kind,&author,&at,&title,&body,&targets,&source]).await.map_err(unavailable)?;
    let current = read::load_core(tx, workspace, reference).await?;
    if current.id != id {
        return Err(TicketError::Conflict("Ticket reference changed during update".into()).into());
    }
    let digest = ticket::ticket_content_digest_for_parts(
        id,
        &current.title,
        &current.initial_post.body,
        &current.targets,
    );
    record_changed(tx, workspace, id, at, &change_id, &digest).await?;
    Ok(current)
}

fn validate_text(value: &str) -> Result<()> {
    if value.contains('\0') {
        return Err(Error::InvalidInput("Ticket text must be NUL-free".into()));
    }
    Ok(())
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}
