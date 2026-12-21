//! Offline conversion of the synthetic Workspace/Ticket rehearsal slice only.

use std::{collections::BTreeSet, path::Path, time::Duration};

use rusqlite::{Connection, OptionalExtension, types::ValueRef};
use tokio_postgres::{Transaction, types::ToSql};

use super::{
    CatalogEndpoint, PostgresCatalog, PostgresProofStore, check_catalog,
    sqlite_admin_import::{initialize_import, open_archive, reject, require_supported_inventory},
    unavailable,
};
use crate::{Result, hosts::EMBEDDED_RUNTIME_ID};

const OUTBOX: &str = "typed_ticket_service_outbox";
const OUTBOX_SEQUENCE: &str = "yoi_catalog.typed_ticket_service_outbox_sequence_seq";

impl PostgresCatalog {
    /// Import a sealed synthetic archive into an owned, empty, private-socket PG
    /// database. The caller must exclude **all** writers, retain the archive and
    /// arrange the separate Workspace signing-material store before admission.
    /// This is not a cutover API. Do not retry an unacknowledged COMMIT.
    pub async fn import_synthetic_sqlite_workspace(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
    ) -> Result<()> {
        Snapshot::read(archive)?
            .import(endpoint, async |_| Ok(()))
            .await
    }

    /// Compare the archive with the committed catalog on a fresh read-only
    /// connection, before any product request is admitted. In addition to the
    /// rows this checks the next outbox allocation without consuming a value.
    pub async fn verify_synthetic_sqlite_workspace(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
    ) -> Result<()> {
        verify_workspace_with_placement(archive, endpoint, None).await
    }

    /// Reconcile the same offline archive and bind the existing Host's physical
    /// lock root. Keep the original catalog stopped at its original path until
    /// verification commits; park it before admitting any PG product requests.
    /// This works even if the old Host never provisioned a Drive. This is
    /// synthetic rehearsal support, not a cutover API; exclude all other writers.
    pub async fn verify_synthetic_sqlite_workspace_with_drive(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
        data_root: &Path,
    ) -> Result<()> {
        let placement =
            super::super::drive::DrivePlacement::verify_cutover_source(data_root.into(), archive)?;
        verify_workspace_with_placement(archive, endpoint, Some(placement)).await
    }
}

async fn verify_workspace_with_placement(
    archive: &Path,
    endpoint: CatalogEndpoint<'_>,
    placement: Option<super::super::drive::Placement>,
) -> Result<()> {
    let expected = Snapshot::read(archive)?;
    let id = endpoint.catalog_id.to_string();
    let store = import_store(endpoint)?;
    store
        .0
        .transact(async |tx| {
            let mode = if placement.is_some() {
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"
            } else {
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY"
            };
            tx.batch_execute(mode).await.map_err(unavailable)?;
            expected.reconcile(tx, &id).await?;
            if let Some(binding) = &placement {
                super::super::drive::bind_verified_placement(tx, binding).await?;
            }
            Ok(())
        })
        .await
}

fn import_store(endpoint: CatalogEndpoint<'_>) -> Result<PostgresProofStore> {
    PostgresProofStore::new(endpoint.connection_config()?, 1, Duration::from_secs(8))
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Int,
    Bool,
}

struct Table {
    name: &'static str,
    columns: &'static [(&'static str, Kind)],
}

macro_rules! table {
    ($name:ident: $($col:ident $kind:ident),+ $(,)?) => {
        Table { name: stringify!($name), columns: &[$((stringify!($col), Kind::$kind)),+] }
    };
}

