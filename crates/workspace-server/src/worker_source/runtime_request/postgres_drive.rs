//! Drive uses its existing feature-local SQLite transaction and blob owner.
//! The order on both paths is the filesystem Workspace lease, then PG rows.
//! Drive checks PG while its shared feature lease and SQLite writer are held;
//! membership removal holds the same lease exclusively through PG settlement.
//! A timed-out PG COMMIT may outlive its caller, but then it already holds the
//! Workspace row exclusively, so the next Drive authority read must wait.
//! Do not mount another authority-reducing writer without making it join this
//! protocol. The isolated catalog has no Workspace deletion execution, account
//! suspension/deletion or Worker/Subject Drive authorization route.

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use server_api::RequestActor;
use workspace_drive::Drive;

use super::{
    catalog::PostgresCatalog,
    membership::{can_access, workspace_access_in_transaction},
    unavailable,
};
use crate::{
    Error, Result,
    db_executor::{DbExecutor, DbExecutorLimits},
    workspace_drive_host::{drive_blob_root, reject_symlink_ancestors},
};

pub(super) struct DrivePlacement {
    socket_dir: PathBuf,
    root: PathBuf,
    storage: crate::FeatureStorage,
    registration: OnceLock<crate::RegisteredFeature>,
    executor: OnceLock<Option<DbExecutor>>,
}

impl DrivePlacement {
    pub(super) fn new(
        socket_dir: &Path,
        database: &str,
        port: u16,
        catalog_id: uuid::Uuid,
    ) -> Result<Self> {
        let socket_dir = socket_dir.canonicalize()?;
        if database.len() > 63 {
            return Err(Error::Config(
                "Drive requires a PostgreSQL database name of at most 63 bytes".into(),
            ));
        }
        let db_key: String = database
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let root = socket_dir
            .join("yoi-drive")
            .join(format!("{port}-{catalog_id}-{db_key}"));
        Ok(Self {
            socket_dir,
            storage: crate::FeatureStorage::new(root.join("feature-storage")),
            root,
            registration: OnceLock::new(),
            executor: OnceLock::new(),
        })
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
        // Same trusted identifier validation as the existing blob placement.
        drive_blob_root(&self.root, workspace)?;
        reject_symlink_ancestors(&self.root.join("feature-storage"))?;
        self.storage.workspace(workspace).map_err(Error::from)
    }

    fn open_drive(&self, workspace: &str) -> Result<Drive> {
        let scope = self.scope(workspace)?;
        let path = drive_blob_root(&self.root, workspace)?;
        reject_symlink_ancestors(&path)?;
        // Executed on the existing one-worker Feature DB executor. Register
        // once for the manager; its normal connection/identity cache applies.
        let registration = match self.registration.get() {
            Some(registration) => registration,
            None => {
                let registration = Drive::register(&scope)?;
                self.registration.get_or_init(|| registration)
            }
        };
        Drive::open(&scope, registration, &path).map_err(Error::from)
    }
}

impl PostgresCatalog {
    pub(crate) async fn verify_drive_endpoint(&self) -> Result<()> {
        // A single private socket provides one local namespace for scope
        // leases even when two Server processes use different config paths.
        // Do not support multiple endpoint aliases to the same PG authority.
        let expected =
            self.drive.socket_dir.to_str().ok_or_else(|| {
                Error::Config("Drive requires a UTF-8 PostgreSQL socket path".into())
            })?;
        self.pool()
            .transact(async |tx| {
                let configured: String = tx
                    .query_one("SHOW unix_socket_directories", &[])
                    .await
                    .map_err(unavailable)?
                    .try_get(0)
                    .map_err(unavailable)?;
                let quoted = format!("\"{}\"", expected.replace('"', "\"\""));
                if configured != expected && configured != quoted {
                    return Err(Error::Config(
                        "Drive requires the catalog's one canonical Unix-socket directory".into(),
                    ));
                }
                Ok(())
            })
            .await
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
                let drive = catalog.drive.open_drive(&workspace)?;
                let check = Arc::new(move || {
                    match runtime.block_on(catalog.drive_member(&workspace, &actor, true)) {
                        Ok(true) => Ok(()),
                        Ok(false) => Err(workspace_drive::Error::Denied),
                        Err(_) => Err(workspace_drive::Error::Storage(
                            feature_storage::FeatureStorageError::operation(
                                "Drive catalog authority is unavailable",
                            ),
                        )),
                    }
                });
                let admission = check.clone();
                Ok(drive
                    .with_authorizer(move |_, _| admission())
                    .with_publication_check(move || check()))
            })
            .await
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
            .executor()?
            .run(move || {
                let scope = catalog.drive.scope(&workspace)?;
                let _fence = scope
                    .try_exclusive_effect_fence()
                    .map_err(|_| Error::DbExecutorUnavailable)?;
                runtime.block_on(effect(workspace))
            })
            .await
    }
}
