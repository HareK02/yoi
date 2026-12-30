//! Preserve the exact SQLite Plugin data facts. The PG holder is the existing
//! catalog reference, not a second copy of SQLite's reference bookkeeping.
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use server_api::{PluginDataCell, PluginDataCollection};

use super::{Kind, Source, Table, reject};
use crate::{
    Result,
    plugin_data::{
        MAX_CURSORS_PER_WORKSPACE, Namespace, PurgeReceipt, address_json, canonical_json, decode,
        digest, encode, valid, validate_key, validate_namespace,
    },
};

pub(super) const SQLITE_HOLDERS: &str = "plugin_data_holders";
pub(super) const TABLES: &[Table] = &[
    table!(plugin_data_cells: workspace_id Text, installation_id Text, ticket_id Text, collection Text, schema_id Text, schema_version Text, cell_key Text, last_write Text, value_json Text),
    table!(plugin_data_cursors: workspace_id Text, installation_id Text, cursor_token Text, namespace_digest Text, after_key Text, expires_at_ms Int),
    table!(plugin_data_receipts: workspace_id Text, invocation_id Text, operation_key Text, namespace_json Text, fingerprint Text, mutation_id Text, result_digest Text, result_json Text),
    table!(plugin_data_purges: workspace_id Text, actor Text, operation_key Text, installation_id Text, fingerprint Text, result_json Text),
];

fn sha256(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(hex64)
}

fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn validate(conn: &Connection) -> Result<()> {
    let invalid = |fact: &str| reject(format!("invalid SQLite Plugin data {fact}"));
    // SQLite imported the catalog reference and duplicated it in a helper
    // table. Collapse them only on an exact match in both directions. A pin
    // may refer to a revoked artifact; that is precisely why it is retained.
    let unmatched: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.plugin_data_holders h
            LEFT JOIN main.plugin_references r ON (r.workspace_id,r.installation_id,r.owner,r.artifact_digest,r.kind)
              =(h.workspace_id,h.installation_id,h.owner,h.artifact_digest,'data')
            WHERE r.workspace_id IS NULL)
         OR EXISTS(SELECT 1 FROM main.plugin_references r
            LEFT JOIN main.plugin_data_holders h USING (workspace_id,installation_id,owner,artifact_digest)
            LEFT JOIN main.plugin_installations i USING (workspace_id,installation_id)
            WHERE r.kind='data' AND (h.workspace_id IS NULL OR i.uninstalled IS NOT 0))",
        [], |row| row.get(0),
    )?;
    if unmatched {
        return Err(invalid("holder/reference relationship"));
    }
    let mut receipts = BTreeMap::new();
    let mut statement = conn.prepare(
        "SELECT r.workspace_id,r.operation_key,r.namespace_json,r.fingerprint,r.mutation_id,
                r.result_digest,r.result_json,i.installation_id,i.expired,
                EXISTS(SELECT 1 FROM main.plugin_effect_receipts e
                       WHERE (e.workspace_id,e.invocation_id,e.effect_key)=(r.workspace_id,r.invocation_id,r.operation_key))
         FROM main.plugin_data_receipts r LEFT JOIN main.plugin_invocations i USING (workspace_id,invocation_id)",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let key: String = row.get(1)?;
        let address: String = row.get(2)?;
        let fingerprint: String = row.get(3)?;
        let mutation: String = row.get(4)?;
        let result_digest: String = row.get(5)?;
        let result_json: Option<String> = row.get(6)?;
        let installation: Option<String> = row.get(7)?;
        let expired: Option<bool> = row.get(8)?;
        let effect_collision: bool = row.get(9)?;
        let (ns, cell_key): (Namespace, String) =
            decode(&address).map_err(|_| invalid("receipt address"))?;
        if ns.workspace_id != workspace
            || installation.as_deref() != Some(ns.installation_id.as_str())
            || expired != Some(result_json.is_none())
            || effect_collision
            || !sha256(&fingerprint)
            || !sha256(&result_digest)
            || !valid(&mutation, 512)
            || validate_namespace(&ns).is_err()
            || validate_key(&cell_key).is_err()
            || validate_key(&key).is_err()
            || address != address_json(&ns, &cell_key)?
        {
            return Err(invalid("receipt identity, retention or address"));
        }
        if let Some(result) = result_json {
            let value: PluginDataCell = decode(&result).map_err(|_| invalid("receipt result"))?;
            let last = match &value {
                PluginDataCell::Present { last_write, .. } => last_write,
                PluginDataCell::Deleted { last_delete } => last_delete,
                PluginDataCell::NeverWritten => return Err(invalid("receipt result")),
            };
            if last != &mutation || digest(&value)? != result_digest {
                return Err(invalid("receipt result digest"));
            }
        }
        receipts.insert(mutation, (address, result_digest));
    }

    let mut holders = BTreeSet::new();
    let mut statement = conn.prepare(
        "SELECT DISTINCT workspace_id,installation_id,owner FROM main.plugin_data_holders",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        holders.insert((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ));
    }
    let mut namespaces = BTreeSet::new();
    let mut after_keys = BTreeSet::new();
    let mut statement = conn.prepare(
        "SELECT workspace_id,installation_id,ticket_id,collection,schema_id,schema_version,
                cell_key,last_write,value_json FROM main.plugin_data_cells",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let ns = Namespace {
            workspace_id: row.get(0)?,
            installation_id: row.get(1)?,
            ticket_id: row.get(2)?,
            collection: PluginDataCollection {
                collection: row.get(3)?,
                schema_id: row.get(4)?,
                schema_version: row.get(5)?,
            },
        };
        let key: String = row.get(6)?;
        let last: String = row.get(7)?;
        let value: Option<String> = row.get(8)?;
        if validate_namespace(&ns).is_err() || validate_key(&key).is_err() {
            return Err(invalid("cell address"));
        }
        let cell = match value {
            Some(value_json) => {
                if canonical_json(&value_json).ok().as_ref() != Some(&value_json) {
                    return Err(invalid("cell JSON"));
                }
                PluginDataCell::Present {
                    last_write: last.clone(),
                    value_json,
                }
            }
            None => PluginDataCell::Deleted {
                last_delete: last.clone(),
            },
        };
        if receipts.get(&last) != Some(&(address_json(&ns, &key)?, digest(&cell)?)) {
            return Err(invalid("last-write evidence"));
        }
        let scope = digest(&ns)?;
        namespaces.insert((
            ns.workspace_id.clone(),
            ns.installation_id.clone(),
            scope.clone(),
        ));
        after_keys.insert((ns.workspace_id, ns.installation_id, scope, key));
    }
    if holders != namespaces {
        return Err(invalid("namespace holders"));
    }

    let mut cursors_per_workspace = BTreeMap::<String, i64>::new();
    let mut statement = conn.prepare(
        "SELECT workspace_id,installation_id,namespace_digest,after_key,cursor_token,expires_at_ms
         FROM main.plugin_data_cursors",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let count = cursors_per_workspace.entry(workspace.clone()).or_default();
        *count += 1;
        let token: String = row.get(4)?;
        let deadline: i64 = row.get(5)?;
        if !token.strip_prefix("pdc-").is_some_and(hex64)
            || deadline <= 0
            || *count > MAX_CURSORS_PER_WORKSPACE
            || !after_keys.contains(&(workspace, row.get(1)?, row.get(2)?, row.get(3)?))
        {
            return Err(invalid("cursor retention"));
        }
    }

    let mut statement = conn.prepare(
        "SELECT actor,operation_key,installation_id,fingerprint,result_json FROM main.plugin_data_purges",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let actor: String = row.get(0)?;
        let key: String = row.get(1)?;
        let installation: String = row.get(2)?;
        let fingerprint: String = row.get(3)?;
        let actor_ids: (String, String) = decode(&actor).map_err(|_| invalid("purge actor"))?;
        let receipt: PurgeReceipt = decode(
            row.get_ref(4)?
                .as_str()
                .map_err(|_| invalid("purge result"))?,
        )
        .map_err(|_| invalid("purge result"))?;
        if !valid(&actor, 512)
            || !valid(&actor_ids.0, 512)
            || !valid(&actor_ids.1, 512)
            || actor != encode(&actor_ids)?
            || validate_key(&key).is_err()
            || !valid(&installation, 512)
            || !valid(&receipt.purge_id, 512)
            || !valid(&receipt.observed.installation_last_operation, 512)
            || !sha256(&receipt.observed.cells_digest)
            || fingerprint != digest(&("ticket-data-purge", installation, &receipt.observed))?
        {
            return Err(invalid("purge receipt"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        plugin_data::PurgeSnapshot,
        worker_source::runtime_request::{
            postgres::{
                PgSession,
                catalog::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
            },
            postgres_tests::pg_fixture::PgFixture,
        },
    };
    use server_api::{ActorAuthMethod, RequestActor};
    use tokio_postgres::config::Host;

    #[tokio::test]
    #[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
    async fn plugin_data_cutover_preserves_expired_key_and_purge_evidence() {
        let sqlite = Connection::open_in_memory().unwrap();
        sqlite.execute_batch("PRAGMA foreign_keys=ON;
            CREATE TABLE workspaces(workspace_id TEXT PRIMARY KEY,state TEXT);
            CREATE TABLE typed_tickets(workspace_id TEXT,ticket_id TEXT,PRIMARY KEY(workspace_id,ticket_id));
            INSERT INTO workspaces VALUES('w','active');").unwrap();
        for sql in [
            include_str!("../../plugin_catalog_schema.sql"),
            crate::plugin_plan::SCHEMA_SQL,
            crate::plugin_receipt::SCHEMA_SQL,
            crate::plugin_data::REFERENCE_MIGRATION_SQL,
            crate::plugin_data::SCHEMA_SQL,
        ] {
            sqlite.execute_batch(sql).unwrap();
        }
        let ns = Namespace {
            workspace_id: "w".into(),
            installation_id: "i".into(),
            ticket_id: "t".into(),
            collection: PluginDataCollection {
                collection: "c".into(),
                schema_id: "s".into(),
                schema_version: "v".into(),
            },
        };
        let address = address_json(&ns, "Z").unwrap();
        let scope = digest(&ns).unwrap();
        let artifact = digest(&"artifact").unwrap();
        let package = digest(&"package").unwrap();
        let fingerprint = digest(&"fixture fingerprint").unwrap();
        let result = PluginDataCell::Deleted {
            last_delete: "last-write-retained".into(),
        };
        let result_digest = digest(&result).unwrap();
        let token = format!("pdc-{}", "0".repeat(64));
        let actor = RequestActor {
            account_id: "owner".into(),
            user_id: "user".into(),
            handle: "owner".into(),
            display_name: "Owner".into(),
            auth_method: ActorAuthMethod::ApiToken,
        };
        let saved = PurgeReceipt {
            purge_id: "old-purge".into(),
            observed: PurgeSnapshot {
                installation_last_operation: "prior-epoch".into(),
                cells_digest: digest(&"prior cells").unwrap(),
                cell_count: 9,
            },
        };
        let saved_actor = encode(&(&actor.account_id, &actor.user_id)).unwrap();
        let purge_fingerprint = digest(&("ticket-data-purge", "i", &saved.observed)).unwrap();
        sqlite
            .execute_batch(
                "INSERT INTO plugin_installations VALUES('w','i','alias','package','current',0);
             INSERT INTO typed_tickets VALUES('w','t');",
            )
            .unwrap();
        sqlite
            .execute(
                "INSERT INTO plugin_artifacts VALUES ('w','i',?1,?2,'1',1,'{}',0,NULL)",
                [&artifact, &package],
            )
            .unwrap();
        sqlite.execute("INSERT INTO plugin_execution_plans VALUES ('w','plan','owner','make-plan',?1,'{}','active')", [&fingerprint]).unwrap();
        sqlite.execute("INSERT INTO plugin_invocations VALUES ('w','inv','plan',?1,'i','runtime','worker','{}','[]','{}',1,100,0,0)", [&fingerprint]).unwrap();
        sqlite
            .execute(
                "INSERT INTO plugin_references VALUES ('w','data',?1,'i',?2)",
                [&scope, &artifact],
            )
            .unwrap();
        sqlite
            .execute(
                "INSERT INTO plugin_data_holders VALUES ('w','i',?1,?2)",
                [&scope, &artifact],
            )
            .unwrap();
        sqlite.execute("INSERT INTO plugin_data_cells VALUES ('w','i','t','c','s','v','Z','last-write-retained',NULL)", []).unwrap();
        sqlite.execute("INSERT INTO plugin_data_receipts VALUES ('w','inv','spent-operation',?1,?2,'last-write-retained',?3,?4)",
            [&address,&fingerprint,&result_digest,&encode(&result).unwrap()]).unwrap();
        sqlite
            .execute(
                "INSERT INTO plugin_data_cursors VALUES ('w','i',?1,?2,'Z',987654321)",
                [&token, &scope],
            )
            .unwrap();
        sqlite
            .execute(
                "INSERT INTO plugin_data_purges VALUES ('w',?1,'old-key','i',?2,?3)",
                [&saved_actor, &purge_fingerprint, &encode(&saved).unwrap()],
            )
            .unwrap();
        sqlite
            .execute_batch(
                "UPDATE plugin_invocations SET expired=1;
             UPDATE plugin_artifacts SET revoked=1,revocation_reason='old artifact';
             DELETE FROM typed_tickets;",
            )
            .unwrap();
        validate(&sqlite).unwrap();
        let references = table!(plugin_references: workspace_id Text, kind Text, owner Text, installation_id Text, artifact_digest Text);
        let refs = references.read(&sqlite).unwrap();
        let rows = TABLES
            .iter()
            .map(|table| table.read(&sqlite).unwrap())
            .collect::<Vec<_>>();
        sqlite
            .execute_batch("DELETE FROM plugin_data_holders")
            .unwrap();
        assert!(
            validate(&sqlite)
                .unwrap_err()
                .to_string()
                .contains("holder/reference")
        );

        let fixture = PgFixture::start().await;
        let config = fixture.config();
        let [Host::Unix(socket_dir)] = config.get_hosts() else {
            panic!("private Unix socket required")
        };
        let catalog = PostgresCatalog::open(
            CatalogEndpoint {
                socket_dir,
                port: config.get_ports()[0],
                database: config.get_dbname().unwrap(),
                user: config.get_user().unwrap(),
                catalog_id: uuid::Uuid::from_u128(1),
            },
            OpenCatalog::InitializeEmpty,
        )
        .await
        .unwrap();
        let mut db = PgSession::connect(&config).await.unwrap();
        let tx = db.client.transaction().await.unwrap();
        tx.batch_execute(
            "SET LOCAL search_path=yoi_catalog;
            INSERT INTO accounts VALUES ('owner','user','owner','Owner','1','1');
            INSERT INTO users VALUES ('user','owner','owner','Owner','1','1');
            INSERT INTO workspaces VALUES ('w','Workspace','active','1','1','owner');
            INSERT INTO plugin_installations VALUES ('w','i','alias','package','current',false);",
        )
        .await
        .unwrap();
        tx.execute(
            "INSERT INTO plugin_artifacts VALUES ('w','i',$1,$2,'1',1,'{}',true,'old artifact')",
            &[&artifact, &package],
        )
        .await
        .unwrap();
        references.insert(&tx, &refs).await.unwrap();
        // Retain the actual expired parent through the same column mapping as
        // the aggregate import, before inserting its redacted Data receipt.
        for table in super::super::imported_tables()
            .filter(|table| matches!(table.name, "plugin_execution_plans" | "plugin_invocations"))
        {
            let parents = table.read(&sqlite).unwrap();
            assert_eq!(parents.len(), 1);
            table.insert(&tx, &parents).await.unwrap();
            table.reconcile(&tx, &parents).await.unwrap();
        }
        for (table, rows) in TABLES.iter().zip(&rows) {
            table.insert(&tx, rows).await.unwrap();
            table.reconcile(&tx, rows).await.unwrap();
        }
        references.reconcile(&tx, &refs).await.unwrap();
        tx.commit().await.unwrap();
        // Reconcile again after COMMIT on a fresh transaction. The already
        // consumed admin key replays only its receipt, even with later cells.
        let tx = db
            .client
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .unwrap();
        for (table, rows) in TABLES.iter().zip(&rows) {
            table.reconcile(&tx, rows).await.unwrap();
        }
        references.reconcile(&tx, &refs).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            catalog
                .plugin_data_purge("w", "i", &actor, "old-key", &saved.observed)
                .await
                .unwrap(),
            saved
        );
        assert_eq!(
            catalog
                .plugin_data_observe("w", "i", &actor)
                .await
                .unwrap()
                .cell_count,
            1
        );
    }
}
