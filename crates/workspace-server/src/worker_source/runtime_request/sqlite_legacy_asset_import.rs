//! Historical Ticket assets and completed SSH archives, not execution input.

use super::{Connection, Kind, Result, Source, Table, reject};

pub(super) const TABLES: &[Table] = &[
    table!(typed_ticket_resources: workspace_id Text, ticket_id Text, resource_path Text, body Utf8Bytes, media_type Text, created_at Text, updated_at Text),
    table!(ticket_objective_link_origins: workspace_id Text, objective_id Text, ticket_id Text, kind Text, created_at Text, decision Text, previous_parent_ticket_id Text, previous_parent_operation_key Text),
    table!(artifacts: workspace_id Text, artifact_id Text, kind Text, uri Text, media_type Text, sha256 Text, size_bytes Int, summary Text, created_at Text, created_by_kind Text, created_by_key Text, created_by_display Text, created_by_source_kind Text, created_by_source_key Text, ticket_id Text, objective_id Text, objective_ticket_id Text, event_id Text, worker_ref_kind Text, worker_ref_key Text, worker_display Text, repository_id Text, source_kind Text, source_reference Text),
    table!(workdir_create_legacy_ssh_archives: workspace_id Text, operation_id Text, operation_json Text, candidates_json Text),
];

pub(super) fn validate(conn: &Connection) -> Result<()> {
    let inconsistent: bool = conn.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM main.workdir_create_legacy_ssh_archives a
            LEFT JOIN main.workdir_create_operations o USING (workspace_id, operation_id)
            WHERE o.state IS NOT 'succeeded' OR o.failure IS NOT NULL
               OR coalesce(o.credential_id, o.credential_fingerprint, o.host_trust_id,
                           o.host_trust_fingerprint, o.repository_access_mode) IS NOT NULL
               OR EXISTS (SELECT 1 FROM main.workdir_create_credential_candidates c
                          WHERE (c.workspace_id,c.operation_id)=(a.workspace_id,a.operation_id))
        )",
        [],
        |row| row.get(0),
    )?;
    if inconsistent {
        return Err(reject(
            "SQLite legacy SSH archive requires a completed nonauthorizing Workdir create receipt",
        ));
    }
    Ok(())
}
