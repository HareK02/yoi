//! Authenticated User comment writes. Worker/Subject publication is not admitted here.

use serde::Serialize;
use sha2::{Digest, Sha256};
use ticket::{
    NewTicketEvent, TicketConversationComment, TicketConversationCommentReceipt,
    TicketConversationPrincipal, TicketEventKind, TicketReference, TicketTarget,
    ticket_content_digest_for_parts,
};

use super::super::membership::visible_account_labels;
use super::{
    Error, PostgresCatalog, RequestActor, Result, TicketError, Transaction, lock_operation_key,
    record_changed, require_workspace_access, unavailable,
};
use crate::user_notifications::Target;

impl PostgresCatalog {
    /// Unkeyed AddEvent comment: no stable conversation identity, receipt or delivery.
    pub(crate) async fn add_ticket_comment(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        event: NewTicketEvent,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                require_workspace_access(tx, workspace, actor).await?;
                let ticket = LockedTicket::load(tx, workspace, reference).await?;
                if event.kind != TicketEventKind::Comment {
                    return Err(TicketError::Conflict("Expected an ordinary comment".into()).into());
                }
                if event.body.as_str().contains('\0')
                    || event.references.iter().any(|r| r.kind.contains('\0') || r.target.contains('\0'))
                {
                    return Err(Error::InvalidInput("Ticket comment must be NUL-free".into()));
                }
                // Same authenticated identity encoding as the ordinary Host post path.
                let author = format!("workspace-user:{}", json(&(&actor.account_id, &actor.user_id))?);
                let post = ticket
                    .insert_post(tx, workspace, &author, event.body.as_str(), &event.references)
                    .await?;
                tx.execute(
                    "INSERT INTO typed_ticket_event_attributes (workspace_id,ticket_id,event_index,key,value)
                     VALUES ($1,$2,$3,'source_account_id',$4),($1,$2,$3,'source_user_id',$5)",
                    &[&workspace, &ticket.id, &post.index, &actor.account_id, &actor.user_id],
                ).await.map_err(unavailable)?;
                ticket.touch_and_record(tx, workspace, &post).await
            })
            .await
    }

    /// The boolean is true only for the first committed insert, not exact replay.
    pub(crate) async fn post_ticket_comment(
        &self,
        workspace: &str,
        actor: &RequestActor,
        reference: &str,
        mut comment: TicketConversationComment,
    ) -> Result<(TicketConversationCommentReceipt, bool)> {
        self.pool()
            .transact(async |tx| {
                let author = TicketConversationPrincipal::User { account_id: actor.account_id.clone() };
                comment.author = Some(author.clone());
                comment.validate()?;
                let accounts = user_recipients(&comment)?;
                // Eligibility applies even to exact replay; no saved receipt grants access.
                authorize_conversation(tx, workspace, &actor.account_id, &accounts).await?;
                let ticket = LockedTicket::load(tx, workspace, reference).await?;
                if let Some(receipt) = replay(tx, workspace, &ticket.id, &comment).await? {
                    return Ok((receipt, false));
                }
                let mut references = accounts.iter().map(|account| TicketReference {
                    kind: "mention_user".into(), target: (*account).to_owned(),
                }).collect::<Vec<_>>();
                if let Some(reply) = &comment.reply_to {
                    if tx.query_opt(
                        "SELECT 1 FROM typed_ticket_events WHERE workspace_id=$1 AND ticket_id=$2
                         AND event_ref=$3 AND kind='comment' AND NOT archived",
                        &[&workspace, &ticket.id, reply],
                    ).await.map_err(unavailable)?.is_none() {
                        return Err(TicketError::Conflict(
                            "reply_to must reference an existing comment post in this Ticket".into(),
                        ).into());
                    }
                    references.push(TicketReference { kind: "reply_to".into(), target: reply.clone() });
                }
                let actor = format!("user:{}", actor.account_id);
                let post = ticket.insert_post(tx, workspace, &actor, comment.body.as_str(), &references).await?;
                let author_json = json(&author)?;
                let input_json = json(&comment)?;
                tx.execute(
                    "INSERT INTO typed_ticket_event_attributes (workspace_id,ticket_id,event_index,key,value)
                     VALUES ($1,$2,$3,'operation_key',$4),($1,$2,$3,'conversation_author',$5),
                            ($1,$2,$3,'conversation_comment_input',$6)",
                    &[&workspace, &ticket.id, &post.index, &comment.operation_key, &author_json, &input_json],
                ).await.map_err(unavailable)?;
                // Acquire the late Workspace cursor lock before allocating any notification IDs.
                ticket.touch_and_record(tx, workspace, &post).await?;
                capture_user_mentions(tx, workspace, &ticket, &post, &comment, &actor, &input_json).await?;
                Ok((receipt(ticket.id, post.reference, post.at, author, comment), true))
            })
            .await
    }
}

