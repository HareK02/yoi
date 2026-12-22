//! Validate SQLite classification and parent receipts before copying them verbatim.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use ticket::{
    TicketIdOrSlug, TicketParentLink, TicketParentObservation, TicketParentSetRequest,
    TicketTagSetRequest, WorkspaceTag, WorkspaceTagAction, WorkspaceTagMutation,
};

use super::reject;
use crate::{Error, Result};

type Identity = BTreeMap<String, String>;
type TagInput<T> = (String, String, T, Identity);

pub(super) fn validate(conn: &Connection) -> Result<()> {
    validate_tags(conn)?;
    validate_parents(conn)
}

struct Receipt<'a> {
    table: &'static str,
    workspace: &'a str,
    key: &'a str,
}

impl Receipt<'_> {
    fn invalid(&self, reason: &str) -> Error {
        reject(format!(
            "invalid {} receipt in Workspace {:?} for operation {:?}: {reason}",
            self.table, self.workspace, self.key
        ))
    }

    fn require(&self, condition: bool, reason: &str) -> Result<()> {
        if !condition {
            return Err(self.invalid(reason));
        }
        Ok(())
    }

    fn decode<T: DeserializeOwned>(&self, json: &str, column: &str) -> Result<T> {
        serde_json::from_str(json).map_err(|_| self.invalid(column))
    }

    fn snapshot<T: DeserializeOwned + Serialize>(&self, json: &str, column: &str) -> Result<T> {
        let snapshot = self.decode::<T>(json, column)?;
        // In particular, a nullable field that replay deserializes as None when
        // omitted was still explicitly written by SQLite. Compare the shape,
        // not the spelling; only input_json is a byte-for-byte replay key.
        let shape = serde_json::to_value(&snapshot).map_err(|_| self.invalid(column))?;
        self.require(
            shape == self.decode::<serde_json::Value>(json, column)?,
            column,
        )?;
        Ok(snapshot)
    }

    fn input(
        &self,
        raw: &str,
        tuple: &impl Serialize,
        identity: &Identity,
        context: &str,
    ) -> Result<()> {
        let mut source: Identity = self.decode(context, "source_context_json")?;
        source.retain(|key, _| {
            matches!(
                key.as_str(),
                "source_account_id" | "source_user_id" | "source_runtime_id" | "source_worker_id"
            )
        });
        self.require(
            identity == &source,
            "input principal differs from saved source context",
        )?;
        self.require(
            serde_json::to_string(tuple).map_err(|_| self.invalid("input_json"))? == raw,
            "input_json does not match the exact replay encoding",
        )
    }
}

fn valid_key(key: &str) -> bool {
    !key.trim().is_empty() && !key.contains(['\0', '\r', '\n']) && !key.contains("-->")
}

fn reference(selector: &TicketIdOrSlug) -> &str {
    // The SQLite writer uses the same resolver for all three variants.
    match selector {
        TicketIdOrSlug::Id(value) | TicketIdOrSlug::Slug(value) | TicketIdOrSlug::Query(value) => {
            value
        }
    }
}

fn matches_selector(
    conn: &Connection,
    workspace: &str,
    selector: &str,
    ticket: &str,
) -> Result<bool> {
    if selector == ticket {
        return Ok(true);
    }
    // Match the addressed Ticket's retained identity, not the outcome of
    // resolving the input today (which can be ambiguous or shadow a legacy key).
    // After deletion a historical slug may be gone, so don't resolve it afresh.
    Ok(conn
        .prepare_cached(
            "SELECT NOT EXISTS (SELECT 1 FROM main.typed_tickets
                             WHERE workspace_id=?1 AND ticket_id=?2)
             OR EXISTS (SELECT 1 FROM main.typed_tickets
                         WHERE workspace_id=?1 AND ticket_id=?2 AND slug=?3)
             OR EXISTS (SELECT 1 FROM main.workspace_resource_keys
                         WHERE workspace_id=?1 AND resource_kind='ticket'
                           AND resource_id=?2 AND resource_key=?3)
             OR EXISTS (SELECT 1 FROM main.ticket_objective_origins
                         WHERE workspace_id=?1 AND ticket_id=?2 AND resource_key=?3)",
        )?
        .query_row(params![workspace, ticket, selector], |row| row.get(0))?)
}