// Dependency order. Every column must have a lossless mapping; no SELECT *,
// default substitution, filtering by state/expiry, or skipping unknown rows.
const TABLES: &[Table] = &[
    table!(accounts: account_id Text, kind Text, handle Text, display_name Text, created_at Text, updated_at Text),
    table!(users: user_id Text, account_id Text, handle Text, display_name Text, created_at Text, updated_at Text),
    table!(hosting_administrators: user_id Text, created_at Text),
    table!(api_tokens: token_id Text, token_hash Text, user_id Text, label Text, created_at Text, expires_at Text, revoked_at Text, last_used_at Text),
    table!(workspaces: workspace_id Text, display_name Text, state Text, created_at Text, updated_at Text, owner_account_id Text),
    // Copy immutable versions before their current pointers. Do not seed
    // defaults or regenerate IDs, digests or timestamps for imported Workspaces.
    table!(workspace_worker_retention_policy_snapshots: workspace_id Text, policy_id Text, policy_digest Text, session_disposition Text, metadata_disposition Text, archive_retention_kind Text, archive_retention_seconds Int, diagnostics_disposition Text, diagnostics_retention_seconds Int, created_at Text),
    table!(workspace_worker_retention_policies: workspace_id Text, policy_id Text, policy_digest Text, updated_at Text),
    // Retained authority facts, not a registration, grant, or Runtime startup.
    table!(workspace_runtime_bindings: workspace_id Text, runtime_id Text, display_name Text, base_url Text, public_key Text, public_key_fingerprint Text, binding_id Text, authentication_mode Text, created_at Text, updated_at Text, revoked_at Text),
    table!(workspace_runtime_binding_audit: workspace_id Text, runtime_id Text, actor_account_id Text, action Text, old_fingerprint Text, new_fingerprint Text, binding_id Text, at Text),
    // No join or expiry filter: a consumed proof can outlive the binding.
    table!(worker_mutation_source_proof_jtis: workspace_id Text, runtime_id Text, jti Text, expires_at Int, consumed_at Text),
    table!(workspace_members: workspace_id Text, account_id Text, membership_key Text),
    table!(workspace_membership_changes: workspace_id Text, last_operation_key Text),
    table!(workspace_membership_operations: workspace_id Text, operation_key Text, actor_account_id Text, request_json Text, receipt_json Text, created_at Text),
    table!(workspace_create_operations: operation_key Text, request_fingerprint Text, workspace_id Text, created_at Text),
    table!(workspace_signing_identities: workspace_id Text, key_id Text, algorithm Text, public_key Text, public_key_fingerprint Text, private_material_ref Text, state Text, created_at Text, provisioned_at Text, updated_at Text),
    table!(workspace_signing_identity_provisioning_operations: operation_key Text, request_fingerprint Text, operation_kind Text, workspace_id Text, key_id Text, private_material_ref Text, actor_account_id Text, state Text, created_at Text, completed_at Text),
    table!(workspace_signing_identity_audit: event_id Text, workspace_id Text, key_id Text, action Text, public_key_fingerprint Text, actor_account_id Text, created_at Text),
    table!(repositories: workspace_id Text, repository_id Text, repository_key Text, kind Text, provider Text, uri Text, default_ref Text, created_at Text, updated_at Text, source_kind Text, source_uri Text, source_fingerprint Text, observed_status Text, observed_at Text),
    table!(workspace_config_trees: workspace_id Text, content_digest Text, schema_version Int, entrypoints_json Text, decodal_version Text, import_policy_version Int, toolchain_fingerprint Text, projection_digest Text, updated_at Text, schema_bundle_json Text),
    table!(workspace_config_entries: workspace_id Text, path Text, content_type Text, content Text, content_digest Text),
    table!(workspace_config_tree_history: workspace_id Text, content_digest Text, toolchain_fingerprint Text, projection_digest Text, manifest_json Text, created_at Text, schema_bundle_json Text),
    table!(subjektiv_memory_settings: workspace_id Text, language Text, created_at Text, updated_at Text),
    table!(workspace_resource_key_counters: workspace_id Text, resource_kind Text, next_sequence Int),
    table!(workspace_resource_keys: workspace_id Text, resource_kind Text, resource_id Text, sequence Int, resource_key Text, allocated_at Text),
    table!(typed_tickets: workspace_id Text, ticket_id Text, slug Text, title Text, status Text, kind Text, priority Text, created_by Text, created_at Text, updated_at Text, readiness Text, workflow_state Text, workflow_state_explicit Bool, queued_by Text, queued_at Text, resolution Text),
    table!(typed_ticket_targets: workspace_id Text, ticket_id Text, ordinal Int, repository_key Text, ref_selector Text, access Text),
    table!(typed_ticket_labels: workspace_id Text, ticket_id Text, ordinal Int, label Text),
    table!(typed_ticket_risk_flags: workspace_id Text, ticket_id Text, ordinal Int, risk_flag Text),
    table!(typed_ticket_events: workspace_id Text, ticket_id Text, event_index Int, event_ref Text, kind Text, author Text, at Text, status Text, from_state Text, to_state Text, reason Text, state_field Text, heading Text, body Text, edited_at Text, edited_by Text, archived Bool),
    table!(typed_ticket_event_attributes: workspace_id Text, ticket_id Text, event_index Int, key Text, value Text),
    table!(typed_ticket_case_metadata: workspace_id Text, ticket_id Text, closure_operation_key Text),
    table!(typed_ticket_case_history: workspace_id Text, ticket_id Text, ordinal Int, operation_key Text, request_fingerprint Text, judgment_json Text),
    table!(typed_ticket_service_outbox: sequence Int, event_id Text, workspace_id Text, ticket_id Text, event_type Text, occurred_at Text, domain_event_ref Text, content_digest Text, correlation_id Text, causation_id Text),
];

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Cell {
    Text(Option<String>),
    Int(Option<i64>),
    Bool(Option<bool>),
}

impl Cell {
    fn sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Text(v) => v,
            Self::Int(v) => v,
            Self::Bool(v) => v,
        }
    }
}

