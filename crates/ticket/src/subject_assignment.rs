//! Ticket owns Subject assignment table constraints and guards. Verification never
//! maps a legacy agent to a Subject, starts work, or rewrites historical receipts.
//! The host separately owns authenticated live Subject bindings, delivery and startup fences.
use rusqlite::{Connection, OptionalExtension, params};

const PRINCIPAL_TABLES: [&str; 3] = [
    "ticket_assignment_operations",
    "ticket_current_worker_assignments",
    "ticket_worker_assignments",
];
#[derive(Debug, thiserror::Error)]
enum SchemaError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Contract(String),
}
type Result<T> = std::result::Result<T, SchemaError>;

pub(crate) fn verify(conn: &Connection) -> crate::Result<()> {
    verify_inner(conn).map_err(super::sqlite_err)
}

fn verify_inner(conn: &Connection) -> Result<()> {
    require_schema_writes_closed(conn)?;
    let canonical = known_table_shape(conn)?;
    let mut statement =
        canonical.prepare("SELECT name FROM sqlite_schema WHERE type='trigger' ORDER BY name")?;
    for name in statement.query_map([], |row| row.get::<_, String>(0))? {
        require_same_sql(conn, &canonical, "trigger", &name?)?;
    }
    Ok(())
}

fn require_schema_writes_closed(conn: &Connection) -> Result<()> {
    for setting in ["writable_schema", "ignore_check_constraints"] {
        if conn.pragma_query_value(None, setting, |row| row.get::<_, bool>(0))? {
            return Err(SchemaError::Contract(format!(
                "Subject assignment schema requires {setting} OFF"
            )));
        }
    }
    Ok(())
}

fn schema_sql(conn: &Connection, kind: &str, name: &str) -> Result<String> {
    conn.query_row(
        "SELECT sql FROM main.sqlite_schema WHERE type=?1 AND name=?2",
        params![kind, name],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| SchemaError::Contract(format!("Missing Subject assignment {kind} {name}")))
}

fn require_same_sql(
    conn: &Connection,
    canonical: &Connection,
    kind: &str,
    name: &str,
) -> Result<()> {
    if normalize_sql(&schema_sql(conn, kind, name)?)
        != normalize_sql(&schema_sql(canonical, kind, name)?)
    {
        return Err(SchemaError::Contract(format!(
            "Subject assignment {kind} {name} differs from canonical schema"
        )));
    }
    Ok(())
}

/// Token boundaries and quoted literal bytes are significant. Only whitespace,
/// unquoted ASCII case and SQLite's ALTER-generated quoting of these three known
/// table identifiers are normalized. In particular, do not globally strip quotes,
/// comments, IF NOT EXISTS, whitespace in literals, or merge adjacent SQL tokens.
fn normalize_sql(sql: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        if matches!(ch, '\'' | '"' | '`' | '[') {
            let end = if ch == '[' { ']' } else { ch };
            let mut token = String::from(ch);
            while let Some(next) = chars.next() {
                token.push(next);
                if next == end {
                    if chars.peek() == Some(&end) && end != ']' {
                        token.push(chars.next().expect("peeked quote"));
                    } else {
                        break;
                    }
                }
            }
            if ch == '"'
                && PRINCIPAL_TABLES
                    .iter()
                    .any(|table| token == format!("\"{table}\""))
            {
                token = token[1..token.len() - 1].to_owned();
            }
            tokens.push(token);
        } else if ch.is_alphanumeric() || matches!(ch, '_' | '$') {
            let mut token = ch.to_string();
            while chars
                .peek()
                .is_some_and(|next| next.is_alphanumeric() || matches!(*next, '_' | '$'))
            {
                token.push(chars.next().expect("peeked token"));
            }
            tokens.push(token.to_ascii_lowercase());
        } else {
            tokens.push(ch.to_string());
        }
    }
    tokens
}

/// Verify the complete current assignment DDL with either supported Host FK variant.
fn canonical_tables(workspace_parent: bool) -> Result<Connection> {
    let canonical = Connection::open_in_memory()?;
    let current = super::TICKET_ASSIGNMENT_SCHEMA_SQL;
    let sql = if workspace_parent {
        current.to_owned()
    } else {
        current.replace("FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE,", "")
            .replace(",\n            FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE\n", "\n")
    };
    canonical.execute_batch(&sql)?;
    Ok(canonical)
}

/// Match a whole published three-table generation. The operation table selects
/// the known Workspace-FK variant; the other two must match that SAME variant.
/// Mixed principal generations or one-off dropped constraints are not accepted.
fn known_table_shape(conn: &Connection) -> Result<Connection> {
    let operation = normalize_sql(&schema_sql(conn, "table", PRINCIPAL_TABLES[0])?);
    for workspace_parent in [true, false] {
        let canonical = canonical_tables(workspace_parent)?;
        if operation != normalize_sql(&schema_sql(&canonical, "table", PRINCIPAL_TABLES[0])?) {
            continue;
        }
        for table in PRINCIPAL_TABLES {
            if normalize_sql(&schema_sql(conn, "table", table)?)
                != normalize_sql(&schema_sql(&canonical, "table", table)?)
            {
                return Err(SchemaError::Contract(format!(
                    "Unsupported complete assignment table SQL in {table}; refusing unknown or mixed schema"
                )));
            }
        }
        return Ok(canonical);
    }
    Err(SchemaError::Contract(format!(
        "Unsupported complete assignment table SQL in {}; refusing unknown schema",
        PRINCIPAL_TABLES[0]
    )))
}