fn tag_name(name: &str) -> Option<&str> {
    let trimmed = name.trim();
    (!trimmed.is_empty() && trimmed.len() <= 128 && !name.chars().any(char::is_control))
        .then_some(trimmed)
}

fn tag_snapshot(tag: &WorkspaceTag, workspace: &str) -> bool {
    tag.workspace_id == workspace
        && !tag.id.trim().is_empty()
        && tag.id.len() <= 128
        && valid_key(&tag.last_operation_key)
        && tag_name(&tag.name) == Some(tag.name.as_str())
}

fn tag_set_matches(tags: &[WorkspaceTag], requested: &[String], workspace: &str) -> bool {
    if requested.len() > 100 || tags.len() != requested.len() {
        return false;
    }
    let mut ids: Vec<_> = requested.iter().map(String::as_str).collect();
    ids.sort_unstable();
    // Writer preserves request order in input_json, but stores sorted, unique
    // active snapshots as both before and result.
    ids.windows(2).all(|pair| pair[0] != pair[1])
        && tags
            .iter()
            .zip(ids)
            .all(|(tag, id)| tag.id == id && !tag.deleted && tag_snapshot(tag, workspace))
}

fn validate_tags(conn: &Connection) -> Result<()> {
    const TABLE: &str = "workspace_tag_operations";
    let mut stmt = conn.prepare(
        "SELECT workspace_id,operation_key,kind,target_id,input_json,source_context_json,before_json,result_json
           FROM main.workspace_tag_operations",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let key: String = row.get(1)?;
        let receipt = Receipt {
            table: TABLE,
            workspace: &workspace,
            key: &key,
        };
        let kind: String = row.get(2)?;
        let target: String = row.get(3)?;
        let raw: String = row.get(4)?;
        let context: String = row.get(5)?;
        let before_json: String = row.get(6)?;
        let result_json: String = row.get(7)?;
        receipt.require(
            valid_key(receipt.key) && !target.is_empty(),
            "invalid operation key or target",
        )?;
        match kind.as_str() {
            "create" | "rename" | "delete" => {
                let input: TagInput<WorkspaceTagMutation> = receipt.decode(&raw, "input_json")?;
                receipt.input(&raw, &input, &input.3, &context)?;
                let (operation, slot, request, _) = input;
                receipt.require(
                    operation == "mutate_workspace_tag"
                        && slot.is_empty()
                        && request.operation_key == receipt.key,
                    "Workspace tag input differs from the receipt key or operation",
                )?;
                let before: Option<WorkspaceTag> = receipt.snapshot(&before_json, "before_json")?;
                let after: WorkspaceTag = receipt.snapshot(&result_json, "result_json")?;
                receipt.require(
                    tag_snapshot(&after, receipt.workspace)
                        && after.id == target
                        && after.last_operation_key == receipt.key,
                    "result tag differs from the Workspace, target, or operation key",
                )?;
                let previous_matches = |tag: &WorkspaceTag, id: &str, key: &str| {
                    tag_snapshot(tag, receipt.workspace)
                        && !tag.deleted
                        && tag.id == target
                        && id == target
                        && tag.last_operation_key == key
                        && key != receipt.key
                };
                let valid = match (kind.as_str(), request.action, before.as_ref()) {
                    ("create", WorkspaceTagAction::Create { name }, None) => {
                        !after.deleted && tag_name(&name) == Some(after.name.as_str())
                    }
                    (
                        "rename",
                        WorkspaceTagAction::Rename {
                            tag_id,
                            expected_last_operation_key,
                            name,
                        },
                        Some(tag),
                    ) => {
                        previous_matches(tag, &tag_id, &expected_last_operation_key)
                            && !after.deleted
                            && tag_name(&name) == Some(after.name.as_str())
                    }
                    (
                        "delete",
                        WorkspaceTagAction::Delete {
                            tag_id,
                            expected_last_operation_key,
                        },
                        Some(tag),
                    ) => {
                        previous_matches(tag, &tag_id, &expected_last_operation_key)
                            && after.deleted
                            && after.name == tag.name
                    }
                    _ => false,
                };
                receipt.require(valid, "Workspace tag kind, input, and snapshots disagree")?;
            }
            "set_ticket_tags" => {
                let input: TagInput<(TicketIdOrSlug, TicketTagSetRequest)> =
                    receipt.decode(&raw, "input_json")?;
                receipt.input(&raw, &input, &input.3, &context)?;
                let (operation, slot, (selector, request), _) = input;
                receipt.require(
                    operation == kind
                        && slot.is_empty()
                        && request.operation_key == receipt.key
                        && matches_selector(
                            conn,
                            receipt.workspace,
                            reference(&selector),
                            &target,
                        )?,
                    "Ticket tag input differs from the receipt key, target, or operation",
                )?;
                let before: Vec<WorkspaceTag> = receipt.snapshot(&before_json, "before_json")?;
                let after: Vec<WorkspaceTag> = receipt.snapshot(&result_json, "result_json")?;
                receipt.require(
                    tag_set_matches(&before, &request.expected_tag_ids, receipt.workspace)
                        && tag_set_matches(&after, &request.tag_ids, receipt.workspace)
                        && before.iter().all(|tag| {
                            after
                                .binary_search_by(|other| other.id.cmp(&tag.id))
                                .map_or(true, |index| after[index] == *tag)
                        }),
                    "Ticket tag sets differ from the saved input or change a tag definition",
                )?;
            }
            _ => return Err(receipt.invalid("unsupported operation kind")),
        }
    }

    // All saved tag definitions, including tombstones, were written together
    // with the receipt for their final key. Memberships have no such key.
    let mut stmt = conn.prepare(
        "SELECT t.workspace_id,t.tag_id,t.last_operation_key,t.name,t.deleted,o.result_json
           FROM main.workspace_tags t LEFT JOIN main.workspace_tag_operations o
             ON o.workspace_id=t.workspace_id AND o.operation_key=t.last_operation_key
            AND o.target_id=t.tag_id AND o.kind IN ('create','rename','delete')",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let key: String = row.get(2)?;
        let receipt = Receipt {
            table: TABLE,
            workspace: &workspace,
            key: &key,
        };
        let result: Option<String> = row.get(5)?;
        let after: WorkspaceTag = receipt.decode(
            &result.ok_or_else(|| receipt.invalid("missing final Workspace tag receipt"))?,
            "result_json",
        )?;
        receipt.require(
            after.name == row.get::<_, String>(3)?
                && i64::from(after.deleted) == row.get::<_, i64>(4)?,
            "final Workspace tag differs from its receipt",
        )?;
    }
    Ok(())
}

