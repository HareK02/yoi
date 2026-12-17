//! Physical acceptance of retained Server schemas and their carried receipts.
//! Historical names and private reference DDL validate carried history; they do
//! not authorize opening an unsupported input or replaying its retired upgrades.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use super::{Connection, Error, Result};

const CONVERGED: &str = "Published schema tail convergence and canonical config source history";
const PRIOR_RELEASE: &str = "Worker removal original Subject release validation checkpoints";
const CLEANUP_COVERAGE: &str = "Backend cleanup complete invocation history origins";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Family {
    Permissions,
    Removal,
    Jobs,
}

const FAMILIES: [Family; 3] = [Family::Permissions, Family::Removal, Family::Jobs];

impl Family {
    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Permissions => &[
                "Canonical config permission authority and sealed legacy transfer",
                "Durable installed Plugin permission registration lineage",
            ],
            Self::Removal => &[
                "Worker removal fixed Journal collection reference",
                "Worker removal expected Feature database identity",
                "Workspace creation Feature provisioning intents",
                "Immutable erased Worker removal supersession links",
            ],
            Self::Jobs => &[
                "Backend Job cleanup ownership claims",
                "Exact Journal cleanup child identities",
                "Backend Job live states and closed effect admission",
                "Backend Job actual cleanup invocation termination",
                "Backend cleanup kernel ownership",
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Base,
    Published(Family, usize),
    Converged(i64),
}

fn invalid(message: impl std::fmt::Display) -> Error {
    Error::Store(format!("Server storage format: {message}"))
}

/// Verify exact saved receipts AND physical tail shape without modifying `conn`.
/// Fresh baselines at a branch-local version are disambiguated by their shape.
/// Every other row, gap, mixed family, unknown suffix and missing object fails.
pub(super) fn verify_history(conn: &Connection, current: i64) -> Result<()> {
    if !(super::OLDEST_SCHEMA_VERSION..=super::LATEST_SCHEMA_VERSION).contains(&current) {
        return Err(invalid(format!(
            "unsupported Server schema version {current}"
        )));
    }
    let rows = super::workspace_schema_migration_history(conn)?;
    let baseline = rows
        .first()
        .ok_or_else(|| invalid("missing migration receipts"))?;
    if baseline.1 != super::SCHEMA_BASELINE_NAME {
        return Err(invalid("unrecognized baseline receipt"));
    }
    if baseline.0 < 124 {
        let prefix: Vec<_> = rows.iter().filter(|r| r.0 < 124).cloned().collect();
        if prefix.last().map(|r| r.0) != Some(123) {
            return Err(invalid("missing historical receipt predecessor"));
        }
        verify_history_records(123, &prefix)?;
    }
    verify_failure_receipts(conn, current, &rows, failure_tail(conn, current, &rows)?)?;
    require_current_shape(conn, current)
}

fn verify_history_records(current: i64, rows: &[(i64, String)]) -> Result<()> {
    if current >= 122 {
        if let Some(prefix) = pre_failure_receipt_prefix(current, rows)? {
            return verify_history_records(prefix.last().unwrap().0, prefix);
        }
        return Ok(());
    }
    if retained_receipt_stages(current, rows)?.is_empty() {
        return Err(invalid("unknown historical receipt prefix"));
    }
    Ok(())
}
fn verify_failure_receipts(
    conn: &Connection,
    current: i64,
    rows: &[(i64, String)],
    tail: FailureTail,
) -> Result<()> {
    let baseline = rows
        .first()
        .ok_or_else(|| invalid("missing migration receipts"))?;
    let expected: Vec<_> = tail
        .migrations_for(conn, current)?
        .into_iter()
        .filter(|(version, _)| *version >= 124 && *version > baseline.0 && *version <= current)
        .map(|(version, name)| (version, name.to_owned()))
        .collect();
    let actual: Vec<_> = rows
        .iter()
        .filter(|row| row.0 >= 124 && row.0 > baseline.0)
        .cloned()
        .collect();
    if expected != actual || rows.last().map(|row| row.0) != Some(current) {
        return Err(invalid(
            "mixed, missing or unrecognized failure migration receipts",
        ));
    }
    Ok(())
}

fn pre_failure_receipt_prefix(
    current: i64,
    rows: &[(i64, String)],
) -> Result<Option<&[(i64, String)]>> {
    if rows == [(current, super::SCHEMA_BASELINE_NAME.to_owned())] {
        return Ok(None);
    }
    if current == 123 {
        if rows.last().map(|(version, name)| (*version, name.as_str()))
            != Some((current, tail_migration_name(current)?))
        {
            return Err(invalid(format!("unrecognized schema-{current} receipt")));
        }
        let prefix = &rows[..rows.len() - 1];
        if prefix.last().map(|row| row.0) != Some(current - 1) {
            return Err(invalid(format!("missing schema-{current} predecessor")));
        }
        return Ok(Some(prefix));
    }
    if current != 122 {
        return Err(invalid("expected configuration or execution receipt"));
    }
    if rows.last().map(|(version, name)| (*version, name.as_str()))
        != Some((122, crate::config_adoption::MIGRATION_NAME))
    {
        return Err(invalid("unrecognized configuration adoption receipt"));
    }
    let prefix = &rows[..rows.len() - 1];
    let prior = prefix
        .last()
        .map(|row| row.0)
        .ok_or_else(|| invalid("missing configuration predecessor"))?;
    if !(113..=121).contains(&prior) {
        return Err(invalid("invalid configuration predecessor"));
    }
    Ok(Some(prefix))
}

fn retained_receipt_stages(current: i64, rows: &[(i64, String)]) -> Result<Vec<Stage>> {
    let Some((baseline, name)) = rows.first() else {
        return Err(invalid("missing migration receipts"));
    };
    if !(50..=121).contains(baseline)
        || !(50..=121).contains(&current)
        || *baseline > current
        || name != super::SCHEMA_BASELINE_NAME
        || rows.last().map(|row| row.0) != Some(current)
    {
        return Err(invalid(format!(
            "unknown baseline or current version: {rows:?}"
        )));
    }
    let mut prefix = vec![(*baseline, super::SCHEMA_BASELINE_NAME.to_owned())];
    for &(version, registered_name) in super::HISTORICAL_MIGRATION_NAMES
        .iter()
        .filter(|(version, _)| *version > *baseline && *version <= current.min(113))
    {
        let name = if version == 103
            && rows
                .iter()
                .any(|(version, name)| *version == 103 && name == super::JOB_INPUT_RETENTION_NAME)
        {
            super::JOB_INPUT_RETENTION_NAME
        } else {
            registered_name
        };
        prefix.push((version, name.to_owned()));
    }
    if current <= 113 {
        if rows != prefix {
            return Err(invalid(format!(
                "unknown or missing retained receipt: {rows:?}"
            )));
        }
        return Ok(if current == 113 {
            vec![Stage::Base]
        } else {
            Vec::new()
        });
    }

    // A converged history may have jumped straight from 113, or retained any
    // exact published prefix. It must not acquire fabricated missing receipts.
    let prior = if current < 119 {
        current
    } else {
        rows.iter()
            .filter(|(version, _)| (114..=118).contains(version))
            .map(|row| row.0)
            .max()
            .unwrap_or((*baseline).max(113))
    };
    let stages: Vec<_> = if *baseline >= 119 {
        vec![Stage::Converged(current)]
    } else if prior == 113 {
        vec![Stage::Base]
    } else {
        FAMILIES
            .into_iter()
            .filter(|family| prior >= 114 && prior <= 113 + family.names().len() as i64)
            .map(|family| Stage::Published(family, (prior - 113) as usize))
            .collect()
    };
    let mut matching = Vec::new();
    for stage in stages {
        let mut expected = prefix.clone();
        if let Stage::Published(family, count) = stage {
            expected.extend(
                family
                    .names()
                    .iter()
                    .take(count)
                    .enumerate()
                    .filter(|(index, _)| 114 + *index as i64 > *baseline)
                    .map(|(index, name)| (114 + index as i64, (*name).to_owned())),
            );
        }
        for (version, name) in [
            (119, CONVERGED),
            (120, PRIOR_RELEASE),
            (121, CLEANUP_COVERAGE),
        ] {
            if version > *baseline && version <= current {
                expected.push((version, name.to_owned()));
            }
        }
        if expected != rows {
            continue;
        }
        let installed = if current >= 119 {
            Stage::Converged(current)
        } else {
            stage
        };
        matching.push(installed);
    }
    Ok(matching)
}

fn tail_migration_name(version: i64) -> Result<&'static str> {
    super::HISTORICAL_MIGRATION_NAMES
        .iter()
        .find(|(number, _)| *number == version)
        .map(|(_, name)| *name)
        .ok_or_else(|| invalid(format!("missing registered schema-{version} migration")))
}

