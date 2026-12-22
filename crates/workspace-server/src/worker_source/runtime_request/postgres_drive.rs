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
#[cfg(all(
    any(test, feature = "test-support"),
    feature = "postgres-catalog-validation"
))]
use std::path::PathBuf;
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, OnceLock},
};

use server_api::{
    RequestActor, ServerRuntimeSource,
    authorization::{
        CoreWorkerExecutionGrant, CoreWorkerGrantSource, OperationAuthorizationRequest,
        PermissionResource, ScopedPermission, WorkerExecutionGrant, canonical_worker_operation,
    },
};
use subjektiv::{SubjectState, SubjektivStore, api::HostOperationContext};
use tokio_postgres::Transaction;
use worker_runtime::identity::RuntimeWorkerRef;
use workspace_drive::Drive;

#[cfg(all(test, feature = "postgres-catalog-validation"))]
use super::catalog::feature_storage_root;
use super::{
    catalog::{HostFeaturePlacement, OpenCatalog, PostgresCatalog},
    membership::{can_access, workspace_access_in_transaction},
    subject_core_grant::{delegated_key_allowed, delegated_origin_subject},
    subject_lifecycle::subject_release_pending,
    subject_policy,
    subject_session::require_body_operation,
    unavailable,
    worker_lifecycle::lock_worker_authority,
    worker_ticket::{current_catalog_worker_allocation, current_core_grant, current_worker_origin},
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

pub(super) async fn check_startup_placement(
    tx: &Transaction<'_>,
    host: Option<&HostFeaturePlacement>,
    mode: OpenCatalog,
) -> Result<()> {
    let expected = host.map(HostFeaturePlacement::binding);
    match (mode, &expected) {
        (OpenCatalog::InitializeEmpty, Some(binding)) => bind_verified_placement(tx, binding).await,
        _ if read_placement(tx).await? == expected => Ok(()),
        _ => Err(misplaced()),
    }
}

impl PostgresCatalog {
    pub(crate) fn has_drive_storage(&self) -> bool {
        self.drive.is_some()
    }

    #[cfg(all(test, feature = "postgres-catalog-validation"))]
    pub async fn bind_drive_storage(
        &mut self,
        root: Option<PathBuf>,
        initialize_empty: bool,
    ) -> Result<()> {
        let host = match root {
            Some(root) => Some(
                DbExecutor::shared()
                    .run(move || {
                        let host = HostFeaturePlacement::new(root)?;
                        host.verify_directories()?;
                        Ok::<_, Error>(Arc::new(host))
                    })
                    .await?,
            ),
            None => None,
        };
        let mode = if initialize_empty {
            OpenCatalog::InitializeEmpty
        } else {
            OpenCatalog::Existing
        };
        self.pool()
            .transact(async |tx| check_startup_placement(tx, host.as_deref(), mode).await)
            .await?;
        if let Some(host) = host {
            self.attach_feature_storage(host);
        }
        Ok(())
    }

    pub(super) fn attach_feature_storage(&mut self, host: Arc<HostFeaturePlacement>) {
        self.native_subjects = Some(super::subject_policy::NativeSubjectPlacement::new(
            host.clone(),
        ));
        self.drive = Some(DrivePlacement {
            host,
            registration: OnceLock::new(),
        });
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
                                let current = catalog
                                    .check_drive_requests(
                                        tx,
                                        &workspace,
                                        &source,
                                        &requested,
                                        reader.as_ref(),
                                        true,
                                    )
                                    .await?;
                                if current != subject {
                                    return Err(denied_worker_drive());
                                }
                                Ok(())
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
        // Reading a saved scoped grant is not a Worker issuance path.
        let allow_saved_scoped = !subject_only;
        let needs_native = self
            .pool()
            .transact(async |tx| {
                match worker_policy_origin(
                    tx,
                    workspace,
                    source,
                    allow_saved_scoped,
                    denied_worker_drive,
                )
                .await?
                {
                    WorkerPolicyOrigin::Account(_) if subject_only => Err(denied_worker_drive()),
                    WorkerPolicyOrigin::Account(grant) => {
                        check_account_operations(
                            tx,
                            workspace,
                            &grant,
                            requests,
                            denied_worker_drive,
                        )
                        .await?;
                        Ok(false)
                    }
                    _ => Ok(true),
                }
            })
            .await?;
        if !needs_native {
            return Ok(None);
        }
        let catalog = self.clone();
        let workspace = workspace.to_owned();
        let source = source.clone();
        let requests = requests.to_vec();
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
                                    Some(native),
                                    allow_saved_scoped,
                                )
                                .await
                        }))
                    })
            })
            .await
    }

    async fn check_drive_requests(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        source: &ServerRuntimeSource,
        requests: &[OperationAuthorizationRequest],
        native: Option<&SubjektivStore>,
        allow_saved_scoped: bool,
    ) -> Result<Option<String>> {
        let origin = worker_policy_origin(
            tx,
            workspace,
            source,
            allow_saved_scoped,
            denied_worker_drive,
        )
        .await?;
        self.check_worker_policy_requests(
            tx,
            workspace,
            source,
            &origin,
            requests,
            native,
            allow_saved_scoped,
            false,
            denied_worker_drive,
        )
        .await
    }

    /// Evaluate exact requests against an origin resolved in this transaction.
    /// The caller must validate request scope and hold the native fence, when
    /// required, through its effect. The two authority lanes are disjoint.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn check_worker_policy_requests(
        &self,
        tx: &Transaction<'_>,
        workspace: &str,
        source: &ServerRuntimeSource,
        origin: &WorkerPolicyOrigin,
        requests: &[OperationAuthorizationRequest],
        native: Option<&SubjektivStore>,
        allow_saved_scoped: bool,
        allow_ticket_aliases: bool,
        denied: fn() -> Error,
    ) -> Result<Option<String>> {
        match (origin, native) {
            (WorkerPolicyOrigin::Account(grant), None) => {
                check_account_operations(tx, workspace, grant, requests, denied).await?;
                Ok(None)
            }
            (WorkerPolicyOrigin::WithoutCore(body), Some(native)) => {
                if allow_saved_scoped {
                    let worker = RuntimeWorkerRef::new(
                        &source.runtime_id,
                        source.worker_id.as_deref().ok_or_else(denied)?,
                    );
                    if native
                        .worker_subject_deleted(&worker.runtime_id, &worker.worker_id)
                        .map_err(crate::server::subjektiv_store_error)?
                    {
                        return Err(denied());
                    }
                    if let Some(grant) = saved_scoped_grant(native, &worker, denied)? {
                        return check_saved_scoped_operations(
                            tx,
                            self,
                            workspace,
                            native,
                            grant,
                            requests,
                            allow_ticket_aliases,
                            denied,
                        )
                        .await
                        .map(Some);
                    }
                }
                let subject = body.as_deref().ok_or_else(denied)?;
                HostOperationContext::validated_body(native, subject, None)?;
                for request in requests {
                    let needed = ScopedPermission {
                        operation: request.operation.clone(),
                        resource: request.resource.clone(),
                    };
                    if allow_ticket_aliases
                        && ticket_reference(workspace, &needed.resource).is_some()
                    {
                        require_body_ticket_operation(
                            tx, self, workspace, subject, &needed, denied,
                        )
                        .await?;
                    } else {
                        require_body_operation(tx, self, workspace, subject, &needed).await?;
                    }
                }
                Ok(Some(subject.to_owned()))
            }
            (WorkerPolicyOrigin::Delegation { subject, grant }, Some(native)) => {
                for request in requests {
                    if !delegated_key_allowed(
                        tx,
                        self,
                        workspace,
                        native,
                        grant,
                        &request.operation,
                    )
                    .await?
                    {
                        return Err(denied());
                    }
                }
                Ok(Some(subject.clone()))
            }
            _ => Err(denied()),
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

/// Only a routing observation until checked again in the effect transaction.
pub(super) enum WorkerPolicyOrigin {
    Account(CoreWorkerExecutionGrant),
    WithoutCore(Option<String>),
    Delegation {
        subject: String,
        grant: CoreWorkerExecutionGrant,
    },
}

impl WorkerPolicyOrigin {
    pub(super) fn requires_native(&self) -> bool {
        !matches!(self, Self::Account(_))
    }
}

fn denied_worker_drive() -> Error {
    Error::WorkspacePermissionDenied("current Worker Drive authority required".into())
}

pub(super) async fn worker_policy_origin(
    tx: &Transaction<'_>,
    workspace: &str,
    source: &ServerRuntimeSource,
    allow_saved_scoped: bool,
    denied: fn() -> Error,
) -> Result<WorkerPolicyOrigin> {
    let worker = source.worker_id.as_deref().ok_or_else(denied)?;
    lock_worker_authority(tx, workspace, worker).await?;
    if allow_saved_scoped
        && current_catalog_worker_allocation(
            tx,
            workspace,
            &crate::worker_source::VerifiedRuntimeRequestSource {
                runtime_id: source.runtime_id.clone(),
                worker_id: source.worker_id.clone(),
                authentication_binding_id: source.authentication_binding_id.clone(),
                token_id_hash: None,
            },
        )
        .await?
        .is_none()
    {
        // The signed Worker is registered but has no create reservation.
        // Core evidence without its reservation is inconsistent, not absent.
        let blocked: bool = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM core_worker_execution_grants WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3)
                     OR EXISTS (SELECT 1 FROM worker_removal_operations WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND state IN ('executing','failed','succeeded'))
                     OR EXISTS (SELECT 1 FROM worker_tombstones WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3)
                     OR EXISTS (SELECT 1 FROM worker_registry_projection_removals WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3)",
                &[&workspace, &source.runtime_id, &worker],
            )
            .await
            .map_err(unavailable)?
            .try_get(0)
            .map_err(unavailable)?;
        if blocked {
            return Err(denied());
        }
        return Ok(WorkerPolicyOrigin::WithoutCore(None));
    }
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
            CoreWorkerGrantSource::Account { .. } => Ok(WorkerPolicyOrigin::Account(grant)),
            CoreWorkerGrantSource::Delegation { .. } => {
                let subject = delegated_origin_subject(tx, workspace, &grant).await?;
                Ok(WorkerPolicyOrigin::Delegation { subject, grant })
            }
            CoreWorkerGrantSource::LaunchPolicy { .. } => Err(denied()),
        };
    }
    let body = match origin.singleton {
        Some(lease)
            if lease
                .key
                .starts_with(crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX)
                && !subject_release_pending(tx, workspace, &lease.worker).await? =>
        {
            crate::server::subjektiv_worker_initialization::subject_body_connection(
                workspace, &lease.key,
            )?
            .subject_id
        }
        Some(_) => return Err(denied()),
        None if allow_saved_scoped => None,
        None => return Err(denied()),
    };
    Ok(WorkerPolicyOrigin::WithoutCore(body))
}

