//! Current composed catalog admission for isolated SQLite backup and restore.
use super::super::*;

/// Verify the current composed catalog in the caller's pinned read-only snapshot.
/// This does not run Server startup, make an old catalog current, validate other
/// storage owners, or prove that replay protection permits cutover.
pub fn verify_current_sqlite_source(conn: &Connection) -> Result<()> {
    fn reject(reason: &str) -> Error {
        Error::Store(reason.to_owned())
    }

    if !conn.is_readonly(rusqlite::MAIN_DB)? || conn.is_autocommit() {
        return Err(reject("catalog preflight requires a read-only transaction"));
    }
    let version = current_schema_version(conn)
        .map_err(|_| reject("Server migration receipts are missing or unreadable"))?;
    if version != LATEST_SCHEMA_VERSION {
        return Err(reject(&format!(
            "unsupported source Server schema {version}; expected {LATEST_SCHEMA_VERSION}"
        )));
    }
    let mut integrity = conn.prepare("PRAGMA main.integrity_check(1)")?;
    let mut checks = integrity.query([])?;
    if !matches!(checks.next()?, Some(row) if row.get::<_, String>(0)? == "ok")
        || checks.next()?.is_some()
    {
        return Err(reject("SQLite integrity_check failed"));
    }
    let mut foreign_keys = conn.prepare("PRAGMA main.foreign_key_check")?;
    if foreign_keys.query([])?.next()?.is_some() {
        return Err(reject("SQLite foreign_key_check failed"));
    }
    // At the exact current Server version this path verifies existing shape,
    // receipts and extension data without upgrading. The read-only handle is
    // also a backstop for incompatible/missing component migrations.
    apply_migrations(conn).map_err(|_| reject("Server schema or saved receipts do not match"))?;
    ticket::verify_sqlite_ticket_schema(conn)
        .map_err(|_| reject("Ticket schema does not match"))?;
    merge_request::migrate(conn).map_err(|_| reject("Merge Request schema does not match"))?;
    validate_workspace_resource_references(conn)
        .map_err(|_| reject("Workspace resource references do not match"))?;
    verify_workspace_resource_constraints(conn)
        .map_err(|_| reject("Workspace resource constraints do not match"))?;
    verify_catalog_inventory(conn)?;
    verify_allocators(conn)
}

fn verify_catalog_inventory(conn: &Connection) -> Result<()> {
    fn objects(conn: &Connection) -> Result<BTreeSet<(String, String)>> {
        let mut query =
            conn.prepare("SELECT type,name FROM main.sqlite_schema WHERE sql IS NOT NULL")?;
        Ok(query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    // The live startup validator tolerates unrelated objects. Offline handoff
    // must not silently treat an unclassified object as a catalog domain.
    let expected = objects(&storage_formats::current_reference()?)?;
    for (kind, name) in objects(conn)?.difference(&expected) {
        if kind == "table"
            && matches!(
                name.as_str(),
                "__yoi_storage_identity"
                    | "__yoi_storage_origins"
                    | "sqlite_stat1"
                    | "sqlite_stat4"
            )
        {
            continue;
        }
        return Err(Error::Store(
            "unexpected object in source catalog inventory".into(),
        ));
    }
    Ok(())
}

fn verify_allocators(conn: &Connection) -> Result<()> {
    let invalid: bool = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM workspace_resource_keys k
             LEFT JOIN workspace_resource_key_counters c
                 USING (workspace_id,resource_kind)
             WHERE c.next_sequence IS NULL OR k.sequence >= c.next_sequence
         ) OR EXISTS(
             SELECT 1 FROM workspace_resource_key_counters
             WHERE typeof(next_sequence)!='integer' OR next_sequence>=9223372036854775807
         ) OR EXISTS(
             SELECT 1 FROM workspace_resource_keys WHERE typeof(sequence)!='integer'
         )",
        [],
        |r| r.get(0),
    )?;
    if invalid {
        return Err(Error::Store(
            "invalid Workspace resource key allocation state".into(),
        ));
    }

    // The next sequence can be free while its rendered key is occupied.
    // Uniqueness is Workspace-wide, including retained keys of other kinds.
    // A missing counter starts at 1 for the current Ticket/Worker allocators.
    for kind in [WorkspaceResourceKind::Ticket, WorkspaceResourceKind::Worker] {
        let key_taken: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM workspaces w
                 LEFT JOIN workspace_resource_key_counters c
                   ON c.workspace_id=w.workspace_id AND c.resource_kind=?1
                 JOIN workspace_resource_keys k
                   ON k.workspace_id=w.workspace_id
                  AND k.resource_key = ?2 || '-' || COALESCE(c.next_sequence, 1)
             )",
            params![kind.as_str(), kind.prefix()],
            |r| r.get(0),
        )?;
        if key_taken {
            return Err(Error::Store(
                "next Workspace resource key is already allocated".into(),
            ));
        }
    }

    let mut tables = conn.prepare(
        "SELECT name FROM main.sqlite_schema
         WHERE type='table' AND instr(upper(sql),'AUTOINCREMENT')>0",
    )?;
    let tables = tables
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let mut seen = BTreeSet::new();
    let mut sequences = conn.prepare("SELECT name,seq FROM main.sqlite_sequence")?;
    let mut sequences = sequences.query([])?;
    while let Some(row) = sequences.next()? {
        let name: String = row.get(0)?;
        let sequence: i64 = row.get(1)?;
        if !tables.contains(&name)
            || !seen.insert(name.clone())
            || !(0..i64::MAX).contains(&sequence)
        {
            return Err(Error::Store("invalid SQLite AUTOINCREMENT record".into()));
        }
        if highest_rowid(conn, &name)? > sequence {
            return Err(Error::Store(
                "SQLite AUTOINCREMENT is behind stored IDs".into(),
            ));
        }
    }
    for name in tables.difference(&seen) {
        if highest_rowid(conn, name)? > 0 {
            return Err(Error::Store(
                "missing SQLite AUTOINCREMENT record for stored IDs".into(),
            ));
        }
    }
    Ok(())
}

fn highest_rowid(conn: &Connection, table: &str) -> Result<i64> {
    // Catalog shape was checked above. Existing AUTOINCREMENT tables use an
    // INTEGER PRIMARY KEY and do not shadow the intrinsic `_rowid_` alias.
    Ok(conn.query_row(
        &format!(
            "SELECT coalesce(max(_rowid_),0) FROM main.\"{}\"",
            table.replace('"', "\"\"")
        ),
        [],
        |r| r.get(0),
    )?)
}
