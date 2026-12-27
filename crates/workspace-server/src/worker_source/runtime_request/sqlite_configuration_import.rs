//! Editing history, exact adoption receipts and publication observations move
//! together. Import does not adopt a source or resume its external publication.

use std::collections::{BTreeMap, BTreeSet};

use config_source::{ConfigEntry, VirtualPath, WorkspaceConfigSchemaBundle};
use content_history::{BlobId, HistoryId, Object, ObjectId, TreeId};

use rusqlite::{OptionalExtension, params};

use super::{Connection, Kind, Result, Source, Table, reject};
use crate::{
    config_adoption::{self, ConfigurationAdoptionResult},
    config_source::{WorkspaceConfigState, load_state},
};

pub(super) const TABLES: &[Table] = &[
    table!(content_objects: kind Int16, hash Bytes, bytes Bytes),
    table!(content_scopes: workspace Text, target Text, head NullableBytes, erased Int16),
    table!(content_scope_objects: workspace Text, target Text, kind Int16, hash Bytes),
    table!(content_reachable: workspace Text, target Text, kind Int16, hash Bytes),
    table!(workspace_configuration_receipts: workspace_id Text, operation_id Text, request_fingerprint Text, result_json Text),
    table!(workspace_configuration_publication_observations: workspace_id Text, operation_id Text, stage Text, runtime_id Text, projection_digest Text, outcome Text, failure_cause Text),
];

fn object_id(kind: i64, hash: Vec<u8>) -> Result<ObjectId> {
    let hash = hash
        .try_into()
        .map_err(|_| reject("invalid configuration object ID"))?;
    match kind {
        1 => Ok(ObjectId::Blob(BlobId::from_bytes(hash))),
        2 => Ok(ObjectId::Tree(TreeId::from_bytes(hash))),
        3 => Ok(ObjectId::History(HistoryId::from_bytes(hash))),
        _ => Err(reject("invalid configuration object kind")),
    }
}

fn ids(conn: &Connection, sql: &str, workspace: &str) -> Result<BTreeSet<ObjectId>> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([workspace])?;
    let mut ids = BTreeSet::new();
    while let Some(r) = rows.next()? {
        ids.insert(object_id(r.get(0)?, r.get(1)?)?);
    }
    Ok(ids)
}

enum Edges {
    Blob,
    Tree(Vec<ObjectId>),
    History {
        root: TreeId,
        parent: Option<HistoryId>,
    },
}

