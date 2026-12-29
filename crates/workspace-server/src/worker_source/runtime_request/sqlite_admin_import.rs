//! Shared archive and target eligibility for offline conversion. The narrow
//! initial hosting administrator fixture importer is validation-only.

use std::{fs, path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags};
use tokio_postgres::Transaction;
#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
use tokio_postgres::types::ToSql;

use super::{CATALOG_LOCK, VERSION, initialize_catalog, unavailable};
#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
use super::{CatalogEndpoint, PostgresCatalog, PostgresProofStore, check_catalog};
use crate::{Error, Result, store::verify_current_sqlite_source};

#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
impl PostgresCatalog {
    /// Import only into a freshly provisioned, dedicated private-socket PG database.
    /// The caller owns isolation, the synthetic source's provenance and the verified
    /// archive. No old or new Server or other writer may be running during import.
    /// A lost COMMIT acknowledgement is unknown: inspect the target, never retry.
    pub async fn import_synthetic_sqlite_admin(
        archive: &Path,
        endpoint: CatalogEndpoint<'_>,
    ) -> Result<()> {
        let state = AdminState::read_archive(archive)?;
        state.import(endpoint, async |_| Ok(())).await
    }
}

const SQLITE_VERSION: i64 = 157;
const PG_VERSION: i32 = 32;

#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
const ACCOUNTS: Table<6> = Table {
    name: "accounts",
    columns: [
        "account_id",
        "kind",
        "handle",
        "display_name",
        "created_at",
        "updated_at",
    ],
    required: 6,
};
#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
const USERS: Table<6> = Table {
    name: "users",
    columns: [
        "user_id",
        "account_id",
        "handle",
        "display_name",
        "created_at",
        "updated_at",
    ],
    required: 6,
};
#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
const ADMINS: Table<2> = Table {
    name: "hosting_administrators",
    columns: ["user_id", "created_at"],
    required: 2,
};
#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
const TOKENS: Table<8> = Table {
    name: "api_tokens",
    columns: [
        "token_id",
        "token_hash",
        "user_id",
        "label",
        "created_at",
        "expires_at",
        "revoked_at",
        "last_used_at",
    ],
    required: 5,
};

#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
struct AdminState {
    account: TextRow<6>,
    user: TextRow<6>,
    grant: TextRow<2>,
    token: TextRow<8>,
}

#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
type TextRow<const N: usize> = [Option<String>; N];

pub(super) fn reject(reason: impl Into<String>) -> Error {
    Error::Config(reason.into())
}

pub(super) fn open_archive(path: &Path) -> Result<Connection> {
    // Do not silently inherit support when either catalog generation changes.
    if crate::store::LATEST_SCHEMA_VERSION != SQLITE_VERSION || VERSION != PG_VERSION {
        return Err(reject(
            "unsupported schema pair for offline SQLite conversion",
        ));
    }
    if !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return Err(reject("expected a regular SQLite archive file"));
    }
    // Refuse any adjacent journal, even an empty or dangling one. The caller
    // must keep this sealed copy offline; do not checkpoint or clean it up.
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match fs::symlink_metadata(sidecar) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => return Err(reject("SQLite archive must not have journal sidecars")),
        }
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::ZERO)?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA foreign_keys=ON; BEGIN;")?;
    let mode: String = conn.query_row("PRAGMA main.journal_mode", [], |r| r.get(0))?;
    if mode != "delete" {
        return Err(reject(
            "expected a standalone SQLite rollback-journal archive",
        ));
    }
    verify_current_sqlite_source(&conn)?;
    Ok(conn)
}

