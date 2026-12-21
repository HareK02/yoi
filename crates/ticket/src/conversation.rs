//! Lightweight participation on ordinary comments. The Host owns authentication,
//! recipient eligibility and delivery; mentioning someone grants no work or resource
//! authority. The existing event and its immutable input attribute are the receipt,
//! not a second request ledger. Editing a post never edits that input or redelivers it.

use super::*;

#[cfg(test)]
#[path = "conversation_retirement_tests.rs"]
mod retirement_tests;
#[cfg(test)]
#[path = "conversation_tests.rs"]
mod tests;

pub(crate) const INPUT_ATTRIBUTE: &str = "conversation_comment_input";
const AUTHOR_ATTRIBUTE: &str = "conversation_author";
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_MENTIONS: usize = 100;

#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TicketConversationPrincipal {
    User { account_id: String },
    Subject { subject_id: String },
}

impl TicketConversationPrincipal {
    fn validate(&self) -> Result<()> {
        let (name, value) = match self {
            Self::User { account_id } => ("account_id", account_id),
            Self::Subject { subject_id } => ("subject_id", subject_id),
        };
        validate_identity(name, value)
    }

    fn author_label(&self) -> String {
        match self {
            Self::User { account_id } => format!("user:{account_id}"),
            Self::Subject { subject_id } => format!("subject:{subject_id}"),
        }
    }

    fn reference(&self) -> TicketReference {
        match self {
            Self::User { account_id } => TicketReference {
                kind: "mention_user".into(),
                target: account_id.clone(),
            },
            Self::Subject { subject_id } => TicketReference {
                kind: "mention_subject".into(),
                target: subject_id.clone(),
            },
        }
    }
}

/// The author is trusted Host input, never accepted from the model or public client.
/// Exact replay binds all fields and the resolved Ticket, but not a transient Worker
/// or current Subject body. Those current authority checks still belong to the Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TicketConversationComment {
    pub operation_key: String,
    pub body: MarkdownText,
    #[serde(default)]
    pub mentions: Vec<TicketConversationPrincipal>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub author: Option<TicketConversationPrincipal>,
}

/// A historical post-creation receipt. The body is the original submitted body,
/// even after editing. It does not attest delivery, model processing or work done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TicketConversationCommentReceipt {
    pub ticket_id: String,
    pub event_ref: String,
    pub operation_key: String,
    pub author: TicketConversationPrincipal,
    pub body: MarkdownText,
    pub mentions: Vec<TicketConversationPrincipal>,
    pub reply_to: Option<String>,
    pub at: String,
}

fn validate_identity(name: &str, value: &str) -> Result<()> {
    if value.is_empty()
        || value.trim() != value
        || value.len() > 256
        || value.chars().any(char::is_control)
    {
        return Err(TicketError::Conflict(format!(
            "conversation {name} must be nonblank, unpadded, control-free and at most 256 UTF-8 bytes"
        )));
    }
    Ok(())
}

impl TicketConversationComment {
    /// Validate the canonical input after the Host binds the authenticated author.
    pub fn validate(&self) -> Result<()> {
        let comment = self;
        validate_identity("operation_key", &comment.operation_key)?;
        let body = comment.body.as_str();
        if body.trim().is_empty() || body.contains('\0') || body.len() > MAX_BODY_BYTES {
            return Err(TicketError::Conflict(format!(
                "conversation body must be nonblank, NUL-free and at most {MAX_BODY_BYTES} UTF-8 bytes"
            )));
        }
        comment
            .author
            .as_ref()
            .ok_or_else(|| {
                TicketError::Conflict("conversation author requires Host authentication".into())
            })?
            .validate()?;
        if comment.mentions.len() > MAX_MENTIONS {
            return Err(TicketError::Conflict(format!(
                "conversation comment exceeds {MAX_MENTIONS} mentions"
            )));
        }
        for principal in &comment.mentions {
            principal.validate()?;
        }
        if comment.mentions.iter().collect::<BTreeSet<_>>().len() != comment.mentions.len() {
            return Err(TicketError::Conflict(
                "conversation mentions must be distinct".into(),
            ));
        }
        if let Some(reply_to) = &comment.reply_to {
            validate_identity("reply_to", reply_to)?;
        }
        Ok(())
    }
}

/// Only explicitly retained stable authors are used. Legacy display names and
/// Worker provenance cannot establish a current User or Subject identity.
pub fn ticket_comment_author(event: &TicketEvent) -> Option<TicketConversationPrincipal> {
    if event.kind != TicketEventKind::Comment {
        return None;
    }
    serde_json::from_str(event.attributes.get(AUTHOR_ATTRIBUTE)?).ok()
}

pub fn ticket_comment_mentions(event: &TicketEvent) -> Vec<TicketConversationPrincipal> {
    if ticket_comment_author(event).is_none() {
        return Vec::new();
    }
    event
        .references
        .iter()
        .filter_map(|reference| match reference.kind.as_str() {
            "mention_user" => Some(TicketConversationPrincipal::User {
                account_id: reference.target.clone(),
            }),
            "mention_subject" => Some(TicketConversationPrincipal::Subject {
                subject_id: reference.target.clone(),
            }),
            _ => None,
        })
        .collect()
}

pub fn ticket_comment_reply_to(event: &TicketEvent) -> Option<&str> {
    ticket_comment_author(event)?;
    event
        .references
        .iter()
        .find(|reference| reference.kind == "reply_to")
        .map(|reference| reference.target.as_str())
}

