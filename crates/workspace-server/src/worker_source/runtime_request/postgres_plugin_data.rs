//! Ticket extension storage. Only a trusted owner adapter may call the guest
//! operations: it must authorize the exact Ticket and collection, validate the
//! value against the closed pinned schema, and verify the current invocation
//! (including cancellation/expiry) inside this same transaction. No new
//! invocation, effect, or service authority is established here.
//!
//! Use READ COMMITTED and one operation per transaction. The lock order is live
//! Workspace -> installation -> Ticket -> pinned artifact -> operation key ->
//! cell. Catalog management takes the installation row exclusively *before*
//! inspecting pins or changing artifacts. The only Workspace-wide exclusive
//! lock below is on cursor issuance quota, not on Ticket or catalog writes.

use ring::rand::{SecureRandom, SystemRandom};
use server_api::{
    PluginDataCell, PluginDataEntry, PluginDataExpectation, PluginDataMutation,
    PluginDataMutationLookup, PluginDataPage, PluginDataReceipt, PluginHostErrorCode, RequestActor,
};
use sha2::{Digest, Sha256};
use tokio_postgres::{Row, Transaction, types::ToSql};

use super::{catalog::PostgresCatalog, plugin_catalog, unavailable};
use crate::{
    Error, Result,
    plugin_data::{
        CURSOR_LIFETIME_MS, MAX_CURSORS_PER_WORKSPACE, Namespace, PurgeReceipt, PurgeSnapshot,
        active, address_json, canonical_json, decode, digest, encode, expired, fail, hex, valid,
        validate_key, validate_namespace,
    },
    plugin_receipt::InvocationRecord,
};

// Installed by the integrating catalog migration and fresh baseline, never by a request.
pub(crate) const SCHEMA_SQL: &str = include_str!("postgres_plugin_data.sql");

/// Exact artifact the owner resolved from the current admitted plan.
pub(crate) struct DataPin<'a> {
    pub installation_id: &'a str,
    pub artifact_digest: &'a str,
    pub package_digest: &'a str,
}

