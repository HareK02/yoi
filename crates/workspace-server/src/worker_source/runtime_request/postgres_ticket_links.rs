//! Transaction-local storage for Ticket decomposition and typed relations.
//!
//! The caller authorizes access in the same transaction. Canonical IDs below
//! are exact IDs, not aliases; parent writes resolve their original selectors
//! only when the operation has no exact receipt.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use ticket::{
    TicketChildrenPage, TicketChildrenRequest, TicketError, TicketIdOrSlug, TicketLinkSummary,
    TicketParentLink, TicketParentObservation, TicketParentSetRequest, TicketRelation,
    TicketRelationKind, TicketRelationView, TicketState, ticket_content_digest,
};
use tokio_postgres::{Row, Transaction};

use super::{
    AmbiguousReference, lock_operation_key, read::load_core_by_id, record_changed,
    resolve_ticket_id, unavailable,
};
use crate::{Error, Result};

// These fields and their order match the legacy on-wire cursor encoding.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChildrenCursor {
    workspace_id: String,
    parent_ticket_id: String,
    after: String,
}

pub(super) async fn read_link_summary(
    tx: &Transaction<'_>,
    workspace: &str,
    id: &str,
) -> Result<TicketLinkSummary> {
    let row = tx
        .query_opt(
            "SELECT t.ticket_id,k.resource_key,t.title,t.workflow_state,
                    CASE WHEN t.workflow_state='closed'
                         THEN (h.judgment_json::jsonb #> '{action,reason}')::text END
             FROM typed_tickets t
             LEFT JOIN workspace_resource_keys k ON k.workspace_id=t.workspace_id
                 AND k.resource_kind='ticket' AND k.resource_id=t.ticket_id
             LEFT JOIN typed_ticket_case_metadata m ON m.workspace_id=t.workspace_id
                 AND m.ticket_id=t.ticket_id
             LEFT JOIN typed_ticket_case_history h ON h.workspace_id=m.workspace_id
                 AND h.ticket_id=m.ticket_id AND h.operation_key=m.closure_operation_key
             WHERE t.workspace_id=$1 AND t.ticket_id=$2",
            &[&workspace, &id],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| TicketError::NotFound(id.into()))?;
    decode_link_summary(&row)
}

fn decode_link_summary(row: &Row) -> Result<TicketLinkSummary> {
    let id: String = row.try_get(0).map_err(unavailable)?;
    let resource_key: Option<String> = row.try_get(1).map_err(unavailable)?;
    let title: Option<String> = row.try_get(2).map_err(unavailable)?;
    let state: Option<&str> = row.try_get(3).map_err(unavailable)?;
    let reason: Option<&str> = row.try_get(4).map_err(unavailable)?;
    let title = title.ok_or_else(|| TicketError::NotFound(id.clone()))?;
    let state = match state {
        Some("open") => TicketState::Open,
        Some("closed") => TicketState::Closed,
        _ => return Err(conflict("invalid Ticket case state")),
    };
    let resource_key =
        resource_key.ok_or_else(|| conflict("linked Ticket has no canonical key"))?;
    Ok(TicketLinkSummary {
        id,
        resource_key,
        title,
        state,
        closure_reason: reason
            .map(serde_json::from_str::<Option<_>>)
            .transpose()
            .map_err(json_error)?
            .flatten(),
    })
}

pub(super) async fn read_parent_link(
    tx: &Transaction<'_>,
    workspace: &str,
    child_id: &str,
) -> Result<TicketParentLink> {
    let row = tx
        .query_opt(
            "SELECT p.parent_ticket_id,k.resource_key,parent.title,parent.workflow_state,
                    CASE WHEN parent.workflow_state='closed'
                         THEN (h.judgment_json::jsonb #> '{action,reason}')::text END,
                    p.last_operation_key
             FROM typed_tickets child
             LEFT JOIN typed_ticket_parent_links p ON p.workspace_id=child.workspace_id
                 AND p.ticket_id=child.ticket_id
             LEFT JOIN typed_tickets parent ON parent.workspace_id=p.workspace_id
                 AND parent.ticket_id=p.parent_ticket_id
             LEFT JOIN workspace_resource_keys k ON k.workspace_id=parent.workspace_id
                 AND k.resource_kind='ticket' AND k.resource_id=parent.ticket_id
             LEFT JOIN typed_ticket_case_metadata m ON m.workspace_id=parent.workspace_id
                 AND m.ticket_id=parent.ticket_id
             LEFT JOIN typed_ticket_case_history h ON h.workspace_id=m.workspace_id
                 AND h.ticket_id=m.ticket_id AND h.operation_key=m.closure_operation_key
             WHERE child.workspace_id=$1 AND child.ticket_id=$2",
            &[&workspace, &child_id],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| TicketError::NotFound(child_id.into()))?;
    let parent_ticket_id: Option<String> = row.try_get(0).map_err(unavailable)?;
    let parent = if parent_ticket_id.is_some() {
        Some(decode_link_summary(&row)?)
    } else {
        None
    };
    Ok(TicketParentLink {
        ticket_id: child_id.into(),
        observation: TicketParentObservation {
            parent_ticket_id,
            last_operation_key: row.try_get(5).map_err(unavailable)?,
        },
        parent,
    })
}

async fn parent_observation(
    tx: &Transaction<'_>,
    workspace: &str,
    child_id: &str,
) -> Result<TicketParentObservation> {
    let row = tx
        .query_opt(
            "SELECT p.parent_ticket_id,p.last_operation_key FROM typed_tickets t
             LEFT JOIN typed_ticket_parent_links p ON p.workspace_id=t.workspace_id
                 AND p.ticket_id=t.ticket_id
             WHERE t.workspace_id=$1 AND t.ticket_id=$2",
            &[&workspace, &child_id],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| TicketError::NotFound(child_id.into()))?;
    Ok(TicketParentObservation {
        parent_ticket_id: row.try_get(0).map_err(unavailable)?,
        last_operation_key: row.try_get(1).map_err(unavailable)?,
    })
}

async fn parent_projection(
    tx: &Transaction<'_>,
    workspace: &str,
    child_id: &str,
    observation: TicketParentObservation,
) -> Result<TicketParentLink> {
    let parent = match &observation.parent_ticket_id {
        Some(id) => Some(read_link_summary(tx, workspace, id).await?),
        None => None,
    };
    Ok(TicketParentLink {
        ticket_id: child_id.into(),
        observation,
        parent,
    })
}

pub(super) async fn read_children_page(
    tx: &Transaction<'_>,
    workspace: &str,
    parent_id: &str,
    request: &TicketChildrenRequest,
) -> Result<TicketChildrenPage> {
    let limit = request.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err(conflict("children limit must be 1..=100"));
    }
    require_ticket(tx, workspace, parent_id).await?;
    let after = request
        .cursor
        .as_deref()
        .map(|encoded| {
            if encoded.len() > 4096 {
                return Err(conflict("invalid children cursor"));
            }
            let cursor: ChildrenCursor =
                serde_json::from_str(encoded).map_err(|_| conflict("invalid children cursor"))?;
            if cursor.workspace_id != workspace || cursor.parent_ticket_id != parent_id {
                return Err(conflict(
                    "children cursor belongs to another Workspace or parent",
                ));
            }
            if cursor.after.contains('\0') {
                return Err(conflict("invalid children cursor"));
            }
            Ok(cursor.after)
        })
        .transpose()?;
    let rows = tx
        .query(
            "WITH page AS (
             SELECT workspace_id,ticket_id FROM typed_ticket_parent_links
             WHERE workspace_id=$1 AND parent_ticket_id=$2
               AND ($3::text IS NULL OR ticket_id>$3)
             ORDER BY ticket_id LIMIT $4
         )
         SELECT p.ticket_id,k.resource_key,t.title,t.workflow_state,
                CASE WHEN t.workflow_state='closed'
                     THEN (h.judgment_json::jsonb #> '{action,reason}')::text END
         FROM page p
         LEFT JOIN typed_tickets t ON t.workspace_id=p.workspace_id AND t.ticket_id=p.ticket_id
         LEFT JOIN workspace_resource_keys k ON k.workspace_id=p.workspace_id
             AND k.resource_kind='ticket' AND k.resource_id=p.ticket_id
         LEFT JOIN typed_ticket_case_metadata m ON m.workspace_id=p.workspace_id
             AND m.ticket_id=p.ticket_id
         LEFT JOIN typed_ticket_case_history h ON h.workspace_id=m.workspace_id
             AND h.ticket_id=m.ticket_id AND h.operation_key=m.closure_operation_key
         ORDER BY p.ticket_id",
            &[&workspace, &parent_id, &after, &((limit + 1) as i64)],
        )
        .await
        .map_err(unavailable)?;
    let has_more = rows.len() > limit;
    let items = rows
        .iter()
        .take(limit)
        .map(decode_link_summary)
        .collect::<Result<Vec<_>>>()?;
    let next_cursor = if has_more {
        Some(
            serde_json::to_string(&ChildrenCursor {
                workspace_id: workspace.into(),
                parent_ticket_id: parent_id.into(),
                after: items[limit - 1].id.clone(),
            })
            .map_err(json_error)?,
        )
    } else {
        None
    };
    Ok(TicketChildrenPage {
        parent_ticket_id: parent_id.into(),
        items,
        next_cursor,
        has_more,
    })
}

/// `selector` and `request` must be the original, unmodified wire values, and
/// `child_id` and `parent_id` their authorized canonical endpoints. The caller
/// must also authorize the request's expected old parent where required. Pass
/// only authenticated source context, never client-supplied attributes.
///
/// Call before taking a Ticket write lock: the Workspace parent-graph fence
/// precedes the child lock, then the shared event-operation and outbox locks.
/// Use READ COMMITTED so observations after waiting see the committed graph.
pub(super) async fn set_parent_link(
    tx: &Transaction<'_>,
    workspace: &str,
    selector: &TicketIdOrSlug,
    request: &TicketParentSetRequest,
    source_context: &BTreeMap<String, String>,
    authorized: Option<&(String, Option<String>)>,
) -> Result<TicketParentLink> {
    let key = &request.operation_key;
    if key.trim().is_empty() {
        return Err(conflict(
            "state_changed event requires non-empty operation_key",
        ));
    }
    if key.contains(['\0', '\n', '\r']) || key.contains("-->") {
        return Err(conflict(
            "thread event attribute `operation_key` must be a single safe comment value",
        ));
    }
    let identity: BTreeMap<_, _> = source_context
        .iter()
        .filter(|(key, _)| {
            matches!(
                key.as_str(),
                "source_account_id" | "source_user_id" | "source_runtime_id" | "source_worker_id"
            )
        })
        .collect();
    let input = serde_json::to_string(&(selector, request, identity)).map_err(json_error)?;

    // A keyed receipt binds the original selectors; it cannot authorize a
    // response or write if either selector now resolves to a different Ticket.
    let check_targets = |child: &str, parent: Option<&str>| -> Result<()> {
        if authorized.is_some_and(|(auth_child, auth_parent)| {
            child != auth_child || parent != auth_parent.as_deref()
        }) {
            return Err(conflict(
                "Ticket parent target no longer matches authorized endpoints",
            ));
        }
        Ok(())
    };

    // Serializing only the child would permit reciprocal links. This lock is
    // scoped to parent writers in one Workspace, not other Ticket operations.
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1::text, 5782996155236355150))",
        &[&workspace],
    )
    .await
    .map_err(unavailable)?;
    let receipt = tx
        .query_opt(
            "SELECT ticket_id,input_json,result_json FROM typed_ticket_parent_operations
         WHERE workspace_id=$1 AND operation_key=$2",
            &[&workspace, key],
        )
        .await
        .map_err(unavailable)?;
    if let Some(receipt) = receipt {
        let original: &str = receipt.try_get(1).map_err(unavailable)?;
        if original != input {
            return Err(TicketError::OperationFingerprintMismatch {
                operation_key: key.clone(),
            }
            .into());
        }
        let stored_child: &str = receipt.try_get(0).map_err(unavailable)?;
        let encoded: &str = receipt.try_get(2).map_err(unavailable)?;
        let result: TicketParentLink = serde_json::from_str(encoded).map_err(json_error)?;
        if stored_child != result.ticket_id
            || result.parent.as_ref().map(|summary| summary.id.as_str())
                != result.observation.parent_ticket_id.as_deref()
        {
            return Err(Error::Store(
                "inconsistent stored Ticket parent receipt".into(),
            ));
        }
        check_targets(stored_child, result.observation.parent_ticket_id.as_deref())?;
        return Ok(result);
    }

    let child_ref = match selector {
        TicketIdOrSlug::Id(value) | TicketIdOrSlug::Slug(value) | TicketIdOrSlug::Query(value) => {
            value
        }
    };
    let child_id =
        &resolve_ticket_id(tx, workspace, child_ref, AmbiguousReference::ReportConflict).await?;
    lock_child(tx, workspace, child_id).await?;
    let before = parent_observation(tx, workspace, child_id).await?;
    if before != request.expected {
        return Err(conflict(
            "stale Ticket parent observation; reread before editing",
        ));
    }
    let parent_id = match request.parent.as_deref() {
        Some(reference) => Some(
            resolve_ticket_id(tx, workspace, reference, AmbiguousReference::ReportConflict).await?,
        ),
        None => None,
    };
    let parent_id = parent_id.as_deref();
    check_targets(child_id, parent_id)?;
    if let Some(id) = parent_id {
        require_ticket(tx, workspace, id).await?;
        require_acyclic_parent(tx, workspace, child_id, id).await?;
    }
    let changed = before.parent_ticket_id.as_deref() != parent_id;
    let observation = if changed {
        TicketParentObservation {
            parent_ticket_id: parent_id.map(str::to_owned),
            last_operation_key: Some(key.clone()),
        }
    } else {
        before.clone()
    };
    let result = parent_projection(tx, workspace, child_id, observation).await?;
    let at = now();
    let before_json = serde_json::to_string(&before).map_err(json_error)?;
    let result_json = serde_json::to_string(&result).map_err(json_error)?;
    let context_json = serde_json::to_string(source_context).map_err(json_error)?;
    let event = if changed {
        lock_operation_key(tx, workspace, key).await?;
        let digest = ticket_content_digest(
            &load_core_by_id(tx, workspace, child_id)
                .await?
                .into_ticket(),
        );
        tx.execute(
            "INSERT INTO typed_ticket_parent_links (workspace_id,ticket_id,parent_ticket_id,last_operation_key)
             VALUES ($1,$2,$3,$4) ON CONFLICT (workspace_id,ticket_id) DO UPDATE
             SET parent_ticket_id=EXCLUDED.parent_ticket_id,last_operation_key=EXCLUDED.last_operation_key",
            &[&workspace, &child_id, &parent_id, key],
        ).await.map_err(unavailable)?;
        let event_ref =
            append_parent_changed(tx, workspace, &result, &before_json, &at, source_context)
                .await?;
        touch_ticket(tx, workspace, child_id, &at).await?;
        Some((event_ref, digest))
    } else {
        None
    };
    tx.execute(
        "INSERT INTO typed_ticket_parent_operations
            (workspace_id,operation_key,ticket_id,input_json,before_json,result_json,source_context_json,at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
        &[&workspace, key, child_id, &input, &before_json, &result_json, &context_json, &at],
    ).await.map_err(unavailable)?;
    if let Some((event_ref, digest)) = event {
        record_changed(tx, workspace, child_id, &at, &event_ref, &digest).await?;
    }
    Ok(result)
}

