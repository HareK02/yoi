//! Validate SQLite classification and parent receipts before copying them verbatim.

use std::collections::{BTreeMap, BTreeSet};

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

fn source_identity_key(key: &str) -> bool {
    matches!(
        key,
        "source_account_id" | "source_user_id" | "source_runtime_id" | "source_worker_id"
    )
}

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
        source.retain(|key, _| source_identity_key(key));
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

const TAG_TABLE: &str = "workspace_tag_operations";
const PARENT_TABLE: &str = "typed_ticket_parent_operations";
const TAG_HISTORY: &str = "tag definition history: missing or inconsistent predecessor";
const TAG_EVENT: &str = "Ticket tag event group: missing or inconsistent receipt or event";
const PARENT_EVENT: &str = "Ticket parent event group: missing or inconsistent receipt or event";
const EVENT_IDENTITY: &str = "replay identity differs from saved Ticket event";
const PARENT_FINAL: &str = "missing or inconsistent final Ticket parent receipt or link";

type ScopedKey = (String, String);

fn scoped(workspace: &str, key: &str) -> ScopedKey {
    (workspace.to_owned(), key.to_owned())
}

fn ticket_exists(conn: &Connection, workspace: &str, ticket: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM main.typed_tickets WHERE workspace_id=?1 AND ticket_id=?2)")?
        .query_row(params![workspace, ticket], |r| r.get(0))?)
}

fn visit_events<T: DeserializeOwned + Serialize>(
    conn: &Connection,
    table: &'static str,
    kind: &str,
    fields: (&str, &str),
    reason: &str,
    mut visit: impl FnMut(&Receipt<'_>, &str, &Identity, T, T) -> Result<()>,
) -> Result<()> {
    // Keep events whose evidence is missing in the scan. Per-Ticket event_index,
    // not wall time or operation-key spelling, orders committed changes.
    let mut stmt = conn.prepare(
        "SELECT e.workspace_id,e.ticket_id,e.event_index,k.value,b.value,a.value
         FROM main.typed_ticket_events e
         LEFT JOIN main.typed_ticket_event_attributes k
           ON (e.workspace_id,e.ticket_id,e.event_index)=(k.workspace_id,k.ticket_id,k.event_index) AND k.key='operation_key'
         LEFT JOIN main.typed_ticket_event_attributes b
           ON (e.workspace_id,e.ticket_id,e.event_index)=(b.workspace_id,b.ticket_id,b.event_index) AND b.key=?2
         LEFT JOIN main.typed_ticket_event_attributes a
           ON (e.workspace_id,e.ticket_id,e.event_index)=(a.workspace_id,a.ticket_id,a.event_index) AND a.key=?3
         WHERE e.kind=?1
         ORDER BY e.workspace_id,e.ticket_id,e.event_index",
    )?;
    let mut attributes = conn.prepare(
        "SELECT key,value FROM main.typed_ticket_event_attributes
         WHERE (workspace_id,ticket_id,event_index)=(?1,?2,?3)",
    )?;
    let mut rows = stmt.query(params![kind, fields.0, fields.1])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let ticket: String = row.get(1)?;
        let index: i64 = row.get(2)?;
        let key: Option<String> = row.get(3)?;
        let event_ref = format!("{ticket}:{index}");
        let receipt = Receipt {
            table,
            workspace: &workspace,
            key: key.as_deref().unwrap_or(&event_ref),
        };
        let (Some(key), Some(before), Some(after)) = (
            key.as_deref(),
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ) else {
            return Err(receipt.invalid(reason));
        };
        receipt.require(valid_key(key), reason)?;
        // The old operation stamped the same identity on the event and saved
        // replay input. Do not compare other (mutable-role) context or author.
        let mut identity = Identity::new();
        let mut facts = attributes.query(params![workspace, ticket, index])?;
        while let Some(fact) = facts.next()? {
            let key: String = fact.get(0)?;
            if source_identity_key(&key) {
                identity.insert(key, fact.get(1)?);
            }
        }
        visit(
            &receipt,
            &ticket,
            &identity,
            receipt.snapshot(&before, reason)?,
            receipt.snapshot(&after, reason)?,
        )?;
    }
    Ok(())
}

struct TagDefinition {
    identity: Identity,
    before: Option<WorkspaceTag>,
    after: WorkspaceTag,
}

struct TagSet {
    identity: Identity,
    ticket: String,
    before: Vec<WorkspaceTag>,
    after: Vec<WorkspaceTag>,
    seen: bool,
}