#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
impl AdminState {
    fn read_archive(path: &Path) -> Result<Self> {
        let conn = open_archive(path)?;
        require_supported_inventory(
            &conn,
            &[ACCOUNTS.name, USERS.name, ADMINS.name, TOKENS.name],
            &[],
        )?;
        let (account, user, grant, token) = (
            ACCOUNTS.read_source(&conn)?,
            USERS.read_source(&conn)?,
            ADMINS.read_source(&conn)?,
            TOKENS.read_source(&conn)?,
        );
        if account[1].as_deref() != Some("user")
            || user[1] != account[0]
            || user[2] != account[2]
            || grant[0] != user[0]
            || token[2] != user[0]
            || token[3].as_deref() != Some("initial hosting administrator passkey setup")
            || !token[5]
                .as_deref()
                .is_some_and(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
        {
            return Err(reject("unsupported initial hosting administrator fixture"));
        }
        Ok(Self {
            account,
            user,
            grant,
            token,
        })
    }

    async fn import(
        &self,
        endpoint: CatalogEndpoint<'_>,
        before_reconcile: impl AsyncFnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        let config = endpoint.connection_config()?;
        let id = endpoint.catalog_id.to_string();
        let store = PostgresProofStore::new(config, 1, Duration::from_secs(8))?;
        store
            .0
            .transact(async |tx| {
                initialize_import(tx, &id).await?;
                ACCOUNTS.insert(tx, &self.account).await?;
                USERS.insert(tx, &self.user).await?;
                ADMINS.insert(tx, &self.grant).await?;
                TOKENS.insert(tx, &self.token).await?;

                before_reconcile(tx).await?;
                check_catalog(tx, &id).await?;
                ACCOUNTS.reconcile(tx, &self.account).await?;
                USERS.reconcile(tx, &self.user).await?;
                ADMINS.reconcile(tx, &self.grant).await?;
                TOKENS.reconcile(tx, &self.token).await?;
                Ok(())
            })
            .await
    }
}

pub(super) async fn initialize_import(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.query_one("SELECT pg_advisory_xact_lock($1)", &[&CATALOG_LOCK])
        .await
        .map_err(unavailable)?;
    let encoding: String = tx
        .query_one("SHOW server_encoding", &[])
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if encoding != "UTF8" {
        return Err(reject(
            "offline SQLite conversion requires a UTF8 PostgreSQL database",
        ));
    }
    // Same eligibility check and DDL as product initialization. Do not
    // open InitializeEmpty separately: no catalog may become visible
    // without its data AND comparison having passed in this transaction.
    initialize_catalog(tx, id).await
}

// These are candidates for offline retention, not mapped domains. A verified
// source backup alone does not account for their omission from PostgreSQL.
const REJECT_IF_POPULATED_OFFLINE_TABLES: [&str; 1] = ["worker_lifecycle_scan_offers"];
const OFFLINE_DISPOSITION_UNSUPPORTED: &str = "; offline archive disposition is not supported";

#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
pub(super) fn require_supported_inventory(
    conn: &Connection,
    mapped: &[&str],
    mapped_allocators: &[&str],
) -> Result<()> {
    require_supported_inventory_with_lifecycle(conn, mapped, mapped_allocators, false)
}

pub(super) fn require_supported_inventory_with_lifecycle(
    conn: &Connection,
    mapped: &[&str],
    mapped_allocators: &[&str],
    allow_lifecycle: bool,
) -> Result<()> {
    // The PostgreSQL catalog does not expose registration. Its absence represents only the
    // canonical closed setting, not arbitrary/missing SQLite configuration.
    let closed: bool = conn.query_row(
        "SELECT count(*)=1 AND count(CASE WHEN singleton=1 AND self_registration_enabled=0 THEN 1 END)=1 FROM main.hosting_settings",
        [],
        |row| row.get(0),
    )?;
    if !closed {
        return Err(reject(
            "unsupported hosting_settings: expected one closed-registration row",
        ));
    }
    let mut unsupported = Vec::new();
    let mut names =
        conn.prepare("SELECT name FROM main.sqlite_schema WHERE type='table' ORDER BY name")?;
    let mut names = names.query([])?;
    while let Some(row) = names.next()? {
        let name: String = row.get(0)?;
        let offline_only = REJECT_IF_POPULATED_OFFLINE_TABLES.contains(&name.as_str())
            && !(allow_lifecycle && name == "worker_lifecycle_scan_offers");
        if !offline_only && mapped.contains(&name.as_str()) {
            continue;
        }
        match name.as_str() {
            // Mapped or checked above. Validated migration ledgers, current
            // SQLite owner identity and planner stats stay in the SQLite archive;
            // none turns into a PG receipt or PG catalog identity.
            "hosting_settings"
            | "__yoi_schema_migrations"
            | "ticket_schema_migrations"
            | "merge_request_schema"
            | "__yoi_storage_identity"
            | "sqlite_stat1"
            | "sqlite_stat4" => continue,
            "sqlite_sequence" => {
                // Inserting from an empty table (e.g. a schema rebuild) can
                // initialize SQLite bookkeeping at 0 without claiming an ID.
                // Source preflight has checked the record types, keys and bounds;
                // any nonzero high-water mark is real allocation state.
                let mut allocators = conn.prepare(
                    "SELECT name FROM main.sqlite_sequence WHERE seq <> 0 ORDER BY name",
                )?;
                let mut rows = allocators.query([])?;
                while let Some(row) = rows.next()? {
                    let name: String = row.get(0)?;
                    if !mapped_allocators.contains(&name.as_str()) {
                        unsupported.push(format!(
                            "unsupported allocated SQLite AUTOINCREMENT state: sqlite_sequence ({name})"
                        ));
                    }
                }
                continue;
            }
            // No filtering by validity, expiry, state or Workspace presence.
            // This includes owner origins, consumed challenges/JTIs and
            // receipts even if their original entity is gone.
            _ => {}
        }
        let identifier = name.replace('"', "\"\"");
        let nonempty: bool = conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM main.\"{identifier}\")"),
            [],
            |row| row.get(0),
        )?;
        if nonempty {
            let disposition = if offline_only {
                OFFLINE_DISPOSITION_UNSUPPORTED
            } else {
                ""
            };
            unsupported.push(format!(
                "unsupported nonempty SQLite table: {name}{disposition}"
            ));
        }
    }
    if !unsupported.is_empty() {
        return Err(reject(unsupported.join("; ")));
    }
    Ok(())
}