fn user_recipients(comment: &TicketConversationComment) -> Result<Vec<&str>> {
    comment
        .mentions
        .iter()
        .map(|principal| match principal {
            TicketConversationPrincipal::User { account_id } => Ok(account_id.as_str()),
            TicketConversationPrincipal::Subject { .. } => Err(Error::WorkspacePermissionDenied(
                "Subject recipients are not supported by PostgreSQL conversation posting".into(),
            )),
        })
        .collect()
}

async fn authorize_conversation(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &str,
    recipients: &[&str],
) -> Result<()> {
    let denied =
        || Error::WorkspacePermissionDenied("Current Workspace membership required".into());
    // Match the membership/activation writer lock order, for the actor and all
    // recipients together. Never hold a later user lock while waiting on an earlier one.
    if tx
        .query_opt(
            "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Err(denied());
    }
    let accounts = std::iter::once(actor)
        .chain(recipients.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    tx.query(
        "SELECT account_id FROM accounts WHERE account_id=ANY($1::text[]) ORDER BY account_id FOR SHARE",
        &[&accounts],
    ).await.map_err(unavailable)?;
    tx.query(
        "SELECT user_id FROM users WHERE account_id=ANY($1::text[]) ORDER BY user_id COLLATE \"C\" FOR SHARE",
        &[&accounts],
    ).await.map_err(unavailable)?;
    let visible = visible_account_labels(tx, workspace, &accounts).await?;
    if !visible.contains_key(actor) {
        return Err(denied());
    }
    if recipients
        .iter()
        .any(|account| !visible.contains_key(*account))
    {
        return Err(Error::WorkspacePermissionDenied(
            "Conversation recipient is unavailable in this Workspace".into(),
        ));
    }
    Ok(())
}

struct LockedTicket {
    id: String,
    case_state: String,
    title: String,
}

struct WrittenPost {
    index: i64,
    reference: String,
    at: String,
}

impl LockedTicket {
    async fn load(tx: &Transaction<'_>, workspace: &str, reference: &str) -> Result<Self> {
        let not_found = || TicketError::NotFound(reference.to_owned());
        if reference.contains('\0') {
            return Err(not_found().into());
        }
        // Use the read path's alias and ambiguity rules, then lock the parent row
        // before allocating an event index. All writers to this Ticket share it.
        let row = tx.query_opt(
            "WITH ordinary AS (
                 SELECT ticket_id FROM typed_tickets WHERE workspace_id=$1 AND (ticket_id=$2 OR slug=$2)
                 UNION SELECT resource_id FROM workspace_resource_keys
                     WHERE workspace_id=$1 AND resource_kind='ticket' AND resource_key=$2
                 LIMIT 2
             ), candidates AS (
                 SELECT ticket_id FROM ordinary
                 UNION ALL SELECT ticket_id FROM ticket_objective_origins
                     WHERE workspace_id=$1 AND resource_key=$2 AND NOT EXISTS (SELECT 1 FROM ordinary)
             )
             SELECT t.ticket_id,t.workflow_state,t.title FROM typed_tickets t JOIN candidates c USING(ticket_id)
             WHERE t.workspace_id=$1 AND (SELECT count(*) FROM candidates)=1 FOR NO KEY UPDATE OF t",
            &[&workspace, &reference],
        ).await.map_err(unavailable)?.ok_or_else(not_found)?;
        Ok(Self {
            id: row.try_get(0).map_err(unavailable)?,
            case_state: row.try_get(1).map_err(unavailable)?,
            title: row.try_get(2).map_err(unavailable)?,
        })
    }

    async fn insert_post(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        author: &str,
        body: &str,
        references: &[TicketReference],
    ) -> Result<WrittenPost> {
        let index: i64 = tx.query_one(
            "SELECT COALESCE(MAX(event_index),-1)+1 FROM typed_ticket_events WHERE workspace_id=$1 AND ticket_id=$2",
            &[&workspace, &self.id],
        ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
        let reference = format!("{}:{index}", self.id);
        let at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        tx.execute(
            "INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,author,at,heading,body)
             VALUES ($1,$2,$3,$4,'comment',$5,$6,'Comment',$7)",
            &[&workspace, &self.id, &index, &reference, &author, &at, &body],
        ).await.map_err(unavailable)?;
        if !references.is_empty() {
            let kinds = references
                .iter()
                .map(|r| r.kind.as_str())
                .collect::<Vec<_>>();
            let targets = references
                .iter()
                .map(|r| r.target.as_str())
                .collect::<Vec<_>>();
            tx.execute(
                "INSERT INTO typed_ticket_event_references (workspace_id,ticket_id,event_index,ordinal,kind,target)
                 SELECT $1,$2,$3,n-1,kind,target FROM unnest($4::text[],$5::text[]) WITH ORDINALITY AS r(kind,target,n)",
                &[&workspace, &self.id, &index, &kinds, &targets],
            ).await.map_err(unavailable)?;
        }
        Ok(WrittenPost {
            index,
            reference,
            at,
        })
    }

    async fn touch_and_record(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        post: &WrittenPost,
    ) -> Result<()> {
        let row = tx.query_one(
            "SELECT e.body,COALESCE((SELECT jsonb_agg(jsonb_build_object(
                 'repository_key',t.repository_key,'ref_selector',t.ref_selector,'access',t.access
             ) ORDER BY t.ordinal) FROM typed_ticket_targets t
             WHERE t.workspace_id=$1 AND t.ticket_id=$2),'[]'::jsonb)::text
             FROM typed_ticket_events e WHERE e.workspace_id=$1 AND e.ticket_id=$2 AND e.event_index=-1",
            &[&workspace, &self.id],
        ).await.map_err(unavailable)?;
        let body: &str = row.try_get(0).map_err(unavailable)?;
        let targets_json: &str = row.try_get(1).map_err(unavailable)?;
        let targets: Vec<TicketTarget> = serde_json::from_str(targets_json)
            .map_err(|error| Error::Store(format!("invalid stored Ticket targets: {error}")))?;
        let digest = ticket_content_digest_for_parts(&self.id, &self.title, body, &targets);
        tx.execute(
            "UPDATE typed_tickets SET updated_at=$3 WHERE workspace_id=$1 AND ticket_id=$2",
            &[&workspace, &self.id, &post.at],
        )
        .await
        .map_err(unavailable)?;
        record_changed(tx, workspace, &self.id, &post.at, &post.reference, &digest).await
    }
}

