//! PostgreSQL storage for Workspace classification and Ticket tag memberships.
//!
//! Call these methods in a READ COMMITTED transaction after checking current
//! authorization. The caller supplies verified event attributes, not request
//! body fields. Run one tag operation per transaction. Acquire authority locks
//! first, but do not pre-lock Ticket rows: deletion fences tag writes before
//! locking all affected Tickets.

use std::collections::{BTreeMap, HashSet};

use project_record::{
    MAX_COLLISION_PROBES, allocate_record_id, encode_unix_epoch_millis, unix_epoch_millis_now,
};
use serde::{Serialize, de::DeserializeOwned};
use ticket::{
    TagListRequest, TicketError, TicketIdOrSlug, TicketTagSetRequest, TicketTarget, WorkspaceTag,
    WorkspaceTagAction, WorkspaceTagMutation, ticket_content_digest_for_parts,
};
use tokio_postgres::{Row, Transaction};

use super::{
    AmbiguousReference, PostgresCatalog, lock_operation_key, lock_ticket_row, record_changed,
    unavailable,
};
use crate::{Error, Result};

impl PostgresCatalog {
    pub(crate) async fn list_workspace_tags_in_transaction(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        request: TagListRequest,
    ) -> Result<Vec<WorkspaceTag>> {
        // TEXT cannot store NUL in PG. Under binary ordering the prefix before
        // the first NUL has the same exclusive lower bound among storable IDs.
        let after = request
            .after
            .as_deref()
            .map(|id| id.split('\0').next().unwrap_or(id));
        let limit = request.limit.unwrap_or(200).min(200) as i64;
        tx.query(
            "SELECT workspace_id,tag_id,name,last_operation_key,deleted FROM workspace_tags
             WHERE workspace_id=$1 AND NOT deleted AND ($2::text IS NULL OR tag_id>$2)
             ORDER BY tag_id LIMIT $3",
            &[&workspace, &after, &limit],
        )
        .await
        .map_err(unavailable)?
        .iter()
        .map(read_tag)
        .collect()
    }

    pub(crate) async fn mutate_workspace_tag_in_transaction(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        context: &BTreeMap<String, String>,
        request: WorkspaceTagMutation,
    ) -> Result<WorkspaceTag> {
        let operation = TagOperation::begin(
            tx,
            workspace,
            context,
            &request.operation_key,
            "mutate_workspace_tag",
            &request,
            true,
        )
        .await?;
        if let Some((_, result)) = operation.replay().await? {
            return Ok(result);
        }
        let (before, result, kind) = match &request.action {
            WorkspaceTagAction::Create { name } => {
                let (name, normalized) = normalize_name(name)?;
                require_unique_name(tx, workspace, &normalized, None).await?;
                let tag = WorkspaceTag {
                    workspace_id: workspace.to_owned(),
                    id: allocate_tag_id(tx, workspace).await?,
                    name,
                    last_operation_key: request.operation_key.clone(),
                    deleted: false,
                };
                tx.execute(
                    "INSERT INTO workspace_tags
                         (workspace_id,tag_id,name,normalized_name,last_operation_key,deleted)
                     VALUES ($1,$2,$3,$4,$5,FALSE)",
                    &[
                        &workspace,
                        &tag.id,
                        &tag.name,
                        &normalized,
                        &tag.last_operation_key,
                    ],
                )
                .await
                .map_err(unavailable)?;
                (None, tag, "create")
            }
            WorkspaceTagAction::Rename {
                tag_id,
                expected_last_operation_key,
                ..
            }
            | WorkspaceTagAction::Delete {
                tag_id,
                expected_last_operation_key,
            } => {
                let previous = load_tag(tx, workspace, tag_id).await?;
                if previous.deleted || &previous.last_operation_key != expected_last_operation_key {
                    return Err(TicketError::Conflict(format!(
                        "stale or deleted tag {tag_id}: expected operation {expected_last_operation_key:?}, actual {:?}",
                        previous.last_operation_key,
                    )).into());
                }
                let mut tag = previous.clone();
                tag.last_operation_key.clone_from(&request.operation_key);
                let kind = match &request.action {
                    WorkspaceTagAction::Rename { name, .. } => {
                        let (name, normalized) = normalize_name(name)?;
                        require_unique_name(tx, workspace, &normalized, Some(tag_id)).await?;
                        tag.name = name;
                        tx.execute(
                            "UPDATE workspace_tags SET name=$3,normalized_name=$4,last_operation_key=$5
                             WHERE workspace_id=$1 AND tag_id=$2",
                            &[&workspace, &tag_id, &tag.name, &normalized, &tag.last_operation_key],
                        )
                        .await
                        .map_err(unavailable)?;
                        "rename"
                    }
                    _ => {
                        operation.remove_memberships(tag_id).await?;
                        tag.deleted = true;
                        tx.execute(
                            "UPDATE workspace_tags SET deleted=TRUE,last_operation_key=$3
                             WHERE workspace_id=$1 AND tag_id=$2",
                            &[&workspace, &tag_id, &tag.last_operation_key],
                        )
                        .await
                        .map_err(unavailable)?;
                        "delete"
                    }
                };
                (Some(previous), tag, kind)
            }
        };
        operation.record(kind, &result.id, &before, &result).await?;
        Ok(result)
    }