async fn require_acyclic_parent(
    tx: &Transaction<'_>,
    workspace: &str,
    child_id: &str,
    parent_id: &str,
) -> Result<()> {
    // UNION (not UNION ALL) visits each ancestor once, even on corrupt data.
    // Because each node has at most one parent, a walk without a terminal
    // node is cyclic. Do not allow attaching a child to such a component.
    let row = tx
        .query_one(
            "WITH RECURSIVE ancestors(id) AS (
             SELECT $3::text COLLATE \"C\"
             UNION
             SELECT p.parent_ticket_id FROM ancestors a JOIN typed_ticket_parent_links p
               ON p.workspace_id=$1 AND p.ticket_id=a.id WHERE p.parent_ticket_id IS NOT NULL
         )
         SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=$2)
             OR NOT EXISTS (
                 SELECT 1 FROM ancestors a LEFT JOIN typed_ticket_parent_links p
                   ON p.workspace_id=$1 AND p.ticket_id=a.id WHERE p.parent_ticket_id IS NULL
             )",
            &[&workspace, &child_id, &parent_id],
        )
        .await
        .map_err(unavailable)?;
    if row.try_get::<_, bool>(0).map_err(unavailable)? {
        return Err(conflict("Ticket parent link would contain a cycle"));
    }
    Ok(())
}