async fn replay(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket_id: &str,
    comment: &TicketConversationComment,
) -> Result<Option<TicketConversationCommentReceipt>> {
    // A Ticket lock is insufficient: the existing replay key binds one request
    // across all Tickets in this Workspace. Lock just that key before reading it.
    lock_operation_key(tx, workspace, &comment.operation_key).await?;
    let rows = tx.query(
        "SELECT e.ticket_id,e.event_ref,e.at,i.value FROM typed_ticket_event_attributes k
         JOIN typed_ticket_events e USING (workspace_id,ticket_id,event_index)
         LEFT JOIN typed_ticket_event_attributes i ON i.workspace_id=k.workspace_id AND i.ticket_id=k.ticket_id
              AND i.event_index=k.event_index AND i.key='conversation_comment_input'
         WHERE k.workspace_id=$1 AND k.key='operation_key' AND k.value=$2 LIMIT 2",
        &[&workspace, &comment.operation_key],
    ).await.map_err(unavailable)?;
    let mismatch = || TicketError::OperationFingerprintMismatch {
        operation_key: comment.operation_key.clone(),
    };
    let row = match rows.as_slice() {
        [] => return Ok(None),
        [row] => row,
        _ => return Err(mismatch().into()),
    };
    let saved_ticket: &str = row.try_get(0).map_err(unavailable)?;
    let input: Option<&str> = row.try_get(3).map_err(unavailable)?;
    let original: TicketConversationComment =
        serde_json::from_str(input.ok_or_else(mismatch)?).map_err(|_| mismatch())?;
    if saved_ticket != ticket_id || &original != comment {
        return Err(mismatch().into());
    }
    let at: Option<String> = row.try_get(2).map_err(unavailable)?;
    Ok(Some(receipt(
        saved_ticket.to_owned(),
        row.try_get(1).map_err(unavailable)?,
        at.ok_or_else(mismatch)?,
        original.author.clone().ok_or_else(mismatch)?,
        original,
    )))
}

