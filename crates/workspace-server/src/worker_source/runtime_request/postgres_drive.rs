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
//! suspension/deletion execution. Subject effects acquire the native Subject
//! writer before the Drive lease, as in the SQLite adapter.

#[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
use std::path::Path;
#[cfg(feature = "postgres-catalog-validation")]
use std::path::PathBuf;
use std::{
    future::Future,
    sync::{Arc, OnceLock},
};

use server_api::{
    RequestActor, ServerRuntimeSource,
    authorization::{
        CoreWorkerExecutionGrant, CoreWorkerGrantSource, OperationAuthorizationRequest,
        PermissionResource, ScopedPermission,
    },
};
use subjektiv::{SubjektivStore, api::HostOperationContext};
use tokio_postgres::Transaction;
use workspace_drive::Drive;

#[cfg(all(test, feature = "postgres-catalog-validation"))]
use super::catalog::feature_storage_root;
use super::{
    catalog::{HostFeaturePlacement, PostgresCatalog},
    membership::{can_access, workspace_access_in_transaction},
    subject_core_grant::{delegated_key_allowed, delegated_origin_subject},
    subject_lifecycle::subject_release_pending,
    subject_session::require_body_operation,
    unavailable,
    worker_lifecycle::lock_worker_authority,
    worker_ticket::{current_core_grant, current_worker_origin},
};
#[cfg(all(test, feature = "postgres-catalog-validation"))]
use crate::server::ServerConfig;
use crate::{
    Error, Result,
    db_executor::DbExecutor,
    workspace_drive_host::{drive_blob_root, reject_symlink_ancestors},
};

pub(super) struct DrivePlacement {
    host: Arc<HostFeaturePlacement>,
    registration: OnceLock<crate::RegisteredFeature>,
}

pub(super) type Placement = (String, String);

fn misplaced() -> Error {
    Error::Config("Drive requires the catalog's one bound physical Server data root".into())
}

impl DrivePlacement {
    fn verify_directories(&self) -> Result<()> {
        self.host.verify_directories()
    }

    #[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
    pub(super) fn verify_cutover_source(root: PathBuf, snapshot: &Path) -> Result<Placement> {
        let host = HostFeaturePlacement::new(root)?;
        host.verify_cutover_source(snapshot)?;
        Ok(host.binding())
    }

    fn executor(&self) -> Result<DbExecutor> {
        self.host.executor()
    }

    fn scope(&self, workspace: &str) -> Result<crate::WorkspaceFeatureStorage> {
        self.verify_directories()?;
        drive_blob_root(self.host.root(), workspace)?;
        self.host.workspace_storage(workspace)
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
        let path = drive_blob_root(self.host.root(), workspace)?;
        reject_symlink_ancestors(&path)?;
        let registration = self.registration(&scope)?;
        // Use the same ensure/open as the SQLite Server. Already bound
        // feature files are verified by FeatureStorage; an unused Workspace
        // may still initialize its first Drive on this validated root.
        Drive::open(&scope, registration, &path).map_err(Error::from)
    }
}