fn saved_scoped_grant(
    native: &SubjektivStore,
    worker: &RuntimeWorkerRef,
    denied: fn() -> Error,
) -> Result<Option<WorkerExecutionGrant>> {
    // Only the native Subject Feature store is authoritative.
    let grant = native
        .worker_execution_grant(&worker.runtime_id, &worker.worker_id)
        .map_err(crate::server::subjektiv_store_error)?;
    if grant.as_ref().is_some_and(|grant| {
        grant.runtime_id != worker.runtime_id || grant.worker_id != worker.worker_id
    }) {
        return Err(denied());
    }
    Ok(grant)
}

#[allow(clippy::too_many_arguments)]
async fn check_saved_scoped_operations(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
    native: &SubjektivStore,
    grant: WorkerExecutionGrant,
    requests: &[OperationAuthorizationRequest],
    allow_ticket_aliases: bool,
    denied: fn() -> Error,
) -> Result<String> {
    let subject = &grant.subject_id;
    if native.scope_id() != workspace {
        return Err(Error::WorkspaceIdMismatch);
    }
    let record = native
        .subject(subject)
        .map_err(crate::server::subjektiv_store_error)?
        .ok_or_else(denied)?;
    if record.id != *subject || record.state != SubjectState::Active {
        return Err(denied());
    }
    subject_policy::policy_lock(tx, workspace, subject, true).await?;
    let policy = subject_policy::current(tx, workspace, subject)
        .await?
        .ok_or_else(denied)?;
    let mut scopes = Vec::new();
    let origin = crate::server::WorkspaceApi::saved_subject_delegation_origin(
        &grant,
        &policy.change_id,
        |worker| saved_scoped_grant(native, worker, denied),
        |scope| {
            scopes.push(scope.clone());
            Ok(())
        },
    )?;
    let key = format!(
        "{}{subject}",
        crate::subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX
    );
    lock_worker_authority(tx, workspace, &origin.worker_id).await?;
    if tx.query_opt(
        "SELECT 1 FROM worker_create_reservations r JOIN worker_singleton_owners o
           ON o.workspace_id=r.workspace_id AND o.runtime_id=r.runtime_id AND o.worker_id=r.worker_id
           AND o.singleton_key=r.singleton_key AND o.generation=r.singleton_generation
         WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3
           AND r.singleton_key=$4 AND r.state<>'removed' AND r.singleton_generation>0
         FOR SHARE OF r,o",
        &[&workspace, &origin.runtime_id, &origin.worker_id, &key],
    )
    .await
    .map_err(unavailable)?
    .is_none() || subject_release_pending(tx, workspace, &origin).await? {
        return Err(denied());
    }

    let placement = catalog
        .native_subjects
        .as_ref()
        .ok_or(Error::DbExecutorUnavailable)?;
    let registry = subject_policy::permission_registry(tx, placement, workspace).await?;
    let host = subject_policy::configured_host(tx, workspace, registry.host()).await?;
    let aliases = match &policy.legacy_constraints {
        Some(constraints) => {
            ticket_resource_aliases(tx, workspace, &scopes, &constraints.delegation).await?
        }
        None => HashMap::new(),
    };
    for scope in &scopes {
        if !crate::subject_policy::canonical_allows(
            &policy,
            scope,
            true,
            subject,
            |op, assignment| {
                let op = canonical_worker_operation(op).unwrap_or(op);
                if !op.contains('.') {
                    return Ok(assignment.is_none());
                }
                crate::subject_policy::key_allowed_with_host(
                    workspace, &registry, &host, op, assignment,
                )
            },
            |granted, requested| {
                Ok(granted.covers(requested)
                    || same_ticket(workspace, &aliases, granted, requested))
            },
        )? {
            return Err(denied());
        }
    }
    // Match aliases only where the caller's existing resource semantics do.
    // They identify the same Ticket; they never widen the leaf's grant.
    let requested_tickets: Vec<_> = requests
        .iter()
        .filter(|request| {
            allow_ticket_aliases && ticket_reference(workspace, &request.resource).is_some()
        })
        .map(|request| ScopedPermission {
            operation: request.operation.clone(),
            resource: request.resource.clone(),
        })
        .collect();
    let aliases =
        ticket_resource_aliases(tx, workspace, &requested_tickets, &grant.permissions).await?;
    if !requests.iter().all(|request| {
        grant.permissions.iter().any(|scope| {
            scope.operation == request.operation
                && (scope.resource.covers(&request.resource)
                    || same_ticket(workspace, &aliases, &scope.resource, &request.resource))
        })
    }) {
        return Err(denied());
    }
    Ok(grant.subject_id)
}