type Rows = Vec<Vec<Cell>>;

impl Table {
    fn column_list(&self) -> String {
        self.columns
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(",")
    }

    fn read(&self, conn: &Connection) -> Result<Rows> {
        let mut shape = conn.prepare("SELECT name FROM pragma_table_xinfo(?1, 'main')")?;
        let actual = shape
            .query_map([self.name], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<BTreeSet<_>>>()?;
        let declared = self
            .columns
            .iter()
            .map(|(name, _)| *name)
            .collect::<BTreeSet<_>>();
        if actual.iter().map(String::as_str).collect::<BTreeSet<_>>() != declared {
            return Err(reject(format!(
                "unsupported SQLite columns in {}",
                self.name
            )));
        }

        let mut statement = conn.prepare(&format!(
            "SELECT {} FROM main.{}",
            self.column_list(),
            self.name
        ))?;
        let mut query = statement.query([])?;
        let mut rows = Vec::new();
        while let Some(row) = query.next()? {
            let cells = self
                .columns
                .iter()
                .enumerate()
                .map(|(i, (column, kind))| {
                    let invalid = || {
                        reject(format!(
                            "unrepresentable SQLite value in {}.{column}",
                            self.name
                        ))
                    };
                    Ok(match (kind, row.get_ref(i)?) {
                        (Kind::Text, ValueRef::Text(bytes)) if !bytes.contains(&0) => {
                            Cell::Text(Some(
                                std::str::from_utf8(bytes)
                                    .map_err(|_| invalid())?
                                    .to_owned(),
                            ))
                        }
                        (Kind::Text, ValueRef::Null) => Cell::Text(None),
                        (Kind::Int, ValueRef::Integer(n)) => Cell::Int(Some(n)),
                        (Kind::Int, ValueRef::Null) => Cell::Int(None),
                        (Kind::Bool, ValueRef::Integer(n @ (0 | 1))) => Cell::Bool(Some(n == 1)),
                        (Kind::Bool, ValueRef::Null) => Cell::Bool(None),
                        _ => return Err(invalid()),
                    })
                })
                .collect::<Result<_>>()?;
            rows.push(cells);
        }
        rows.sort_unstable();
        Ok(rows)
    }

    async fn insert(&self, tx: &Transaction<'_>, rows: &Rows) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let placeholders = (1..=self.columns.len())
            .map(|i| format!("${i}"))
            .collect::<Vec<_>>()
            .join(",");
        let identity = if self.name == OUTBOX {
            " OVERRIDING SYSTEM VALUE"
        } else {
            ""
        };
        let stmt = tx
            .prepare(&format!(
                "INSERT INTO yoi_catalog.{} ({}){identity} VALUES ({placeholders})",
                self.name,
                self.column_list()
            ))
            .await
            .map_err(unavailable)?;
        for row in rows {
            let args = row.iter().map(Cell::sql).collect::<Vec<_>>();
            tx.execute(&stmt, &args).await.map_err(unavailable)?;
        }
        Ok(())
    }

    async fn reconcile(&self, tx: &Transaction<'_>, expected: &Rows) -> Result<()> {
        let mut actual = Vec::new();
        for row in tx
            .query(
                &format!(
                    "SELECT {} FROM yoi_catalog.{}",
                    self.column_list(),
                    self.name
                ),
                &[],
            )
            .await
            .map_err(unavailable)?
        {
            let values = self
                .columns
                .iter()
                .enumerate()
                .map(|(i, (_, kind))| {
                    Ok(match kind {
                        Kind::Text => Cell::Text(row.try_get(i)?),
                        Kind::Int => Cell::Int(row.try_get(i)?),
                        Kind::Bool => Cell::Bool(row.try_get(i)?),
                    })
                })
                .collect::<std::result::Result<Vec<_>, tokio_postgres::Error>>()
                .map_err(unavailable)?;
            actual.push(values);
        }
        actual.sort_unstable();
        if &actual != expected {
            return Err(reject(format!(
                "PostgreSQL comparison mismatch in {}",
                self.name
            )));
        }
        Ok(())
    }
}

struct Snapshot {
    tables: Vec<Rows>,
    outbox_next: i64,
}

impl Snapshot {
    fn read(path: &Path) -> Result<Self> {
        let conn = open_archive(path)?;
        let mapped = TABLES.iter().map(|t| t.name).collect::<Vec<_>>();
        require_supported_inventory(&conn, &mapped, Some(OUTBOX))?;
        for (sql, reason) in [
            (
                "SELECT NOT EXISTS (SELECT 1 FROM main.workspaces) OR NOT EXISTS (SELECT 1 FROM main.typed_tickets)",
                "expected existing synthetic Workspaces and Tickets",
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.workspaces WHERE state <> 'active')",
                "unsupported Workspace lifecycle state",
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.workspace_signing_identities WHERE state <> 'active') OR EXISTS(SELECT 1 FROM main.workspace_signing_identity_provisioning_operations WHERE state <> 'completed')",
                "unsupported pending Workspace signing material",
            ),
            (
                // SQLite seeds worker=1 even when no Worker has ever been
                // allocated. A higher watermark is history even without a key row.
                "SELECT EXISTS(SELECT 1 FROM main.workspace_resource_keys WHERE resource_kind <> 'ticket')
                     OR EXISTS(SELECT 1 FROM main.workspace_resource_key_counters
                               WHERE resource_kind <> 'ticket'
                                 AND NOT (resource_kind='worker' AND next_sequence=1))",
                "unsupported non-Ticket resource allocation",
            ),
            (
                // SQLite 157 does not constrain these pairs as strictly as PG.
                "SELECT EXISTS(SELECT 1 FROM main.workspace_worker_retention_policy_snapshots
                  WHERE (archive_retention_kind='forever' AND archive_retention_seconds IS NOT NULL)
                     OR (archive_retention_kind='for_seconds' AND (archive_retention_seconds IS NULL OR archive_retention_seconds <= 0))
                     OR (diagnostics_disposition='purge' AND diagnostics_retention_seconds IS NOT NULL)
                     OR (diagnostics_disposition='retain' AND (diagnostics_retention_seconds IS NULL OR diagnostics_retention_seconds <= 0)))",
                "unsupported SQLite Worker retention duration"
            ),
            (
                "SELECT EXISTS(SELECT 1 FROM main.typed_ticket_service_outbox o WHERE o.sequence <= 0 OR NOT EXISTS (SELECT 1 FROM main.workspaces w WHERE w.workspace_id=o.workspace_id))",
                "unsupported Ticket outbox sequence or Workspace",
            ),
        ] {
            if conn.query_row(sql, [], |r| r.get::<_, bool>(0))? {
                return Err(reject(reason));
            }
        }
        // Only the product-owned in-process binding is in this rehearsal.
        // Do not migrate ordinary Runtime registrations into live credentials.
        let unsupported_binding: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.workspace_runtime_bindings
             WHERE runtime_id <> ?1 OR base_url <> 'in-process://embedded'
                OR authentication_mode <> 'legacy_server_issuer')",
            [EMBEDDED_RUNTIME_ID],
            |r| r.get(0),
        )?;
        if unsupported_binding {
            return Err(reject("unsupported non-embedded SQLite Runtime binding"));
        }
        // The source watermark, not MAX(retained sequence), determines the next
        // allocation even after higher rows were deleted. Preflight validates it.
        let watermark: Option<i64> = conn
            .query_row(
                "SELECT seq FROM main.sqlite_sequence WHERE name=?1",
                [OUTBOX],
                |r| r.get(0),
            )
            .optional()?;
        Ok(Self {
            tables: TABLES
                .iter()
                .map(|t| t.read(&conn))
                .collect::<Result<_>>()?,
            outbox_next: watermark.unwrap_or(0) + 1,
        })
    }

    async fn import(
        &self,
        endpoint: CatalogEndpoint<'_>,
        before_reconcile: impl AsyncFnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        let id = endpoint.catalog_id.to_string();
        let store = import_store(endpoint)?;
        store
            .0
            .transact(async |tx| {
                initialize_import(tx, &id).await?;
                for (table, rows) in TABLES.iter().zip(&self.tables) {
                    table.insert(tx, rows).await?;
                }
                // Unlike setval(), RESTART is transactional. No sequence or table
                // is made available before the rows and watermark have reconciled.
                tx.batch_execute(&format!(
                    "ALTER SEQUENCE {OUTBOX_SEQUENCE} RESTART WITH {}",
                    self.outbox_next
                ))
                .await
                .map_err(unavailable)?;
                before_reconcile(tx).await?;
                self.reconcile(tx, &id).await
            })
            .await
    }

    async fn reconcile(&self, tx: &Transaction<'_>, id: &str) -> Result<()> {
        check_catalog(tx, id).await?;
        for (table, rows) in TABLES.iter().zip(&self.tables) {
            table.reconcile(tx, rows).await?;
        }
        let sequence = tx
            .query_one(
                &format!("SELECT last_value,is_called FROM {OUTBOX_SEQUENCE}"),
                &[],
            )
            .await
            .map_err(unavailable)?;
        let next: i64 = sequence.try_get(0).map_err(unavailable)?;
        let called: bool = sequence.try_get(1).map_err(unavailable)?;
        if next != self.outbox_next || called {
            return Err(reject(
                "PostgreSQL comparison mismatch in Ticket outbox allocator",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "sqlite_workspace_import_tests.rs"]
mod tests;
