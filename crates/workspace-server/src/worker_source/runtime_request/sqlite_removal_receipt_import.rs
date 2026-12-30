//! Preserve original removal receipts without treating them as native admission.

use super::{Connection, Kind, Result, Source, Table, reject};

pub(super) const TABLES: &[Table] = &[
    table!(legacy_repository_unregistration_receipts, Source::Table("repository_unregistration_receipts"); workspace_id Text, operation_key Text, repository_key Text, registration_id Text, registration_json Text, unregistered_by_account_id Text, unregistered_at Text),
    table!(legacy_runtime_removal_operations, Source::Table("runtime_removal_operations"); operation_id Text, workspace_id Text, runtime_id Text, request_fingerprint Text, expected_binding_id Text, config_digest Text, state Text, failure_category Text, binding_removed Flag, runtime_registration_removed NullableInt32, created_at Text, updated_at Text, completed_at Text),
];

pub(super) fn validate(conn: &Connection) -> Result<()> {
    for (sql, reason) in [
        (
            "SELECT EXISTS (
                SELECT 1 FROM main.repository_unregistration_receipts r
                WHERE CASE WHEN json_valid(r.registration_json) THEN
                       json_type(r.registration_json) IS NOT 'object'
                       OR json_extract(r.registration_json,'$.workspace_id') IS NOT r.workspace_id
                       OR json_extract(r.registration_json,'$.repository_key') IS NOT r.repository_key
                       OR json_extract(r.registration_json,'$.repository_id') IS NOT r.registration_id
                      ELSE 1 END
                   OR EXISTS (SELECT 1 FROM main.repositories p
                       WHERE p.workspace_id=r.workspace_id AND p.repository_id=r.registration_id))",
            "SQLite Repository unregistration receipt has inconsistent registration identity",
        ),
        (
            "SELECT EXISTS (
                SELECT 1 FROM main.runtime_removal_operations r
                WHERE (r.state IN ('cleanup_pending','succeeded')) IS NOT (r.binding_removed=1)
                   OR (r.state='succeeded') IS NOT (r.runtime_registration_removed IS NOT NULL)
                   OR (r.state IN ('failed','succeeded')) IS NOT (r.completed_at IS NOT NULL)
                   OR (r.state='failed') IS NOT (r.failure_category IS NOT NULL)
                   OR (r.state='pending' AND NOT EXISTS (SELECT 1 FROM main.workspace_runtime_bindings b
                       WHERE (b.workspace_id,b.runtime_id,b.binding_id) =
                             (r.workspace_id,r.runtime_id,r.expected_binding_id)))
                   OR (r.binding_removed=1 AND EXISTS (SELECT 1 FROM main.workspace_runtime_bindings b
                       WHERE (b.workspace_id,b.runtime_id,b.binding_id) =
                             (r.workspace_id,r.runtime_id,r.expected_binding_id)))
                   OR (r.state='cleanup_pending' AND EXISTS (SELECT 1 FROM main.workspace_runtime_bindings b
                       WHERE (b.workspace_id,b.runtime_id)=(r.workspace_id,r.runtime_id)))
                   OR (r.state IN ('pending','cleanup_pending') AND EXISTS (
                       SELECT 1 FROM main.runtime_removal_operations other
                       WHERE other.runtime_id=r.runtime_id AND other.operation_id<>r.operation_id
                         AND other.state IN ('pending','cleanup_pending'))))",
            "SQLite Runtime removal receipt has inconsistent state or binding identity",
        ),
    ] {
        if conn.query_row(sql, [], |row| row.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }
    Ok(())
}