    /// For a Ticket-scoped grant, pass the canonical ID that was authorized.
    /// This pins both the replay target and the freshly resolved write target
    /// without replacing the original route selector in the operation input.
    pub(crate) async fn set_ticket_tags_in_transaction(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        context: &BTreeMap<String, String>,
        id: &TicketIdOrSlug,
        authorized_ticket_id: Option<&str>,
        request: TicketTagSetRequest,
    ) -> Result<Vec<WorkspaceTag>> {
        let operation = TagOperation::begin(
            tx,
            workspace,
            context,
            &request.operation_key,
            "set_ticket_tags",
            &(id, &request),
            false,
        )
        .await?;
        let reference = match id {
            TicketIdOrSlug::Id(value)
            | TicketIdOrSlug::Slug(value)
            | TicketIdOrSlug::Query(value) => value.as_str(),
        };
        let check_target = |ticket_id: &str| -> Result<()> {
            if authorized_ticket_id.is_some_and(|authorized| authorized != ticket_id) {
                return Err(TicketError::NotFound(reference.to_owned()).into());
            }
            Ok(())
        };
        if let Some((target, result)) = operation.replay().await? {
            check_target(&target)?;
            return Ok(result);
        }

        let ambiguity = if authorized_ticket_id.is_some() {
            AmbiguousReference::HideAsNotFound
        } else {
            AmbiguousReference::ReportConflict
        };
        let ticket_id: String = lock_ticket_row(tx, workspace, reference, ambiguity)
            .await?
            .try_get(0)
            .map_err(unavailable)?;
        check_target(&ticket_id)?;

        let before = load_ticket_tags(tx, workspace, &ticket_id).await?;
        let expected = sorted_ids(&request.expected_tag_ids)?;
        let desired = sorted_ids(&request.tag_ids)?;
        if !before.iter().map(|tag| &tag.id).eq(expected.iter()) {
            return Err(TicketError::Conflict("stale Ticket tag set".into()).into());
        }
        let after = load_desired_tags(tx, workspace, &desired).await?;
        if before != after {
            lock_operation_key(tx, workspace, operation.key).await?;
            tx.execute(
                "DELETE FROM typed_ticket_tags WHERE workspace_id=$1 AND ticket_id=$2",
                &[&workspace, &ticket_id],
            )
            .await
            .map_err(unavailable)?;
            tx.execute(
                "INSERT INTO typed_ticket_tags (workspace_id,ticket_id,tag_id)
                 SELECT $1,$2,tag_id FROM unnest($3::text[]) AS ids(tag_id)",
                &[&workspace, &ticket_id, &desired],
            )
            .await
            .map_err(unavailable)?;
            operation.audit(&ticket_id, &before, &after).await?;
        }
        // Even a no-op consumes the key and returns this saved snapshot on replay.
        operation
            .record("set_ticket_tags", &ticket_id, &before, &after)
            .await?;
        Ok(after)
    }
}

struct TagOperation<'a, 'conn> {
    tx: &'a Transaction<'conn>,
    workspace: &'a str,
    context: &'a BTreeMap<String, String>,
    key: &'a str,
    input: String,
}