fn validate_tags(conn: &Connection) -> Result<()> {
    let mut definitions = BTreeMap::new();
    let mut sets = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT workspace_id,operation_key,kind,target_id,input_json,source_context_json,before_json,result_json
           FROM main.workspace_tag_operations",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let key: String = row.get(1)?;
        let receipt = Receipt {
            table: TAG_TABLE,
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
                let (operation, slot, request, identity) = input;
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
                definitions.insert(
                    scoped(&workspace, &key),
                    TagDefinition {
                        identity,
                        before,
                        after,
                    },
                );
            }
            "set_ticket_tags" => {
                let input: TagInput<(TicketIdOrSlug, TicketTagSetRequest)> =
                    receipt.decode(&raw, "input_json")?;
                receipt.input(&raw, &input, &input.3, &context)?;
                let (operation, slot, (selector, request), identity) = input;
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
                sets.insert(
                    scoped(&workspace, &key),
                    TagSet {
                        identity,
                        ticket: target,
                        before,
                        after,
                        seen: false,
                    },
                );
            }
            _ => return Err(receipt.invalid("unsupported operation kind")),
        }
    }

    validate_tag_definitions(conn, &definitions)?;
    validate_tag_membership(conn, &definitions, sets)
}

fn validate_tag_definitions(
    conn: &Connection,
    definitions: &BTreeMap<ScopedKey, TagDefinition>,
) -> Result<()> {
    // Tags are tombstoned, never physically removed. Walk from each final
    // definition through its saved predecessors; reject detached branches too.
    let mut visited = BTreeSet::new();
    let mut stmt = conn.prepare(
        "SELECT workspace_id,tag_id,last_operation_key,name,deleted,normalized_name
         FROM main.workspace_tags",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let key: String = row.get(2)?;
        let receipt = Receipt {
            table: TAG_TABLE,
            workspace: &workspace,
            key: &key,
        };
        let final_key = scoped(&workspace, &key);
        let mut definition = definitions
            .get(&final_key)
            .ok_or_else(|| receipt.invalid("missing final Workspace tag receipt"))?;
        receipt.require(
            definition.after.id == row.get::<_, String>(1)?
                && definition.after.name == row.get::<_, String>(3)?
                && i64::from(definition.after.deleted) == row.get::<_, i64>(4)?
                && definition.after.name.to_lowercase() == row.get::<_, String>(5)?,
            "final Workspace tag differs from its receipt",
        )?;
        receipt.require(visited.insert(final_key), TAG_HISTORY)?;
        while let Some(before) = &definition.before {
            let receipt = Receipt {
                table: TAG_TABLE,
                workspace: &workspace,
                key: &before.last_operation_key,
            };
            let prior = scoped(&workspace, receipt.key);
            definition = definitions
                .get(&prior)
                .ok_or_else(|| receipt.invalid(TAG_HISTORY))?;
            receipt.require(
                definition.after == *before && visited.insert(prior),
                TAG_HISTORY,
            )?;
        }
    }
    if let Some((workspace, key)) = definitions.keys().find(|key| !visited.contains(*key)) {
        return Err(Receipt {
            table: TAG_TABLE,
            workspace,
            key,
        }
        .invalid("tag definition history: receipt does not lead to a retained tag definition"));
    }
    Ok(())
}

fn check_tag_snapshots<'a>(
    receipt: &Receipt<'_>,
    definitions: &BTreeMap<ScopedKey, TagDefinition>,
    tags: impl Iterator<Item = &'a WorkspaceTag>,
) -> Result<()> {
    for tag in tags {
        receipt.require(
            definitions
                .get(&scoped(receipt.workspace, &tag.last_operation_key))
                .is_some_and(|definition| definition.after == *tag && !tag.deleted),
            "tag definition history: Ticket tag snapshot differs from its definition receipt",
        )?;
    }
    Ok(())
}