fn failure_tail(conn: &Connection, current: i64, rows: &[(i64, String)]) -> Result<FailureTail> {
    if current > super::LATEST_SCHEMA_VERSION {
        return Err(invalid("unsupported future failure history"));
    }
    if current < 124 {
        return Ok(FailureTail::Canonical);
    }
    if let Some((_, name)) = rows
        .iter()
        .find(|row| row.0 == 124 && row.1 != super::SCHEMA_BASELINE_NAME)
    {
        return match name.as_str() {
            super::worker_input_handoff_store::MIGRATION_NAME => Ok(FailureTail::Journal),
            super::WORKER_CREATE_FAILURE_MIGRATION_NAME => Ok(FailureTail::Canonical),
            super::backend_job_recovery_store::CAUSE_MIGRATION_NAME => Ok(FailureTail::Retained),
            _ => Err(invalid("unrecognized schema-124 identity")),
        };
    }
    let baseline = rows
        .first()
        .ok_or_else(|| invalid("missing failure baseline"))?
        .0;
    // The independently published Journal-124 baseline lacks all failure extensions.
    // Its complete shape and immutable receipt prefix are verified by the caller.
    if baseline == 124
        && !rows.iter().any(|row| (125..=126).contains(&row.0))
        && super::column_exists(conn, "worker_removal_operations", "journal_removal_json")?
    {
        return Ok(FailureTail::Journal);
    }
    // A retained baseline after completion is identified by its 126 receipt.
    if baseline < 126
        && rows
            .iter()
            .any(|row| row.0 == 126 && row.1 == super::RETAINED_STARTUP_MIGRATION_NAME)
    {
        return Ok(FailureTail::Retained);
    }
    if baseline == 124
        && rows
            .iter()
            .any(|row| row.0 == 125 && row.1 == super::SERVICE_OUTCOME_MIGRATION_NAME)
    {
        return Ok(FailureTail::Retained);
    }
    if current < 126
        && !super::column_exists(conn, "worker_create_reservations", "startup_failure_json")?
    {
        return Ok(FailureTail::Retained);
    }
    Ok(FailureTail::Canonical)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureTail {
    Canonical,
    Retained,
    Journal,
}
impl FailureTail {
    fn migrations_for(self, conn: &Connection, current: i64) -> Result<Vec<(i64, &'static str)>> {
        let mut steps = self.migrations();
        steps.retain(|(v, _)| *v <= 141);
        steps.extend(super::branch_convergence::tail(conn, current)?);
        Ok(steps)
    }

    fn migrations(self) -> Vec<(i64, &'static str)> {
        let mut tail = vec![
            (122, crate::config_adoption::MIGRATION_NAME),
            (
                123,
                "Backend Job execution retirement and owned reconciliation",
            ),
        ];
        tail.extend(match self {
            Self::Canonical => vec![
                (124, super::WORKER_CREATE_FAILURE_MIGRATION_NAME),
                (125, super::backend_job_recovery_store::CAUSE_MIGRATION_NAME),
                (126, super::SERVICE_OUTCOME_MIGRATION_NAME),
                (127, super::worker_input_handoff_store::MIGRATION_NAME),
            ],
            Self::Retained => vec![
                (124, super::backend_job_recovery_store::CAUSE_MIGRATION_NAME),
                (125, super::SERVICE_OUTCOME_MIGRATION_NAME),
                (126, super::RETAINED_STARTUP_MIGRATION_NAME),
                (127, super::worker_input_handoff_store::MIGRATION_NAME),
            ],
            Self::Journal => vec![
                (124, super::worker_input_handoff_store::MIGRATION_NAME),
                (127, super::worker_input_handoff_store::RETAINED_BRIDGE_NAME),
            ],
        });
        tail.push((128, super::TICKET_PLAN_RETIREMENT_MIGRATION_NAME));
        tail.push((129, super::DOMAIN_FAILURE_OBSERVATIONS_MIGRATION_NAME));
        tail.push((130, super::backend_job_current::MIGRATION_NAME));
        tail.push((131, crate::launch_policy::MIGRATION_NAME));
        tail.push((133, crate::subject_policy::MIGRATION_NAME));
        tail.push((134, super::backend_job_finalizing::MIGRATION_NAME));
        tail.push((
            135,
            super::subject_release_input_handoff_store::MIGRATION_NAME,
        ));
        tail.push((136, "Launch policy authorization operation identities"));
        tail.push((137, super::worker_lifecycle_notifications::MIGRATION_NAME));
        tail.push((
            138,
            super::notification_routing::merge_requests::MIGRATION_NAME,
        ));
        tail.push((139, super::backend_job_result_application::MIGRATION_NAME));
        tail.push((140, super::backend_job_recording_input::MIGRATION_NAME));
        tail.push((141, super::EXTERNAL_WORKDIR_SESSION_MIGRATION_NAME));
        tail.push((142, super::feature_initialization::MIGRATION_NAME));
        tail.push((143, super::feature_worker_launch::MIGRATION_NAME));
        tail.push((144, super::memory_retirement::MIGRATION_NAME));
        tail
    }
}

type Shape = BTreeMap<String, (String, String, Vec<String>)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Variant {
    Canonical,
    ResultsFirst153,
    RepositoryFirst154,
}

pub(super) fn current_reference() -> Result<Connection> {
    reference_for(super::LATEST_SCHEMA_VERSION, Variant::Canonical)
}

fn reference_for(current: i64, variant: Variant) -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    super::configure_sqlite(&conn)?;
    if current >= 157 {
        ticket::migrate_sqlite_ticket_schema(&conn).map_err(invalid)?;
    } else {
        let tx = conn.unchecked_transaction()?;
        let target = if current >= 154 || (current == 153 && variant != Variant::ResultsFirst153) {
            ticket::HistoricalTicketSchemaTarget::Comments19
        } else if current >= 151 {
            ticket::HistoricalTicketSchemaTarget::RelatedWorkers18
        } else {
            ticket::HistoricalTicketSchemaTarget::PlanRetired17
        };
        ticket::migrate_historical_sqlite_ticket_schema_in_transaction(&tx, target)
            .map_err(invalid)?;
        tx.commit()?;
    }
    merge_request::migrate(&conn).map_err(invalid)?;
    conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA legacy_alter_table=ON;")?;
    let tx = conn.unchecked_transaction()?;
    super::create_workspace_schema_for_ticket(&tx, current >= 151)?;
    if current >= 158 {
        tx.execute_batch(super::runtime_cleanup_schema::SCHEMA)?;
    }
    if current < 156 {
        tx.execute_batch("DROP TRIGGER user_notification_created; DROP TRIGGER user_notification_read_changed; DROP TRIGGER user_notification_identity_immutable; DROP TABLE user_notification_changes; DROP TABLE user_notifications;")?;
    }
    if current >= 155
        || (current == 154 && variant != Variant::RepositoryFirst154)
        || (current == 153 && variant == Variant::ResultsFirst153)
    {
        tx.execute_batch(super::backend_job_result_handling::SCHEMA)?;
        super::backend_job_result_handling::install_notification_guard(&tx)?;
    }
    if current < 154 || (current == 154 && variant != Variant::RepositoryFirst154) {
        tx.execute_batch("DROP TRIGGER repository_retired_identity; DROP TRIGGER workdir_create_repository_insert; DROP TRIGGER workdir_create_repository_retry; DROP TABLE repository_unregistration_receipts;")?;
    }
    super::ticket_worker_separation::verify_workspace_ticket_boundary(
        &tx,
        if variant == Variant::ResultsFirst153 {
            152
        } else {
            current
        },
    )?;
    tx.commit()?;
    Ok(conn)
}

