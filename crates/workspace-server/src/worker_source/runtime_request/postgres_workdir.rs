//! Transaction boundaries shared by PostgreSQL Workdir writers.

use tokio_postgres::Transaction;

use super::unavailable;
use crate::Result;

/// An absent registration must serialize with reservation and removal too.
/// Acquire Worker authority first, then Workdir keys in sorted order when an
/// operation affects more than one identity. Do not hold this lock over Runtime I/O.
pub(super) async fn lock_workdir(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<()> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtextextended(
            jsonb_build_array('yoi-workdir'::text, $1::text, $2::text)::text, 0))",
        &[&workspace, &workdir],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

use super::{catalog::PostgresCatalog, membership::workspace_access_in_transaction};
use crate::{
    Error,
    store::{RepositoryRecord, WorkdirRegistryRecord, WorkdirRegistrySource},
};
use tokio_postgres::Row;

const COLUMNS: &str = "r.workspace_id,r.workdir_id,r.display_name,r.source_kind,r.runtime_id,
    r.repository_id,r.external_grant_id,r.workspace_config_grant_id,r.creation_selector,
    r.creation_ref,r.creation_tree,r.current_selector,r.current_ref,r.current_tree,
    r.observed_at_epoch_seconds,r.materialization_status,r.cleanliness,r.created_at,r.updated_at";

pub(super) fn read_registry(row: &Row) -> Result<WorkdirRegistryRecord> {
    let source = match row.try_get::<_, &str>(3).map_err(unavailable)? {
        "repository" => WorkdirRegistrySource::Repository {
            runtime_id: row.try_get(4).map_err(unavailable)?,
            repository_id: row.try_get(5).map_err(unavailable)?,
        },
        "external_grant" => WorkdirRegistrySource::ExternalGrant {
            grant_id: row.try_get(6).map_err(unavailable)?,
        },
        "workspace_config" => WorkdirRegistrySource::WorkspaceConfig {
            grant_id: row.try_get(7).map_err(unavailable)?,
        },
        _ => {
            return Err(Error::RegistryInconsistency(
                "invalid Workdir source".into(),
            ));
        }
    };
    Ok(WorkdirRegistryRecord {
        workspace_id: row.try_get(0).map_err(unavailable)?,
        workdir_id: row.try_get(1).map_err(unavailable)?,
        display_name: row.try_get(2).map_err(unavailable)?,
        source,
        creation_selector: row.try_get(8).map_err(unavailable)?,
        creation_ref: row.try_get(9).map_err(unavailable)?,
        creation_tree: row.try_get(10).map_err(unavailable)?,
        current_selector: row.try_get(11).map_err(unavailable)?,
        current_ref: row.try_get(12).map_err(unavailable)?,
        current_tree: row.try_get(13).map_err(unavailable)?,
        observed_at_epoch_seconds: row
            .try_get::<_, Option<i64>>(14)
            .map_err(unavailable)?
            .map(|t| t as u64),
        materialization_status: row.try_get(15).map_err(unavailable)?,
        cleanliness: row.try_get(16).map_err(unavailable)?,
        created_at: row.try_get(17).map_err(unavailable)?,
        updated_at: row.try_get(18).map_err(unavailable)?,
    })
}

pub(super) async fn load_registry(
    tx: &Transaction<'_>,
    workspace: &str,
    workdir: &str,
) -> Result<Option<WorkdirRegistryRecord>> {
    tx.query_opt(
        &format!(
            "SELECT {COLUMNS} FROM workdir_registry r WHERE r.workspace_id=$1 AND r.workdir_id=$2"
        ),
        &[&workspace, &workdir],
    )
    .await
    .map_err(unavailable)?
    .as_ref()
    .map(read_registry)
    .transpose()
}

