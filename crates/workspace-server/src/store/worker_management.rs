//! Logical management owners are metadata on canonical directional grants, not another ACL.
//! Issuance identities remain immutable. Active projections resolve only a live current
//! singleton lease; explicit revocation and ordinary operation authorization still apply.
use super::*;
use worker::feature::contracts::{WorkerManagementConnection, WorkerManagementOwnerConnection};

pub(super) const MIGRATION_NAME: &str = "Worker management relation logical owners";

pub(super) const TABLE: &str = r#"
CREATE TABLE worker_control_grants (
    grant_id TEXT NOT NULL, workspace_id TEXT NOT NULL,
    controller_runtime_id TEXT NOT NULL, controller_worker_id TEXT NOT NULL,
    subject_runtime_id TEXT NOT NULL, subject_worker_id TEXT NOT NULL,
    relation TEXT NOT NULL, origin TEXT NOT NULL, permissions_json TEXT NOT NULL,
    operation_id TEXT NOT NULL, created_at TEXT NOT NULL, revoked_at TEXT,
    continuation_key TEXT, continuation_side TEXT, continuation_connection_json TEXT,
    PRIMARY KEY(workspace_id,grant_id),
    UNIQUE(workspace_id,controller_runtime_id,controller_worker_id,operation_id),
    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE,
    CHECK ((continuation_key IS NULL AND continuation_side IS NULL AND continuation_connection_json IS NULL)
        OR (continuation_key IS NOT NULL AND continuation_side IS NOT NULL AND continuation_side IN ('controller','recipient')
            AND continuation_connection_json IS NOT NULL AND json_valid(continuation_connection_json)))
);
CREATE INDEX worker_control_grants_controller ON worker_control_grants(
    workspace_id,controller_runtime_id,controller_worker_id,revoked_at);
CREATE INDEX worker_control_grants_subject ON worker_control_grants(
    workspace_id,subject_runtime_id,subject_worker_id,revoked_at);
CREATE INDEX worker_control_grants_continuation ON worker_control_grants(
    workspace_id,continuation_key,continuation_side,revoked_at);
CREATE TRIGGER worker_control_grant_live_endpoints BEFORE INSERT ON worker_control_grants
WHEN NOT EXISTS (SELECT 1 FROM worker_control_grants WHERE workspace_id=NEW.workspace_id
    AND controller_runtime_id=NEW.controller_runtime_id AND controller_worker_id=NEW.controller_worker_id
    AND operation_id=NEW.operation_id)
AND (NOT EXISTS (SELECT 1 FROM worker_registry WHERE workspace_id=NEW.workspace_id
    AND runtime_id=NEW.controller_runtime_id AND worker_id=NEW.controller_worker_id)
    OR NOT EXISTS (SELECT 1 FROM worker_registry WHERE workspace_id=NEW.workspace_id
    AND runtime_id=NEW.subject_runtime_id AND worker_id=NEW.subject_worker_id))
BEGIN SELECT RAISE(ABORT,'Worker control endpoints must exist'); END;
CREATE TRIGGER worker_control_grant_endpoint_changed
BEFORE UPDATE OF workspace_id,controller_runtime_id,controller_worker_id,subject_runtime_id,subject_worker_id ON worker_control_grants
WHEN (NEW.workspace_id<>OLD.workspace_id OR NEW.controller_runtime_id<>OLD.controller_runtime_id
    OR NEW.controller_worker_id<>OLD.controller_worker_id OR NEW.subject_runtime_id<>OLD.subject_runtime_id
    OR NEW.subject_worker_id<>OLD.subject_worker_id)
AND (NOT EXISTS (SELECT 1 FROM worker_registry WHERE workspace_id=NEW.workspace_id
    AND runtime_id=NEW.controller_runtime_id AND worker_id=NEW.controller_worker_id)
    OR NOT EXISTS (SELECT 1 FROM worker_registry WHERE workspace_id=NEW.workspace_id
    AND runtime_id=NEW.subject_runtime_id AND worker_id=NEW.subject_worker_id))