impl<'a, 'conn> TagOperation<'a, 'conn> {
    async fn begin(
        tx: &'a Transaction<'conn>,
        workspace: &'a str,
        context: &'a BTreeMap<String, String>,
        key: &'a str,
        kind: &str,
        request: &impl Serialize,
        catalog_write: bool,
    ) -> Result<Self> {
        let identity: BTreeMap<_, _> = context
            .iter()
            .filter(|(key, _)| {
                matches!(
                    key.as_str(),
                    "source_account_id"
                        | "source_user_id"
                        | "source_runtime_id"
                        | "source_worker_id"
                )
            })
            .collect();
        let input = json(&(kind, "", request, identity))?;
        validate_operation_key(key)?;

        // Only tag definition changes take the exclusive catalog lock. Sets on
        // independent Tickets can proceed together; rename/delete cannot change
        // the snapshots beneath them. Ordinary Ticket writes don't use this lock.
        let catalog_lock = if catalog_write {
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 6073457817536718173))"
        } else {
            "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 6073457817536718173))"
        };
        tx.query_one(catalog_lock, &[&workspace])
            .await
            .map_err(unavailable)?;
        // Distinct from the event key lock: tag receipts are checked before
        // resolution, whereas case/conversation writers lock the Ticket first.
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array($1::text,$2::text)::text, 6073457817536718174))",
            &[&workspace, &key],
        )
        .await
        .map_err(unavailable)?;
        Ok(Self {
            tx,
            workspace,
            context,
            key,
            input,
        })
    }

    async fn replay<T: DeserializeOwned>(&self) -> Result<Option<(String, T)>> {
        let Some(row) = self
            .tx
            .query_opt(
                "SELECT target_id,input_json,result_json FROM workspace_tag_operations
             WHERE workspace_id=$1 AND operation_key=$2",
                &[&self.workspace, &self.key],
            )
            .await
            .map_err(unavailable)?
        else {
            return Ok(None);
        };
        let original: &str = row.try_get(1).map_err(unavailable)?;
        if original != self.input {
            return Err(TicketError::OperationFingerprintMismatch {
                operation_key: self.key.to_owned(),
            }
            .into());
        }
        Ok(Some((
            row.try_get(0).map_err(unavailable)?,
            from_json(row.try_get(2).map_err(unavailable)?)?,
        )))
    }

    async fn record(
        &self,
        kind: &str,
        target: &str,
        before: &impl Serialize,
        result: &impl Serialize,
    ) -> Result<()> {
        let before = json(before)?;
        let result = json(result)?;
        let context = json(self.context)?;
        let at = now_utc();
        self.tx.execute(
            "INSERT INTO workspace_tag_operations
                 (workspace_id,operation_key,kind,target_id,input_json,before_json,result_json,at,source_context_json)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
            &[&self.workspace, &self.key, &kind, &target, &self.input, &before, &result, &at, &context],
        ).await.map_err(unavailable)?;
        Ok(())
    }

    async fn remove_memberships(&self, tag_id: &str) -> Result<()> {
        // Acquire every affected Ticket lock in ID order before the first event
        // can take the late Workspace outbox cursor lock. Do not resolve aliases
        // for canonical IDs read from the membership foreign key.
        let tickets = self
            .tx
            .query(
                "SELECT t.ticket_id FROM typed_ticket_tags AS link
             JOIN typed_tickets AS t USING (workspace_id,ticket_id)
             WHERE link.workspace_id=$1 AND link.tag_id=$2
             ORDER BY t.ticket_id FOR NO KEY UPDATE OF t",
                &[&self.workspace, &tag_id],
            )
            .await
            .map_err(unavailable)?;
        if !tickets.is_empty() {
            lock_operation_key(self.tx, self.workspace, self.key).await?;
        }
        for row in tickets {
            let id: &str = row.try_get(0).map_err(unavailable)?;
            // Capture active snapshots before removing the link or tombstoning.
            let before = load_ticket_tags(self.tx, self.workspace, id).await?;
            let after: Vec<_> = before
                .iter()
                .filter(|tag| tag.id != tag_id)
                .cloned()
                .collect();
            self.tx.execute(
                "DELETE FROM typed_ticket_tags WHERE workspace_id=$1 AND ticket_id=$2 AND tag_id=$3",
                &[&self.workspace, &id, &tag_id],
            ).await.map_err(unavailable)?;
            self.audit(id, &before, &after).await?;
        }
        Ok(())
    }

    async fn audit(&self, id: &str, before: &[WorkspaceTag], after: &[WorkspaceTag]) -> Result<()> {
        let at = now_utc();
        let author = std::env::var("USER").unwrap_or_else(|_| "unknown".to_owned());
        let row = self.tx.query_one(
            "WITH next AS (
                 SELECT COALESCE(MAX(event_index),-1)+1 AS idx FROM typed_ticket_events
                 WHERE workspace_id=$1 AND ticket_id=$2
             )
             INSERT INTO typed_ticket_events (workspace_id,ticket_id,event_index,event_ref,kind,author,at,heading,body)
             SELECT $1,$2,idx,$2||':'||idx::text,'tags_changed',$3,$4,'Tags changed','Ticket tags changed'
             FROM next RETURNING event_index,event_ref",
            &[&self.workspace, &id, &author, &at],
        ).await.map_err(unavailable)?;
        let index: i64 = row.try_get(0).map_err(unavailable)?;
        let event_ref: &str = row.try_get(1).map_err(unavailable)?;
        let mut attributes = BTreeMap::from([
            ("operation_key".to_owned(), self.key.to_owned()),
            ("tags_before".to_owned(), json(before)?),
            ("tags_after".to_owned(), json(after)?),
        ]);
        attributes.extend(self.context.clone());
        let (keys, values): (Vec<_>, Vec<_>) = attributes.into_iter().unzip();
        self.tx.execute(
            "INSERT INTO typed_ticket_event_attributes (workspace_id,ticket_id,event_index,key,value)
             SELECT $1,$2,$3,key,value FROM unnest($4::text[],$5::text[]) AS a(key,value)",
            &[&self.workspace, &id, &index, &keys, &values],
        ).await.map_err(unavailable)?;
        let digest = content_digest(self.tx, self.workspace, id).await?;
        // As in SQLite, publish a changed fact but do not touch updated_at,
        // editable content, the case state, or any closure metadata.
        record_changed(self.tx, self.workspace, id, &at, event_ref, &digest).await
    }
}

