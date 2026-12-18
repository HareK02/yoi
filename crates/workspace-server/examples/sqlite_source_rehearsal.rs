//! Offline, SQLite-only copy/restore and comparison. No Server startup or PG admission.

use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
    types::ValueRef,
};
use std::{error::Error, ffi::OsStr, fs, path::Path, time::Duration};
use tempfile::NamedTempFile;
use yoi_workspace_server::test_support::verify_current_sqlite_source;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [op, source, destination] if op == "copy" => {
            copy(Path::new(source), Path::new(destination))
        }
        [op, source, destination] if op == "compare" => {
            compare(Path::new(source), Path::new(destination))
        }
        _ => Err("usage: sqlite_source_rehearsal (copy|compare) SOURCE DESTINATION".into()),
    };
    match result {
        Ok(()) => {
            println!("SQLite source comparison passed; cutover not assessed");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("SQLite source rehearsal stopped: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn read_snapshot(path: &Path) -> Result<Connection> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err("input must be a regular SQLite file".into());
    }
    // No immutable=1: the source's committed WAL is part of the image.
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::ZERO)?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA foreign_keys=ON; BEGIN;")?;
    verify_current_sqlite_source(&conn)?;
    Ok(conn)
}

fn require_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err("output or one of its SQLite sidecars already exists".into()),
    }
}

fn copy(source: &Path, destination: &Path) -> Result<()> {
    let name = destination.file_name().ok_or("missing output file name")?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    require_absent(destination)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = name.to_os_string();
        sidecar.push(OsStr::new(suffix));
        require_absent(&parent.join(sidecar))?;
    }
    let source = read_snapshot(source)?;
    // The directory must be private and exclusively controlled by the caller.
    // Validate a closed, reopened image before publishing its name; fail rather
    // than retry an unexpected Busy/Locked or overwrite an earlier backup.
    let staged = NamedTempFile::new_in(parent)?;
    {
        let mut target =
            Connection::open_with_flags(staged.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        target.busy_timeout(Duration::ZERO)?;
        if !matches!(
            Backup::new(&source, &mut target)?.step(-1)?,
            StepResult::Done
        ) {
            return Err("SQLite backup did not finish".into());
        }
        let mode: String = target.query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err("output could not be made independent of WAL".into());
        }
        target.close().map_err(|(_, error)| error)?;
    }
    let reopened = read_snapshot(staged.path())?;
    compare_snapshots(&source, &reopened)?;
    drop(reopened);
    staged.as_file().sync_all()?;
    let _published = staged
        .persist_noclobber(destination)
        .map_err(|failure| failure.error)?;
    #[cfg(unix)]
    fs::File::open(parent).and_then(|dir| dir.sync_all()).map_err(|_| {
        "output name may have been published, but directory sync failed; preserve it and reconcile before use"
    })?;
    Ok(())
}

fn compare(source: &Path, destination: &Path) -> Result<()> {
    compare_snapshots(&read_snapshot(source)?, &read_snapshot(destination)?)
}

fn schema(conn: &Connection) -> rusqlite::Result<Vec<(String, String, String, Option<String>)>> {
    conn.prepare("SELECT type,name,tbl_name,sql FROM main.sqlite_schema ORDER BY type,name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect()
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn compare_snapshots(a: &Connection, b: &Connection) -> Result<()> {
    for setting in ["application_id", "user_version", "encoding"] {
        let read = |conn: &Connection| {
            conn.pragma_query_value(None, setting, |row| row.get::<_, rusqlite::types::Value>(0))
        };
        if read(a)? != read(b)? {
            return Err(format!("header mismatch: {setting}").into());
        }
    }
    let layout = schema(a)?;
    if layout != schema(b)? {
        return Err("SQLite object definitions differ".into());
    }
    for (kind, name, _, _) in layout {
        if kind != "table" {
            continue;
        }
        let without_rowid: bool = a.query_row(
            "SELECT wr FROM pragma_table_list WHERE schema='main' AND name=?1 AND type='table'",
            [&name],
            |row| row.get(0),
        )?;
        let query = if without_rowid {
            let pk = a
                .prepare("SELECT name FROM pragma_table_xinfo(?1,'main') WHERE pk>0 ORDER BY pk")?
                .query_map([&name], |row| row.get::<_, String>(0))?
                .map(|column| column.map(|column| format!("{} COLLATE BINARY", quote(&column))))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if pk.is_empty() {
                return Err("no ordering key for WITHOUT ROWID table".into());
            }
            format!(
                "SELECT * FROM main.{} ORDER BY {}",
                quote(&name),
                pk.join(",")
            )
        } else {
            let rowid: String = a.query_row(
                "SELECT alias FROM (SELECT '_rowid_' alias UNION ALL SELECT 'rowid' UNION ALL SELECT 'oid')
                 WHERE NOT EXISTS (SELECT 1 FROM pragma_table_xinfo(?1,'main') WHERE name=alias COLLATE NOCASE) LIMIT 1",
                [&name],
                |row| row.get(0),
            )?;
            format!(
                "SELECT {rowid}, * FROM main.{} ORDER BY {rowid}",
                quote(&name)
            )
        };
        let mut left = a.prepare(&query)?;
        let mut right = b.prepare(&query)?;
        let columns = left.column_count();
        let mut left = left.query([])?;
        let mut right = right.query([])?;
        loop {
            match (left.next()?, right.next()?) {
                (None, None) => break,
                (Some(l), Some(r)) => {
                    for i in 0..columns {
                        let equal = match (l.get_ref(i)?, r.get_ref(i)?) {
                            (ValueRef::Real(a), ValueRef::Real(b)) => a.to_bits() == b.to_bits(),
                            (a, b) => a == b,
                        };
                        if !equal {
                            return Err(format!("stored row mismatch in {name}").into());
                        }
                    }
                }
                _ => return Err(format!("row count mismatch in {name}").into()),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "sqlite_source_rehearsal/tests.rs"]
mod tests;
