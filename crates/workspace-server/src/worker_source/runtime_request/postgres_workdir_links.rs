//! Transaction-local persistence for ordinary Workdir links and spawn reservations.
//! The caller owns the catalog transaction, authorization and Runtime effects;
//! roll back on error, and reconcile an unknown outcome instead of retrying a write.
//! When composing writes for several Workdirs in one transaction, acquire the
//! Worker lock and the full sorted Workdir union before the first write.

use tokio_postgres::{Row, Transaction, error::SqlState};
use workdir::{WorkdirAttachmentAlias, WorkdirSessionCapabilities as Capabilities};
use worker_runtime::identity::RuntimeWorkerRef;

use super::{
    managed_workdirs::{
        require_managed_workdir_admission_for_locked_workdir,
        require_managed_workdir_admission_for_worker,
    },
    unavailable,
    workdir::lock_workdir,
};
use crate::{Error, Result, store::WorkerWorkdirLinkRecord};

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

/// Inspection read; binding must use managed admission and the Host's live-use guards.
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
             WHERE worker_workdir_links.unlinked_at IS NOT NULL",
            &[
                &record.workspace_id,
                &record.worker.runtime_id,
                &record.worker.worker_id,
                &record.workdir_id,
                &record.alias,
                &capabilities,
                &record.linked_at,
                &connection_id,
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
    let active =
        require_managed_workdir_admission_for_worker(tx, workspace, &record.worker, &[workdir])
            .await?;
    // The repository-only PostgreSQL schema has no external grant table yet.
    // Consult it only for an external registration, and fail closed if unavailable.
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
    write_new_lifetime(tx, record).await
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
    let active = require_managed_workdir_admission_for_worker(tx, workspace, worker, &[])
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
    require_managed_workdir_admission_for_worker(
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
    require_managed_workdir_admission_for_locked_workdir(tx, workspace, workdir).await?;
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
    require_managed_workdir_admission_for_worker(tx, workspace, &record.worker, &[workdir]).await?;
    if !owns_reservation(tx, workspace, workdir, reservation_id).await? {
        return Err(reservation_changed(workdir));
    }
    let link = write_new_lifetime(tx, record).await?;
    delete_reservation(tx, workspace, workdir, reservation_id).await?;
    Ok(link)
}

/// Stale or non-owner release is a no-op, even if a managed operation is pending.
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
    require_managed_workdir_admission_for_locked_workdir(tx, workspace, workdir).await?;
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
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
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
    source: &crate::worker_source::VerifiedRuntimeRequestSource,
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

impl super::catalog::PostgresCatalog {
    pub(crate) async fn inspect_self_workdir_attach(
        &self,
        workspace: &str,
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
        worker: &RuntimeWorkerRef,
        alias: &str,
        workdir: &str,
        requested: Capabilities,
    ) -> Result<Option<(WorkerWorkdirLinkRecord, Capabilities)>> {
        use crate::server::attachment_workflow::{reattach_capabilities, require_available_alias};
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, workspace, source, worker).await?;
                let active = list_worker_workdir_links_on(tx, workspace, worker).await?;
                let mut touched = active
                    .iter()
                    .map(|link| link.workdir_id.as_str())
                    .collect::<Vec<_>>();
                touched.push(workdir);
                super::managed_workdirs::lock_workdirs_on(tx, workspace, &mut touched).await?;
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
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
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
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
        link: &WorkerWorkdirLinkRecord,
    ) -> Result<WorkerWorkdirLinkRecord> {
        self.pool()
            .transact(async |tx| {
                require_current_workdir_worker(tx, &link.workspace_id, source, &link.worker)
                    .await?;
                attach_worker_workdir_on(tx, link).await
            })
            .await
    }

    pub(crate) async fn save_self_workdir_detach(
        &self,
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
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
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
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