async fn read_placement(tx: &tokio_postgres::Transaction<'_>) -> Result<Option<Placement>> {
    tx.query_opt(
        "SELECT data_directory, feature_directory FROM drive_storage_placement WHERE singleton",
        &[],
    )
    .await
    .map_err(unavailable)?
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .transpose()
    .map_err(unavailable)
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

/// Reserve the placement only during explicit empty initialization or offline
/// verification of the old Host catalog. Never infer it from the first caller
/// or require a preexisting per-Workspace Drive to prove Host placement.
#[cfg(feature = "postgres-catalog-validation")]
pub(super) async fn bind_verified_placement(
    tx: &tokio_postgres::Transaction<'_>,
    binding: &Placement,
) -> Result<()> {
    tx.query_one(
        "SELECT 1 FROM catalog_identity WHERE singleton FOR UPDATE",
        &[],
    )
    .await
    .map_err(unavailable)?;
    match read_placement(tx).await? {
        Some(current) if &current == binding => Ok(()),
        Some(_) => Err(misplaced()),
        None => {
            tx.execute(
                "INSERT INTO drive_storage_placement (singleton, data_directory, feature_directory) VALUES(TRUE,$1,$2)",
                &[&binding.0, &binding.1],
            )
            .await
            .map_err(unavailable)?;
            Ok(())
        }
    }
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
        let host = DbExecutor::shared()
            .run(move || {
                let host = HostFeaturePlacement::new(root)?;
                host.verify_directories()?;
                Ok::<_, Error>(Arc::new(host))
            })
            .await?;
        let binding = host.binding();
        if initialize_empty {
            self.pool()
                .transact(async |tx| bind_verified_placement(tx, &binding).await)
                .await?;
        } else if previous.as_ref() != Some(&binding) {
            return Err(misplaced());
        }
        // In isolated validation this cutover binding is the only evidence of
        // the Host feature root. The Subject provider does not use Drive paths.
        self.native_subjects = Some(super::subject_policy::NativeSubjectPlacement::new(
            host.clone(),
        ));
        self.drive = Some(DrivePlacement {
            host,
            registration: OnceLock::new(),
        });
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
        let subject = self
            .require_worker_drive_authority(workspace, source, &requests)
            .await?;
        let runtime = tokio::runtime::Handle::current();
        let catalog = self.clone();
        let workspace = workspace.to_owned();
        let source = source.clone();
        DbExecutor::shared()
            .run(move || {
                let drive = catalog
                    .drive
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?
                    .open_drive(&workspace)?;
                // The initial observation selects the lock order, not the grant.
                let native = subject
                    .as_ref()
                    .map(|_| {
                        catalog
                            .native_subjects
                            .as_ref()
                            .ok_or(Error::DbExecutorUnavailable)?
                            .database(&workspace)
                    })
                    .transpose()?;
                let reader = native
                    .as_ref()
                    .map(|database| {
                        SubjektivStore::from_database(database.query_reader()?)
                            .map_err(crate::server::subjektiv_store_error)
                    })
                    .transpose()?;
                let check = Arc::new(move |project_write: bool| {
                    let current = async {
                        catalog
                            .drive
                            .as_ref()
                            .ok_or(Error::DbExecutorUnavailable)?
                            .verify_directories()?;
                        let mut requested = requests.clone();
                        if project_write && !write {
                            requested.extend(crate::server::DRIVE_WRITE_OPERATIONS.iter().map(
                                |key| OperationAuthorizationRequest {
                                    operation: (*key).into(),
                                    resource: PermissionResource::Workspace {
                                        workspace_id: workspace.clone(),
                                    },
                                },
                            ));
                        }
                        catalog
                            .pool()
                            .transact(async |tx| {
                                catalog
                                    .check_drive_requests(
                                        tx,
                                        &workspace,
                                        &source,
                                        &requested,
                                        subject.as_deref().zip(reader.as_ref()),
                                    )
                                    .await
                            })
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
                    .with_authority_fence(move || {
                        Ok(native.as_ref().map(|db| db.writer_fence()).transpose()?)
                    })
                    .with_authorizer(move |_, projecting| admission(projecting))
                    .with_publication_check(move || check(false)))
            })
            .await
    }

    pub(crate) async fn require_worker_drive_authority(
        self: &Arc<Self>,
        workspace: &str,
        source: &ServerRuntimeSource,
        requests: &[OperationAuthorizationRequest],
    ) -> Result<Option<String>> {
        if self.drive.is_none() {
            return Err(Error::DbExecutorUnavailable);
        }
        self.require_worker_policy_operations(workspace, source, requests, false)
            .await
    }

    pub(crate) async fn require_subject_create_authority(
        self: &Arc<Self>,
        workspace: &str,
        source: &crate::worker_source::VerifiedRuntimeRequestSource,
    ) -> Result<()> {
        let source = ServerRuntimeSource {
            runtime_id: source.runtime_id.clone(),
            worker_id: source.worker_id.clone(),
            authentication_binding_id: source.authentication_binding_id.clone(),
        };
        let request = OperationAuthorizationRequest {
            operation: "worker.create".into(),
            resource: PermissionResource::Workspace {
                workspace_id: workspace.into(),
            },
        };
        self.require_worker_policy_operations(workspace, &source, &[request], true)
            .await?;
        Ok(())
    }

    async fn require_worker_policy_operations(
        self: &Arc<Self>,
        workspace: &str,
        source: &ServerRuntimeSource,
        requests: &[OperationAuthorizationRequest],
        subject_only: bool,
    ) -> Result<Option<String>> {
        for request in requests {
            request.validate().map_err(|_| denied_worker_drive())?;
            if request.resource.workspace_id() != Some(workspace) {
                return Err(denied_worker_drive());
            }
        }
        // Avoid opening a native DB without a current Subject origin.
        let subject = self
            .pool()
            .transact(
                async |tx| match drive_origin(tx, workspace, source).await? {
                    DriveOrigin::Account(_) if subject_only => return Err(denied_worker_drive()),
                    DriveOrigin::Account(grant) => {
                        check_account_drive(tx, workspace, &grant, requests).await?;
                        Ok(None)
                    }
                    DriveOrigin::Subject(subject) | DriveOrigin::Delegation { subject, .. } => {
                        Ok(Some(subject))
                    }
                },
            )
            .await?;
        if let Some(subject) = &subject {
            let catalog = self.clone();
            let workspace = workspace.to_owned();
            let source = source.clone();
            let requests = requests.to_vec();
            let subject = subject.clone();
            let runtime = tokio::runtime::Handle::current();
            self.native_subjects
                .as_ref()
                .ok_or(Error::DbExecutorUnavailable)?
                .executor()?
                .run(move || {
                    catalog
                        .native_subjects
                        .as_ref()
                        .ok_or(Error::DbExecutorUnavailable)?
                        .with_writer_fence(&workspace, |native| {
                            runtime.block_on(catalog.pool().transact(async |tx| {
                                catalog
                                    .check_drive_requests(
                                        tx,
                                        &workspace,
                                        &source,
                                        &requests,
                                        Some((&subject, native)),
                                    )
                                    .await
                            }))
                        })
                })
                .await?;
        }
        Ok(subject)
    }

    async fn check_drive_requests(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        source: &ServerRuntimeSource,
        requests: &[OperationAuthorizationRequest],
        native: Option<(&str, &SubjektivStore)>,
    ) -> Result<()> {
        match (drive_origin(tx, workspace, source).await?, native) {
            (DriveOrigin::Account(grant), None) => {
                check_account_drive(tx, workspace, &grant, requests).await
            }
            (DriveOrigin::Subject(subject), Some((expected, native))) if subject == expected => {
                HostOperationContext::validated_body(native, &subject, None)?;
                for request in requests {
                    let needed = ScopedPermission {
                        operation: request.operation.clone(),
                        resource: request.resource.clone(),
                    };
                    require_body_operation(tx, self, workspace, &subject, &needed).await?;
                }
                Ok(())
            }
            (DriveOrigin::Delegation { subject, grant }, Some((expected, native)))
                if subject == expected =>
            {
                for request in requests {
                    if !delegated_key_allowed(
                        tx,
                        self,
                        workspace,
                        native,
                        &grant,
                        &request.operation,
                    )
                    .await?
                    {
                        return Err(denied_worker_drive());
                    }
                }
                Ok(())
            }
            _ => Err(denied_worker_drive()),
        }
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

enum DriveOrigin {
    Account(CoreWorkerExecutionGrant),
    Subject(String),
    Delegation {
        subject: String,
        grant: CoreWorkerExecutionGrant,
    },
}

fn denied_worker_drive() -> Error {
    Error::WorkspacePermissionDenied("current Worker Drive authority required".into())
}

async fn drive_origin(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &ServerRuntimeSource,
) -> Result<DriveOrigin> {
    let worker = source
        .worker_id
        .as_deref()
        .ok_or_else(denied_worker_drive)?;
    lock_worker_authority(tx, workspace, worker).await?;
    let origin = current_worker_origin(
        tx,
        workspace,
        &source.runtime_id,
        worker,
        &source.authentication_binding_id,
        true,
    )
    .await?;
    if let Some(grant) = current_core_grant(
        tx,
        workspace,
        &source.runtime_id,
        worker,
        &origin.allocation,
    )
    .await?
    {
        return match grant.source {
            CoreWorkerGrantSource::Account { .. } => Ok(DriveOrigin::Account(grant)),
            CoreWorkerGrantSource::Delegation { .. } => {
                let subject = delegated_origin_subject(tx, workspace, &grant).await?;
                Ok(DriveOrigin::Delegation { subject, grant })
            }
            CoreWorkerGrantSource::LaunchPolicy { .. } => Err(denied_worker_drive()),
        };
    }
    let lease = origin.singleton.ok_or_else(denied_worker_drive)?;
    if !lease
        .key
        .starts_with(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
        || subject_release_pending(tx, workspace, &lease.worker).await?
    {
        return Err(denied_worker_drive());
    }
    crate::server::subjektiv_worker_initialization::subject_body_connection(workspace, &lease.key)?
        .subject_id
        .map(DriveOrigin::Subject)
        .ok_or_else(denied_worker_drive)
}

async fn check_account_drive(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &CoreWorkerExecutionGrant,
    requests: &[OperationAuthorizationRequest],
) -> Result<()> {
    let state = super::workspace_bootstrap::read_config(tx, workspace).await?;
    let operations: Vec<_> = requests
        .iter()
        .map(|request| request.operation.as_str())
        .collect();
    if crate::server::account_grant_allows_operations(workspace, state, grant, &operations)? {
        Ok(())
    } else {
        Err(denied_worker_drive())
    }
}

#[cfg(all(test, feature = "postgres-catalog-validation"))]
#[path = "postgres_drive_tests.rs"]
mod tests;
