//! Preflight for the offline policy and logical Workdir grant conversion. Saved
//! requests and receipts are evidence, not mutations to execute in PostgreSQL.

use std::collections::BTreeMap;

use rusqlite::Connection;
use server_api::launch_policy::{
    WorkerLaunchPolicy, WorkerLaunchPolicyAction, WorkerLaunchPolicyMutation,
    WorkerLaunchPolicyObservation, WorkerLaunchPolicyReceipt, WorkerLaunchPolicyState,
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
                o.request_json,o.receipt_json,p.state,h.workspace_id
         FROM main.worker_launch_policy_history h
         LEFT JOIN main.worker_launch_policy_operations o USING (workspace_id,operation_key)
         LEFT JOIN main.worker_launch_policies p
           ON (p.workspace_id,p.policy_id,p.last_operation_key)=(h.workspace_id,h.policy_id,h.operation_key)",
    )?;
    let mut rows = statement.query([])?;
    let mut histories = BTreeMap::<_, PolicyHistory>::new();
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
        let head_state = row.get::<_, Option<String>>(6)?;
        if policy.policy_id != row.get::<_, String>(0)?
            || policy.last_operation_key != row.get::<_, String>(1)?
            || policy.authorization_key != row.get::<_, String>(2)?
            || head_state.as_deref().is_some_and(|head| head != state)
            || request.operation_key != policy.last_operation_key
            || request.policy_id != policy.policy_id
            || receipt.operation_key != policy.last_operation_key
            || receipt.policy != policy
        {
            return Err(reject(
                "SQLite launch policy snapshot, request and receipt disagree",
            ));
        }

        // Rename preserves its predecessor's identity; every other operation
        // issues its own. Do not infer an issuer from a rename's snapshot.
        let creates = matches!(request.action, WorkerLaunchPolicyAction::Create { .. });
        let renames = matches!(request.action, WorkerLaunchPolicyAction::Rename { .. });
        let issued;
        let authorization = if renames {
            request
                .expected
                .as_ref()
                .map(|e| e.authorization_key.as_str())
        } else {
            issued = format!("operation:{}", request.operation_key);
            Some(issued.as_str())
        };
        if creates != request.expected.is_none()
            || authorization != Some(policy.authorization_key.as_str())
        {
            return Err(reject(
                "SQLite launch policy operation has inconsistent authorization lineage",
            ));
        }

        let history = histories
            .entry((row.get::<_, String>(7)?, policy.policy_id))
            .or_default();
        if head_state.is_some() {
            history.head = Some(policy.last_operation_key.clone());
        }
        history.operations.insert(
            policy.last_operation_key,
            (policy.authorization_key, request.expected),
        );
    }
    for history in histories.into_values() {
        history.validate()?;
    }
    Ok(())
}

#[derive(Default)]
struct PolicyHistory {
    head: Option<String>,
    operations: BTreeMap<String, (String, Option<WorkerLaunchPolicyObservation>)>,
}

impl PolicyHistory {
    fn validate(mut self) -> Result<()> {
        let missing =
            || reject("SQLite launch policy has no matching predecessor history and receipt");
        let head = self.head.ok_or_else(missing)?;
        let (_, mut expected) = self.operations.remove(&head).ok_or_else(missing)?;
        // Validate both saved CAS keys within this Workspace and policy. Each
        // step consumes one checked history/receipt pair, so cycles fail instead
        // of looping, and a fork or detached history cannot be silently copied.
        while let Some(previous) = expected {
            let (authorization_key, next) = self
                .operations
                .remove(&previous.last_operation_key)
                .ok_or_else(missing)?;
            if authorization_key != previous.authorization_key {
                return Err(reject(
                    "SQLite launch policy expected authorization does not match predecessor",
                ));
            }
            expected = next;
        }
        if !self.operations.is_empty() {
            return Err(reject(
                "SQLite launch policy has history outside the head lineage",
            ));
        }
        Ok(())
    }
}