BEGIN SELECT RAISE(ABORT,'Worker control endpoints must exist'); END;
CREATE TRIGGER worker_control_grant_registry_identity_changed
BEFORE UPDATE OF workspace_id,runtime_id,worker_id ON worker_registry
WHEN (NEW.workspace_id<>OLD.workspace_id OR NEW.runtime_id<>OLD.runtime_id OR NEW.worker_id<>OLD.worker_id)
AND EXISTS (SELECT 1 FROM worker_control_grants WHERE workspace_id=OLD.workspace_id
    AND ((controller_runtime_id=OLD.runtime_id AND controller_worker_id=OLD.worker_id)
        OR (subject_runtime_id=OLD.runtime_id AND subject_worker_id=OLD.worker_id)))
BEGIN SELECT RAISE(ABORT,'Referenced Worker identity cannot change'); END;
CREATE TRIGGER worker_control_grant_endpoint_removed AFTER DELETE ON worker_registry
BEGIN
    DELETE FROM worker_control_grants WHERE workspace_id=OLD.workspace_id
    AND ((controller_runtime_id=OLD.runtime_id AND controller_worker_id=OLD.worker_id
            AND COALESCE(continuation_side,'')<>'controller')
        OR (subject_runtime_id=OLD.runtime_id AND subject_worker_id=OLD.worker_id
            AND COALESCE(continuation_side,'')<>'recipient'));
END;
"#;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if current_schema_version(conn)? != 143 || !conn.is_autocommit() {
        return Err(Error::Store(
            "Management continuity migration requires schema 143".into(),
        ));
    }
    let foreign_keys: bool = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
    let legacy_alter: bool = conn.query_row("PRAGMA legacy_alter_table", [], |r| r.get(0))?;
    conn.execute_batch("PRAGMA foreign_keys=OFF; PRAGMA legacy_alter_table=ON;")?;
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "DROP INDEX worker_control_grants_controller;
            DROP INDEX worker_control_grants_subject;
            ALTER TABLE worker_control_grants RENAME TO worker_control_grants_previous;",
        )?;
        tx.execute_batch(TABLE)?;
        // Migration copies issuance evidence, not a new grant or an inferred owner.
        tx.execute_batch(
            "DROP TRIGGER worker_control_grant_live_endpoints;
            INSERT INTO worker_control_grants
            SELECT *,NULL,NULL,NULL FROM worker_control_grants_previous;
            DROP TABLE worker_control_grants_previous;",
        )?;
        let trigger = TABLE
            .split("CREATE TRIGGER worker_control_grant_live_endpoints")
            .nth(1)
            .and_then(|s| {
                s.split("CREATE TRIGGER worker_control_grant_endpoint_changed")
                    .next()
            })
            .expect("trusted endpoint trigger");
        tx.execute_batch(&format!(
            "CREATE TRIGGER worker_control_grant_live_endpoints{trigger}"
        ))?;
        let violations: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
            [],
            |r| r.get(0),
        )?;
        if violations {
            return Err(Error::Store(
                "Management continuity foreign-key violation".into(),
            ));
        }
        tx.execute(
            "INSERT INTO __yoi_schema_migrations(version,name) VALUES(144,?1)",
            [MIGRATION_NAME],
        )?;
        tx.commit()?;
        Ok(())
    })();
    let restore = conn
        .execute_batch(&format!(
            "PRAGMA legacy_alter_table={}; PRAGMA foreign_keys={};",
            i32::from(legacy_alter),
            i32::from(foreign_keys)
        ))
        .map_err(Error::from);
    result.and(restore)
}

/// A projection for operation admission, never used to rewrite issuance history.
const ACTIVE: &str = r#"
SELECT g.workspace_id,g.grant_id,
    CASE WHEN g.continuation_side='controller' THEN o.runtime_id ELSE g.controller_runtime_id END AS controller_runtime_id,
    CASE WHEN g.continuation_side='controller' THEN o.worker_id ELSE g.controller_worker_id END AS controller_worker_id,
    CASE WHEN g.continuation_side='recipient' THEN o.runtime_id ELSE g.subject_runtime_id END AS subject_runtime_id,
    CASE WHEN g.continuation_side='recipient' THEN o.worker_id ELSE g.subject_worker_id END AS subject_worker_id,
    g.relation,g.origin,g.permissions_json,g.operation_id,g.created_at,g.revoked_at