/// Caller owns the Workdir lock and the workflow's admission checks. An
/// observation does not by itself establish an active link or new authority.
pub(super) async fn upsert_registry_on(
    tx: &Transaction<'_>,
    r: &WorkdirRegistryRecord,
) -> Result<()> {
    let (kind, config) = match &r.source {
        WorkdirRegistrySource::Repository { .. } => ("repository", None),
        WorkdirRegistrySource::ExternalGrant { .. } => ("external_grant", None),
        WorkdirRegistrySource::WorkspaceConfig { grant_id } => {
            ("workspace_config", Some(grant_id.as_str()))
        }
    };
    let time = r.observed_at_epoch_seconds.map(|v| v as i64);
    let changed = tx.execute(
        "INSERT INTO workdir_registry (workspace_id,workdir_id,display_name,source_kind,runtime_id,
            repository_id,external_grant_id,workspace_config_grant_id,creation_selector,creation_ref,creation_tree,
            current_selector,current_ref,current_tree,observed_at_epoch_seconds,materialization_status,cleanliness,created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19)
         ON CONFLICT (workspace_id,workdir_id) DO UPDATE SET display_name=excluded.display_name,
            source_kind=excluded.source_kind,runtime_id=excluded.runtime_id,repository_id=excluded.repository_id,
            external_grant_id=excluded.external_grant_id,workspace_config_grant_id=excluded.workspace_config_grant_id,
            creation_selector=excluded.creation_selector,creation_ref=excluded.creation_ref,creation_tree=excluded.creation_tree,
            current_selector=excluded.current_selector,current_ref=excluded.current_ref,current_tree=excluded.current_tree,
            observed_at_epoch_seconds=excluded.observed_at_epoch_seconds,materialization_status=excluded.materialization_status,
            cleanliness=excluded.cleanliness,updated_at=excluded.updated_at
         WHERE workdir_registry.source_kind != 'workspace_config' OR
             (excluded.source_kind = 'workspace_config' AND workdir_registry.workspace_config_grant_id = excluded.workspace_config_grant_id)",
        &[&r.workspace_id,&r.workdir_id,&r.display_name,&kind,&r.source.runtime_id(),&r.source.repository_id(),
          &r.source.external_grant_id(),&config,&r.creation_selector,&r.creation_ref,&r.creation_tree,
          &r.current_selector,&r.current_ref,&r.current_tree,&time,&r.materialization_status,&r.cleanliness,&r.created_at,&r.updated_at],
    ).await.map_err(unavailable)?;
    if changed != 1 {
        return Err(Error::WorkspacePermissionDenied(
            "Logical config source identity cannot be replaced by a Runtime observation".into(),
        ));
    }
    Ok(())
}

pub(super) async fn require_access(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
) -> Result<()> {
    if !workspace_access_in_transaction(tx, workspace, account).await? {
        return Err(Error::WorkspacePermissionDenied(
            "Workspace membership required".into(),
        ));
    }
    Ok(())
}

/// Admit only the currently selected provider generation, not just its name.
pub(super) async fn require_selected_runtime_on(
    tx: &Transaction<'_>,
    expected: &crate::store::WorkspaceRuntimeBinding,
) -> Result<()> {
    let current = tx.query_opt(
        "SELECT workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,
                binding_id,authentication_mode,created_at,updated_at,revoked_at
         FROM workspace_runtime_bindings b
         WHERE workspace_id=$1 AND runtime_id=$2 AND revoked_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
                           WHERE l.workspace_id=b.workspace_id AND l.runtime_id=b.runtime_id)
         FOR SHARE OF b",
        &[&expected.workspace_id, &expected.runtime_id],
    ).await.map_err(unavailable)?.map(super::binding::read_binding).transpose()?;
    if current.as_ref() != Some(expected) {
        return Err(Error::UnknownRuntime(expected.runtime_id.clone()));
    }
    Ok(())
}

