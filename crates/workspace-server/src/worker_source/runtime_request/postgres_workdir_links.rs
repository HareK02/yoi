//! Transaction-local persistence for ordinary Workdir links and spawn reservations.
//! The caller owns the catalog transaction, authorization and Runtime effects;
//! roll back on error, and reconcile an unknown outcome instead of retrying a write.
//! When composing writes for several Workdirs in one transaction, acquire the
//! Worker lock and the full sorted Workdir union before the first write.

use std::collections::HashSet;

use tokio_postgres::{Row, Transaction, error::SqlState};
use workdir::{WorkdirAttachmentAlias, WorkdirSessionCapabilities as Capabilities};
use worker_runtime::{catalog::LogicalWorkdirAttachment, identity::RuntimeWorkerRef};

use super::{
    managed_workdirs::{lock_workdirs_on, lock_worker_workdirs_on},
    unavailable,
    workdir::{load_registry, lock_workdir, upsert_registry_on},
};
use crate::{
    Error, Result,
    store::{
        ExternalWorkdirGrantRecord, WorkdirRegistryRecord, WorkdirRegistrySource,
        WorkerWorkdirLinkRecord,
    },
    worker_source::VerifiedRuntimeRequestSource,
};

const ACTIVE_LINKS: &str = "SELECT workspace_id, runtime_id, worker_id, workdir_id, alias,
    capabilities, linked_at, unlinked_at, connection_id
    FROM worker_workdir_links WHERE workspace_id=$1 AND unlinked_at IS NULL";

// The v157 link encodings, not the wire representation of capabilities.
const CAPABILITY_ENCODINGS: &[(Capabilities, &str)] = &[
    (Capabilities::ALL, "all"),
    (Capabilities::READ_ONLY, "read_only"),
    (Capabilities::READ_WRITE, "read_write"),
    (Capabilities::COMMAND_ONLY, "command_only"),
    (
        Capabilities::READ_ONLY.union(Capabilities::COMMAND_ONLY),
        "read_command",
    ),
];

fn encode_capabilities(capabilities: Capabilities) -> Result<&'static str> {
    CAPABILITY_ENCODINGS
        .iter()
        .find_map(|(candidate, value)| (*candidate == capabilities).then_some(*value))
        .ok_or_else(|| {
            Error::InvalidInput(
                "Workdir attachment capabilities must be exactly all, read_only, read_write, command_only, or read_command"
                    .into(),
            )
        })
}

fn decode_capabilities(value: &str) -> Result<Capabilities> {
    CAPABILITY_ENCODINGS
        .iter()
        .find_map(|(candidate, encoded)| (*encoded == value).then_some(*candidate))
        .ok_or_else(|| Error::Store("invalid Worker Workdir link capabilities".into()))
}

fn decode_link(row: &Row) -> Result<WorkerWorkdirLinkRecord> {
    Ok(WorkerWorkdirLinkRecord {
        workspace_id: row.try_get("workspace_id").map_err(unavailable)?,
        worker: RuntimeWorkerRef::new(
            row.try_get::<_, String>("runtime_id")
                .map_err(unavailable)?,
            row.try_get::<_, String>("worker_id").map_err(unavailable)?,
        ),
        workdir_id: row.try_get("workdir_id").map_err(unavailable)?,
        alias: row.try_get("alias").map_err(unavailable)?,
        capabilities: decode_capabilities(row.try_get("capabilities").map_err(unavailable)?)?,
        linked_at: row.try_get("linked_at").map_err(unavailable)?,
        unlinked_at: row.try_get("unlinked_at").map_err(unavailable)?,
        connection_id: row.try_get("connection_id").map_err(unavailable)?,
    })
}

/// Inspection read; binding must check the current lifetime and use Host live-use guards.
pub(super) async fn list_worker_workdir_links_on(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Vec<WorkerWorkdirLinkRecord>> {
    let sql = format!(
        "{ACTIVE_LINKS} AND runtime_id=$2 AND worker_id=$3 ORDER BY linked_at COLLATE \"C\" DESC"
    );
    tx.query(&sql, &[&workspace, &worker.runtime_id, &worker.worker_id])
        .await
        .map_err(unavailable)?
        .iter()
        .map(decode_link)
        .collect()
}

/// Inspection read of the single active occupant, independent of Worker alias.
pub(super) async fn active_workdir_link_on(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<Option<WorkerWorkdirLinkRecord>> {
    let sql = format!("{ACTIVE_LINKS} AND workdir_id=$2");
    tx.query_opt(&sql, &[&workspace, &workdir])
        .await
        .map_err(unavailable)?
        .as_ref()
        .map(decode_link)
        .transpose()
}

async fn exists(tx: &Transaction<'_>, sql: &str, workspace: &str, workdir: &str) -> Result<bool> {
    tx.query_one(sql, &[&workspace, &workdir])
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)
}

async fn registered_source_kind(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<String> {
    let row = tx
        .query_opt(
            "SELECT source_kind FROM workdir_registry WHERE workspace_id=$1 AND workdir_id=$2",
            &[&workspace, &workdir],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| {
            Error::WorkdirAttachmentConflict(format!(
                "Workdir {workdir} is not registered in Workspace {workspace}"
            ))
        })?;
    row.try_get(0).map_err(unavailable)
}

async fn require_no_pending_removal(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<()> {
    if exists(
        tx,
        "SELECT EXISTS(SELECT 1 FROM workdir_removal_operations
         WHERE workspace_id=$1 AND workdir_id=$2 AND state='pending')",
        workspace,
        workdir,
    )
    .await?
    {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir {workdir} has a pending durable removal operation"
        )));
    }
    Ok(())
}

