//! Preflight for the offline policy and logical Workdir grant conversion. Saved
//! requests and receipts are evidence, not mutations to execute in PostgreSQL.

use rusqlite::Connection;
use server_api::launch_policy::{
    WorkerLaunchPolicy, WorkerLaunchPolicyMutation, WorkerLaunchPolicyReceipt,
    WorkerLaunchPolicyState,
};

use super::{decode_worker_json, reject};
use crate::Result;

pub(super) fn validate(conn: &Connection) -> Result<()> {
    for (sql, reason) in [
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_launch_policies p
                WHERE NOT EXISTS (SELECT 1 FROM main.worker_launch_policy_history h
                    WHERE (h.workspace_id,h.policy_id,h.operation_key,h.authorization_key,h.policy_json) =
                          (p.workspace_id,p.policy_id,p.last_operation_key,p.authorization_key,p.policy_json)))",
            "SQLite launch policy head has no matching history snapshot",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_launch_policy_operations o
                WHERE NOT EXISTS (SELECT 1 FROM main.worker_launch_policy_history h
                    WHERE (h.workspace_id,h.operation_key) = (o.workspace_id,o.operation_key)))",
            "SQLite launch policy receipt has no matching history snapshot",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.workdir_registry r
                WHERE r.source_kind='workspace_config' AND NOT EXISTS (
                    SELECT 1 FROM main.workspace_config_grants g
                    WHERE (g.workspace_id,g.workdir_id,g.grant_id) =
                          (r.workspace_id,r.workdir_id,r.workspace_config_grant_id)))",
            "SQLite Workspace-config Workdir has no matching grant identity",
        ),
    ] {
        if conn.query_row(sql, [], |row| row.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }

    let mut statement = conn.prepare(
        "SELECT h.policy_id,h.operation_key,h.authorization_key,h.policy_json,
                o.request_json,o.receipt_json,p.state
         FROM main.worker_launch_policy_history h
         LEFT JOIN main.worker_launch_policy_operations o USING (workspace_id,operation_key)
         LEFT JOIN main.worker_launch_policies p
           ON (p.workspace_id,p.policy_id,p.last_operation_key)=(h.workspace_id,h.policy_id,h.operation_key)",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let policy: WorkerLaunchPolicy =
            decode_worker_json(&row.get::<_, String>(3)?, "launch policy snapshot")?;
        let state = match policy.state {
            WorkerLaunchPolicyState::Active => "active",
            WorkerLaunchPolicyState::Revoked => "revoked",
            WorkerLaunchPolicyState::Deleted => "deleted",
        };
        let (Some(request), Some(receipt)) = (
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
        ) else {
            return Err(reject(
                "SQLite launch policy history has no operation receipt",
            ));
        };
        let request: WorkerLaunchPolicyMutation =
            decode_worker_json(&request, "launch policy request")?;
        let receipt: WorkerLaunchPolicyReceipt =
            decode_worker_json(&receipt, "launch policy receipt")?;
        if policy.policy_id != row.get::<_, String>(0)?
            || policy.last_operation_key != row.get::<_, String>(1)?
            || policy.authorization_key != row.get::<_, String>(2)?
            || row
                .get::<_, Option<String>>(6)?
                .is_some_and(|head| head != state)
            || request.operation_key != policy.last_operation_key
            || request.policy_id != policy.policy_id
            || receipt.operation_key != policy.last_operation_key
            || receipt.policy != policy
        {
            return Err(reject(
                "SQLite launch policy snapshot, request and receipt disagree",
            ));
        }
    }
    Ok(())
}