impl PostgresCatalog {
    pub(crate) async fn require_selected_workdir_runtime(
        &self,
        account: &str,
        binding: &crate::store::WorkspaceRuntimeBinding,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                require_access(tx, &binding.workspace_id, account).await?;
                require_selected_runtime_on(tx, binding).await
            })
            .await
    }

    pub(crate) async fn workdir_repository_by_key(
        &self,
        workspace: &str,
        account: &str,
        key: &str,
    ) -> Result<RepositoryRecord> {
        self.pool()
            .transact(async |tx| {
                require_access(tx, workspace, account).await?;
                super::workspace_bootstrap::read_repository(tx, workspace, key)
                    .await?
                    .ok_or_else(|| Error::UnknownRepository(key.to_owned()))
            })
            .await
    }

    pub(crate) async fn get_repository_workdir(
        &self,
        workspace: &str,
        account: &str,
        workdir: &str,
    ) -> Result<Option<WorkdirRegistryRecord>> {
        self.pool()
            .transact(async |tx| {
                require_access(tx, workspace, account).await?;
                load_registry(tx, workspace, workdir).await
            })
            .await
    }

    pub(crate) async fn list_repository_workdirs(
        &self,
        workspace: &str,
        account: &str,
        limit: i64,
    ) -> Result<Vec<crate::store::WorkdirCatalogEntry>> {
        self.pool()
            .transact(async |tx| {
                require_access(tx, workspace, account).await?;
                query_workdir_entries(tx, workspace, limit, false).await
            })
            .await
    }

    /// Workspace-facing inventory: Repository entries plus non-terminal
    /// External grants (pending/online/offline) with their permission ceiling
    /// and current occupancy. Revoked/expired grants are excluded. Runtime
    /// observation paths stay on `list_repository_workdirs`.
    pub(crate) async fn list_workspace_workdirs(
        &self,
        workspace: &str,
        account: &str,
        limit: i64,
    ) -> Result<Vec<crate::store::WorkdirCatalogEntry>> {
        self.pool()
            .transact(async |tx| {
                require_access(tx, workspace, account).await?;
                query_workdir_entries(tx, workspace, limit, true).await
            })
            .await
    }
}

async fn query_workdir_entries(
    tx: &Transaction<'_>,
    workspace: &str,
    limit: i64,
    include_external: bool,
) -> Result<Vec<crate::store::WorkdirCatalogEntry>> {
    let repository_join = if include_external {
        "LEFT JOIN"
    } else {
        "JOIN"
    };
    let source_filter = if include_external {
        "AND (r.source_kind = 'repository' OR (r.source_kind = 'external_grant' \
         AND g.status NOT IN ('revoked', 'expired')))"
    } else {
        "AND r.source_kind = 'repository'"
    };
    let rows = tx.query(&format!("SELECT {COLUMNS},p.repository_key,l.runtime_id,l.worker_id,w.display_name,l.linked_at,g.permissions
        FROM workdir_registry r
        {repository_join} repositories p ON (p.workspace_id,p.repository_id)=(r.workspace_id,r.repository_id)
        LEFT JOIN external_workdir_grants g ON (g.workspace_id,g.workdir_id,g.grant_id)=(r.workspace_id,r.workdir_id,r.external_grant_id)
        LEFT JOIN worker_workdir_links l ON (l.workspace_id,l.workdir_id)=(r.workspace_id,r.workdir_id) AND l.unlinked_at IS NULL
        LEFT JOIN worker_registry w ON (w.workspace_id,w.runtime_id,w.worker_id)=(l.workspace_id,l.runtime_id,l.worker_id)
        WHERE r.workspace_id=$1 {source_filter}
        ORDER BY r.updated_at COLLATE \"C\" DESC LIMIT $2"), &[&workspace, &limit]).await.map_err(unavailable)?;
    rows.into_iter().map(read_projection).collect()
}