async fn append_parent_changed(
    tx: &Transaction<'_>,
    workspace: &str,
    result: &TicketParentLink,
    before_json: &str,
    at: &str,
    source_context: &BTreeMap<String, String>,
) -> Result<String> {
    let id = &result.ticket_id;
    let mut attributes = source_context.clone();
    let after_json = serde_json::to_string(&result.observation).map_err(json_error)?;
    let key = result
        .observation
        .last_operation_key
        .as_ref()
        .ok_or_else(|| Error::Store("changed Ticket parent has no operation key".into()))?;
    attributes.extend([
        ("operation_key".into(), key.clone()),
        ("parent_before".into(), before_json.into()),
        ("parent_after".into(), after_json),
    ]);
    let author = default_author();
    let row = tx.query_one(
        "WITH next AS (
             SELECT COALESCE(MAX(event_index),-1)+1 AS idx FROM typed_ticket_events
             WHERE workspace_id=$1 AND ticket_id=$2
         )
         INSERT INTO typed_ticket_events
             (workspace_id,ticket_id,event_index,event_ref,kind,author,at,heading,body)
         SELECT $1,$2,idx,$2||':'||idx::text,'parent_changed',$3,$4,'Parent changed','Ticket parent changed'
         FROM next RETURNING event_index,event_ref",
        &[&workspace, id, &author, &at],
    ).await.map_err(unavailable)?;
    let index: i64 = row.try_get(0).map_err(unavailable)?;
    let event_ref = row.try_get(1).map_err(unavailable)?;
    let (keys, values): (Vec<_>, Vec<_>) = attributes
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .unzip();
    tx.execute(
        "INSERT INTO typed_ticket_event_attributes (workspace_id,ticket_id,event_index,key,value)
         SELECT $1,$2,$3,key,value FROM unnest($4::text[],$5::text[]) AS a(key,value)",
        &[&workspace, id, &index, &keys, &values],
    )
    .await
    .map_err(unavailable)?;
    Ok(event_ref)
}