FROM worker_control_grants g
LEFT JOIN worker_singleton_owners o ON o.workspace_id=g.workspace_id AND o.singleton_key=g.continuation_key
LEFT JOIN worker_create_reservations r ON r.workspace_id=o.workspace_id AND r.runtime_id=o.runtime_id
    AND r.worker_id=o.worker_id AND r.singleton_key=o.singleton_key AND r.singleton_generation=o.generation
LEFT JOIN worker_registry live ON live.workspace_id=o.workspace_id AND live.runtime_id=o.runtime_id AND live.worker_id=o.worker_id
WHERE g.revoked_at IS NULL AND (g.continuation_key IS NULL OR (r.state IN ('reserved','created') AND live.worker_id IS NOT NULL))
"#;

pub(super) fn active(
    conn: &Connection,
    workspace: &str,
    controller: &RuntimeWorkerRef,
    target: Option<&RuntimeWorkerRef>,
    limit: usize,
) -> Result<Vec<WorkerControlGrantRecord>> {
    let target_sql = if target.is_some() {
        " AND subject_runtime_id=?5 AND subject_worker_id=?6"
    } else {
        ""
    };
    let order = if target.is_some() {
        "created_at DESC,grant_id DESC"
    } else {
        "created_at ASC,grant_id ASC"
    };
    let sql = format!(
        "SELECT * FROM ({ACTIVE}) WHERE workspace_id=?1 AND controller_runtime_id=?2 AND controller_worker_id=?3{target_sql} ORDER BY {order} LIMIT ?4"
    );
    let mut statement = conn.prepare(&sql)?;
    let limit = i64::try_from(limit)
        .map_err(|_| Error::InvalidInput("Worker grant limit is too large".into()))?;
    let rows = if let Some(target) = target {
        statement.query_map(
            params![
                workspace,
                controller.runtime_id,
                controller.worker_id,
                limit,
                target.runtime_id,
                target.worker_id
            ],
            read_worker_control_grant_record,
        )?
    } else {
        statement.query_map(
            params![
                workspace,
                controller.runtime_id,
                controller.worker_id,
                limit
            ],
            read_worker_control_grant_record,
        )?
    };
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

impl SqliteWorkspaceStore {
    /// The owning Feature authorizes on this transaction's connection, so a denied
    /// or stale admission cannot commit an owner binding through a check/use gap.
    pub(crate) fn connect_worker_management(
        &self,
        workspace: &str,
        request: &WorkerManagementConnection,
        authorize: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<()> {
        self.with_conn_mut(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            authorize(&tx)?;
            bind(&tx, workspace, request)?;
            tx.commit()?;
            Ok(())
        })
    }
}

fn bind(conn: &Connection, workspace: &str, request: &WorkerManagementConnection) -> Result<()> {
    let lease = require_management_owner(
        conn,
        workspace,
        &WorkerManagementOwnerConnection {
            allocation_key: request.allocation_key.clone(),
            owner_key: request.owner_key.clone(),
            owner_generation: request.owner_generation,
            controller: request.controller.clone(),
        },
    )?;
    let grant = conn.query_row("SELECT workspace_id,grant_id,controller_runtime_id,controller_worker_id,subject_runtime_id,subject_worker_id,relation,origin,permissions_json,operation_id,created_at,revoked_at FROM worker_control_grants WHERE workspace_id=?1 AND grant_id=?2",params![workspace,request.spawn_grant_id],read_worker_control_grant_record)?;
    if grant.relation != "spawned" || grant.origin != "worker_spawn" || grant.revoked_at.is_some() {
        return Err(Error::WorkspacePermissionDenied(
            "Management continuation requires an unrevoked direct spawn relation".into(),
        ));
    }
    let origin_matches: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND singleton_key=?4)",params![workspace,grant.controller.runtime_id,grant.controller.worker_id,lease.key],|r|r.get(0))?;
    if !origin_matches {
        return Err(Error::WorkspacePermissionDenied(
            "Management spawn origin does not match the owner".into(),
        ));
    }
    use server_api::authorization::{CoreWorkerGrantParent, CoreWorkerGrantSource};
    let execution = crate::launch_policy::core_grant(
        conn,
        workspace,
        &grant.subject.runtime_id,
        &grant.subject.worker_id,
    )?
    .ok_or_else(|| {
        Error::WorkspacePermissionDenied("Management spawn execution provenance is missing".into())
    })?;
    let parent = match &execution.source {
        CoreWorkerGrantSource::Delegation { parent }
        | CoreWorkerGrantSource::LaunchPolicy { parent, .. } => parent,
        CoreWorkerGrantSource::Account { .. } => {
            return Err(Error::WorkspacePermissionDenied(
                "Account origin is not a direct Worker spawn".into(),
            ));
        }
    };
    let (runtime_id, worker_id) = match parent {
        CoreWorkerGrantParent::SubjectBody {
            runtime_id,
            worker_id,
            ..
        }
        | CoreWorkerGrantParent::LegacySubjectGrant {
            runtime_id,
            worker_id,
            ..
        }
        | CoreWorkerGrantParent::WorkerGrant {
            runtime_id,
            worker_id,
            ..
        } => (runtime_id, worker_id),
    };
    if runtime_id != &grant.controller.runtime_id || worker_id != &grant.controller.worker_id {
        return Err(Error::WorkspacePermissionDenied(
            "Management relation differs from saved direct spawn provenance".into(),
        ));
    }
    let job: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM backend_job_attempts WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3)",params![workspace,grant.subject.runtime_id,grant.subject.worker_id],|r|r.get(0))?;
    if job {
        return Err(Error::WorkspacePermissionDenied(
            "Jobs cannot acquire management continuity".into(),
        ));
    }
    let encoded = serde_json::to_string(request).map_err(|e| Error::Store(e.to_string()))?;
    let saved: Option<String> = conn.query_row("SELECT continuation_connection_json FROM worker_control_grants WHERE workspace_id=?1 AND grant_id=?2",params![workspace,grant.grant_id],|r|r.get(0))?;
    if let Some(saved) = saved {
        let original: WorkerManagementConnection =
            serde_json::from_str(&saved).map_err(|e| Error::Store(e.to_string()))?;
        if original.owner_key != request.owner_key
            || original.spawn_grant_id != request.spawn_grant_id
        {
            return Err(Error::RepositoryConflict(
                "Management connection already bound to different input".into(),
            ));
        }
    } else {
        conn.execute("UPDATE worker_control_grants SET continuation_key=?3,continuation_side='controller',continuation_connection_json=?4 WHERE workspace_id=?1 AND grant_id=?2",params![workspace,grant.grant_id,lease.key,encoded])?;
        // Reverse control remains notify-only, with its own revocation. No
        // missing/revoked reverse grant is minted or revived by connecting.
        conn.execute("UPDATE worker_control_grants SET continuation_key=?6,continuation_side='recipient',continuation_connection_json=?7 WHERE workspace_id=?1 AND controller_runtime_id=?2 AND controller_worker_id=?3 AND subject_runtime_id=?4 AND subject_worker_id=?5 AND relation='reply' AND origin='execution_grant' AND permissions_json='[\"notify\"]' AND revoked_at IS NULL AND continuation_key IS NULL",params![workspace,grant.subject.runtime_id,grant.subject.worker_id,grant.controller.runtime_id,grant.controller.worker_id,lease.key,encoded])?;
    }

    Ok(())
}