fn validate_tag_membership(
    conn: &Connection,
    definitions: &BTreeMap<ScopedKey, TagDefinition>,
    mut sets: BTreeMap<ScopedKey, TagSet>,
) -> Result<()> {
    let mut membership: BTreeMap<ScopedKey, Vec<String>> = BTreeMap::new();
    let mut delete_events = BTreeSet::new();
    visit_events(
        conn,
        TAG_TABLE,
        "tags_changed",
        ("tags_before", "tags_after"),
        TAG_EVENT,
        |receipt, ticket, identity, before: Vec<WorkspaceTag>, after: Vec<WorkspaceTag>| {
            let key = scoped(receipt.workspace, receipt.key);
            let target = scoped(receipt.workspace, ticket);
            if let Some(set) = sets.get_mut(&key) {
                receipt.require(
                    !set.seen
                        && set.ticket == ticket
                        && before != after
                        && set.before == before
                        && set.after == after,
                    TAG_EVENT,
                )?;
                receipt.require(&set.identity == identity, EVENT_IDENTITY)?;
                set.seen = true;
            } else {
                // A delete may emit zero or many events, at most one per Ticket.
                // It removes precisely the active definition in the delete's before.
                let deleted = definitions
                    .get(&key)
                    .filter(|d| d.after.deleted)
                    .ok_or_else(|| receipt.invalid(TAG_EVENT))?;
                receipt.require(&deleted.identity == identity, EVENT_IDENTITY)?;
                let deleted = deleted
                    .before
                    .as_ref()
                    .ok_or_else(|| receipt.invalid(TAG_EVENT))?;
                receipt.require(
                    before
                        .iter()
                        .filter(|tag| tag.id == deleted.id)
                        .eq([deleted])
                        && before.iter().filter(|tag| tag.id != deleted.id).eq(&after)
                        && delete_events.insert((key, ticket.to_owned())),
                    TAG_EVENT,
                )?;
            }
            check_tag_snapshots(receipt, definitions, before.iter().chain(&after))?;
            // Renames change displayed snapshots without any membership event.
            // Chain only IDs across events, not names or tag operation keys.
            let previous = membership.entry(target).or_default();
            receipt.require(
                previous.iter().eq(before.iter().map(|tag| &tag.id)),
                "Ticket tag event group: membership history is discontinuous",
            )?;
            *previous = after.into_iter().map(|tag| tag.id).collect();
            Ok(())
        },
    )?;
    for ((workspace, key), set) in sets {
        let receipt = Receipt {
            table: TAG_TABLE,
            workspace: &workspace,
            key: &key,
        };
        // A deleted Ticket cascades its events/memberships but keeps receipts.
        if set.before != set.after && ticket_exists(conn, &workspace, &set.ticket)? {
            receipt.require(set.seen, TAG_EVENT)?;
        }
        if !set.seen {
            check_tag_snapshots(&receipt, definitions, set.before.iter().chain(&set.after))?;
        }
    }
    let mut stmt = conn.prepare(
        "SELECT l.workspace_id,l.ticket_id,l.tag_id,t.deleted
         FROM main.typed_ticket_tags l LEFT JOIN main.workspace_tags t USING(workspace_id,tag_id)
         ORDER BY l.workspace_id,l.ticket_id,l.tag_id",
    )?;
    let mut rows = stmt.query([])?;
    let mut projection: BTreeMap<ScopedKey, Vec<String>> = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let ticket: String = row.get(1)?;
        // A tombstoned tag must leave no raw link, not merely be filtered
        // out of the read projection.
        if row.get::<_, Option<i64>>(3)? != Some(0) {
            return Err(tag_membership_mismatch(&workspace, &ticket));
        }
        projection
            .entry((workspace, ticket))
            .or_default()
            .push(row.get(2)?);
    }
    for (key, tags) in membership {
        if tags != projection.remove(&key).unwrap_or_default() {
            return Err(tag_membership_mismatch(&key.0, &key.1));
        }
    }
    if let Some(((workspace, ticket), _)) = projection.first_key_value() {
        return Err(tag_membership_mismatch(workspace, ticket));
    }
    Ok(())
}

fn tag_membership_mismatch(workspace: &str, ticket: &str) -> Error {
    reject(format!(
        "final Ticket tag membership differs from history in Workspace {workspace:?} for Ticket {ticket:?}"
    ))
}

struct ParentChange {
    identity: Identity,
    child: String,
    before: TicketParentObservation,
    after: TicketParentObservation,
    seen: bool,
}

impl ParentChange {
    fn changed(&self) -> bool {
        self.before.parent_ticket_id != self.after.parent_ticket_id
    }
}