/// Records (or replaces) the directed edge. Author selection belongs to the
/// caller; `None` retains the legacy store's default-author behavior.
pub(super) async fn record_relation(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket_id: &str,
    target_id: &str,
    kind: TicketRelationKind,
    note: Option<&str>,
    author: Option<&str>,
) -> Result<TicketRelation> {
    if note.is_some_and(|value| value.contains('\0'))
        || author.is_some_and(|value| value.contains('\0'))
    {
        return Err(conflict("Ticket relation note and author must be NUL-free"));
    }
    lock_child(tx, workspace, ticket_id).await?;
    lock_relation_target(tx, workspace, target_id).await?;
    let relation = TicketRelation {
        ticket_id: ticket_id.into(),
        target: target_id.into(),
        kind,
        note: note.map(str::to_owned),
        author: author.map(str::to_owned).unwrap_or_else(default_author),
        at: now(),
    };
    tx.execute(
        "INSERT INTO typed_ticket_relations (workspace_id,ticket_id,kind,target,note,author,at)
         VALUES ($1,$2,$3,$4,$5,$6,$7)
         ON CONFLICT (workspace_id,ticket_id,kind,target) DO UPDATE
         SET note=EXCLUDED.note,author=EXCLUDED.author,at=EXCLUDED.at",
        &[
            &workspace,
            &ticket_id,
            &kind.as_str(),
            &target_id,
            &relation.note,
            &relation.author,
            &relation.at,
        ],
    )
    .await
    .map_err(unavailable)?;
    Ok(relation)
}