impl SqliteWorkspaceStore {
    pub(crate) fn management_owner_connection(
        &self,
        workspace: &str,
        key: &str,
    ) -> Result<Option<WorkerManagementOwnerConnection>> {
        self.with_conn(|conn| Ok(conn.query_row(
            "SELECT r.allocation_key,o.singleton_key,o.generation,o.runtime_id,o.worker_id FROM worker_singleton_owners o
             JOIN worker_create_reservations r ON r.workspace_id=o.workspace_id AND r.runtime_id=o.runtime_id AND r.worker_id=o.worker_id
                AND r.singleton_key=o.singleton_key AND r.singleton_generation=o.generation
             WHERE o.workspace_id=?1 AND o.singleton_key=?2 AND r.state IN ('reserved','created')",
            params![workspace,key], |r| Ok(WorkerManagementOwnerConnection {
                allocation_key:r.get(0)?,owner_key:r.get(1)?,owner_generation:r.get(2)?,
                controller:RuntimeWorkerRef::new(r.get::<_,String>(3)?,r.get::<_,String>(4)?)
            })).optional()?))
    }

    pub(crate) fn connect_worker_management_owner(
        &self,
        workspace: &str,
        owner: &WorkerManagementOwnerConnection,
        authorize_owner: impl FnOnce(&Connection) -> Result<()>,
        authorize: impl Fn(&Connection, &WorkerManagementConnection) -> Result<()>,
    ) -> Result<()> {
        self.with_conn_mut(|conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_management_owner(&tx,workspace,owner)?;
            authorize_owner(&tx)?;
            // No LIMIT: binding is atomic for all proven direct children, not a UI page.
            // Revoked relations remain untouched. No relation is inferred from names/history.
            let ids = {
                let mut stmt=tx.prepare("SELECT g.grant_id FROM worker_control_grants g
                    JOIN worker_create_reservations r ON r.workspace_id=g.workspace_id
                        AND r.runtime_id=g.controller_runtime_id AND r.worker_id=g.controller_worker_id
                    WHERE g.workspace_id=?1 AND r.singleton_key=?2 AND g.relation='spawned'
                        AND g.origin='worker_spawn' AND g.revoked_at IS NULL ORDER BY g.grant_id")?;
                stmt.query_map(params![workspace,owner.owner_key],|r| r.get::<_,String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for id in ids {
                let child: (String, String) = tx.query_row(
                    "SELECT subject_runtime_id,subject_worker_id FROM worker_control_grants WHERE workspace_id=?1 AND grant_id=?2",
                    params![workspace,id], |r| Ok((r.get(0)?,r.get(1)?)))?;
                if crate::launch_policy::core_grant(&tx, workspace, &child.0, &child.1)?.is_none() {
                    // Missing historical provenance is local non-adoption, not
                    // permission to infer a child or to abort a valid owner.
                    tracing::warn!(workspace_id=workspace, grant_id=id,
                        "Management history not adopted: missing core spawn provenance");
                    continue;
                }
                let request=WorkerManagementConnection { allocation_key:owner.allocation_key.clone(),
                    owner_key:owner.owner_key.clone(),owner_generation:owner.owner_generation,
                    controller:owner.controller.clone(),spawn_grant_id:id };
                authorize(&tx,&request)?;
                bind(&tx,workspace,&request)?;
            }
            tx.commit()?;
            Ok(())
        })
    }
}

fn require_management_owner(
    conn: &Connection,
    workspace: &str,
    owner: &WorkerManagementOwnerConnection,
) -> Result<WorkerSingletonLease> {
    let lease = WorkerSingletonLease {
        key: owner.owner_key.clone(),
        generation: owner.owner_generation,
        worker: owner.controller.clone(),
    };
    require_current_worker_singleton_lease(conn, workspace, &lease)?;
    let allocation_matches: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM worker_create_reservations WHERE workspace_id=?1 AND allocation_key=?2 AND runtime_id=?3 AND worker_id=?4 AND singleton_key=?5 AND singleton_generation=?6 AND state IN ('reserved','created'))",params![workspace,owner.allocation_key,lease.worker.runtime_id,lease.worker.worker_id,lease.key,lease.generation],|r|r.get(0))?;
    if !allocation_matches {
        return Err(Error::WorkspacePermissionDenied(
            "Management connection differs from its create allocation".into(),
        ));
    }

    Ok(lease)
}