fn reference_shape(current: i64, variant: Variant) -> Result<Shape> {
    let conn = reference_for(current, variant)?;
    if current < 152 {
        conn.execute_batch("DROP TRIGGER external_workdir_retired_grant_identity; DROP TRIGGER external_workdir_retired_registry_identity; DROP TABLE external_workdir_cleanup_receipts;")?;
    }
    if current < 150 {
        conn.execute_batch("DROP TABLE runtime_enrollments; DROP TABLE runtime_enrollment_clock;")?;
    }
    if current < 149 {
        conn.execute_batch("DROP TRIGGER external_workdir_attach_fence_insert; DROP TRIGGER external_workdir_attach_fence_update; DROP TRIGGER external_workdir_owner_insert; DROP TRIGGER external_workdir_owner_update; ALTER TABLE external_workdir_grants DROP COLUMN resource_owner;")?;
    }
    if current < 147 {
        conn.execute_batch("DROP TABLE artifacts; DROP TABLE ticket_objective_link_origins; DROP TABLE typed_ticket_resources; DROP TABLE ticket_objective_origins;")?;
        conn.execute_batch(&super::objective_retirement::shape_sql(false)?)?;
    }
    snapshot(&conn)
}
fn expected(current: i64, variant: Variant) -> Result<&'static Shape> {
    static SHAPES: OnceLock<std::result::Result<BTreeMap<(i64, Variant), Shape>, String>> =
        OnceLock::new();
    SHAPES
        .get_or_init(|| {
            (|| {
                let mut shapes = BTreeMap::new();
                for v in super::OLDEST_SCHEMA_VERSION..=super::LATEST_SCHEMA_VERSION {
                    shapes.insert(
                        (v, Variant::Canonical),
                        reference_shape(v, Variant::Canonical)?,
                    );
                    let alternate = match v {
                        153 => Some(Variant::ResultsFirst153),
                        154 => Some(Variant::RepositoryFirst154),
                        _ => None,
                    };
                    if let Some(alternate) = alternate {
                        shapes.insert((v, alternate), reference_shape(v, alternate)?);
                    }
                }
                Ok::<_, Error>(shapes)
            })()
            .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(invalid)?
        .get(&(current, variant))
        .ok_or_else(|| invalid("missing supported reference"))
}
fn require_current_shape(conn: &Connection, current: i64) -> Result<()> {
    let variant = match current {
        153 if super::backend_job_result_handling::results_first_history(conn, current)? => {
            Variant::ResultsFirst153
        }
        154 if super::job_repository_convergence::repository_first_history(conn, current)? => {
            Variant::RepositoryFirst154
        }
        _ => Variant::Canonical,
    };
    let expected = expected(current, variant)?;
    let actual = snapshot(conn)?;
    if current < 157 {
        verify_assignment_workspace_parents(conn)?;
    }
    let receipts = super::workspace_schema_migration_history(conn)?;
    let carried = |version| {
        current < 148
            && receipts.first().is_some_and(|row| row.0 < version)
            && receipts.iter().any(|row| row.0 == version)
    };
    let tables: BTreeSet<_> = expected
        .values()
        .filter(|o| o.0 == "table")
        .map(|o| o.1.clone())
        .collect();
    for (name, object) in &actual {
        if tables.contains(&object.1) && !expected.contains_key(name) {
            return Err(invalid(format!("unexpected schema object {name}")));
        }
    }
    for (name, object) in expected {
        if actual.get(name) != Some(object) {
            if actual.get(name).is_none()
                && super::schema_convergence::INDEX_ORIGINS
                    .iter()
                    .any(|(index, version)| name == index && carried(*version))
            {
                continue;
            }
            if super::schema_convergence::WORKDIR_GUARDS.contains(&name.as_str()) && carried(64) {
                let mut variant = object.clone();
                let when = tokens("WHEN")?;
                if let Some(position) = variant.2.iter().position(|token| token == &when[0]) {
                    variant.2.splice(
                        position + 1..position + 1,
                        tokens("NEW.runtime_id IS NOT NULL AND")?,
                    );
                    if actual.get(name) == Some(&variant) {
                        continue;
                    }
                }
            }
            // A published upgrade uses the same singleton guards but lacks this
            // redundant table CHECK. Preserve that exact retained program only.
            if name == "worker_create_reservations" {
                let mut variant = object.clone();
                let mut check =
                    tokens("CHECK ((singleton_key IS NULL) = (singleton_generation IS NULL))")?;
                check.push(",".into());
                if let Some(i) = variant.2.windows(check.len()).position(|w| w == check) {
                    variant.2.drain(i..i + check.len());
                    if actual.get(name) == Some(&variant) {
                        continue;
                    }
                }
            }
            return Err(invalid(format!("schema drift: {name}")));
        }
    }
    super::ticket_worker_separation::verify_workspace_ticket_boundary(conn, current)?;
    super::objective_retirement::verify_shape(conn, current)?;
    super::backend_job_current::verify(conn)?;
    Ok(())
}
#[cfg(test)]
pub(super) fn convergence_schema_signature(conn: &Connection) -> Result<Shape> {
    snapshot(conn)
}
fn snapshot(conn: &Connection) -> Result<Shape> {
    let mut statement = conn.prepare("SELECT name,type,tbl_name,sql FROM sqlite_schema WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' AND name!='__yoi_schema_migrations' ORDER BY name")?;
    let mut shape = BTreeMap::new();
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })? {
        let (name, kind, table, sql) = row?;
        let mut tokens = tokens(&sql)?;
        if kind == "table" {
            if ASSIGNMENT_WORKSPACE_PARENTS.contains(&name.as_str()) {
                remove_workspace_parent(&mut tokens)?;
            }
            tokens = declarations(tokens)?;
        }
        shape.insert(name, (kind, table, tokens));
    }
    Ok(shape)
}