fn validate_parents(conn: &Connection) -> Result<()> {
    const TABLE: &str = "typed_ticket_parent_operations";
    let mut stmt = conn.prepare(
        "SELECT workspace_id,operation_key,ticket_id,input_json,before_json,result_json,source_context_json
           FROM main.typed_ticket_parent_operations",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let key: String = row.get(1)?;
        let receipt = Receipt {
            table: TABLE,
            workspace: &workspace,
            key: &key,
        };
        let child: String = row.get(2)?;
        let raw: String = row.get(3)?;
        let input: (TicketIdOrSlug, TicketParentSetRequest, Identity) =
            receipt.decode(&raw, "input_json")?;
        receipt.input(&raw, &input, &input.2, &row.get::<_, String>(6)?)?;
        let (selector, request, _) = input;
        receipt.require(
            valid_key(&key)
                && !child.is_empty()
                && request.operation_key == key
                && matches_selector(conn, &workspace, reference(&selector), &child)?,
            "Ticket parent input differs from the receipt key or child",
        )?;
        let before: TicketParentObservation =
            receipt.snapshot(&row.get::<_, String>(4)?, "before_json")?;
        let after: TicketParentLink = receipt.snapshot(&row.get::<_, String>(5)?, "result_json")?;
        let observed_parent = after.observation.parent_ticket_id.as_deref();
        receipt.require(
            before == request.expected
                && before.parent_ticket_id.as_deref() != Some(child.as_str())
                && before
                    .last_operation_key
                    .as_deref()
                    .map_or(before.parent_ticket_id.is_none(), valid_key)
                && after.ticket_id == child
                && observed_parent != Some(child.as_str())
                && after.parent.as_ref().map(|summary| summary.id.as_str()) == observed_parent,
            "Ticket parent CAS, child, or parent summary disagrees with its receipt",
        )?;
        match (request.parent.as_deref(), after.parent.as_ref()) {
            (None, None) => {}
            (Some(selector), Some(parent)) => {
                receipt.require(
                    matches_selector(conn, &workspace, selector, &parent.id)?,
                    "desired parent differs from the saved result",
                )?;
                let resource_key: Option<String> = conn
                    .prepare_cached(
                        "SELECT resource_key FROM main.workspace_resource_keys
                      WHERE workspace_id=?1 AND resource_kind='ticket' AND resource_id=?2",
                    )?
                    .query_row(params![workspace, parent.id], |row| row.get(0))
                    .optional()?;
                receipt.require(
                    !parent.id.is_empty()
                        && !parent.resource_key.is_empty()
                        && resource_key.is_none_or(|current| current == parent.resource_key),
                    "parent summary differs from the retained identity",
                )?;
            }
            _ => return Err(receipt.invalid("parent presence differs from the saved input")),
        }
        let expected_key = if before.parent_ticket_id == after.observation.parent_ticket_id {
            before.last_operation_key.as_deref()
        } else {
            Some(key.as_str())
        };
        receipt.require(
            after.observation.last_operation_key.as_deref() == expected_key,
            "Ticket parent result has the wrong observation key",
        )?;
    }

    // A changed parent, even an unlink, leaves a final-key row. A never-mutated
    // child may have no row and a no-op receipt is not a final-key witness.
    let mut stmt = conn.prepare(
        "SELECT p.workspace_id,p.ticket_id,p.parent_ticket_id,p.last_operation_key,o.before_json,o.result_json
           FROM main.typed_ticket_parent_links p LEFT JOIN main.typed_ticket_parent_operations o
             ON o.workspace_id=p.workspace_id AND o.operation_key=p.last_operation_key AND o.ticket_id=p.ticket_id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let child: String = row.get(1)?;
        let parent: Option<String> = row.get(2)?;
        let key: String = row.get(3)?;
        let receipt = Receipt {
            table: TABLE,
            workspace: &workspace,
            key: &key,
        };
        if let (Some(before), Some(after)) = (
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ) {
            let before: TicketParentObservation = receipt.decode(&before, "before_json")?;
            let after: TicketParentLink = receipt.decode(&after, "result_json")?;
            if before.parent_ticket_id != after.observation.parent_ticket_id
                && after.observation.parent_ticket_id == parent
            {
                continue;
            }
        }
        if let Some(parent) = parent.as_deref()
            && objective_retirement_link(conn, &workspace, &child, parent, &key)?
        {
            continue;
        }
        return Err(receipt.invalid("missing or inconsistent final Ticket parent receipt"));
    }
    Ok(())
}