async fn content_digest(tx: &Transaction<'_>, workspace: &str, id: &str) -> Result<String> {
    let row = tx.query_one(
        "SELECT t.title,e.body,COALESCE((SELECT jsonb_agg(jsonb_build_object(
             'repository_key',target.repository_key,'ref_selector',target.ref_selector,'access',target.access
         ) ORDER BY target.ordinal) FROM typed_ticket_targets AS target
         WHERE target.workspace_id=$1 AND target.ticket_id=$2),'[]'::jsonb)::text
         FROM typed_tickets AS t JOIN typed_ticket_events AS e USING (workspace_id,ticket_id)
         WHERE t.workspace_id=$1 AND t.ticket_id=$2 AND e.event_index=-1",
        &[&workspace, &id],
    ).await.map_err(unavailable)?;
    let targets: Vec<TicketTarget> = from_json(row.try_get(2).map_err(unavailable)?)?;
    Ok(ticket_content_digest_for_parts(
        id,
        row.try_get(0).map_err(unavailable)?,
        row.try_get(1).map_err(unavailable)?,
        &targets,
    ))
}

async fn load_ticket_tags(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
) -> Result<Vec<WorkspaceTag>> {
    tx.query(
        "SELECT tag.workspace_id,tag.tag_id,tag.name,tag.last_operation_key,tag.deleted
         FROM workspace_tags AS tag JOIN typed_ticket_tags AS link USING (workspace_id,tag_id)
         WHERE link.workspace_id=$1 AND link.ticket_id=$2 AND NOT tag.deleted ORDER BY tag.tag_id",
        &[&workspace, &id],
    )
    .await
    .map_err(unavailable)?
    .iter()
    .map(read_tag)
    .collect()
}

async fn load_desired_tags(
    tx: &Transaction<'_>,
    workspace: &str,
    sorted_ids: &[String],
) -> Result<Vec<WorkspaceTag>> {
    if sorted_ids.is_empty() {
        return Ok(Vec::new());
    }
    let storable_ids: Vec<_> = sorted_ids
        .iter()
        .map(String::as_str)
        .filter(|id| !id.contains('\0'))
        .collect();
    let mut rows = tx
        .query(
            "SELECT workspace_id,tag_id,name,last_operation_key,deleted FROM workspace_tags
             WHERE workspace_id=$1 AND tag_id=ANY($2::text[]) ORDER BY tag_id",
            &[&workspace, &storable_ids],
        )
        .await
        .map_err(unavailable)?
        .into_iter();
    // Report the first missing or tombstoned ID in the sorted request, as
    // the SQLite per-ID lookup does, without one round trip per tag.
    sorted_ids
        .iter()
        .map(|id| {
            let missing = || TicketError::NotFound(format!("workspace tag {id}"));
            let tag = read_tag(&rows.next().ok_or_else(missing)?)?;
            if &tag.id != id {
                return Err(missing().into());
            }
            if tag.deleted {
                return Err(TicketError::Conflict(format!("workspace tag {id} is deleted")).into());
            }
            Ok(tag)
        })
        .collect()
}