/// Conversation membership is projected from stable authors and mentions, without
/// acceptance, work state or inferred identity from legacy posts.
pub fn ticket_conversation_members(ticket: &Ticket) -> Vec<TicketConversationPrincipal> {
    let mut members = BTreeSet::new();
    for event in &ticket.events {
        if let Some(author) = ticket_comment_author(event) {
            members.insert(author);
            members.extend(ticket_comment_mentions(event));
        }
    }
    members.into_iter().collect()
}

impl SqliteTicketBackend {
    pub(crate) fn append_conversation_comment(
        &self,
        id: TicketIdOrSlug,
        mut comment: TicketConversationComment,
    ) -> Result<TicketConversationCommentReceipt> {
        // Local hosts may bind the authenticated identity through the same trusted
        // context as other event provenance. Public adapters must replace authors
        // before reaching this store; these attributes are not request parameters.
        if comment.author.is_none() {
            comment.author = self
                .event_attributes
                .get("source_subject_id")
                .map(|subject_id| TicketConversationPrincipal::Subject {
                    subject_id: subject_id.clone(),
                })
                .or_else(|| {
                    self.event_attributes
                        .get("source_account_id")
                        .map(|account_id| TicketConversationPrincipal::User {
                            account_id: account_id.clone(),
                        })
                });
        }
        comment.validate()?;
        for reserved in ["operation_key", AUTHOR_ATTRIBUTE, INPUT_ATTRIBUTE] {
            if self.event_attributes.contains_key(reserved) {
                return Err(TicketError::Conflict(format!(
                    "Host context cannot overwrite conversation receipt attribute {reserved}"
                )));
            }
        }
        self.with_write(|conn| {
            let ticket_id = self.resolve_ticket_id(conn, id)?;
            if let Some(receipt) = self.conversation_comment_replay(conn, &ticket_id, &comment)? {
                return Ok(receipt);
            }
            if let Some(reply_to) = &comment.reply_to {
                let is_post: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM typed_ticket_events WHERE workspace_id=?1 AND ticket_id=?2 AND event_ref=?3 AND kind='comment' AND archived=0)",
                    params![self.workspace_id, ticket_id, reply_to], |row| row.get(0),
                ).map_err(sqlite_err)?;
                if !is_post {
                    return Err(TicketError::Conflict(
                        "reply_to must reference an existing comment post in this Ticket".into(),
                    ));
                }
            }
            let at = now_utc();
            let author = comment.author.as_ref().expect("validated author");
            let mut references: Vec<_> = comment.mentions.iter().map(|p| p.reference()).collect();
            if let Some(reply_to) = &comment.reply_to {
                references.push(TicketReference { kind: "reply_to".into(), target: reply_to.clone() });
            }
            let attributes = BTreeMap::from([
                ("operation_key".into(), comment.operation_key.clone()),
                (AUTHOR_ATTRIBUTE.into(), serde_json::to_string(author).map_err(sqlite_err)?),
                (INPUT_ATTRIBUTE.into(), serde_json::to_string(&comment).map_err(sqlite_err)?),
            ]);
            self.insert_event(conn, &ticket_id, &TicketEvent {
                event_ref: String::new(), is_initial: false, edited_at: None, edited_by: None,
                kind: TicketEventKind::Comment, author: Some(author.author_label()), at: Some(at.clone()),
                status: None, from: None, to: None, reason: None, state_field: None,
                heading: Some(TicketEventKind::Comment.heading()), body: comment.body.clone(), references, attributes,
            })?;
            self.touch_ticket(conn, &ticket_id, &at)?;
            self.conversation_comment_replay(conn, &ticket_id, &comment)?
                .ok_or_else(|| TicketError::Conflict("conversation receipt was not retained".into()))
        })
    }

    fn conversation_comment_replay(
        &self,
        conn: &Connection,
        ticket_id: &str,
        comment: &TicketConversationComment,
    ) -> Result<Option<TicketConversationCommentReceipt>> {
        // BEGIN IMMEDIATE serializes key lookup and insertion. Workspace scope
        // prevents the same operation from being silently redirected to a new Ticket.
        let mut statement = conn.prepare(
            "SELECT e.ticket_id,e.event_ref,e.at,i.value FROM typed_ticket_event_attributes k
             JOIN typed_ticket_events e ON e.workspace_id=k.workspace_id AND e.ticket_id=k.ticket_id AND e.event_index=k.event_index
             LEFT JOIN typed_ticket_event_attributes i ON i.workspace_id=k.workspace_id AND i.ticket_id=k.ticket_id AND i.event_index=k.event_index AND i.key=?3
             WHERE k.workspace_id=?1 AND k.key='operation_key' AND k.value=?2",
        ).map_err(sqlite_err)?;
        let rows = statement
            .query_map(
                params![self.workspace_id, comment.operation_key, INPUT_ATTRIBUTE],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .map_err(sqlite_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sqlite_err)?;
        let mismatch = || TicketError::OperationFingerprintMismatch {
            operation_key: comment.operation_key.clone(),
        };
        let row = match rows.as_slice() {
            [] => return Ok(None),
            [row] => row,
            _ => return Err(mismatch()),
        };
        let original: TicketConversationComment =
            serde_json::from_str(row.3.as_deref().ok_or_else(mismatch)?).map_err(|_| mismatch())?;
        if row.0 != ticket_id || &original != comment {
            return Err(mismatch());
        }
        Ok(Some(TicketConversationCommentReceipt {
            ticket_id: row.0.clone(),
            event_ref: row.1.clone(),
            at: row.2.clone().ok_or_else(mismatch)?,
            operation_key: original.operation_key,
            author: original.author.ok_or_else(mismatch)?,
            body: original.body,
            mentions: original.mentions,
            reply_to: original.reply_to,
        }))
    }
}