fn validate_new_link(record: &WorkerWorkdirLinkRecord, inactive_reason: &str) -> Result<()> {
    WorkdirAttachmentAlias::new(record.alias.clone()).map_err(|error| {
        Error::WorkdirAttachmentConflict(format!(
            "invalid Workdir attachment alias `{}`: {error}",
            record.alias
        ))
    })?;
    if record.unlinked_at.is_some() {
        return Err(Error::WorkdirAttachmentConflict(inactive_reason.into()));
    }
    Ok(())
}

fn new_lifetime_conflict() -> Error {
    Error::WorkdirAttachmentConflict("Worker or Workdir acquired another active attachment".into())
}

fn map_unique_conflict(error: tokio_postgres::Error, conflict: impl FnOnce() -> Error) -> Error {
    if error.code() == Some(&SqlState::UNIQUE_VIOLATION) {
        conflict()
    } else {
        unavailable(error)
    }
}

async fn write_new_lifetime(
    tx: &Transaction<'_>,
    record: &WorkerWorkdirLinkRecord,
    reuse_inactive_row: bool,
) -> Result<WorkerWorkdirLinkRecord> {
    let capabilities = encode_capabilities(record.capabilities)?;
    let connection_id = uuid::Uuid::now_v7().to_string();
    let changed = tx
        .execute(
            "INSERT INTO worker_workdir_links (
                workspace_id, runtime_id, worker_id, workdir_id, alias, capabilities,
                linked_at, unlinked_at, connection_id
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, $8)
             ON CONFLICT (workspace_id, runtime_id, worker_id, workdir_id, alias) DO UPDATE SET
                capabilities=excluded.capabilities, linked_at=excluded.linked_at,
                connection_id=excluded.connection_id, unlinked_at=NULL
             WHERE $9 AND worker_workdir_links.unlinked_at IS NOT NULL",
            &[
                &record.workspace_id,
                &record.worker.runtime_id,
                &record.worker.worker_id,
                &record.workdir_id,
                &record.alias,
                &capabilities,
                &record.linked_at,
                &connection_id,
                &reuse_inactive_row,
            ],
        )
        .await
        .map_err(|error| map_unique_conflict(error, new_lifetime_conflict))?;
    if changed != 1 {
        return Err(new_lifetime_conflict());
    }
    Ok(WorkerWorkdirLinkRecord {
        connection_id,
        ..record.clone()
    })
}

pub(super) async fn attach_worker_workdir_on(
    tx: &Transaction<'_>,
    record: &WorkerWorkdirLinkRecord,
) -> Result<WorkerWorkdirLinkRecord> {
    validate_new_link(record, "a new attachment cannot already be unlinked")?;
    let workspace = record.workspace_id.as_str();
    let workdir = record.workdir_id.as_str();
    let active = lock_worker_workdirs_on(tx, workspace, &record.worker, &[workdir]).await?;
    // Only external registrations require checking their current grant state.
    // The catalog foreign key binds this lookup to the registered Workdir.
    let source_kind = registered_source_kind(tx, workspace, workdir).await?;
    if source_kind == "external_grant"
        && exists(
            tx,
            "SELECT EXISTS(SELECT 1 FROM external_workdir_grants
             WHERE workspace_id=$1 AND workdir_id=$2 AND status IN ('revoked','expired'))",
            workspace,
            workdir,
        )
        .await?
    {
        return Err(Error::WorkdirAttachmentConflict(
            "External Workdir grant is terminal".into(),
        ));
    }
    if exists(
        tx,
        "SELECT EXISTS(SELECT 1 FROM worker_workdir_attachment_reservations
         WHERE workspace_id=$1 AND workdir_id=$2)",
        workspace,
        workdir,
    )
    .await?
    {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir {workdir} has a pending attachment reservation"
        )));
    }
    if let Some(mut prior) = active_workdir_link_on(tx, workspace, workdir).await? {
        if prior.worker != record.worker {
            return Err(Error::WorkdirOccupied {
                workdir_id: record.workdir_id.clone(),
                runtime_id: prior.worker.runtime_id,
                worker_id: prior.worker.worker_id,
            });
        }
        // The same occupant keeps its original alias, timestamp and connection
        // ID even when the request names another alias. Never widen capabilities.
        let capabilities = prior.capabilities.intersection(record.capabilities);
        if capabilities != prior.capabilities {
            let changed = tx
                .execute(
                    "UPDATE worker_workdir_links SET capabilities=$7
                     WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND workdir_id=$4
                       AND alias=$5 AND connection_id=$6 AND unlinked_at IS NULL",
                    &[
                        &workspace,
                        &record.worker.runtime_id,
                        &record.worker.worker_id,
                        &workdir,
                        &prior.alias,
                        &prior.connection_id,
                        &encode_capabilities(capabilities)?,
                    ],
                )
                .await
                .map_err(unavailable)?;
            if changed != 1 {
                return Err(new_lifetime_conflict());
            }
            prior.capabilities = capabilities;
        }
        return Ok(prior);
    }
    if let Some(prior) = active.iter().find(|link| link.alias == record.alias) {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Worker {}:{} attachment alias `{}` is already bound to Workdir {}",
            record.worker.runtime_id, record.worker.worker_id, record.alias, prior.workdir_id
        )));
    }
    require_no_pending_removal(tx, workspace, workdir).await?;
    write_new_lifetime(tx, record, true).await
}