fn receipt(
    ticket_id: String,
    event_ref: String,
    at: String,
    author: TicketConversationPrincipal,
    original: TicketConversationComment,
) -> TicketConversationCommentReceipt {
    TicketConversationCommentReceipt {
        ticket_id,
        event_ref,
        at,
        author,
        operation_key: original.operation_key,
        body: original.body,
        mentions: original.mentions,
        reply_to: original.reply_to,
    }
}

fn json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|error| Error::Store(error.to_string()))
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn capture_user_mentions(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket: &LockedTicket,
    post: &WrittenPost,
    comment: &TicketConversationComment,
    actor: &str,
    input_json: &str,
) -> Result<()> {
    if comment.mentions.is_empty() {
        return Ok(());
    }
    let original_digest = digest(input_json.as_bytes());
    let target = json(&Target::TicketPost {
        ticket_id: ticket.id.clone(),
        event_ref: post.reference.clone(),
    })?;
    for principal in &comment.mentions {
        let TicketConversationPrincipal::User { account_id } = principal else {
            return Err(Error::WorkspacePermissionDenied(
                "Subject notification capture is not supported".into(),
            ));
        };
        // Same stable identity and facts as the existing User capture. Neither
        // @text nor reply_to (nor existing membership) selects a recipient.
        let identity = json(&(workspace, &ticket.id, &post.reference, principal))?;
        let hash = digest(identity.as_bytes());
        let input = format!("conversation-user-post:{hash}");
        let delivery = format!("conversation-user-notification:{hash}");
        let facts = json(&serde_json::json!({
            "principal_kind": "user", "principal_id": account_id,
            "runtime_id":null,"worker_id":null,"status":null,
            "case_state":ticket.case_state,"released":false,
            "conversation":{"post_ref":post.reference,"original_digest":original_digest}
        }))?;
        // Replay never enters capture. An unexpected duplicate on a new post
        // fails the whole transaction rather than substituting its saved facts.
        tx.execute(
            "WITH source AS (
               INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,actor,event_index,facts_json)
               VALUES($1,$2,$3,'conversation_user','','comment',$4,$5,$6) RETURNING sequence
             )
             INSERT INTO notification_decisions(source_sequence,workspace_id,delivery_id,disposition,reason,purpose)
             SELECT sequence,$1,$7,'deliver','attention','attention' FROM source",
            &[&workspace, &ticket.id, &input, &actor, &post.index, &facts, &delivery],
        ).await.map_err(unavailable)?;
        tx.execute(
            "INSERT INTO user_notifications(workspace_id,account_id,source_domain,source_event_id,target_json,at)
             VALUES ($1,$2,'ticket_user_mention',$3,$4,$5)",
            &[&workspace, account_id, &input, &target, &post.at],
        ).await.map_err(unavailable)?;
    }
    Ok(())
}
