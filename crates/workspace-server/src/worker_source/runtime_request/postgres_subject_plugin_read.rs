//! Read-only Plugin inputs to Subject authority. Neither a saved execution plan
//! nor package metadata substitutes for current owner-adopted declarations.

use std::{path::Path, sync::LazyLock};

use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    subject_lifecycle::{LegacySubjectUse, require_unfenced_subject_use},
    unavailable,
};
use crate::{
    Error, Result,
    plugin_catalog::{
        ArtifactManifestCache, PluginCatalogError,
        permissions::{AdoptedPluginPermissionDeclarations, read_adopted_permission_declarations},
    },
    plugin_plan::{StoredPluginPlan, decode_stored_plugin_plan},
};

static MANIFEST_CACHE: LazyLock<ArtifactManifestCache> =
    LazyLock::new(ArtifactManifestCache::default);

/// Read the same config-selected live artifacts as SQLite, then verify the
/// bytes using the shared loader. Reconcile the returned projection into the
/// registry before evaluating permissions; a read/verification error denies
/// the current operation, rather than reusing an earlier projection.
pub(crate) async fn read_permission_declarations(
    tx: &impl tokio_postgres::GenericClient,
    artifact_root: &Path,
    workspace: &str,
) -> Result<AdoptedPluginPermissionDeclarations> {
    let rows = tx
        .query(
            "SELECT r.installation_id,r.artifact_digest,a.artifact_size
             FROM plugin_references r JOIN plugin_installations i USING(workspace_id,installation_id)
             JOIN plugin_artifacts a USING(workspace_id,installation_id,artifact_digest)
             WHERE r.workspace_id=$1 AND r.kind='config' AND r.owner='workspace-config'
             AND NOT i.uninstalled AND NOT a.revoked
             ORDER BY r.installation_id COLLATE \"C\",r.artifact_digest COLLATE \"C\"",
            &[&workspace],
        )
        .await
        .map_err(unavailable)?;
    let selected = rows
        .into_iter()
        .map(|row| {
            let size: i64 = row.try_get(2).map_err(unavailable)?;
            Ok((
                row.try_get::<_, String>(0).map_err(unavailable)?,
                row.try_get::<_, String>(1).map_err(unavailable)?,
                u64::try_from(size)
                    .map_err(|_| Error::PluginCatalog(PluginCatalogError::Invalid))?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let root = artifact_root.to_owned();
    let workspace = workspace.to_owned();
    tokio::task::spawn_blocking(move || {
        read_adopted_permission_declarations(&MANIFEST_CACHE, &root, &workspace, selected)
    })
    .await
    .map_err(|_| Error::PluginCatalog(PluginCatalogError::Unavailable))?
}

/// Read a plan by exact saved identity, without consulting live configuration.
/// Released plans remain readable; reading never restores or admits them.
pub(crate) async fn load_plugin_plan(
    tx: &Transaction<'_>,
    workspace: &str,
    plan_id: &str,
) -> Result<StoredPluginPlan> {
    read_plugin_plan(tx, workspace, plan_id, false).await
}

pub(super) async fn lock_plugin_plan(
    tx: &Transaction<'_>,
    workspace: &str,
    plan_id: &str,
) -> Result<StoredPluginPlan> {
    let plan = read_plugin_plan(tx, workspace, plan_id, true).await?;
    let execution = plan.plan.execution();
    let worker = RuntimeWorkerRef::new(&execution.runtime_id, &execution.worker_id);
    require_unfenced_subject_use(
        tx,
        workspace,
        LegacySubjectUse {
            subject: execution.principal_id.strip_prefix("subject:"),
            worker: Some(&worker),
            ..LegacySubjectUse::default()
        },
    )
    .await?;
    Ok(plan)
}

async fn read_plugin_plan(
    tx: &Transaction<'_>,
    workspace: &str,
    plan_id: &str,
    lock: bool,
) -> Result<StoredPluginPlan> {
    const READ: &str = "SELECT fingerprint,plan_json,pin_state FROM plugin_execution_plans WHERE workspace_id=$1 AND plan_id=$2";
    let row = tx
        .query_opt(
            &if lock {
                format!("{READ} FOR SHARE")
            } else {
                READ.into()
            },
            &[&workspace, &plan_id],
        )
        .await
        .map_err(unavailable)?;
    let row = row
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?)))
        .transpose()
        .map_err(unavailable)?;
    decode_stored_plugin_plan(workspace, plan_id, row)
}

/// `None` is no saved launch selection; `Some(None)` is a sealed empty
/// selection. A non-NULL selection with a missing plan is an error, not empty.
pub(crate) async fn load_worker_plugin_plan(
    tx: &Transaction<'_>,
    workspace: &str,
    runtime: &str,
    worker: &str,
) -> Result<Option<Option<StoredPluginPlan>>> {
    let row = tx
        .query_opt(
            "SELECT l.plan_id,p.plan_id IS NOT NULL,p.fingerprint,p.plan_json,p.pin_state
             FROM worker_plugin_launches l
             LEFT JOIN plugin_execution_plans p USING(workspace_id,plan_id)
             WHERE l.workspace_id=$1 AND l.runtime_id=$2 AND l.worker_id=$3",
            &[&workspace, &runtime, &worker],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let Some(plan_id) = row.try_get::<_, Option<String>>(0).map_err(unavailable)? else {
        return Ok(Some(None));
    };
    let fields = if row.try_get::<_, bool>(1).map_err(unavailable)? {
        Some((
            row.try_get(2).map_err(unavailable)?,
            row.try_get(3).map_err(unavailable)?,
            row.try_get(4).map_err(unavailable)?,
        ))
    } else {
        None
    };
    let plan = decode_stored_plugin_plan(workspace, &plan_id, fields)?;
    Ok(Some(Some(plan)))
}

#[cfg(test)]
mod tests {
    use tokio_postgres::config::Host;
    use uuid::Uuid;

    use super::*;
    use crate::{
        plugin_plan::{PlanPinState, WorkerPluginExecutionPlan},
        worker_source::runtime_request::{
            postgres::{
                PgSession,
                catalog::{CatalogEndpoint, OpenCatalog, PostgresCatalog},
            },
            postgres_tests::pg_fixture::PgFixture,
        },
    };

    #[tokio::test]
    #[ignore = "requires the pinned PostgreSQL 17 distribution; run via nix shell .#postgresql-test"]
    async fn reads_saved_nonempty_plugin_plan_without_live_catalog() {
        const PLAN_ID: &str = "pep-fixture";
        const FINGERPRINT: &str =
            "sha256:00ee15d79098f4afa137da5d4b0b9b78acde48a6157fdda0f3327d8c122bd889";
        let raw =
            include_str!("../../../../plugin-plan/src/fixtures/canonical-plan.json").trim_end();
        let plan: WorkerPluginExecutionPlan = serde_json::from_str(raw).unwrap();
        assert!(!plan.plugins().is_empty());
        let expected = StoredPluginPlan {
            plan_id: PLAN_ID.into(),
            fingerprint: FINGERPRINT.into(),
            pin_state: PlanPinState::Active,
            plan,
        };

        let pg = PgFixture::start().await;
        let config = pg.config();
        let [Host::Unix(socket_dir)] = config.get_hosts() else {
            panic!("fixture requires a private local socket");
        };
        let _catalog = PostgresCatalog::open(
            CatalogEndpoint {
                socket_dir,
                port: config.get_ports()[0],
                database: config.get_dbname().unwrap(),
                user: config.get_user().unwrap(),
                catalog_id: Uuid::from_u128(1),
            },
            OpenCatalog::InitializeEmpty,
        )
        .await
        .unwrap();
        let mut db = PgSession::connect(&config).await.unwrap();
        // Seed only the saved rows and their FK prerequisites in the private
        // fixture. No Plugin catalog, blob, admission, writer or ACK is needed.
        db.client
            .batch_execute(
                "SET search_path = yoi_catalog;
                 INSERT INTO accounts VALUES ('owner-account','user','owner','Owner','1','1');
                 INSERT INTO workspaces VALUES ('workspace','Workspace','active','1','1','owner-account');
                 INSERT INTO worker_create_reservations
                    (workspace_id,allocation_key,worker_id,runtime_id,create_fingerprint,state,created_at,updated_at)
                 VALUES
                    ('workspace','allocation','worker','runtime','create','created','1','1'),
                    ('workspace','empty-allocation','empty-worker','runtime','empty-create','created','1','1');",
            )
            .await
            .unwrap();
        db.client
            .execute(
                "INSERT INTO plugin_execution_plans
                    (workspace_id,plan_id,actor,operation_key,fingerprint,plan_json,pin_state)
                 VALUES ('workspace',$1,'server-plugin-launch','operation',$2,$3,'active')",
                &[&PLAN_ID, &FINGERPRINT, &raw],
            )
            .await
            .unwrap();
        db.client
            .execute(
                "INSERT INTO worker_plugin_launches (workspace_id,worker_id,runtime_id,plan_id)
                 VALUES ('workspace','worker','runtime',$1),
                        ('workspace','empty-worker','runtime',NULL)",
                &[&PLAN_ID],
            )
            .await
            .unwrap();

        let tx = db
            .client
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .unwrap();
        assert_eq!(
            load_plugin_plan(&tx, "workspace", PLAN_ID).await.unwrap(),
            expected,
        );
        assert_eq!(
            load_worker_plugin_plan(&tx, "workspace", "runtime", "worker")
                .await
                .unwrap(),
            Some(Some(expected)),
        );
        assert_eq!(
            load_worker_plugin_plan(&tx, "workspace", "runtime", "empty-worker")
                .await
                .unwrap(),
            Some(None),
        );
        assert_eq!(
            load_worker_plugin_plan(&tx, "workspace", "other-runtime", "worker")
                .await
                .unwrap(),
            None,
        );
        assert!(matches!(
            load_plugin_plan(&tx, "other-workspace", PLAN_ID).await,
            Err(Error::PluginCatalog(PluginCatalogError::NotFound)),
        ));
        tx.commit().await.unwrap();
    }
}