// As with `require_body_operation`, exact current execution policy applies.
// For Ticket operations the retained resource can use a different spelling of
// the same Ticket, but may not cover any other resource.
async fn require_body_ticket_operation(
    tx: &Transaction<'_>,
    catalog: &PostgresCatalog,
    workspace: &str,
    subject: &str,
    needed: &ScopedPermission,
    denied: fn() -> Error,
) -> Result<()> {
    let placement = catalog
        .native_subjects
        .as_ref()
        .ok_or(Error::DbExecutorUnavailable)?;
    subject_policy::policy_lock(tx, workspace, subject, true).await?;
    let policy = subject_policy::current(tx, workspace, subject)
        .await?
        .ok_or_else(denied)?;
    let registry = subject_policy::permission_registry(tx, placement, workspace).await?;
    let host = subject_policy::configured_host(tx, workspace, registry.host()).await?;
    let aliases = match &policy.legacy_constraints {
        Some(constraints)
            if !constraints.execution.iter().any(|granted| {
                granted.operation == needed.operation && granted.resource.covers(&needed.resource)
            }) =>
        {
            ticket_resource_aliases(
                tx,
                workspace,
                std::slice::from_ref(needed),
                &constraints.execution,
            )
            .await?
        }
        _ => HashMap::new(),
    };
    if !crate::subject_policy::canonical_allows(
        &policy,
        needed,
        false,
        subject,
        |op, assignment| {
            crate::subject_policy::key_allowed_with_host(
                workspace, &registry, &host, op, assignment,
            )
        },
        |granted, requested| {
            Ok(granted.covers(requested) || same_ticket(workspace, &aliases, granted, requested))
        },
    )? {
        return Err(denied());
    }
    Ok(())
}