async fn load_tag(tx: &Transaction<'_>, workspace: &str, id: &str) -> Result<WorkspaceTag> {
    let missing = || TicketError::NotFound(format!("workspace tag {id}"));
    if id.contains('\0') {
        return Err(missing().into());
    }
    let row = tx
        .query_opt(
            "SELECT workspace_id,tag_id,name,last_operation_key,deleted FROM workspace_tags
         WHERE workspace_id=$1 AND tag_id=$2",
            &[&workspace, &id],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(missing)?;
    read_tag(&row)
}

fn read_tag(row: &Row) -> Result<WorkspaceTag> {
    Ok(WorkspaceTag {
        workspace_id: row.try_get(0).map_err(unavailable)?,
        id: row.try_get(1).map_err(unavailable)?,
        name: row.try_get(2).map_err(unavailable)?,
        last_operation_key: row.try_get(3).map_err(unavailable)?,
        deleted: row.try_get(4).map_err(unavailable)?,
    })
}

async fn require_unique_name(
    tx: &Transaction<'_>,
    workspace: &str,
    normalized: &str,
    except: Option<&str>,
) -> Result<()> {
    if tx.query_opt(
        "SELECT 1 FROM workspace_tags WHERE workspace_id=$1 AND normalized_name=$2 AND NOT deleted
         AND ($3::text IS NULL OR tag_id<>$3)",
        &[&workspace, &normalized, &except],
    ).await.map_err(unavailable)?.is_some() {
        return Err(TicketError::Conflict("active workspace tag name already exists".into()).into());
    }
    Ok(())
}

async fn allocate_tag_id(tx: &Transaction<'_>, workspace: &str) -> Result<String> {
    let millis = unix_epoch_millis_now().map_err(|error| {
        TicketError::Conflict(format!("failed to read tag ID timestamp: {error}"))
    })?;
    let start = encode_unix_epoch_millis(millis);
    let end = encode_unix_epoch_millis(millis.saturating_add(MAX_COLLISION_PROBES - 1));
    let rows = tx
        .query(
            "SELECT tag_id FROM workspace_tags WHERE workspace_id=$1 AND tag_id BETWEEN $2 AND $3",
            &[&workspace, &start, &end],
        )
        .await
        .map_err(unavailable)?;
    let occupied: HashSet<&str> = rows
        .iter()
        .map(|row| row.try_get(0))
        .collect::<std::result::Result<_, _>>()
        .map_err(unavailable)?;
    allocate_record_id(millis, |candidate| occupied.contains(candidate))
        .map_err(|error| TicketError::Conflict(error.to_string()).into())
}

fn normalize_name(input: &str) -> Result<(String, String)> {
    let name = input.trim();
    if name.is_empty() || name.len() > 128 || input.chars().any(char::is_control) {
        return Err(TicketError::Conflict("tag name must be nonempty, contain no control characters, and be at most 128 UTF-8 bytes after trimming".into()).into());
    }
    Ok((name.to_owned(), name.to_lowercase()))
}

fn sorted_ids(ids: &[String]) -> Result<Vec<String>> {
    if ids.len() > 100 || ids.iter().any(|id| id.len() > 128) {
        return Err(TicketError::Conflict(
            "tag sets require at most 100 IDs of at most 128 bytes".into(),
        )
        .into());
    }
    let mut sorted = ids.to_vec();
    sorted.sort();
    if sorted.iter().any(|id| id.trim().is_empty())
        || sorted.windows(2).any(|pair| pair[0] == pair[1])
    {
        return Err(TicketError::Conflict("tag IDs must be nonempty and unique".into()).into());
    }
    Ok(sorted)
}

fn validate_operation_key(key: &str) -> Result<()> {
    if key.trim().is_empty() {
        return Err(TicketError::Conflict(
            "state_changed event requires non-empty operation_key".into(),
        )
        .into());
    }
    if key.contains(['\0', '\n', '\r']) || key.contains("-->") {
        return Err(TicketError::Conflict(
            "thread event attribute `operation_key` must be a single safe comment value".into(),
        )
        .into());
    }
    Ok(())
}

fn now_utc() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn json(value: &(impl Serialize + ?Sized)) -> Result<String> {
    serde_json::to_string(value).map_err(|error| Error::Store(error.to_string()))
}

fn from_json<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|error| Error::Store(error.to_string()))
}