pub(super) async fn detach_worker_workdir_connection_on(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
    alias: &str,
    expected_connection_id: &str,
    unlinked_at: &str,
) -> Result<WorkerWorkdirLinkRecord> {
    let conflict = || {
        Error::WorkdirAttachmentConflict(format!(
            "Workdir attachment `{alias}` connection changed during detach"
        ))
    };
    let active = lock_worker_workdirs_on(tx, workspace, worker, &[])
        .await?
        .into_iter()
        .find(|link| link.alias == alias && link.connection_id == expected_connection_id)
        .ok_or_else(conflict)?;
    let changed = tx
        .execute(
            "UPDATE worker_workdir_links SET unlinked_at=$7
             WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND workdir_id=$4
               AND alias=$5 AND connection_id=$6 AND unlinked_at IS NULL",
            &[
                &workspace,
                &worker.runtime_id,
                &worker.worker_id,
                &active.workdir_id,
                &alias,
                &expected_connection_id,
                &unlinked_at,
            ],
        )
        .await
        .map_err(unavailable)?;
    if changed != 1 {
        return Err(conflict());
    }
    Ok(WorkerWorkdirLinkRecord {
        unlinked_at: Some(unlinked_at.into()),
        ..active
    })
}

/// Compensation for an ordinary detach, not a way to acquire a new lifetime.
pub(super) async fn restore_worker_workdir_connection_on(
    tx: &Transaction<'_>,
    record: &WorkerWorkdirLinkRecord,
) -> Result<()> {
    lock_worker_workdirs_on(
        tx,
        &record.workspace_id,
        &record.worker,
        &[record.workdir_id.as_str()],
    )
    .await?;
    let changed = tx
        .execute(
            "UPDATE worker_workdir_links SET unlinked_at=NULL
             WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND workdir_id=$4
               AND alias=$5 AND connection_id=$6 AND unlinked_at IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM worker_workdir_attachment_reservations
                                WHERE workspace_id=$1 AND workdir_id=$4)",
            &[
                &record.workspace_id,
                &record.worker.runtime_id,
                &record.worker.worker_id,
                &record.workdir_id,
                &record.alias,
                &record.connection_id,
            ],
        )
        .await
        .map_err(|error| {
            map_unique_conflict(error, || {
                Error::WorkdirAttachmentConflict(
                    "Workdir acquired another active attachment during compensation".into(),
                )
            })
        })?;
    if changed != 1 {
        return Err(Error::WorkdirAttachmentConflict(
            "Workdir attachment connection changed during compensation".into(),
        ));
    }
    Ok(())
}

pub(super) async fn reserve_worker_workdir_attachment_on(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
    reservation_id: &str,
    reserved_at: &str,
) -> Result<()> {
    lock_workdir(tx, workspace, workdir).await?;
    registered_source_kind(tx, workspace, workdir).await?;
    require_no_pending_removal(tx, workspace, workdir).await?;
    if exists(
        tx,
        "SELECT EXISTS(SELECT 1 FROM worker_workdir_links
         WHERE workspace_id=$1 AND workdir_id=$2 AND unlinked_at IS NULL)",
        workspace,
        workdir,
    )
    .await?
    {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir {workdir} already has an active attachment"
        )));
    }
    // Either the Workdir or the Workspace-scoped reservation ID can conflict.
    let inserted = tx
        .execute(
            "INSERT INTO worker_workdir_attachment_reservations
                (workspace_id, workdir_id, reservation_id, reserved_at)
             VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
            &[&workspace, &workdir, &reservation_id, &reserved_at],
        )
        .await
        .map_err(unavailable)?;
    if inserted != 1 {
        return Err(Error::WorkdirAttachmentConflict(format!(
            "Workdir {workdir} already has a pending attachment reservation"
        )));
    }
    Ok(())
}