// Ticket already supports both complete Host-FK generations. Compare their
// remaining declarations exactly, without removing or weakening saved FKs.
const ASSIGNMENT_WORKSPACE_PARENTS: [&str; 3] = [
    "ticket_assignment_operations",
    "ticket_worker_assignment_events",
    "ticket_worker_assignments",
];
fn remove_workspace_parent(program: &mut Vec<String>) -> Result<bool> {
    let parent = tokens(
        ", FOREIGN KEY (workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE",
    )?;
    if let Some(position) = program
        .windows(parent.len())
        .position(|window| window == parent)
    {
        program.drain(position..position + parent.len());
        Ok(true)
    } else {
        Ok(false)
    }
}
fn verify_assignment_workspace_parents(conn: &Connection) -> Result<()> {
    let mut selected = None;
    for name in ASSIGNMENT_WORKSPACE_PARENTS {
        let sql: String = conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE type='table' AND name=?1",
            [name],
            |row| row.get(0),
        )?;
        let parent = remove_workspace_parent(&mut tokens(&sql)?)?;
        if selected.is_some_and(|expected| parent != expected) {
            return Err(invalid(
                "mixed Ticket assignment Workspace parent generations",
            ));
        }
        selected = Some(parent);
    }
    Ok(())
}

fn extension_shape(sql: &str) -> Result<Shape> {
    let reference = Connection::open_in_memory()?;
    reference.execute_batch("CREATE TABLE backend_jobs(workspace_id TEXT,job_id TEXT,request_json TEXT); CREATE TABLE backend_job_attempts(workspace_id TEXT,job_id TEXT,attempt_id TEXT); CREATE TABLE backend_job_deliveries(workspace_id TEXT,delivery_id TEXT);")?;
    reference.execute_batch(sql)?;
    let mut shape = snapshot(&reference)?;
    for name in [
        "backend_jobs",
        "backend_job_attempts",
        "backend_job_deliveries",
    ] {
        shape.remove(name);
    }
    Ok(shape)
}