fn validate_parents(conn: &Connection) -> Result<()> {
    let mut operations = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT workspace_id,operation_key,ticket_id,input_json,before_json,result_json,source_context_json
           FROM main.typed_ticket_parent_operations",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let key: String = row.get(1)?;
        let receipt = Receipt {
            table: PARENT_TABLE,
            workspace: &workspace,
            key: &key,
        };
        let child: String = row.get(2)?;
        let raw: String = row.get(3)?;
        let input: (TicketIdOrSlug, TicketParentSetRequest, Identity) =
            receipt.decode(&raw, "input_json")?;
        receipt.input(&raw, &input, &input.2, &row.get::<_, String>(6)?)?;
        let (selector, request, identity) = input;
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
        operations.insert(
            scoped(&workspace, &key),
            ParentChange {
                identity,
                child,
                before,
                after: after.observation,
                seen: false,
            },
        );
    }

    validate_parent_history(conn, operations)
}

fn validate_parent_history(
    conn: &Connection,
    mut operations: BTreeMap<ScopedKey, ParentChange>,
) -> Result<()> {
    // Check projection -> changed receipt independently of the event scan.
    // Receipt-free links written by Objective retirement are not supported:
    // their provenance table (ticket_objective_link_origins) is not mapped by
    // this importer. Neither key spelling nor a matching parent is evidence.
    let mut links = BTreeMap::new();
    let mut stmt = conn.prepare(
        "SELECT workspace_id,ticket_id,parent_ticket_id,last_operation_key
         FROM main.typed_ticket_parent_links",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let child: String = row.get(1)?;
        let parent: Option<String> = row.get(2)?;
        let key: String = row.get(3)?;
        let receipt = Receipt {
            table: PARENT_TABLE,
            workspace: &workspace,
            key: &key,
        };
        let observation = TicketParentObservation {
            parent_ticket_id: parent,
            last_operation_key: Some(key.clone()),
        };
        receipt.require(
            operations
                .get(&scoped(&workspace, &key))
                .is_some_and(|op| op.child == child && op.changed() && op.after == observation),
            PARENT_FINAL,
        )?;
        links.insert((workspace, child), observation);
    }

    let mut final_events = BTreeMap::new();
    visit_events(
        conn,
        PARENT_TABLE,
        "parent_changed",
        ("parent_before", "parent_after"),
        PARENT_EVENT,
        |receipt,
         child,
         identity,
         before: TicketParentObservation,
         after: TicketParentObservation| {
            let operation = operations
                .get_mut(&scoped(receipt.workspace, receipt.key))
                .ok_or_else(|| receipt.invalid(PARENT_EVENT))?;
            receipt.require(
                !operation.seen
                    && operation.child == child
                    && operation.changed()
                    && operation.before == before
                    && operation.after == after,
                PARENT_EVENT,
            )?;
            receipt.require(&operation.identity == identity, EVENT_IDENTITY)?;
            operation.seen = true;
            let observation = final_events
                .entry(scoped(receipt.workspace, child))
                .or_insert_with(TicketParentObservation::default);
            receipt.require(
                *observation == before,
                "Ticket parent event group: parent history is discontinuous",
            )?;
            *observation = after;
            Ok(())
        },
    )?;

    for ((workspace, key), operation) in &operations {
        let receipt = Receipt {
            table: PARENT_TABLE,
            workspace,
            key,
        };
        if operation.changed() && ticket_exists(conn, workspace, &operation.child)? {
            receipt.require(operation.seen, PARENT_EVENT)?;
        }
        // No-op receipts don't identify a new event, but their observed key
        // must still resolve. Check it even when deletion cascaded the events.
        if let Some(prior) = &operation.before.last_operation_key {
            receipt.require(
                operations
                    .get(&scoped(workspace, prior))
                    .is_some_and(|previous| {
                        previous.child == operation.child
                            && previous.changed()
                            && previous.after == operation.before
                    }),
                "Ticket parent event group: missing or inconsistent prior parent receipt",
            )?;
        }
    }

    // The final change must still have a row (including NULL parent after
    // unlink). This compares observations only, never historical summaries.
    for (target, observation) in final_events {
        let receipt = Receipt {
            table: PARENT_TABLE,
            workspace: &target.0,
            key: observation
                .last_operation_key
                .as_deref()
                .unwrap_or(&target.1),
        };
        receipt.require(
            links.remove(&target).as_ref() == Some(&observation),
            PARENT_FINAL,
        )?;
    }
    if let Some(((workspace, child), observation)) = links.first_key_value() {
        return Err(Receipt {
            table: PARENT_TABLE,
            workspace,
            key: observation.last_operation_key.as_deref().unwrap_or(child),
        }
        .invalid(PARENT_FINAL));
    }
    Ok(())
}