async fn owns_reservation(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
    reservation_id: &str,
) -> Result<bool> {
    tx.query_one(
        "SELECT EXISTS(SELECT 1 FROM worker_workdir_attachment_reservations
         WHERE workspace_id=$1 AND workdir_id=$2 AND reservation_id=$3)",
        &[&workspace, &workdir, &reservation_id],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

async fn delete_reservation(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
    reservation_id: &str,
) -> Result<()> {
    let deleted = tx
        .execute(
            "DELETE FROM worker_workdir_attachment_reservations
             WHERE workspace_id=$1 AND workdir_id=$2 AND reservation_id=$3",
            &[&workspace, &workdir, &reservation_id],
        )
        .await
        .map_err(unavailable)?;
    if deleted != 1 {
        return Err(reservation_changed(workdir));
    }
    Ok(())
}

fn reservation_changed(workdir: &str) -> Error {
    Error::WorkdirAttachmentConflict(format!(
        "Workdir {workdir} attachment reservation is missing or owned by another spawn"
    ))
}

/// Finalize only the exact reservation, consuming it atomically with the link.
pub(super) async fn finalize_reserved_worker_workdir_attachment_on(
    tx: &Transaction<'_>,
    record: &WorkerWorkdirLinkRecord,
    reservation_id: &str,
) -> Result<WorkerWorkdirLinkRecord> {
    validate_new_link(
        record,
        "reserved attachment finalization requires an active attachment",
    )?;
    let workspace = record.workspace_id.as_str();
    let workdir = record.workdir_id.as_str();
    lock_worker_workdirs_on(tx, workspace, &record.worker, &[workdir]).await?;
    if !owns_reservation(tx, workspace, workdir, reservation_id).await? {
        return Err(reservation_changed(workdir));
    }
    let link = write_new_lifetime(tx, record, true).await?;
    delete_reservation(tx, workspace, workdir, reservation_id).await?;
    Ok(link)
}

/// Stale or non-owner release is a no-op.
pub(super) async fn release_worker_workdir_attachment_reservation_on(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
    reservation_id: &str,
) -> Result<()> {
    lock_workdir(tx, workspace, workdir).await?;
    if !owns_reservation(tx, workspace, workdir, reservation_id).await? {
        return Ok(());
    }
    delete_reservation(tx, workspace, workdir, reservation_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_capabilities_use_the_v157_values() {
        for &(capabilities, encoded) in CAPABILITY_ENCODINGS {
            assert_eq!(encode_capabilities(capabilities).unwrap(), encoded);
            assert_eq!(decode_capabilities(encoded).unwrap(), capabilities);
        }
        let empty = Capabilities::READ_ONLY.intersection(Capabilities::COMMAND_ONLY);
        assert!(matches!(
            encode_capabilities(empty),
            Err(Error::InvalidInput(_))
        ));
        assert!(decode_capabilities("none").is_err());
    }
}

impl super::catalog::PostgresCatalog {
    pub(crate) async fn current_worker_workdir_links_page(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        limit: u32,
        offset: u32,
        connection_id: Option<&str>,
    ) -> Result<(Vec<WorkerWorkdirLinkRecord>, String)> {
        use crate::store::{WorkdirConnectionDigest, validate_workdir_connection_page};
        use futures::TryStreamExt as _;
        use tokio_postgres::types::ToSql;
        validate_workdir_connection_page(limit, connection_id)?;
        self.pool()
            .transact(async |tx| {
                super::worker_ticket::current_catalog_worker_allocation(tx, workspace, source)
                    .await?;
                let worker = RuntimeWorkerRef::new(
                    &source.runtime_id,
                    source.worker_id.as_deref().ok_or_else(|| {
                        Error::WorkspacePermissionDenied("current Worker required".into())
                    })?,
                );
                let mut digest = WorkdirConnectionDigest::new(workspace, &worker)?;
                // One statement fixes the digest and page to the same snapshot.
                let sql = format!(
                    "{ACTIVE_LINKS} AND runtime_id=$2 AND worker_id=$3 ORDER BY alias COLLATE \"C\""
                );
                let parameters: [&(dyn ToSql + Sync); 3] =
                    [&workspace, &worker.runtime_id, &worker.worker_id];
                let rows = tx.query_raw(&sql, parameters).await.map_err(unavailable)?;
                futures::pin_mut!(rows);
                let mut links = Vec::new();
                let mut offset = offset;
                while let Some(row) = rows.try_next().await.map_err(unavailable)? {
                    let link = decode_link(&row)?;
                    digest.add(
                        &link.alias,
                        &link.connection_id,
                        &link.workdir_id,
                        link.capabilities,
                    )?;
                    if connection_id.is_none_or(|expected| expected == link.connection_id) {
                        if offset > 0 {
                            offset -= 1;
                        } else if links.len() < limit as usize {
                            links.push(link);
                        }
                    }
                }
                Ok((links, digest.finish()))
            })
            .await
    }
}

/// The verified binding, current Workspace and Worker allocation must all still
/// match at the saved stage. This is self authority, not an account grant.
async fn require_current_workdir_worker(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &VerifiedRuntimeRequestSource,
    worker: &RuntimeWorkerRef,
) -> Result<()> {
    if source.runtime_id != worker.runtime_id
        || source.worker_id.as_deref() != Some(worker.worker_id.as_str())
    {
        return Err(Error::WorkspacePermissionDenied(
            "current Worker required".into(),
        ));
    }
    super::worker_lifecycle::lock_worker_authority(tx, workspace, &worker.worker_id).await?;
    super::worker_ticket::current_catalog_worker_allocation(tx, workspace, source).await?;
    Ok(())
}

// SQLite attachment preflight and session-open search the newest 10,000
// eligible registrations. Hold the requested Workdir lock across the membership
// test and exact read. As in SQLite, terminal grants do not count toward the
// bound. Nonterminal registration is not authority to use a provider.
async fn load_bounded_attachment_registry_on(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<Option<WorkdirRegistryRecord>> {
    if !exists(
        tx,
        "SELECT EXISTS (SELECT 1 FROM (
            SELECT r.workdir_id FROM workdir_registry r
            WHERE r.workspace_id=$1 AND (r.source_kind <> 'external_grant' OR EXISTS (
                SELECT 1 FROM external_workdir_grants g
                WHERE (g.workspace_id,g.workdir_id,g.grant_id) =
                      (r.workspace_id,r.workdir_id,r.external_grant_id)
                  AND g.status NOT IN ('revoked','expired')
            ))
            ORDER BY r.updated_at COLLATE \"C\" DESC, r.workdir_id COLLATE \"C\"
            LIMIT 10000
         ) AS bounded WHERE workdir_id=$2)",
        workspace,
        workdir,
    )
    .await?
    {
        return Ok(None);
    }
    load_registry(tx, workspace, workdir).await
}

async fn require_link_registry_on(
    tx: &Transaction<'_>,
    link: &WorkerWorkdirLinkRecord,
) -> Result<WorkdirRegistryRecord> {
    load_registry(tx, &link.workspace_id, &link.workdir_id)
        .await?
        .ok_or_else(|| {
            Error::RegistryInconsistency(format!(
                "Worker attachment references unknown Workdir {}",
                link.workdir_id
            ))
        })
}

fn external_binding_unavailable() -> Error {
    Error::RuntimeOperationFailed {
        runtime_id: "external-workdir-provider".into(),
        code: "external_workdir_unavailable".into(),
        message: "External Workdir grant is unavailable or its connection changed".into(),
    }
}

// Take membership authority before Workdir/grant locks. The provider registry
// check is deliberately outside this transaction; it is not proof of DB authority.
pub(super) async fn require_external_creator_on(
    tx: &Transaction<'_>,
    workspace: &str,
    expected: Option<&ExternalWorkdirGrantRecord>,
) -> Result<()> {
    if let Some(grant) = expected
        && (grant.workspace_id != workspace
            || !super::membership::workspace_access_in_transaction(
                tx,
                workspace,
                &grant.created_by,
            )
            .await?)
    {
        return Err(external_binding_unavailable());
    }
    Ok(())
}

pub(super) async fn require_live_external_binding_on(
    tx: &Transaction<'_>,
    record: &WorkdirRegistryRecord,
    grant_id: &str,
    expected: &ExternalWorkdirGrantRecord,
) -> Result<()> {
    if record.materialization_status != "present"
        || expected.workspace_id != record.workspace_id
        || expected.workdir_id != record.workdir_id
        || expected.grant_id != grant_id
    {
        return Err(external_binding_unavailable());
    }
    let generation =
        i64::try_from(expected.generation).map_err(|_| external_binding_unavailable())?;
    if tx.query_opt(
        "SELECT 1 FROM external_workdir_grants
         WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3 AND provider_instance_id=$4
           AND generation=$5 AND permissions=$6 AND created_by=$7 AND status='online'
           AND expires_at IS NOT DISTINCT FROM $8 AND reconnect_deadline_at IS NOT DISTINCT FROM $9
           AND (expires_at IS NULL OR expires_at::timestamptz > clock_timestamp())
           AND (reconnect_deadline_at IS NULL OR reconnect_deadline_at::timestamptz > clock_timestamp())
         FOR SHARE",
        &[&record.workspace_id, &grant_id, &record.workdir_id, &expected.provider_instance_id,
          &generation, &expected.permissions, &expected.created_by, &expected.expires_at,
          &expected.reconnect_deadline_at],
    ).await.map_err(unavailable)?.is_none() {
        return Err(external_binding_unavailable());
    }
    Ok(())
}

async fn require_self_binding_source_on(
    tx: &Transaction<'_>,
    record: &WorkdirRegistryRecord,
    expected_source: &WorkdirRegistrySource,
    expected_grant: Option<&ExternalWorkdirGrantRecord>,
) -> Result<()> {
    if &record.source != expected_source {
        return Err(Error::WorkdirAttachmentConflict(
            "Workdir registration source changed during attachment preparation".into(),
        ));
    }
    match (&record.source, expected_grant) {
        (WorkdirRegistrySource::Repository { .. }, None) => Ok(()),
        (WorkdirRegistrySource::ExternalGrant { grant_id }, Some(expected)) => {
            require_live_external_binding_on(tx, record, grant_id, expected).await
        }
        (WorkdirRegistrySource::WorkspaceConfig { .. }, _) => Err(
            Error::WorkspacePermissionDenied("Logical config has no filesystem session".into()),
        ),
        _ => Err(external_binding_unavailable()),
    }
}

async fn require_self_attach_source_on(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
    expected_source: &WorkdirRegistrySource,
    expected_grant: Option<&ExternalWorkdirGrantRecord>,
) -> Result<()> {
    let record = load_bounded_attachment_registry_on(tx, workspace, workdir)
        .await?
        .ok_or_else(|| {
            Error::WorkdirAttachmentConflict(
                "Workdir registration changed during attachment preparation".into(),
            )
        })?;
    require_self_binding_source_on(tx, &record, expected_source, expected_grant).await?;
    if expected_grant.is_some() {
        require_no_pending_removal(tx, workspace, workdir).await?;
    }
    Ok(())
}

impl super::catalog::PostgresCatalog {
    /// Attachment preflight input only: keep materialization and provider
    /// validation with the caller and recheck authority at the saved stage.
    pub(crate) async fn lookup_self_workdir_attach_registry(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
        workdir: &str,
    ) -> Result<Option<WorkdirRegistryRecord>> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                lock_workdir(tx, workspace, workdir).await?;
                load_bounded_attachment_registry_on(tx, workspace, workdir).await
            })
            .await
    }

    /// Inspection only, including the same filesystem-vs-logical-config
    /// distinction as SQLite. Session-open independently requires admission.
    pub(crate) async fn list_self_active_filesystem_workdir_links(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<WorkerWorkdirLinkRecord>> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                let sql = format!(
                    "{ACTIVE_LINKS} AND runtime_id=$2 AND worker_id=$3
                     AND NOT EXISTS (SELECT 1 FROM workdir_registry r
                         WHERE r.workspace_id=worker_workdir_links.workspace_id
                           AND r.workdir_id=worker_workdir_links.workdir_id
                           AND r.source_kind='workspace_config')
                     ORDER BY linked_at COLLATE \"C\" DESC"
                );
                tx.query(&sql, &[&workspace, &worker.runtime_id, &worker.worker_id])
                    .await
                    .map_err(unavailable)?
                    .iter()
                    .map(decode_link)
                    .collect()
            })
            .await
    }

    /// Re-read the exact lifetime and current capability ceiling. The Host must
    /// retain its live-use guard through opening the session, outside this tx.
    pub(crate) async fn prepare_self_workdir_session(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
        expected: &WorkerWorkdirLinkRecord,
        expected_source: &WorkdirRegistrySource,
        expected_grant: Option<&ExternalWorkdirGrantRecord>,
    ) -> Result<(WorkdirRegistryRecord, Capabilities)> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                require_external_creator_on(tx, workspace, expected_grant).await?;
                let changed = || {
                    Error::WorkdirAttachmentConflict(format!(
                        "Workdir attachment `{}` connection changed during session open",
                        expected.alias
                    ))
                };
                if expected.workspace_id != workspace
                    || expected.worker != *worker
                    || expected.unlinked_at.is_some()
                {
                    return Err(changed());
                }
                lock_worker_workdirs_on(tx, workspace, worker, &[expected.workdir_id.as_str()])
                    .await?;
                let active = active_workdir_link_on(tx, workspace, &expected.workdir_id)
                    .await?
                    .filter(|link| {
                        link.worker == *worker
                            && link.alias == expected.alias
                            && link.connection_id == expected.connection_id
                    })
                    .ok_or_else(changed)?;
                let record = load_bounded_attachment_registry_on(tx, workspace, &active.workdir_id)
                    .await?
                    .ok_or_else(|| Error::RuntimeOperationFailed {
                        runtime_id: worker.runtime_id.clone(),
                        code: "working_directory_not_found".into(),
                        message: format!(
                            "attached Workdir {} is not registered in this Workspace",
                            active.workdir_id
                        ),
                    })?;
                require_self_binding_source_on(tx, &record, expected_source, expected_grant)
                    .await?;
                if expected_grant.is_some() {
                    require_no_pending_removal(tx, workspace, &active.workdir_id).await?;
                }
                Ok((record, active.capabilities))
            })
            .await
    }

    /// Prepare a whole-set Runtime replacement from current active lifetimes.
    /// Keep the Worker lifecycle lock even for an empty set or an excluded Workdir.
    pub(crate) async fn prepare_self_runtime_workdir_attachments(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
        expected_grant: Option<&ExternalWorkdirGrantRecord>,
        external_capabilities: fn(&str) -> Result<Capabilities>,
    ) -> Result<Vec<LogicalWorkdirAttachment>> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                if let Some(expected) = expected_grant
                    && active_workdir_link_on(tx, workspace, &expected.workdir_id)
                        .await?
                        .is_some_and(|link| link.worker == *worker)
                {
                    require_external_creator_on(tx, workspace, Some(expected)).await?;
                }
                let active = lock_worker_workdirs_on(tx, workspace, worker, &[]).await?;
                let mut attachments = Vec::new();
                for link in active {
                    let record = require_link_registry_on(tx, &link).await?;
                    let capabilities = match &record.source {
                        WorkdirRegistrySource::Repository { .. } => link.capabilities,
                        WorkdirRegistrySource::WorkspaceConfig { .. } => continue,
                        WorkdirRegistrySource::ExternalGrant { grant_id } => {
                            let expected =
                                expected_grant.filter(|g| g.workdir_id == link.workdir_id);
                            if let Some(expected) = expected {
                                require_live_external_binding_on(tx, &record, grant_id, expected)
                                    .await?;
                                link.capabilities
                                    .intersection(external_capabilities(&expected.permissions)?)
                            } else {
                                // Whole-set projection includes retained offline links, but
                                // never grants access: all dispatch uses exact live admission.
                                let row = tx
                                    .query_opt(
                                        "SELECT permissions FROM external_workdir_grants
                                     WHERE workspace_id=$1 AND grant_id=$2 AND workdir_id=$3
                                       AND status NOT IN ('revoked','expired') FOR SHARE",
                                        &[&workspace, grant_id, &link.workdir_id],
                                    )
                                    .await
                                    .map_err(unavailable)?;
                                let Some(row) = row else {
                                    continue;
                                };
                                link.capabilities.intersection(external_capabilities(
                                    row.try_get(0).map_err(unavailable)?,
                                )?)
                            }
                        }
                    };
                    attachments.push(LogicalWorkdirAttachment {
                        alias: WorkdirAttachmentAlias::new(link.alias)
                            .map_err(|error| Error::InvalidInput(error.to_string()))?,
                        working_directory_id: link.workdir_id,
                        capabilities,
                    });
                }
                Ok(attachments)
            })
            .await
    }
}