pub(super) fn verify_objective_programs(conn: &Connection, sql: &str) -> Result<()> {
    require_extension(conn, sql)
        .map(|_| ())
        .map_err(|error| invalid(format!("Objective retirement physical schema: {error}")))
}

fn require_extension(conn: &Connection, sql: &str) -> Result<Shape> {
    let expected = extension_shape(sql)?;
    let actual = snapshot(conn)?;
    let tables: BTreeSet<_> = expected
        .iter()
        .filter(|(_, object)| object.0 == "table")
        .map(|(_, object)| object.1.clone())
        .collect();
    for (name, object) in &actual {
        if tables.contains(&object.1) && !expected.contains_key(name) {
            return Err(invalid(format!("unreceipted Job evidence object: {name}")));
        }
    }
    for (name, object) in &expected {
        if actual.get(name) != Some(object) {
            return Err(invalid(format!("Job evidence schema drift: {name}")));
        }
    }
    Ok(expected)
}

fn tokens(sql: &str) -> Result<Vec<String>> {
    let chars: Vec<_> = sql.chars().collect();
    let mut result = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if chars[i..].starts_with(&['-', '-']) {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if chars[i..].starts_with(&['/', '*']) {
            i += 2;
            while i + 1 < chars.len() && !chars[i..].starts_with(&['*', '/']) {
                i += 1;
            }
            if i + 1 >= chars.len() {
                return Err(invalid("unterminated SQL comment"));
            }
            i += 2;
            continue;
        }
        if ['\'', '"', '`', '['].contains(&ch) {
            let end = if ch == '[' { ']' } else { ch };
            i += 1;
            let mut word = String::new();
            loop {
                let next = *chars
                    .get(i)
                    .ok_or_else(|| invalid("unterminated SQL quote"))?;
                i += 1;
                if next == end {
                    if end != ']' && chars.get(i) == Some(&end) {
                        word.push(end);
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    word.push(next);
                }
            }
            result.push(if ch == '\'' {
                format!("literal:{word}")
            } else {
                format!("word:{}", word.to_ascii_lowercase())
            });
        } else if ch.is_alphanumeric() || ch == '_' {
            let begin = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            result.push(format!(
                "word:{}",
                chars[begin..i]
                    .iter()
                    .collect::<String>()
                    .to_ascii_lowercase()
            ));
        } else {
            result.push(ch.to_string());
            i += 1;
        }
    }
    Ok(result)
}

fn declarations(tokens: Vec<String>) -> Result<Vec<String>> {
    let start = tokens
        .iter()
        .position(|token| token == "(")
        .ok_or_else(|| invalid("missing table declarations"))?;
    let mut depth = 1;
    let mut begin = start + 1;
    let mut fields = Vec::new();
    for i in begin..tokens.len() {
        match tokens[i].as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => {}
        }
        if depth == 0 || (depth == 1 && tokens[i] == ",") {
            fields.push(tokens[begin..i].to_vec());
            begin = i + 1;
        }
        if depth == 0 {
            fields.sort();
            let mut result = tokens[..=start].to_vec();
            for (index, field) in fields.into_iter().enumerate() {
                if index != 0 {
                    result.push(",".into());
                }
                result.extend(field);
            }
            result.extend_from_slice(&tokens[i..]);
            return Ok(result);
        }
    }
    Err(invalid("unbalanced table declarations"))
}