fn read_projection(row: Row) -> Result<crate::store::WorkdirCatalogEntry> {
    use ::workdir::workspace::{WorkdirPermissionSummary, WorkingDirectoryOccupancy};
    let record = read_registry(&row)?;
    let repository_key: Option<String> = row.try_get(19).map_err(unavailable)?;
    // Mirror the SQLite catalog projection: hierarchical grant levels map to a
    // summary, legacy non-hierarchical combinations stay unprojectable (None),
    // and a missing/unknown persisted level is an inconsistency, not a guess.
    let external_grant_permissions = match &record.source {
        WorkdirRegistrySource::Repository { .. } => {
            if repository_key.is_none() {
                return Err(Error::RegistryInconsistency(
                    "Workdir catalog Repository is unavailable".into(),
                ));
            }
            None
        }
        WorkdirRegistrySource::WorkspaceConfig { .. } => None,
        WorkdirRegistrySource::ExternalGrant { .. } => {
            let permissions: Option<String> = row.try_get(24).map_err(unavailable)?;
            match permissions.as_deref() {
                Some("read_only") => Some(WorkdirPermissionSummary {
                    read: true,
                    write: false,
                    command: false,
                }),
                Some("read_write") => Some(WorkdirPermissionSummary {
                    read: true,
                    write: true,
                    command: false,
                }),
                Some("read_write_command") => Some(WorkdirPermissionSummary {
                    read: true,
                    write: true,
                    command: true,
                }),
                Some("command_only" | "read_command") => None,
                _ => {
                    return Err(Error::RegistryInconsistency(
                        "Workdir catalog External grant permissions are unavailable".into(),
                    ));
                }
            }
        }
    };
    let occupied_by =
        if let Some(runtime_id) = row.try_get::<_, Option<String>>(20).map_err(unavailable)? {
            Some(WorkingDirectoryOccupancy {
                runtime_id,
                worker_id: row.try_get(21).map_err(unavailable)?,
                display_name: row.try_get(22).map_err(unavailable)?,
                linked_at: row.try_get(23).map_err(unavailable)?,
            })
        } else {
            None
        };
    Ok(crate::store::WorkdirCatalogEntry {
        record,
        repository_key,
        external_grant_permissions,
        occupied_by,
    })
}