async fn worker_workdir_link_history_exists_on(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<bool> {
    tx.query_one(
        "SELECT EXISTS(SELECT 1 FROM worker_workdir_links
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3)",
        &[&workspace, &worker.runtime_id, &worker.worker_id],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

async fn workdir_observation_blocked_on(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<bool> {
    exists(
        tx,
        "SELECT EXISTS (
            SELECT 1 FROM worker_workdir_links WHERE workspace_id=$1 AND workdir_id=$2
            UNION ALL SELECT 1 FROM worker_workdir_attachment_reservations
             WHERE workspace_id=$1 AND workdir_id=$2
            UNION ALL SELECT 1 FROM workdir_removal_operations
             WHERE workspace_id=$1 AND workdir_id=$2 AND (state='pending' OR disposition='removed'))",
        workspace,
        workdir,
    )
    .await
}

fn use_observed_workdir_attributes(
    retained: &WorkdirRegistryRecord,
    observed: &WorkdirRegistryRecord,
) -> bool {
    retained.observed_at_epoch_seconds.is_none()
        || observed.observed_at_epoch_seconds > retained.observed_at_epoch_seconds
}

impl super::catalog::PostgresCatalog {
    /// This read only decides whether to inspect Runtime. The import checks
    /// history again under the Worker lifecycle lock before writing anything.
    pub(crate) async fn self_workdir_link_history_exists(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                worker_workdir_link_history_exists_on(tx, workspace, worker).await
            })
            .await
    }

    /// Save a trusted live observation for an already registered Worker, never
    /// recreate a detached lifetime. The Host converts the exact Worker's live
    /// summary to repository records before calling; this method performs no I/O
    /// to Runtime. A true result means new links were saved for projection.
    pub(crate) async fn import_self_workdir_observation(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
        observed: &[(WorkdirRegistryRecord, WorkdirAttachmentAlias)],
    ) -> Result<bool> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                if observed.is_empty()
                    || worker_workdir_link_history_exists_on(tx, workspace, worker).await?
                {
                    return Ok(false);
                }
                for (record, _) in observed {
                    if record.workspace_id != workspace
                        || !matches!(&record.source, WorkdirRegistrySource::Repository { runtime_id, .. }
                            if runtime_id == &worker.runtime_id)
                    {
                        return Err(Error::InvalidInput(
                            "Worker observation must be a repository Workdir of that Runtime in this Workspace".into(),
                        ));
                    }
                }
                let mut touched = observed
                    .iter()
                    .map(|(record, _)| record.workdir_id.as_str())
                    .collect::<Vec<_>>();
                lock_workdirs_on(tx, workspace, &mut touched).await?;

                let mut workdirs = HashSet::new();
                let mut aliases = HashSet::new();
                let mut eligible = Vec::new();
                for (record, alias) in observed {
                    let id = record.workdir_id.as_str();
                    if workdirs.contains(id) || aliases.contains(alias.as_str())
                        || workdir_observation_blocked_on(tx, workspace, id).await?
                    {
                        continue;
                    }
                    let current = load_registry(tx, workspace, id).await?;
                    if current.as_ref().is_some_and(|saved| saved.source != record.source) {
                        continue;
                    }
                    let update = current.as_ref().is_none_or(|saved| {
                        use_observed_workdir_attributes(saved, record)
                    });
                    workdirs.insert(id);
                    aliases.insert(alias.as_str());
                    eligible.push((record, alias, update));
                }
                if eligible.is_empty() {
                    return Ok(false);
                }
                // Registration belongs to the existing Worker lifecycle. A
                // reservation alone does not support the link table's Worker FK.
                if tx.query_opt(
                    "SELECT 1 FROM worker_registry WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3",
                    &[&workspace, &worker.runtime_id, &worker.worker_id],
                ).await.map_err(unavailable)?.is_none() {
                    return Err(Error::RegistryInconsistency(
                        "Worker must be registered before importing Workdir observations".into(),
                    ));
                }
                for (record, alias, update) in eligible {
                    if update {
                        upsert_registry_on(tx, record).await?;
                    }
                    write_new_lifetime(tx, &WorkerWorkdirLinkRecord {
                        workspace_id: workspace.to_owned(),
                        worker: worker.clone(),
                        workdir_id: record.workdir_id.clone(),
                        alias: alias.as_str().to_owned(),
                        // Runtime's legacy summary imports a default repository
                        // link, not a capability update to a saved lifetime.
                        capabilities: Capabilities::ALL,
                        linked_at: record.updated_at.clone(),
                        unlinked_at: None,
                        connection_id: String::new(),
                    }, false).await?;
                }
                Ok(true)
            })
            .await
    }

    /// Workdir-side inputs for a Worker projection rebuild. This is an
    /// inspection, not binding authority or publication of a new projection.
    pub(crate) async fn self_workdir_projection_inputs(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
    ) -> Result<Vec<(WorkerWorkdirLinkRecord, WorkdirRegistryRecord)>> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                let links = list_worker_workdir_links_on(tx, workspace, worker).await?;
                let mut touched = links
                    .iter()
                    .map(|link| link.workdir_id.as_str())
                    .collect::<Vec<_>>();
                lock_workdirs_on(tx, workspace, &mut touched).await?;
                let mut inputs = Vec::with_capacity(links.len());
                for link in links {
                    let registry = require_link_registry_on(tx, &link).await?;
                    inputs.push((link, registry));
                }
                Ok(inputs)
            })
            .await
    }

    pub(crate) async fn inspect_self_workdir_attach(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
        alias: &str,
        workdir: &str,
        requested: Capabilities,
        expected_source: &WorkdirRegistrySource,
        expected_grant: Option<&ExternalWorkdirGrantRecord>,
    ) -> Result<Option<(WorkerWorkdirLinkRecord, Capabilities)>> {
        use crate::server::attachment_workflow::{reattach_capabilities, require_available_alias};
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                require_external_creator_on(tx, workspace, expected_grant).await?;
                let active = list_worker_workdir_links_on(tx, workspace, worker).await?;
                let mut touched = active
                    .iter()
                    .map(|link| link.workdir_id.as_str())
                    .collect::<Vec<_>>();
                touched.push(workdir);
                lock_workdirs_on(tx, workspace, &mut touched).await?;
                require_self_attach_source_on(
                    tx,
                    workspace,
                    workdir,
                    expected_source,
                    expected_grant,
                )
                .await?;
                if let Some(existing) = active_workdir_link_on(tx, workspace, workdir).await? {
                    let effective = reattach_capabilities(&existing, worker, requested)?;
                    if effective != existing.capabilities {
                        let mut attenuated = existing.clone();
                        attenuated.capabilities = effective;
                        attach_worker_workdir_on(tx, &attenuated).await?;
                    }
                    return Ok(Some((existing, effective)));
                }
                require_available_alias(active, worker, alias)?;
                Ok(None)
            })
            .await
    }

    pub(crate) async fn inspect_self_workdir_detach(
        &self,
        workspace: &str,
        source: &VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
        alias: &str,
        expected_connection: Option<&str>,
    ) -> Result<WorkerWorkdirLinkRecord> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                crate::server::attachment_workflow::select_detach_link(
                    list_worker_workdir_links_on(tx, workspace, worker).await?,
                    worker,
                    alias,
                    expected_connection,
                )
            })
            .await
    }

    pub(crate) async fn save_self_workdir_attach(
        &self,
        source: &VerifiedRuntimeRequestSource,
        link: &WorkerWorkdirLinkRecord,
        expected_source: &WorkdirRegistrySource,
        expected_grant: Option<&ExternalWorkdirGrantRecord>,
    ) -> Result<WorkerWorkdirLinkRecord> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, &link.workspace_id, source, &link.worker)
                    .await?;
                let workspace = &link.workspace_id;
                let workdir = &link.workdir_id;
                require_external_creator_on(tx, workspace, expected_grant).await?;
                lock_worker_workdirs_on(tx, workspace, &link.worker, &[workdir.as_str()]).await?;
                require_self_attach_source_on(
                    tx,
                    workspace,
                    workdir,
                    expected_source,
                    expected_grant,
                )
                .await?;
                if let Some(prior) = active_workdir_link_on(tx, workspace, workdir).await? {
                    if prior.worker != link.worker {
                        return Err(Error::WorkdirOccupied {
                            workdir_id: workdir.clone(),
                            runtime_id: prior.worker.runtime_id,
                            worker_id: prior.worker.worker_id,
                        });
                    }
                    // AttachmentStages compensates only lifetimes it created. Do not
                    // let a concurrent attach's existing connection stand in for ours.
                    return Err(new_lifetime_conflict());
                }
                attach_worker_workdir_on(tx, link).await
            })
            .await
    }

    pub(crate) async fn save_self_workdir_detach(
        &self,
        source: &VerifiedRuntimeRequestSource,
        link: &WorkerWorkdirLinkRecord,
        unlinked_at: &str,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, &link.workspace_id, source, &link.worker)
                    .await?;
                detach_worker_workdir_connection_on(
                    tx,
                    &link.workspace_id,
                    &link.worker,
                    &link.alias,
                    &link.connection_id,
                    unlinked_at,
                )
                .await
                .map(|_| ())
            })
            .await
    }

    pub(crate) async fn restore_self_workdir_link(
        &self,
        source: &VerifiedRuntimeRequestSource,
        link: &WorkerWorkdirLinkRecord,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, &link.workspace_id, source, &link.worker)
                    .await?;
                restore_worker_workdir_connection_on(tx, link).await
            })
            .await
    }
}
