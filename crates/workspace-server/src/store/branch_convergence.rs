//! Preserve both published 142/143 histories without relabeling their receipts.
//! Shape acceptance stays with storage_formats; this owner installs only the
//! missing branch inside one transaction, including the Memory retirement.
use super::*;

pub(super) const HARE_NAME: &str = "Hare membership and Feature launch schema convergence";
pub(super) const DEVELOP_NAME: &str = "Feature launch and membership schema convergence";

// This selects the expected exact history, NOT permission to accept a shape.
// After convergence the distinct receipt retains the identity of a fresh hare
// 142/143 baseline even though its physical shape has become the union.
pub(super) fn hare_history(conn: &Connection, current: i64) -> Result<bool> {
    let rows = workspace_schema_migration_history(conn)?;
    if let Some((_, name)) = rows.iter().find(|(v, _)| *v == 145) {
        if name == HARE_NAME {
            if rows.first().is_some_and(|(v, _)| *v >= 144) {
                return Err(Error::Store(
                    "Hare convergence has no published schema-144 baseline".into(),
                ));
            }
            return Ok(true);
        }
        if name == DEVELOP_NAME || name == SCHEMA_BASELINE_NAME {
            return Ok(false);
        }
    }
    if rows.iter().any(|(v, n)| {
        (*v == 142 && n == passkey_addition_code::MIGRATION_NAME)
            || (*v == 143 && n == workspace_members::MIGRATION_NAME)
    }) {
        return Ok(true);
    }
    if (142..=143).contains(&current)
        && rows
            .first()
            .is_some_and(|(v, n)| *v >= 142 && n == SCHEMA_BASELINE_NAME)
    {
        return table_exists(conn, "passkey_addition_codes");
    }
    Ok(false)
}

pub(super) fn tail(conn: &Connection, current: i64) -> Result<Vec<(i64, &'static str)>> {
    let mut tail = if hare_history(conn, current)? {
        vec![
            (142, passkey_addition_code::MIGRATION_NAME),
            (143, workspace_members::MIGRATION_NAME),
            (145, HARE_NAME),
        ]
    } else {
        vec![
            (142, feature_initialization::MIGRATION_NAME),
            (143, feature_worker_launch::MIGRATION_NAME),
            (144, memory_retirement::MIGRATION_NAME),
            (145, DEVELOP_NAME),
        ]
    };
    tail.push((146, worker_management::MIGRATION_NAME));
    tail.push((147, objective_retirement::MIGRATION_NAME));
    tail.push((148, schema_convergence::MIGRATION_NAME));
    tail.push((149, external_workdir_owner::MIGRATION_NAME));
    tail.push((150, runtime_enrollment_store::MIGRATION_NAME));
    tail.push((151, ticket_worker_separation::MIGRATION_NAME));
    tail.push((152, external_workdir_retirement::MIGRATION_NAME));
    tail.push((
        153,
        if backend_job_result_handling::results_first_history(conn, current)? {
            backend_job_result_handling::MIGRATION_NAME
        } else {
            ticket_comment_inputs::MIGRATION_NAME
        },
    ));
    tail.push((
        154,
        if job_repository_convergence::repository_first_history(conn, current)? {
            repository_unregistration::MIGRATION_NAME
        } else {
            backend_job_result_handling::CONVERGENCE_NAME
        },
    ));
    tail.push((155, job_repository_convergence::MIGRATION_NAME));
    tail.push((156, crate::user_notifications::MIGRATION_NAME));
    tail.push((157, retire_ticket_assignments::MIGRATION_NAME));
    tail.push((158, runtime_cleanup_schema::MIGRATION_NAME));
    Ok(tail)
}