pub(super) async fn remove_relation(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket_id: &str,
    target_id: &str,
    kind: TicketRelationKind,
) -> Result<TicketRelation> {
    lock_child(tx, workspace, ticket_id).await?;
    lock_relation_target(tx, workspace, target_id).await?;
    let row = tx
        .query_opt(
            "DELETE FROM typed_ticket_relations
         WHERE workspace_id=$1 AND ticket_id=$2 AND kind=$3 AND target=$4
         RETURNING ticket_id,kind,target,note,author,at",
            &[&workspace, &ticket_id, &kind.as_str(), &target_id],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| TicketError::NotFound(format!("relation {ticket_id} {kind} {target_id}")))?;
    let relation = decode_relation(&row)?;
    touch_ticket(tx, workspace, ticket_id, &now()).await?;
    Ok(relation)
}

/// `ticket_id` filters both orientations without manufacturing inverse rows.
/// The caller owns authorization of the search and of the returned edges.
pub(super) async fn query_relations(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket_id: Option<&str>,
    kind: Option<TicketRelationKind>,
) -> Result<Vec<TicketRelation>> {
    if let Some(id) = ticket_id {
        require_ticket(tx, workspace, id).await?;
    }
    let mut relations = tx
        .query(
            "SELECT ticket_id,kind,target,note,author,at FROM typed_ticket_relations
         WHERE workspace_id=$1 AND ($2::text IS NULL OR ticket_id=$2 OR target=$2)
           AND ($3::text IS NULL OR kind=$3)",
            &[
                &workspace,
                &ticket_id,
                &kind.map(TicketRelationKind::as_str),
            ],
        )
        .await
        .map_err(unavailable)?
        .iter()
        .map(decode_relation)
        .collect::<Result<Vec<_>>>()?;
    // Legacy list order uses domain enum order, not SQL's lexical kind order.
    relations.sort_by(|a, b| {
        (&a.ticket_id, a.kind, &a.target, &a.at).cmp(&(&b.ticket_id, b.kind, &b.target, &b.at))
    });
    Ok(relations)
}