fn objective_retirement_link(
    conn: &Connection,
    workspace: &str,
    child: &str,
    parent: &str,
    key: &str,
) -> Result<bool> {
    // Host migration 147 wrote these parent links without product receipts.
    // A key prefix alone is not provenance: require the matching retained
    // origin decision and no evidence this key came from a product mutation.
    let Some(suffix) = key.strip_prefix("objective-retirement-v147:") else {
        return Ok(false);
    };
    if !uuid::Uuid::parse_str(suffix)
        .is_ok_and(|id| id.get_version_num() == 7 && id.to_string() == suffix)
    {
        return Ok(false);
    }
    Ok(conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM main.ticket_objective_link_origins l
                          JOIN main.ticket_objective_origins o USING(workspace_id,objective_id)
                         WHERE l.workspace_id=?1 AND l.ticket_id=?2 AND o.ticket_id=?3 AND l.decision='parent')
            AND NOT EXISTS (SELECT 1 FROM main.typed_ticket_events e
                            JOIN main.typed_ticket_event_attributes a USING(workspace_id,ticket_id,event_index)
                            WHERE e.workspace_id=?1 AND e.ticket_id=?2 AND e.kind='parent_changed'
                              AND a.key='operation_key' AND a.value=?4)",
    )?.query_row(params![workspace, child, parent, key], |row| row.get(0))?)
}