// Both engines use the same named text columns in these four tables. The
// explicit projection (instead of SELECT *) and typed nullable text equality
// preserve exact identifiers, token hashes and timestamp spellings.
#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
struct Table<const N: usize> {
    name: &'static str,
    columns: [&'static str; N],
    required: usize,
}

#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
impl<const N: usize> Table<N> {
    fn select(&self, schema: &str) -> String {
        format!(
            "SELECT {} FROM {schema}.{}",
            self.columns.join(","),
            self.name
        )
    }

    fn read_source(&self, conn: &Connection) -> Result<TextRow<N>> {
        let invalid = |_| reject(format!("invalid SQLite text row in {}", self.name));
        let cardinality = || reject(format!("expected exactly one SQLite row in {}", self.name));
        let mut statement = conn.prepare(&self.select("main")).map_err(invalid)?;
        let mut rows = statement.query([]).map_err(invalid)?;
        let row = rows.next().map_err(invalid)?.ok_or_else(cardinality)?;
        let mut result: TextRow<N> = std::array::from_fn(|_| None);
        for (i, value) in result.iter_mut().enumerate() {
            *value = row.get::<_, Option<String>>(i).map_err(invalid)?;
            if value.as_ref().is_some_and(|text| text.contains('\0'))
                || (i < self.required && value.is_none())
            {
                return Err(reject(format!(
                    "unrepresentable SQLite text in {}",
                    self.name
                )));
            }
        }
        if rows.next().map_err(invalid)?.is_some() {
            return Err(cardinality());
        }
        Ok(result)
    }

    async fn insert(&self, tx: &Transaction<'_>, row: &TextRow<N>) -> Result<()> {
        let placeholders: Vec<_> = (1..=N).map(|i| format!("${i}")).collect();
        let args: [&(dyn ToSql + Sync); N] =
            std::array::from_fn(|i| &row[i] as &(dyn ToSql + Sync));
        tx.execute(
            &format!(
                "INSERT INTO yoi_catalog.{} ({}) VALUES ({})",
                self.name,
                self.columns.join(","),
                placeholders.join(",")
            ),
            &args,
        )
        .await
        .map_err(unavailable)?;
        Ok(())
    }

    async fn reconcile(&self, tx: &Transaction<'_>, expected: &TextRow<N>) -> Result<()> {
        let mismatch = || reject(format!("PostgreSQL comparison mismatch in {}", self.name));
        let row = tx
            .query_opt(&self.select("yoi_catalog"), &[])
            .await
            .map_err(|_| mismatch())?
            .ok_or_else(mismatch)?;
        for (i, value) in expected.iter().enumerate() {
            if &row.try_get::<_, Option<String>>(i).map_err(unavailable)? != value {
                return Err(mismatch());
            }
        }
        Ok(())
    }
}

#[cfg(all(
    test,
    feature = "test-support",
    feature = "postgres-catalog-validation"
))]
#[path = "sqlite_admin_import_tests.rs"]
mod tests;