pub(super) fn validate(conn: &Connection) -> Result<()> {
    if conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.content_scopes s
             WHERE s.target<>'configuration' OR NOT EXISTS
                 (SELECT 1 FROM main.workspaces w WHERE w.workspace_id=s.workspace))",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(reject(
            "configuration content scope has no supported Workspace target",
        ));
    }

    let mut stmt = conn.prepare("SELECT kind,hash,bytes FROM main.content_objects")?;
    let mut rows = stmt.query([])?;
    let mut objects = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let id = object_id(row.get(0)?, row.get(1)?)?;
        let bytes: Vec<u8> = row.get(2)?;
        let object = content_history::verify(id, &bytes)
            .map_err(|_| reject("invalid canonical configuration content"))?;
        let edges = match object {
            Object::Blob(_) => Edges::Blob,
            Object::Tree(tree) => {
                Edges::Tree(tree.entries().iter().map(|e| e.target.into()).collect())
            }
            Object::History(h) => Edges::History {
                root: h.root,
                parent: h.parent,
            },
        };
        objects.insert(id, edges);
    }

    let mut stmt = conn.prepare("SELECT workspace,head,erased FROM main.content_scopes")?;
    let mut rows = stmt.query([])?;
    let mut adopted = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let head: Option<Vec<u8>> = row.get(1)?;
        let erased: i64 = row.get(2)?;
        let prepared = ids(
            conn,
            "SELECT kind,hash FROM main.content_scope_objects WHERE workspace=?1 AND target='configuration'",
            &workspace,
        )?;
        let reachable = ids(
            conn,
            "SELECT kind,hash FROM main.content_reachable WHERE workspace=?1 AND target='configuration'",
            &workspace,
        )?;
        if erased == 1 && (head.is_some() || !prepared.is_empty() || !reachable.is_empty()) {
            return Err(reject("erased configuration scope still owns content"));
        }

        // A globally deduplicated object is not proof of access. The reachable
        // set must be exactly the closure of the saved head in THIS scope.
        // Unadopted preparation stays private and need not form a complete tree.
        let head = head.map(|head| object_id(3, head)).transpose()?;
        let mut pending: Vec<_> = head.into_iter().collect();
        let mut visited = BTreeSet::new();
        let mut histories = BTreeMap::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            let edges = objects
                .get(&id)
                .filter(|_| prepared.contains(&id))
                .ok_or_else(|| {
                    reject("configuration history requires an object outside its scope")
                })?;
            match edges {
                Edges::Blob => {}
                Edges::Tree(children) => pending.extend(children),
                Edges::History { root, parent } => {
                    let ObjectId::History(history) = id else {
                        unreachable!()
                    };
                    histories.insert(history.to_string(), *root);
                    pending.push(ObjectId::Tree(*root));
                    pending.extend(parent.map(ObjectId::History));
                }
            }
        }
        if visited != reachable {
            return Err(reject(
                "configuration reachable objects differ from the saved history",
            ));
        }
        if let Some(head) = head {
            let Some(Edges::History { root, .. }) = objects.get(&head) else {
                return Err(reject("configuration editing head is not a history object"));
            };
            // System reevaluation can change the contract and projection without
            // changing source or editing identity. Compare only the source here.
            let invalid = || reject("current configuration source differs from its editing head");
            let current = load_state(conn, &workspace)
                .map_err(|_| invalid())?
                .ok_or_else(invalid)?;
            let prepared = content_history_adapters::settings::prepare(&current.snapshot)
                .map_err(|_| invalid())?;
            if prepared.root != *root {
                return Err(invalid());
            }
        }
        adopted.insert(workspace, histories);
    }

    let mut stmt = conn.prepare("SELECT workspace_id,operation_id,request_fingerprint,result_json FROM main.workspace_configuration_receipts")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (workspace, operation, fingerprint, raw): (String, String, String, String) =
            (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
        let invalid = || reject("configuration receipt does not match its retained adoption");
        let receipt: ConfigurationAdoptionResult =
            config_adoption::decode(&raw).map_err(|_| invalid())?;
        if receipt.workspace_id != workspace
            || receipt.operation_id != operation
            || !receipt.source_stored
            || !receipt.policy_committed
            || server_api::authorization::validate_authorization_identifier(&operation).is_err()
            || !fingerprint.strip_prefix("sha256:").is_some_and(|hex| {
                hex.len() == 64
                    && hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        {
            return Err(invalid());
        }
        let root = adopted
            .get_mut(&workspace)
            .and_then(|h| h.remove(&receipt.history_head))
            .ok_or_else(invalid)?;
        let prepared = content_history_adapters::settings::prepare(&receipt.state.snapshot)
            .map_err(|_| invalid())?;
        if prepared.root != root {
            return Err(invalid());
        }
        validate_evaluation(conn, &workspace, &receipt.state)?;
    }
    // SQLite appends each configuration history and its operation receipt in one
    // transaction. A missing receipt would allow the accepted operation again.
    if adopted.values().any(|histories| !histories.is_empty()) {
        return Err(reject(
            "configuration history lacks a matching operation receipt",
        ));
    }
    validate_publication(conn)
}

fn validate_evaluation(
    conn: &Connection,
    workspace: &str,
    state: &WorkspaceConfigState,
) -> Result<()> {
    // Multiple edits with the same source and evaluation share a single
    // materialization record. Receipt matching never consumes that record.
    let invalid = || reject("configuration receipt lacks matching evaluation evidence");
    let (manifest, schema): (String, String) = conn
        .query_row(
            "SELECT manifest_json,schema_bundle_json FROM main.workspace_config_tree_history
         WHERE workspace_id=?1 AND content_digest=?2 AND toolchain_fingerprint=?3
             AND projection_digest=?4",
            params![
                workspace,
                state.snapshot.digest,
                state.contract.fingerprint,
                state.projection_digest
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(invalid)?;
    let entries: BTreeMap<VirtualPath, ConfigEntry> =
        serde_json::from_str(&manifest).map_err(|_| invalid())?;
    let schema: WorkspaceConfigSchemaBundle =
        serde_json::from_str(&schema).map_err(|_| invalid())?;
    if entries != state.snapshot.entries || schema != state.contract.schema_bundle {
        return Err(invalid());
    }
    Ok(())
}

fn validate_publication(conn: &Connection) -> Result<()> {
    // A queued continuation computes one projection and sends exactly that
    // projection to each Runtime. Failure to record a stage does not stop
    // later stages, so only contradictory observations, not missing ones,
    // make a publication inconsistent.
    let inconsistent: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.workspace_configuration_publication_observations
          GROUP BY workspace_id,operation_id
          HAVING COUNT(DISTINCT projection_digest)>1
              OR (COUNT(CASE WHEN stage='projection' AND outcome='unconfirmed' THEN 1 END)>0
                  AND COUNT(CASE WHEN stage='runtime' THEN 1 END)>0)
              OR (COUNT(CASE WHEN stage='dispatch' AND outcome='unconfirmed' THEN 1 END)>0
                  AND COUNT(CASE WHEN stage<>'dispatch' THEN 1 END)>0))",
        [],
        |row| row.get(0),
    )?;
    if inconsistent {
        return Err(reject(
            "contradictory configuration publication observations",
        ));
    }
    Ok(())
}