pub(super) async fn read_relation_view(
    tx: &Transaction<'_>,
    workspace: &str,
    ticket_id: &str,
) -> Result<TicketRelationView> {
    Ok(load_core_by_id(tx, workspace, ticket_id)
        .await?
        .into_ticket()
        .relations)
}

fn decode_relation(row: &Row) -> Result<TicketRelation> {
    let kind: &str = row.try_get(1).map_err(unavailable)?;
    let kind = TicketRelationKind::parse(kind)
        .ok_or_else(|| Error::Store("invalid stored Ticket relation kind".into()))?;
    Ok(TicketRelation {
        ticket_id: row.try_get(0).map_err(unavailable)?,
        kind,
        target: row.try_get(2).map_err(unavailable)?,
        note: row.try_get(3).map_err(unavailable)?,
        author: row.try_get(4).map_err(unavailable)?,
        at: row.try_get(5).map_err(unavailable)?,
    })
}

async fn lock_relation_target(tx: &Transaction<'_>, workspace: &str, id: &str) -> Result<()> {
    // The relation table has no target FK. Keep the authorized target alive
    // through the write; KEY SHARE is compatible with another edge's source lock.
    if id.contains('\0')
        || tx
            .query_opt(
                "SELECT 1 FROM typed_tickets WHERE workspace_id=$1 AND ticket_id=$2 FOR KEY SHARE",
                &[&workspace, &id],
            )
            .await
            .map_err(unavailable)?
            .is_none()
    {
        return Err(TicketError::NotFound(id.into()).into());
    }
    Ok(())
}

async fn require_ticket(tx: &Transaction<'_>, workspace: &str, id: &str) -> Result<()> {
    if id.contains('\0')
        || tx
            .query_opt(
                "SELECT 1 FROM typed_tickets WHERE workspace_id=$1 AND ticket_id=$2",
                &[&workspace, &id],
            )
            .await
            .map_err(unavailable)?
            .is_none()
    {
        return Err(TicketError::NotFound(id.into()).into());
    }
    Ok(())
}

async fn lock_child(tx: &Transaction<'_>, workspace: &str, id: &str) -> Result<()> {
    if id.contains('\0') || tx.query_opt(
        "SELECT 1 FROM typed_tickets WHERE workspace_id=$1 AND ticket_id=$2 FOR NO KEY UPDATE",
        &[&workspace, &id],
    ).await.map_err(unavailable)?.is_none() {
        return Err(TicketError::NotFound(id.into()).into());
    }
    Ok(())
}

async fn touch_ticket(tx: &Transaction<'_>, workspace: &str, id: &str, at: &str) -> Result<()> {
    tx.execute(
        "UPDATE typed_tickets SET updated_at=$3 WHERE workspace_id=$1 AND ticket_id=$2",
        &[&workspace, &id, &at],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

fn now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn default_author() -> String {
    std::env::var("USER").unwrap_or_else(|_| "unknown".into())
}

fn conflict(message: &str) -> Error {
    TicketError::Conflict(message.into()).into()
}

fn json_error(error: serde_json::Error) -> Error {
    Error::Store(format!("invalid Ticket link JSON: {error}"))
}
