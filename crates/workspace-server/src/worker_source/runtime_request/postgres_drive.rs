//! Drive uses its existing feature-local SQLite transaction and blob owner.
//! The order on both paths is the filesystem Workspace lease, then PG rows.
//! Drive checks PG while its shared feature lease and SQLite writer are held;
//! membership removal holds the same lease exclusively through PG settlement.
//! A timed-out PG COMMIT may outlive its caller, but then it already holds the
//! Workspace row exclusively, so the next Drive authority read must wait.
//! Do not mount another authority-reducing writer without making it join this
//! protocol. A confirmed authority observation survives a later PG disconnect
//! for this one effect: the native lease still orders cooperating writers
//! against the local commit. Never treat an unconfirmed observation that way.
//! The isolated catalog has no Workspace deletion execution, account
//! suspension/deletion or Worker/Subject Drive authorization route.

use std::{
    future::Future,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use server_api::{RequestActor, ServerRuntimeSource, authorization::OperationAuthorizationRequest};
use workspace_drive::Drive;

use super::{
    catalog::PostgresCatalog,
    membership::{can_access, workspace_access_in_transaction},
    unavailable,
};
use crate::{
    Error, Result,
    db_executor::{DbExecutor, DbExecutorLimits},
    server::ServerConfig,
    workspace_drive_host::{drive_blob_root, reject_symlink_ancestors},
};

pub(super) struct DrivePlacement {
    root: PathBuf,
    data_directory: String,
    feature_directory: String,
    existing_only: bool,
    storage: crate::FeatureStorage,
    registration: OnceLock<crate::RegisteredFeature>,
    executor: OnceLock<Option<DbExecutor>>,
}

type Placement = (String, String, String, bool);

fn misplaced() -> Error {
    Error::Config("Drive requires the catalog's one bound physical Server data root".into())
}

fn directory_identity(path: &Path) -> Result<String> {
    reject_symlink_ancestors(path)?;
    let metadata = std::fs::metadata(path).map_err(|_| misplaced())?;
    Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
}

fn feature_storage_root(data_root: &Path) -> PathBuf {
    ServerConfig::server_data_root_for_data_dir(data_root).join("feature-storage")
}

impl DrivePlacement {
    fn new(root: PathBuf, existing_only: bool) -> Result<Self> {
        if !root.is_absolute() || root.to_str().is_none() || root.canonicalize()? != root {
            return Err(misplaced());
        }
        reject_symlink_ancestors(&root)?;
        let legacy_database = ServerConfig::server_database_path_for_data_dir(&root);
        let storage = crate::FeatureStorage::for_server_database(&legacy_database)?;
        let result = Self {
            data_directory: directory_identity(&root)?,
            feature_directory: directory_identity(&feature_storage_root(&root))?,
            root,
            existing_only,
            storage,
            registration: OnceLock::new(),
            executor: OnceLock::new(),
        };
        result.verify_directories()?;
        Ok(result)
    }

    fn verify_directories(&self) -> Result<()> {
        if directory_identity(&self.root)? != self.data_directory
            || directory_identity(&feature_storage_root(&self.root))? != self.feature_directory
        {
            return Err(misplaced());
        }
        // This is an offline authority cutover, not simultaneous SQLite and
        // PostgreSQL authority for the same data. Never open the old catalog.
        match std::fs::symlink_metadata(ServerConfig::server_database_path_for_data_dir(&self.root))
        {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(Error::Config(
                "park the stopped SQLite Server database before opening Drive on PostgreSQL".into(),
            )),
        }
    }

    fn binding(&self) -> Placement {
        (
            self.root.to_str().unwrap().into(),
            self.data_directory.clone(),
            self.feature_directory.clone(),
            self.existing_only,
        )
    }

    fn executor(&self) -> Result<DbExecutor> {
        self.executor
            .get_or_init(|| {
                DbExecutor::new(DbExecutorLimits {
                    workers: std::num::NonZeroUsize::new(2).unwrap(),
                    queued: std::num::NonZeroUsize::new(16).unwrap(),
                })
                .ok()
            })
            .clone()
            .ok_or(Error::DbExecutorUnavailable)
    }

    fn scope(&self, workspace: &str) -> Result<crate::WorkspaceFeatureStorage> {
        self.verify_directories()?;
        drive_blob_root(&self.root, workspace)?;
        self.storage.workspace(workspace).map_err(Error::from)
    }

    fn registration(
        &self,
        scope: &crate::WorkspaceFeatureStorage,
    ) -> Result<&crate::RegisteredFeature> {
        // Concurrent managers (or threads) must share the same registered plan.
        // Callers of this method run on the one-worker shared DB executor.
        match self.registration.get() {
            Some(registration) => Ok(registration),
            None => {
                let registration = Drive::register(scope)?;
                Ok(self.registration.get_or_init(|| registration))
            }
        }
    }

    fn open_drive(&self, workspace: &str) -> Result<Drive> {
        let scope = self.scope(workspace)?;
        let path = drive_blob_root(&self.root, workspace)?;
        reject_symlink_ancestors(&path)?;
        let registration = self.registration(&scope)?;
        if self.existing_only {
            Drive::open_existing(&scope, registration, &path)
        } else {
            Drive::open(&scope, registration, &path)
        }
        .map_err(Error::from)
    }
}

async fn read_placement(tx: &tokio_postgres::Transaction<'_>) -> Result<Option<Placement>> {
    tx.query_opt("SELECT data_root, data_directory, feature_directory, existing_only FROM drive_storage_placement WHERE singleton", &[])
        .await.map_err(unavailable)?
        .map(|row| Ok((row.try_get(0)?,row.try_get(1)?,row.try_get(2)?,row.try_get(3)?)))
        .transpose().map_err(unavailable)
}

/// Unbound processes (including those started before the first binding) may
/// change authority only while Drive still has no placement. Hold this row
/// through PG settlement; the initial binding waits for these transactions.
pub(super) async fn require_no_drive_placement(tx: &tokio_postgres::Transaction<'_>) -> Result<()> {
    tx.query_one(
        "SELECT 1 FROM catalog_identity WHERE singleton FOR SHARE",
        &[],
    )
    .await
    .map_err(unavailable)?;
    if read_placement(tx).await?.is_some() {
        return Err(Error::DbExecutorUnavailable);
    }
    Ok(())
}

impl PostgresCatalog {
    #[cfg(feature = "postgres-catalog-validation")]
    pub async fn bind_drive_storage(
        &mut self,
        root: Option<PathBuf>,
        initialize_empty: bool,
    ) -> Result<()> {
        let previous = self
            .pool()
            .transact(async |tx| read_placement(tx).await)
            .await?;
        let Some(root) = root else {
            return if previous.is_none() {
                Ok(())
            } else {
                Err(misplaced())
            };
        };
        let existing_only = previous.as_ref().map_or(!initialize_empty, |bound| bound.3);
        let workspaces = if previous.is_none() && existing_only {
            self.list_workspaces().await?
        } else {
            Vec::new()
        };
        let needs_legacy_proof = previous.is_none() && existing_only;
        let placement = DbExecutor::shared()
            .run(move || {
                let placement = DrivePlacement::new(root, existing_only)?;
                if needs_legacy_proof {
                    let mut found = false;
                    for workspace in workspaces
                        .iter()
                        .filter(|workspace| workspace.state == "active")
                    {
                        let scope = placement.scope(&workspace.workspace_id)?;
                        let blobs = drive_blob_root(&placement.root, &workspace.workspace_id)?;
                        reject_symlink_ancestors(&blobs)?;
                        if !blobs.is_dir() {
                            continue;
                        }
                        let registration = placement.registration(&scope)?;
                        // Verify the legacy FeatureStorage ownership and regular blob
                        // directory without provisioning a new DB at this root.
                        scope.existing_identity(registration)?;
                        found = true;
                    }
                    if !found {
                        return Err(misplaced());
                    }
                }
                Ok(placement)
            })
            .await?;
        let binding = placement.binding();
        self.pool()
            .transact(async |tx| {
                tx.query_one(
                    "SELECT 1 FROM catalog_identity WHERE singleton FOR UPDATE",
                    &[],
                )
                .await
                .map_err(unavailable)?;
                match read_placement(tx).await? {
                    Some(current) if current == binding => Ok(()),
                    Some(_) => Err(misplaced()),
                    None => {
                        tx.execute(
                            "INSERT INTO drive_storage_placement VALUES(TRUE,$1,$2,$3,$4)",
                            &[&binding.0, &binding.1, &binding.2, &binding.3],
                        )
                        .await
                        .map_err(unavailable)?;
                        Ok(())
                    }
                }
            })
            .await?;
        self.drive = Some(placement);
        Ok(())
    }

    fn check_drive_effect(
        &self,
        workspace: &str,
        actor: &RequestActor,
        runtime: &tokio::runtime::Handle,
    ) -> std::result::Result<(), workspace_drive::Error> {
        let unavailable = || {
            workspace_drive::Error::Storage(feature_storage::FeatureStorageError::operation(
                "Drive catalog authority is unavailable",
            ))
        };
        self.drive
            .as_ref()
            .ok_or_else(unavailable)?
            .verify_directories()
            .map_err(|_| unavailable())?;
        match runtime.block_on(self.drive_member(workspace, actor, true)) {
            Ok(true) => Ok(()),
            Ok(false) => Err(workspace_drive::Error::Denied),
            Err(_) => Err(unavailable()),
        }
    }

    async fn drive_member(
        &self,
        workspace: &str,
        actor: &RequestActor,
        fenced: bool,
    ) -> Result<bool> {
        if workspace.contains('\0') {
            return Err(Error::WorkspaceIdMismatch);
        }
        self.pool()
            .transact(async |tx| {
                let member = if fenced {
                    workspace_access_in_transaction(tx, workspace, &actor.account_id).await?
                } else {
                    // Do not wait for the PG workspace writer before obtaining
                    // the local fence on the actual effect path.
                    can_access(tx, workspace, &actor.account_id).await?
                };
                if !member {
                    if !fenced
                        && tx
                            .query_opt(
                                "SELECT 1 FROM workspaces WHERE workspace_id=$1",
                                &[&workspace],
                            )
                            .await
                            .map_err(unavailable)?
                            .is_none()
                    {
                        return Err(Error::WorkspaceIdMismatch);
                    }
                    return Ok(false);
                }
                Ok(tx
                    .query_opt(
                        "SELECT 1 FROM users WHERE account_id=$1 AND user_id=$2",
                        &[&actor.account_id, &actor.user_id],
                    )
                    .await
                    .map_err(unavailable)?
                    .is_some())
            })
            .await
    }

    pub(crate) async fn open_authorized_drive(
        self: &Arc<Self>,
        workspace: &str,
        actor: &RequestActor,
    ) -> Result<Drive> {
        if self.drive.is_none() {
            return Err(Error::DbExecutorUnavailable);
        }
        // Don't provision local storage for an arbitrary or inactive target.
        // This preliminary read never carries a permission verdict into Drive.
        if !self.drive_member(workspace, actor, false).await? {
            return Err(Error::WorkspacePermissionDenied(
                "current Workspace membership required".into(),
            ));
        }
        let runtime = tokio::runtime::Handle::current();
        let catalog = self.clone();
        let workspace = workspace.to_owned();
        let actor = actor.clone();
        DbExecutor::shared()
            .run(move || {
                let drive = catalog
                    .drive
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?
                    .open_drive(&workspace)?;
                let check =
                    Arc::new(move || catalog.check_drive_effect(&workspace, &actor, &runtime));
                let admission = check.clone();
                Ok(drive
                    .with_authorizer(move |_, _| admission())
                    .with_publication_check(move || check()))
            })
            .await
    }

    pub(crate) async fn open_worker_drive(
        self: &Arc<Self>,
        workspace: &str,
        source: &ServerRuntimeSource,
        requests: Vec<OperationAuthorizationRequest>,
        write: bool,
    ) -> Result<Drive> {
        let denied =
            || Error::WorkspacePermissionDenied("current Worker Drive authority required".into());
        for request in &requests {
            request.validate().map_err(|_| denied())?;
            if request.resource.workspace_id() != Some(workspace) {
                return Err(denied());
            }
        }
        if self.drive.is_none() {
            return Err(Error::DbExecutorUnavailable);
        }
        let operations: Vec<&str> = requests
            .iter()
            .map(|request| request.operation.as_str())
            .collect();
        // Avoid opening local storage for an ineligible caller. The admission
        // and publication checks below do not reuse this preliminary verdict.
        self.require_worker_drive_authority(workspace, source, &operations)
            .await?;
        let runtime = tokio::runtime::Handle::current();
        let catalog = self.clone();
        let workspace = workspace.to_owned();
        let source = source.clone();
        let operations: Vec<String> = operations.into_iter().map(str::to_owned).collect();
        DbExecutor::shared()
            .run(move || {
                let drive = catalog
                    .drive
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?
                    .open_drive(&workspace)?;
                let check = Arc::new(move |project_write: bool| {
                    let current = async {
                        catalog
                            .drive
                            .as_ref()
                            .ok_or(Error::DbExecutorUnavailable)?
                            .verify_directories()?;
                        let mut requested: Vec<&str> =
                            operations.iter().map(String::as_str).collect();
                        if project_write && !write {
                            requested.extend(crate::server::DRIVE_WRITE_OPERATIONS);
                        }
                        catalog
                            .require_worker_drive_authority(&workspace, &source, &requested)
                            .await
                    };
                    runtime.block_on(current).map_err(|error| match error {
                        Error::WorkspacePermissionDenied(_) => workspace_drive::Error::Denied,
                        _ => workspace_drive::Error::Storage(
                            feature_storage::FeatureStorageError::operation(
                                "Drive catalog authority is unavailable",
                            ),
                        ),
                    })
                });
                let admission = check.clone();
                Ok(drive
                    .with_authorizer(move |_, projecting| admission(projecting))
                    .with_publication_check(move || check(false)))
            })
            .await
    }

    pub(crate) async fn require_worker_drive_authority(
        &self,
        workspace: &str,
        source: &ServerRuntimeSource,
        operations: &[&str],
    ) -> Result<()> {
        let denied =
            || Error::WorkspacePermissionDenied("current Worker Drive authority required".into());
        let worker = source.worker_id.as_deref().ok_or_else(denied)?;
        if self.drive.is_none() {
            return Err(Error::DbExecutorUnavailable);
        }
        self.pool()
            .transact(async |tx| {
                let grant = super::worker_ticket::current_account_grant(
                    tx,
                    workspace,
                    &source.runtime_id,
                    worker,
                    &source.authentication_binding_id,
                    true,
                )
                .await?;
                let state = super::workspace_bootstrap::read_config(tx, workspace).await?;
                if crate::server::account_grant_allows_operations(
                    workspace, state, &grant, operations,
                )? {
                    Ok(())
                } else {
                    Err(denied())
                }
            })
            .await
    }

    pub(super) async fn drive_authority_change<T, F, Fut>(
        self: &Arc<Self>,
        workspace: String,
        effect: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        if self.drive.is_none() {
            effect(workspace).await
        } else {
            self.with_drive_revocation_fence(workspace, effect).await
        }
    }

    pub(super) async fn require_drive_writer(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
    ) -> Result<()> {
        if self.drive.is_none() {
            require_no_drive_placement(tx).await?;
        }
        Ok(())
    }

    pub(super) async fn with_drive_revocation_fence<T, F, Fut>(
        self: &Arc<Self>,
        workspace: String,
        effect: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let catalog = self.clone();
        let runtime = tokio::runtime::Handle::current();
        // The owned executor, not the HTTP waiter, retains the local lease
        // through completion/timeout. Admission failure executes no PG write.
        self.drive
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?
            .executor()?
            .run(move || {
                let scope = catalog
                    .drive
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?
                    .scope(&workspace)?;
                let _fence = scope
                    .try_exclusive_effect_fence()
                    .map_err(|_| Error::DbExecutorUnavailable)?;
                runtime.block_on(effect(workspace))
            })
            .await
    }
}

#[cfg(all(test, feature = "postgres-catalog-validation"))]
#[path = "postgres_drive_tests.rs"]
mod tests;