fn ticket_reference<'a>(workspace: &str, resource: &'a PermissionResource) -> Option<&'a str> {
    match resource {
        PermissionResource::Ticket {
            workspace_id,
            ticket_id,
        } if workspace_id == workspace => Some(ticket_id),
        _ => None,
    }
}

fn same_ticket(
    workspace: &str,
    aliases: &HashMap<String, String>,
    granted: &PermissionResource,
    requested: &PermissionResource,
) -> bool {
    let granted = ticket_reference(workspace, granted).and_then(|id| aliases.get(id));
    let requested = ticket_reference(workspace, requested).and_then(|id| aliases.get(id));
    granted.is_some() && granted == requested
}

async fn ticket_resource_aliases(
    tx: &Transaction<'_>,
    workspace: &str,
    scopes: &[ScopedPermission],
    ceiling: &[ScopedPermission],
) -> Result<HashMap<String, String>> {
    let references =
        |scope: &ScopedPermission| ticket_reference(workspace, &scope.resource).map(str::to_owned);
    let mut needed: Vec<_> = scopes.iter().filter_map(references).collect();
    if needed.is_empty() {
        return Ok(HashMap::new());
    }
    needed.extend(ceiling.iter().filter_map(references));
    needed.sort_unstable();
    needed.dedup();
    // Mixed legacy grants can carry Ticket scopes. Resolve only identity
    // metadata, with ordinary aliases taking precedence over old O-keys.
    let rows = tx.query(
        "SELECT reference, min(candidate.ticket_id) FROM unnest($2::text[]) AS refs(reference)
         CROSS JOIN LATERAL (
           WITH ordinary AS (
             SELECT ticket_id FROM typed_tickets WHERE workspace_id=$1 AND (ticket_id=reference OR slug=reference)
             UNION SELECT resource_id FROM workspace_resource_keys
               WHERE workspace_id=$1 AND resource_kind='ticket' AND resource_key=reference
           )
           SELECT ticket_id FROM ordinary
           UNION ALL SELECT ticket_id FROM ticket_objective_origins
             WHERE workspace_id=$1 AND resource_key=reference AND NOT EXISTS (SELECT 1 FROM ordinary)
         ) candidate GROUP BY reference HAVING count(*)=1",
        &[&workspace, &needed],
    )
    .await
    .map_err(unavailable)?;
    rows.into_iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<std::result::Result<_, tokio_postgres::Error>>()
        .map_err(unavailable)
}

async fn check_account_operations(
    tx: &Transaction<'_>,
    workspace: &str,
    grant: &CoreWorkerExecutionGrant,
    requests: &[OperationAuthorizationRequest],
    denied: fn() -> Error,
) -> Result<()> {
    let state = super::workspace_bootstrap::read_config(tx, workspace).await?;
    let operations: Vec<_> = requests
        .iter()
        .map(|request| request.operation.as_str())
        .collect();
    if crate::server::account_grant_allows_operations(workspace, state, grant, &operations)? {
        Ok(())
    } else {
        Err(denied())
    }
}

#[cfg(all(test, feature = "postgres-catalog-validation"))]
#[path = "postgres_drive_tests.rs"]
mod tests;