impl PostgresCatalog {
    pub(crate) async fn require_workdir_access(
        &self,
        workspace: &str,
        account: &str,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| require_access(tx, workspace, account).await)
            .await
    }

    pub(crate) async fn external_workdir_launch_registry(
        &self,
        workspace: &str,
        account: &str,
        id: &str,
    ) -> Result<Option<WorkdirRegistryRecord>> {
        self.pool()
            .transact(async |tx| {
                require_access(tx, workspace, account).await?;
                Ok(load_registry(tx, workspace, id)
                    .await?
                    .filter(|record| record.source.external_grant_id().is_some()))
            })
            .await
    }

    pub(crate) async fn repository_workdir_projection(
        &self,
        workspace: &str,
        account: &str,
        id: &str,
    ) -> Result<Option<crate::store::WorkdirCatalogEntry>> {
        self.pool().transact(async |tx| {
            require_access(tx, workspace, account).await?;
            tx.query_opt(&format!("SELECT {COLUMNS},p.repository_key,l.runtime_id,l.worker_id,w.display_name,l.linked_at,g.permissions
                FROM workdir_registry r
                JOIN repositories p ON (p.workspace_id,p.repository_id)=(r.workspace_id,r.repository_id)
                LEFT JOIN external_workdir_grants g ON (g.workspace_id,g.workdir_id,g.grant_id)=(r.workspace_id,r.workdir_id,r.external_grant_id)
                LEFT JOIN worker_workdir_links l ON (l.workspace_id,l.workdir_id)=(r.workspace_id,r.workdir_id) AND l.unlinked_at IS NULL
                LEFT JOIN worker_registry w ON (w.workspace_id,w.runtime_id,w.worker_id)=(l.workspace_id,l.runtime_id,l.worker_id)
                WHERE r.workspace_id=$1 AND r.workdir_id=$2 AND r.source_kind='repository'"), &[&workspace, &id])
                .await.map_err(unavailable)?.map(read_projection).transpose()
        }).await
    }

    pub(crate) async fn workspace_workdir_projection(
        &self,
        workspace: &str,
        account: &str,
        id: &str,
    ) -> Result<Option<crate::store::WorkdirCatalogEntry>> {
        self.pool().transact(async |tx| {
            require_access(tx, workspace, account).await?;
            tx.query_opt(&format!("SELECT {COLUMNS},p.repository_key,l.runtime_id,l.worker_id,w.display_name,l.linked_at,g.permissions
                FROM workdir_registry r
                LEFT JOIN repositories p ON (p.workspace_id,p.repository_id)=(r.workspace_id,r.repository_id)
                LEFT JOIN external_workdir_grants g ON (g.workspace_id,g.workdir_id,g.grant_id)=(r.workspace_id,r.workdir_id,r.external_grant_id)
                LEFT JOIN worker_workdir_links l ON (l.workspace_id,l.workdir_id)=(r.workspace_id,r.workdir_id) AND l.unlinked_at IS NULL
                LEFT JOIN worker_registry w ON (w.workspace_id,w.runtime_id,w.worker_id)=(l.workspace_id,l.runtime_id,l.worker_id)
                WHERE r.workspace_id=$1 AND r.workdir_id=$2 AND (r.source_kind='repository' OR (r.source_kind='external_grant' AND g.status NOT IN ('revoked', 'expired')))"), &[&workspace, &id])
                .await.map_err(unavailable)?.map(read_projection).transpose()
        }).await
    }

    pub(crate) async fn refresh_repository_workdir(
        &self,
        account: &str,
        expected: &WorkdirRegistryRecord,
        observation: &WorkdirRegistryRecord,
    ) -> Result<()> {
        let workspace = expected.workspace_id.as_str();
        let id = expected.workdir_id.as_str();
        self.pool()
            .transact(async |tx| {
                require_access(tx, workspace, account).await?;
                lock_workdir(tx, workspace, id).await?;
                // Never recreate a registration deleted while the observation was in flight.
                let Some(current) = load_registry(tx, workspace, id).await? else {
                    return Ok(());
                };
                if current.source != expected.source
                    || observation.source != expected.source
                    || observation.workdir_id != id
                    || observation.workspace_id != workspace
                {
                    return Err(Error::WorkdirAttachmentConflict(
                        "Workdir materialization changed".into(),
                    ));
                }
                if &current != expected
                    || super::workdir_create::has_pending_removal(tx, workspace, id).await?
                {
                    return Ok(());
                }
                upsert_registry_on(tx, observation).await
            })
            .await
    }
}

impl PostgresCatalog {
    pub(crate) async fn require_self_workdir_repository_without_ssh(
        &self,
        workspace: &str,
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
        repository: &str,
    ) -> Result<()> {
        self.pool().transact(async |tx| {
            super::worker_ticket::current_catalog_worker_allocation(tx, workspace, source).await?;
            let row = tx.query_opt(
                "SELECT source_kind FROM repositories WHERE workspace_id=$1 AND repository_id=$2 FOR SHARE",
                &[&workspace, &repository],
            ).await.map_err(unavailable)?.ok_or_else(|| Error::UnknownRepository(repository.to_owned()))?;
            match row.try_get::<_, &str>(0).map_err(unavailable)? {
                "local_path" | "file" | "https" => Ok(()),
                "ssh" => Err(Error::RuntimeOperationFailed {
                    runtime_id: source.runtime_id.clone(),
                    code: "working_directory_remote_repository_access_required".into(),
                    message: "current Repository SSH access authority is unavailable".into(),
                }),
                _ => Err(Error::Store("invalid stored Repository source kind".into())),
            }
        }).await
    }
}
