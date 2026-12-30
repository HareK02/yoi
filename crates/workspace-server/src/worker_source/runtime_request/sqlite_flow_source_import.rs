//! Only Workspace-owned Flow source rows can map to the PG source catalogue.
//! Preserve the installed current pointer and every immutable content record;
//! comparison with the compiler checks the saved definition but never replaces it.

use flow::CompiledFlowDefinition;
use rusqlite::Connection;

use super::{Kind, Source, Table, reject};
use crate::Result;

pub(super) const TABLES: &[Table] = &[
    table!(flow_sources: workspace_id Text, flow_id Text, name Text, path Text, content_digest Text, created_at Text, updated_at Text),
    table!(flow_source_contents: workspace_id Text, flow_id Text, content_digest Text, content Utf8Bytes, definition_json Text, created_at Text),
];

pub(super) fn source_only_columns(table: &str) -> &[&'static str] {
    match table {
        "flow_sources" => &["source_kind", "content"],
        _ => &[],
    }
}

pub(super) fn validate(conn: &Connection) -> Result<()> {
    // PG derives current content from the pinned digest and keeps builtins in
    // resources. A SQLite duplicate is redundant only when it matches bytewise.
    let unsupported: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM main.flow_sources s LEFT JOIN main.flow_source_contents c
            USING (workspace_id, flow_id, content_digest)
            WHERE s.source_kind IS NOT 'workspace' OR c.content_digest IS NULL
               OR typeof(s.content) <> 'text' OR typeof(c.content) <> 'text'
               OR CAST(s.content AS BLOB) IS NOT CAST(c.content AS BLOB)
        )",
        [],
        |row| row.get(0),
    )?;
    if unsupported {
        return Err(reject(
            "unrepresentable SQLite Flow source kind or current content mismatch",
        ));
    }

    let mut paths = conn.prepare("SELECT name,path FROM main.flow_sources")?;
    let mut rows = paths.query([])?;
    while let Some(row) = rows.next()? {
        let (name, path): (String, String) = (row.get(0)?, row.get(1)?);
        if crate::store::flow_source_name(&path).ok().as_deref() != Some(name.as_str()) {
            return Err(reject("SQLite Flow source path does not match its name"));
        }
    }

    let mut contents = conn.prepare(
        "SELECT s.name,c.content,c.content_digest,c.definition_json
           FROM main.flow_source_contents c
           LEFT JOIN main.flow_sources s USING (workspace_id, flow_id)",
    )?;
    let mut rows = contents.query([])?;
    while let Some(row) = rows.next()? {
        let name: Option<String> = row.get(0)?;
        let (content, digest, definition_json): (String, String, String) =
            (row.get(1)?, row.get(2)?, row.get(3)?);
        let compiled = flow::compile_flow_source(&content)
            .map_err(|_| reject("invalid SQLite Flow source content"))?;
        if name.as_deref() != Some(compiled.name.as_str()) || digest != compiled.content_digest {
            return Err(reject("SQLite Flow source content identity mismatch"));
        }
        let saved: CompiledFlowDefinition = serde_json::from_str(&definition_json)
            .map_err(|_| reject("invalid SQLite Flow source definition"))?;
        if saved != compiled {
            return Err(reject("SQLite Flow source definition mismatch"));
        }
    }
    Ok(())
}