async fn lock(tx: &Transaction<'_>, identity: &impl serde::Serialize) -> Result<()> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&encode(identity)?],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

async fn adjoin(
    tx: &Transaction<'_>,
    ns: &Namespace,
    record: &InvocationRecord,
    pin: &DataPin<'_>,
    now_ms: i64,
) -> Result<()> {
    validate_namespace(ns)?;
    if now_ms < 0 {
        return fail(PluginHostErrorCode::InvalidInput);
    }
    if record.workspace_id != ns.workspace_id
        || record.installation_id != ns.installation_id
        || pin.installation_id != ns.installation_id
    {
        return fail(PluginHostErrorCode::Conflict);
    }
    if tx
        .query_opt(
            "SELECT 1 FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE",
            &[&ns.workspace_id],
        )
        .await
        .map_err(unavailable)?
        .is_none()
        || tx
            .query_opt(
                "SELECT 1 FROM plugin_installations WHERE workspace_id=$1 AND installation_id=$2
                 AND NOT uninstalled FOR SHARE",
                &[&ns.workspace_id, &ns.installation_id],
            )
            .await
            .map_err(unavailable)?
            .is_none()
        || tx
            .query_opt(
                "SELECT 1 FROM typed_tickets WHERE workspace_id=$1 AND ticket_id=$2 FOR KEY SHARE",
                &[&ns.workspace_id, &ns.ticket_id],
            )
            .await
            .map_err(unavailable)?
            .is_none()
    {
        return fail(PluginHostErrorCode::NotFound);
    }
    if tx
        .query_opt(
            "SELECT 1 FROM plugin_artifacts WHERE workspace_id=$1 AND installation_id=$2
             AND artifact_digest=$3 AND package_digest=$4 AND NOT revoked FOR SHARE",
            &[
                &ns.workspace_id,
                &ns.installation_id,
                &pin.artifact_digest,
                &pin.package_digest,
            ],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return fail(PluginHostErrorCode::Denied);
    }
    Ok(())
}

fn namespace_args(ns: &Namespace) -> [&(dyn ToSql + Sync); 6] {
    [
        &ns.workspace_id,
        &ns.installation_id,
        &ns.ticket_id,
        &ns.collection.collection,
        &ns.collection.schema_id,
        &ns.collection.schema_version,
    ]
}

fn cell(row: Row, offset: usize) -> Result<PluginDataCell> {
    let last = row.try_get(offset).map_err(unavailable)?;
    Ok(match row.try_get(offset + 1).map_err(unavailable)? {
        Some(value_json) => PluginDataCell::Present {
            last_write: last,
            value_json,
        },
        None => PluginDataCell::Deleted { last_delete: last },
    })
}

async fn read_cell(tx: &Transaction<'_>, ns: &Namespace, key: &str) -> Result<PluginDataCell> {
    let [w, i, t, c, s, v] = namespace_args(ns);
    match tx
        .query_opt(
            "SELECT last_write,value_json FROM plugin_data_cells WHERE workspace_id=$1
         AND installation_id=$2 AND ticket_id=$3 AND collection=$4 AND schema_id=$5
         AND schema_version=$6 AND cell_key=$7",
            &[w, i, t, c, s, v, &key],
        )
        .await
        .map_err(unavailable)?
    {
        Some(row) => cell(row, 0),
        None => Ok(PluginDataCell::NeverWritten),
    }
}

pub(crate) async fn get(
    tx: &Transaction<'_>,
    record: &InvocationRecord,
    ns: &Namespace,
    pin: &DataPin<'_>,
    key: &str,
    now_ms: i64,
) -> Result<PluginDataCell> {
    validate_key(key)?;
    adjoin(tx, ns, record, pin, now_ms).await?;
    active(record, now_ms)?;
    read_cell(tx, ns, key).await
}

async fn issue_cursor(
    tx: &Transaction<'_>,
    ns: &Namespace,
    scope: &str,
    after: &str,
    deadline: i64,
    now_ms: i64,
) -> Result<String> {
    // Shared Workspace quota is fenced independently, only when issuing a cursor.
    lock(tx, &("yoi-plugin-data-cursor-quota", &ns.workspace_id)).await?;
    tx.execute(
        "DELETE FROM plugin_data_cursors WHERE workspace_id=$1 AND expires_at_ms<=$2",
        &[&ns.workspace_id, &now_ms],
    )
    .await
    .map_err(unavailable)?;
    if let Some(row) = tx.query_opt(
        "SELECT cursor_token FROM plugin_data_cursors WHERE workspace_id=$1 AND installation_id=$2
         AND namespace_digest=$3 AND after_key=$4 AND expires_at_ms=$5",
        &[&ns.workspace_id,&ns.installation_id,&scope,&after,&deadline],
    ).await.map_err(unavailable)? {
        return row.try_get(0).map_err(unavailable);
    }
    let count: i64 = tx
        .query_one(
            "SELECT count(*) FROM plugin_data_cursors WHERE workspace_id=$1",
            &[&ns.workspace_id],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if count >= MAX_CURSORS_PER_WORKSPACE {
        return fail(PluginHostErrorCode::QuotaExceeded);
    }
    let mut random = [0; 32];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| Error::Store("Plugin data cursor entropy unavailable".into()))?;
    let token = format!("pdc-{}", hex(&random));
    tx.execute(
        "INSERT INTO plugin_data_cursors
         (workspace_id,installation_id,cursor_token,namespace_digest,after_key,expires_at_ms)
         VALUES($1,$2,$3,$4,$5,$6)",
        &[
            &ns.workspace_id,
            &ns.installation_id,
            &token,
            &scope,
            &after,
            &deadline,
        ],
    )
    .await
    .map_err(unavailable)?;
    Ok(token)
}

/// Bytewise ordered, not a cross-page snapshot. A continuation never extends
/// its traversal's deadline or confers permission on the current caller.
pub(crate) async fn list(
    tx: &Transaction<'_>,
    record: &InvocationRecord,
    ns: &Namespace,
    pin: &DataPin<'_>,
    cursor: Option<&str>,
    limit: u32,
    now_ms: i64,
) -> Result<PluginDataPage> {
    if !(1..=server_api::PLUGIN_DATA_LIST_LIMIT).contains(&limit) {
        return fail(PluginHostErrorCode::InvalidInput);
    }
    adjoin(tx, ns, record, pin, now_ms).await?;
    active(record, now_ms)?;
    let scope = digest(ns)?;
    let (after, deadline): (String, i64) = match cursor {
        Some(raw) => {
            let Some(hex) = raw.strip_prefix("pdc-") else {
                return fail(PluginHostErrorCode::InvalidInput);
            };
            if hex.len() != 64
                || !hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return fail(PluginHostErrorCode::InvalidInput);
            }
            let Some(row) = tx.query_opt(
                "SELECT after_key,expires_at_ms FROM plugin_data_cursors WHERE workspace_id=$1
                 AND installation_id=$2 AND namespace_digest=$3 AND cursor_token=$4 AND expires_at_ms>$5",
                &[&ns.workspace_id,&ns.installation_id,&scope,&raw,&now_ms],
            ).await.map_err(unavailable)? else {
                return fail(PluginHostErrorCode::InvalidInput);
            };
            (
                row.try_get(0).map_err(unavailable)?,
                row.try_get(1).map_err(unavailable)?,
            )
        }
        None => (
            String::new(),
            now_ms
                .checked_add(CURSOR_LIFETIME_MS)
                .ok_or_else(|| Error::InvalidInput("Plugin cursor time".into()))?,
        ),
    };
    let [w, i, t, c, s, v] = namespace_args(ns);
    let mut entries = tx
        .query(
            "SELECT cell_key,last_write,value_json FROM plugin_data_cells WHERE workspace_id=$1
         AND installation_id=$2 AND ticket_id=$3 AND collection=$4 AND schema_id=$5
         AND schema_version=$6 AND cell_key>$7 ORDER BY cell_key LIMIT $8",
            &[w, i, t, c, s, v, &after, &(i64::from(limit) + 1)],
        )
        .await
        .map_err(unavailable)?
        .into_iter()
        .map(|row| {
            Ok(PluginDataEntry {
                key: row.try_get(0).map_err(unavailable)?,
                cell: cell(row, 1)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let next_cursor = if entries.len() > limit as usize {
        entries.pop();
        Some(
            issue_cursor(
                tx,
                ns,
                &scope,
                &entries.last().expect("nonzero limit").key,
                deadline,
                now_ms,
            )
            .await?,
        )
    } else {
        None
    };
    Ok(PluginDataPage {
        entries,
        next_cursor,
    })
}

/// The invocation/effect owner must use this same guard when consuming an
/// effect key. It must check the data key under the guard before dispatch.
/// Lock the authoritative invocation before taking this guard, and never
/// release either lock between checking, writing, and committing.
pub(crate) async fn lock_operation_key(
    tx: &Transaction<'_>,
    workspace: &str,
    invocation: &str,
    key: &str,
) -> Result<()> {
    validate_key(key)?;
    lock(
        tx,
        &(
            "yoi-plugin-invocation-operation-key",
            workspace,
            invocation,
            key,
        ),
    )
    .await
}

async fn saved(tx: &Transaction<'_>, record: &InvocationRecord, key: &str) -> Result<Option<Row>> {
    tx.query_opt(
        "SELECT namespace_json,fingerprint,mutation_id,result_digest FROM plugin_data_receipts
         WHERE workspace_id=$1 AND invocation_id=$2 AND operation_key=$3",
        &[&record.workspace_id, &record.invocation_id, &key],
    )
    .await
    .map_err(unavailable)
}

/// Effect owner's collision check, only after `lock_operation_key`.
pub(crate) async fn has_mutation_key(
    tx: &Transaction<'_>,
    record: &InvocationRecord,
    key: &str,
) -> Result<bool> {
    Ok(saved(tx, record, key).await?.is_some())
}

fn receipt(row: &Row) -> Result<PluginDataReceipt> {
    Ok(PluginDataReceipt {
        mutation_id: row.try_get(2).map_err(unavailable)?,
        result_digest: row.try_get(3).map_err(unavailable)?,
    })
}

/// `effect_key_exists` reads the effect owner's authoritative table in this
/// transaction and fails closed. Transport failure is never `NotRecorded`.
pub(crate) async fn lookup_mutation(
    tx: &Transaction<'_>,
    record: &InvocationRecord,
    ns: &Namespace,
    pin: &DataPin<'_>,
    key: &str,
    operation_key: &str,
    now_ms: i64,
    effect_key_exists: impl AsyncFnOnce(&Transaction<'_>, &InvocationRecord, &str) -> Result<bool>,
) -> Result<PluginDataMutationLookup> {
    validate_key(key)?;
    validate_key(operation_key)?;
    adjoin(tx, ns, record, pin, now_ms).await?;
    if expired(record, now_ms) {
        return Ok(PluginDataMutationLookup::Expired);
    }
    active(record, now_ms)?;
    lock_operation_key(tx, &ns.workspace_id, &record.invocation_id, operation_key).await?;
    if let Some(row) = saved(tx, record, operation_key).await? {
        if row.try_get::<_, String>(0).map_err(unavailable)? != address_json(ns, key)? {
            return fail(PluginHostErrorCode::Conflict);
        }
        return Ok(PluginDataMutationLookup::Committed(receipt(&row)?));
    }
    if effect_key_exists(tx, record, operation_key).await? {
        return fail(PluginHostErrorCode::Conflict);
    }
    Ok(PluginDataMutationLookup::NotRecorded)
}

pub(crate) async fn mutate(
    tx: &Transaction<'_>,
    record: &InvocationRecord,
    ns: &Namespace,
    pin: &DataPin<'_>,
    key: &str,
    operation_key: &str,
    mutation: &PluginDataMutation,
    now_ms: i64,
    effect_key_exists: impl AsyncFnOnce(&Transaction<'_>, &InvocationRecord, &str) -> Result<bool>,
) -> Result<PluginDataReceipt> {
    validate_key(key)?;
    validate_key(operation_key)?;
    adjoin(tx, ns, record, pin, now_ms).await?;
    active(record, now_ms)?;
    let mutation = match mutation {
        PluginDataMutation::Put {
            expected,
            value_json,
        } => PluginDataMutation::Put {
            expected: expected.clone(),
            value_json: canonical_json(value_json)?,
        },
        delete => delete.clone(),
    };
    let address = address_json(ns, key)?;
    let fingerprint = digest(&("ticket-data-mutation", ns, key, &mutation))?;
    lock_operation_key(tx, &ns.workspace_id, &record.invocation_id, operation_key).await?;
    if let Some(row) = saved(tx, record, operation_key).await? {
        if row.try_get::<_, String>(0).map_err(unavailable)? != address
            || row.try_get::<_, String>(1).map_err(unavailable)? != fingerprint
        {
            return fail(PluginHostErrorCode::Conflict);
        }
        return receipt(&row);
    }
    if effect_key_exists(tx, record, operation_key).await? {
        return fail(PluginHostErrorCode::Conflict);
    }
    let (expected, value) = match mutation {
        PluginDataMutation::Put {
            expected,
            value_json,
        } => (expected, Some(value_json)),
        PluginDataMutation::Delete {
            expected_last_write,
        } => (PluginDataExpectation::LastWrite(expected_last_write), None),
    };
    if let PluginDataExpectation::LastWrite(last) = &expected
        && !valid(last, 512)
    {
        return fail(PluginHostErrorCode::InvalidInput);
    }
    // Covers the absence of a row as well as an existing cell or tombstone.
    lock(tx, &("yoi-plugin-data-cell", &address)).await?;
    let current = read_cell(tx, ns, key).await?;
    let matches = match (&expected, &current) {
        (PluginDataExpectation::NeverWritten, PluginDataCell::NeverWritten) => true,
        (
            PluginDataExpectation::LastWrite(expected),
            PluginDataCell::Present { last_write, .. },
        ) => expected == last_write,
        (PluginDataExpectation::LastWrite(expected), PluginDataCell::Deleted { last_delete }) => {
            expected == last_delete
        }
        _ => false,
    };
    if !matches {
        return fail(PluginHostErrorCode::Conflict);
    }
    let mutation_id = uuid::Uuid::now_v7().to_string();
    let result = match &value {
        Some(value_json) => PluginDataCell::Present {
            last_write: mutation_id.clone(),
            value_json: value_json.clone(),
        },
        None => PluginDataCell::Deleted {
            last_delete: mutation_id.clone(),
        },
    };
    let receipt = PluginDataReceipt {
        mutation_id,
        result_digest: digest(&result)?,
    };
    let result_json = encode(&result)?;
    let owner = digest(ns)?;
    // From here, only PostgreSQL errors are possible; they abort the transaction.
    // Every writing artifact remains pinned even if a later artifact replaces a cell.
    let [w, i, t, c, s, v] = namespace_args(ns);
    tx.execute(
        "INSERT INTO plugin_references(workspace_id,kind,owner,installation_id,artifact_digest)
         VALUES($1,'data',$2,$3,$4) ON CONFLICT DO NOTHING",
        &[w, &owner, i, &pin.artifact_digest],
    )
    .await
    .map_err(unavailable)?;
    tx.execute(
        "INSERT INTO plugin_data_cells(workspace_id,installation_id,ticket_id,collection,schema_id,schema_version,cell_key,last_write,value_json)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)
         ON CONFLICT(workspace_id,installation_id,ticket_id,collection,schema_id,schema_version,cell_key)
         DO UPDATE SET last_write=excluded.last_write,value_json=excluded.value_json",
        &[w,i,t,c,s,v,&key,&receipt.mutation_id,&value],
    ).await.map_err(unavailable)?;
    tx.execute(
        "INSERT INTO plugin_data_receipts(workspace_id,invocation_id,operation_key,namespace_json,fingerprint,mutation_id,result_digest,result_json)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
        &[w,&record.invocation_id,&operation_key,&address,&fingerprint,&receipt.mutation_id,&receipt.result_digest,&result_json],
    ).await.map_err(unavailable)?;
    Ok(receipt)
}

/// Enforce current human ownership in the same transaction even for replays.
async fn authorize_purge(
    tx: &Transaction<'_>,
    workspace: &str,
    actor: &RequestActor,
) -> Result<String> {
    if !valid(workspace, 512) {
        return fail(PluginHostErrorCode::InvalidInput);
    }
    plugin_catalog::authorize(tx, workspace, actor, true).await?;
    plugin_catalog::actor_key(actor)
}

async fn observe_fenced(
    tx: &Transaction<'_>,
    workspace: &str,
    installation: &str,
) -> Result<PurgeSnapshot> {
    if !valid(installation, 512) {
        return fail(PluginHostErrorCode::InvalidInput);
    }
    let Some(row) = tx.query_opt(
        "SELECT last_operation FROM plugin_installations WHERE workspace_id=$1 AND installation_id=$2
         AND NOT uninstalled FOR UPDATE",
        &[&workspace,&installation],
    ).await.map_err(unavailable)? else {
        return fail(PluginHostErrorCode::Conflict);
    };
    let installation_last_operation = row.try_get(0).map_err(unavailable)?;
    // A new statement observes any artifact changes committed by the prior lock
    // holder. Management must take the same installation row before any change.
    if tx.query_opt(
        "SELECT 1 FROM plugin_artifacts WHERE workspace_id=$1 AND installation_id=$2 AND NOT revoked LIMIT 1",
        &[&workspace,&installation],
    ).await.map_err(unavailable)?.is_some() {
        return fail(PluginHostErrorCode::Conflict);
    }
    use futures::TryStreamExt as _;
    let args: [&(dyn ToSql + Sync); 2] = [&workspace, &installation];
    let rows = tx.query_raw(
        "SELECT ticket_id,collection,schema_id,schema_version,cell_key,last_write,value_json IS NULL
         FROM plugin_data_cells WHERE workspace_id=$1 AND installation_id=$2
         ORDER BY ticket_id,collection,schema_id,schema_version,cell_key",
        args,
    ).await.map_err(unavailable)?;
    futures::pin_mut!(rows);
    let mut hash = Sha256::new();
    hash.update(b"ticket-data-purge-exact-set-v1\0");
    hash.update(encode(&(workspace, installation))?.as_bytes());
    let mut cell_count = 0;
    while let Some(row) = rows.try_next().await.map_err(unavailable)? {
        let tuple = (
            row.try_get::<_, &str>(0).map_err(unavailable)?,
            row.try_get::<_, &str>(1).map_err(unavailable)?,
            row.try_get::<_, &str>(2).map_err(unavailable)?,
            row.try_get::<_, &str>(3).map_err(unavailable)?,
            row.try_get::<_, &str>(4).map_err(unavailable)?,
            row.try_get::<_, &str>(5).map_err(unavailable)?,
            row.try_get::<_, bool>(6).map_err(unavailable)?,
        );
        let bytes = encode(&tuple)?;
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes.as_bytes());
        cell_count += 1;
    }
    Ok(PurgeSnapshot {
        installation_last_operation,
        cells_digest: format!("sha256:{}", hex(&hash.finalize())),
        cell_count,
    })
}

async fn purge(
    tx: &Transaction<'_>,
    workspace: &str,
    installation: &str,
    actor: &RequestActor,
    operation_key: &str,
    expected: &PurgeSnapshot,
) -> Result<PurgeReceipt> {
    let actor = authorize_purge(tx, workspace, actor).await?;
    validate_key(operation_key)?;
    if !valid(installation, 512) {
        return fail(PluginHostErrorCode::InvalidInput);
    }
    let fingerprint = digest(&("ticket-data-purge", installation, expected))?;
    // Before the installation fence: exact replay can work even after uninstall,
    // but never executes the CAS/delete again. Key scope crosses installations.
    lock(
        tx,
        &(
            "yoi-plugin-data-purge-key",
            workspace,
            &actor,
            operation_key,
        ),
    )
    .await?;
    if let Some(row) = tx
        .query_opt(
            "SELECT fingerprint,result_json FROM plugin_data_purges
         WHERE workspace_id=$1 AND actor=$2 AND operation_key=$3",
            &[&workspace, &actor, &operation_key],
        )
        .await
        .map_err(unavailable)?
    {
        if row.try_get::<_, &str>(0).map_err(unavailable)? != fingerprint {
            return fail(PluginHostErrorCode::Conflict);
        }
        return decode(row.try_get(1).map_err(unavailable)?);
    }
    let observed = observe_fenced(tx, workspace, installation).await?;
    if observed != *expected {
        return fail(PluginHostErrorCode::Conflict);
    }
    let receipt = PurgeReceipt {
        purge_id: uuid::Uuid::now_v7().to_string(),
        observed,
    };
    let result_json = encode(&receipt)?;
    tx.execute(
        "INSERT INTO plugin_data_purges(workspace_id,actor,operation_key,installation_id,fingerprint,result_json)
         VALUES($1,$2,$3,$4,$5,$6)",
        &[&workspace,&actor,&operation_key,&installation,&fingerprint,&result_json],
    ).await.map_err(unavailable)?;
    let args: [&(dyn ToSql + Sync); 2] = [&workspace, &installation];
    tx.execute(
        "DELETE FROM plugin_data_cells WHERE workspace_id=$1 AND installation_id=$2",
        &args,
    )
    .await
    .map_err(unavailable)?;
    tx.execute(
        "DELETE FROM plugin_data_cursors WHERE workspace_id=$1 AND installation_id=$2",
        &args,
    )
    .await
    .map_err(unavailable)?;
    tx.execute("DELETE FROM plugin_references WHERE workspace_id=$1 AND installation_id=$2 AND kind='data'", &args)
        .await.map_err(unavailable)?;
    Ok(receipt)
}

impl PostgresCatalog {
    pub(crate) async fn plugin_data_observe(
        &self,
        workspace: &str,
        installation: &str,
        actor: &RequestActor,
    ) -> Result<PurgeSnapshot> {
        self.pool()
            .transact(async |tx| {
                authorize_purge(tx, workspace, actor).await?;
                observe_fenced(tx, workspace, installation).await
            })
            .await
    }

    pub(crate) async fn plugin_data_purge(
        &self,
        workspace: &str,
        installation: &str,
        actor: &RequestActor,
        operation_key: &str,
        expected: &PurgeSnapshot,
    ) -> Result<PurgeReceipt> {
        self.pool()
            .transact(async |tx| {
                purge(tx, workspace, installation, actor, operation_key, expected).await
            })
            .await
    }
}

#[cfg(test)]
#[path = "postgres_plugin_data_tests.rs"]
mod tests;
