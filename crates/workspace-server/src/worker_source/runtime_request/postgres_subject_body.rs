//! PostgreSQL admission and settlement for the existing first Subject Body Start.
//! Subject and Journal authority remain in native FeatureStorage. Runtime I/O
//! must not run inside these transactions or the native writer fence.

use std::sync::Arc;

use server_api::SubjectBodyRef;
use tokio_postgres::Transaction;
use worker_runtime::identity::{RuntimeWorkerRef, WorkerId};

use super::{
    catalog::PostgresCatalog,
    feature_worker_launch::{
        NewSubjectFeatureReservation, SubjectFeatureLaunchInput, SubjectFeatureLaunchReplay,
        read_subject_feature_launch_replay, replay_subject_feature_launch,
        reserve_new_subject_feature_launch,
    },
    membership::workspace_access_in_transaction,
    subject_lifecycle::{
        LegacySubjectUse, completed_subject_lifecycle_intent, require_unfenced_subject_use,
        subject_release_pending,
    },
    unavailable,
    worker_lifecycle::{
        allocate_worker_key, lock_worker_authority, mark_create_completed, read_registry_record,
        require_launch_binding, upsert_registry,
    },
};
use crate::{
    Error, Result,
    hosts::{WorkerControlOperation, WorkerSpawnRequest, worker_spawn_create_fingerprint},
    server::{subjektiv_journal::check_start_writer, subjektiv_store_error},
    store::{
        WorkerCreateReservation, WorkerRegistryRecord, WorkerSingletonLease,
        bound_worker_create_fingerprint, worker_resource_id,
    },
};

pub(crate) enum SubjectBodyStartAdmission {
    First { display_name: String },
    Dispatch(WorkerCreateReservation),
    Completed,
    Removed,
    Unresolved,
    Existing,
}

#[derive(PartialEq, Eq)]
pub(crate) struct SubjectBodyCatalogObservation {
    pub(crate) lease: Option<WorkerSingletonLease>,
    pub(crate) registered: Option<(WorkerRegistryRecord, String)>,
    pub(crate) failed_create: bool,
    pub(crate) can_start: bool,
}

impl PostgresCatalog {
    pub(crate) async fn check_subject_body_runtime(
        &self,
        workspace: &str,
        account: &str,
        runtime: &str,
        binding: &str,
    ) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                authorize(tx, workspace, account, false).await?;
                require_launch_binding(tx, workspace, runtime, binding).await
            })
            .await
    }

    pub(crate) async fn read_subject_body(
        self: &Arc<Self>,
        workspace: &str,
        account: &str,
        subject: &str,
    ) -> Result<SubjectBodyCatalogObservation> {
        self.with_subject_body_native(
            workspace,
            account,
            subject,
            false,
            move |catalog, native, workspace, account, subject, handle| {
                let key = singleton_key(subject)?;
                handle.block_on(catalog.pool().transact(async |tx| {
                    let owner = authorize(tx, workspace, account, false).await?;
                    require_unfenced_subject_use(
                        tx,
                        workspace,
                        LegacySubjectUse::for_subject(subject),
                    )
                    .await?;
                    require_active_subject(native, subject)?;
                    let lease = observed_lease(tx, workspace, &key).await?;
                    let (registered, failed_create) = if let Some(lease) = &lease {
                        let registered = registry(tx, workspace, &lease.worker).await?;
                        let failed_create = registered.is_none()
                            && retained_failed_create(tx, workspace, lease).await?
                            && native
                                .journal_body_is_unpublished(
                                    subject,
                                    &lease.worker.runtime_id,
                                    &lease.worker.worker_id,
                                )
                                .map_err(|error| Error::Store(error.to_string()))?;
                        (registered, failed_create)
                    } else {
                        (None, false)
                    };
                    let can_start =
                        owner && lease.is_none() && !has_history(tx, workspace, &key).await?;
                    Ok(SubjectBodyCatalogObservation {
                        lease,
                        registered,
                        failed_create,
                        can_start,
                    })
                }))
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn read_subject_body_start(
        self: &Arc<Self>,
        workspace: &str,
        account: &str,
        subject: &str,
        runtime_id: &str,
        binding_id: &str,
        operation: &WorkerControlOperation,
        expected: Option<&SubjectBodyRef>,
    ) -> Result<SubjectBodyStartAdmission> {
        let runtime_id = runtime_id.to_owned();
        let binding_id = binding_id.to_owned();
        let operation = operation.clone();
        let expected = expected.cloned();
        self.with_subject_body_native(
            workspace,
            account,
            subject,
            true,
            move |catalog, native, workspace, account, subject, handle| {
                let key = singleton_key(subject)?;
                handle.block_on(catalog.pool().transact(async |tx| {
                    authorize(tx, workspace, account, true).await?;
                    let allocation = format!("manual:{}", operation.operation_id);
                    require_unfenced_subject_use(
                        tx,
                        workspace,
                        LegacySubjectUse {
                            subject: Some(subject),
                            allocation_key: Some(&allocation),
                            ..LegacySubjectUse::default()
                        },
                    )
                    .await?;
                    let record = require_active_subject(native, subject)?;
                    if let Some(replay) = replay(
                        tx,
                        native,
                        workspace,
                        subject,
                        &key,
                        &runtime_id,
                        &binding_id,
                        &operation,
                    )
                    .await?
                    {
                        return Ok(replay);
                    }
                    let current = observed_lease(tx, workspace, &key).await?;
                    if let Some(expected) = expected.as_ref() {
                        if !current.as_ref().is_some_and(|lease| {
                            expected.runtime_id == lease.worker.runtime_id
                                && expected.worker_id == lease.worker.worker_id
                                && expected.generation == lease.generation.to_string()
                        }) {
                            return Err(Error::SubjectBodySuperseded);
                        }
                        return Ok(SubjectBodyStartAdmission::Existing);
                    }
                    admit_first(tx, native, workspace, subject, &key, current.as_ref()).await?;
                    require_launch_binding(tx, workspace, &runtime_id, &binding_id).await?;
                    Ok(SubjectBodyStartAdmission::First {
                        display_name: record.role.as_str().into(),
                    })
                }))
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn reserve_subject_body(
        self: &Arc<Self>,
        workspace: &str,
        account: &str,
        subject: &str,
        runtime_id: &str,
        binding_id: &str,
        operation: &WorkerControlOperation,
        display_name: &str,
        profile: &str,
        spawn: &WorkerSpawnRequest,
    ) -> Result<SubjectBodyStartAdmission> {
        let runtime_id = runtime_id.to_owned();
        let binding_id = binding_id.to_owned();
        let operation = operation.clone();
        let display_name = display_name.to_owned();
        let profile = profile.to_owned();
        let spawn = spawn.clone();
        self.with_subject_body_native(
            workspace,
            account,
            subject,
            true,
            move |catalog, native, workspace, account, subject, handle| {
                let key = singleton_key(subject)?;
                handle.block_on(catalog.pool().transact(async |tx| {
                    authorize(tx, workspace, account, true).await?;
                    let allocation = format!("manual:{}", operation.operation_id);
                    require_unfenced_subject_use(
                        tx,
                        workspace,
                        LegacySubjectUse {
                            subject: Some(subject),
                            allocation_key: Some(&allocation),
                            ..LegacySubjectUse::default()
                        },
                    )
                    .await?;
                    let record = require_active_subject(native, subject)?;
                    if let Some(replay) = replay(
                        tx,
                        native,
                        workspace,
                        subject,
                        &key,
                        &runtime_id,
                        &binding_id,
                        &operation,
                    )
                    .await?
                    {
                        return Ok(replay);
                    }
                    let current = observed_lease(tx, workspace, &key).await?;
                    admit_first(tx, native, workspace, subject, &key, current.as_ref()).await?;
                    if record.role.as_str() != display_name {
                        return Err(Error::RepositoryConflict(
                            "Subject role changed before Start admission".into(),
                        ));
                    }
                    let bundle = spawn.resolved_config_bundle.as_ref().ok_or_else(|| {
                        Error::Config("Subject body has no resolved Profile bundle".into())
                    })?;
                    let manifest =
                        crate::profile_settings::resolve_profile_manifest_from_config_bundle(
                            bundle, &profile,
                        )?;
                    if !manifest.plugins.selections.is_empty() {
                        return Err(Error::InvalidInput(
                            "Plugin-backed Subject Body Start is not connected to this catalog"
                                .into(),
                        ));
                    }
                    let attachment = native
                        .authorize_worker_attachment(subject, &manifest)
                        .map_err(subjektiv_store_error)?;
                    if attachment.singleton_key != key
                        || spawn.singleton_key.as_deref() != Some(key.as_str())
                    {
                        return Err(Error::WorkspacePermissionDenied(
                            "Subject attachment does not match the reserved singleton".into(),
                        ));
                    }
                    let row = tx
                        .query_opt(
                            "SELECT language FROM subjektiv_memory_settings WHERE workspace_id=$1",
                            &[&workspace],
                        )
                        .await
                        .map_err(unavailable)?
                        .ok_or_else(|| {
                            Error::Store("Subjektiv Memory settings are missing".into())
                        })?;
                    let settings = manifest::SubjektivMemorySettingsSnapshot {
                        workspace_id: workspace.into(),
                        language: row.try_get(0).map_err(unavailable)?,
                    };
                    let initialization = &spawn.resolved_feature_initialization;
                    let initialization_json =
                        serde_json::to_string(initialization).map_err(|_| {
                            Error::Store("Feature initialization could not be encoded".into())
                        })?;
                    let request_fingerprint =
                        worker_spawn_create_fingerprint(&spawn).map_err(Error::Config)?;
                    let create_fingerprint = bound_worker_create_fingerprint(
                        &request_fingerprint,
                        workspace,
                        Some(&settings),
                        &initialization_json,
                    );
                    let worker_id = WorkerId::now_v7();
                    let worker = RuntimeWorkerRef::new(&runtime_id, worker_id.to_string());
                    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
                    require_unfenced_subject_use(
                        tx,
                        workspace,
                        LegacySubjectUse {
                            worker: Some(&worker),
                            ..LegacySubjectUse::default()
                        },
                    )
                    .await?;
                    require_launch_binding(tx, workspace, &runtime_id, &binding_id).await?;
                    allocate_worker_key(tx, workspace, &worker).await?;
                    let reservation = reserve_new_subject_feature_launch(
                        tx,
                        workspace,
                        &NewSubjectFeatureReservation {
                            runtime: &runtime_id,
                            worker_id,
                            singleton_key: &key,
                            create_fingerprint: &create_fingerprint,
                            memory_settings: &settings,
                        },
                        &SubjectFeatureLaunchInput {
                            operation: &operation.operation_id,
                            caller_fingerprint: &operation.input_fingerprint,
                            request_fingerprint: &request_fingerprint,
                            profile: &profile,
                            bundle,
                            initialization,
                        },
                    )
                    .await?;
                    Ok(SubjectBodyStartAdmission::Dispatch(reservation))
                }))
            },
        )
        .await
    }

    /// Called only with the launch reservation from this invocation and a
    /// matching direct Runtime acceptance. Neither lookup nor replay calls it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn complete_subject_body_start(
        self: &Arc<Self>,
        workspace: &str,
        account: &str,
        subject: &str,
        binding_id: &str,
        operation: &WorkerControlOperation,
        reservation: &WorkerCreateReservation,
        record: &WorkerRegistryRecord,
    ) -> Result<()> {
        let binding_id = binding_id.to_owned();
        let operation = operation.clone();
        let reservation = reservation.clone();
        let record = record.clone();
        self.with_subject_body_native(workspace, account, subject, true, move |catalog, native, workspace, account, subject, handle| {
            let lease = reservation.singleton.as_ref().ok_or(Error::SubjectBodySuperseded)?;
            if lease.key != singleton_key(subject)? || lease.worker != record.worker || record.workspace_id != workspace {
                return Err(Error::SubjectBodySuperseded);
            }
            handle.block_on(catalog.pool().transact(async |tx| {
                authorize(tx, workspace, account, true).await?;
                require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(lease)).await?;
                require_active_subject(native, subject)?;
                let saved = replay_subject_feature_launch(tx, workspace, lease, &operation.operation_id, &operation.input_fingerprint)
                    .await?.ok_or(Error::SubjectBodySuperseded)?;
                if saved.profile.allocation_key != format!("manual:{}", operation.operation_id)
                    || saved.reservation != reservation
                    || record.profile.as_deref() != Some(saved.profile.profile.as_str()) {
                    return Err(Error::SubjectBodySuperseded);
                }
                require_launch_binding(tx, workspace, &lease.worker.runtime_id, &binding_id).await?;
                if subject_release_pending(tx, workspace, &lease.worker).await? {
                    return Err(Error::RepositoryConflict("Subject release or recovery fences Body Start completion".into()));
                }
                check_start_writer(native, subject, Some(lease))?;
                if tx.query_opt(
                    "SELECT 1 FROM worker_create_reservations WHERE workspace_id=$1 AND allocation_key=$2
                        AND runtime_id=$3 AND worker_id=$4 AND state='reserved' AND startup_failure_json IS NULL",
                    &[&workspace, &saved.profile.allocation_key, &lease.worker.runtime_id, &lease.worker.worker_id],
                ).await.map_err(unavailable)?.is_none() {
                    return Err(Error::RepositoryConflict("Subject Body Start reservation is not pending".into()));
                }
                upsert_registry(tx, &record).await?;
                mark_create_completed(tx, workspace, &record.worker).await
            }))
        }).await
    }

    /// Keep typed startup evidence on only this reservation. Persistence is not
    /// terminalization, cleanup proof, nor permission to replay Runtime create.
    pub(crate) async fn save_subject_body_start_failure(
        &self,
        workspace: &str,
        operation: &WorkerControlOperation,
        reservation: &WorkerCreateReservation,
        encoded: &str,
    ) -> Result<bool> {
        let lease = reservation
            .singleton
            .as_ref()
            .ok_or(Error::SubjectBodySuperseded)?;
        let allocation = format!("manual:{}", operation.operation_id);
        self.pool().transact(async |tx| {
            lock_worker_authority(tx, workspace, &lease.worker.worker_id).await?;
            let mut target = LegacySubjectUse::for_lease(lease);
            target.allocation_key = Some(&allocation);
            require_unfenced_subject_use(tx, workspace, target).await?;
            Ok(tx.execute(
                "UPDATE worker_create_reservations r SET startup_failure_json=$6
                 WHERE r.workspace_id=$1 AND r.allocation_key=$2 AND r.runtime_id=$3 AND r.worker_id=$4
                   AND r.create_fingerprint=$5 AND r.state='reserved' AND r.startup_failure_json IS NULL
                   AND EXISTS (SELECT 1 FROM worker_create_operation_bindings b
                       WHERE b.workspace_id=r.workspace_id AND b.allocation_key=r.allocation_key
                         AND b.operation_id=$7 AND b.caller_fingerprint=$8)",
                &[&workspace, &allocation, &lease.worker.runtime_id, &lease.worker.worker_id,
                    &reservation.create_fingerprint, &encoded, &operation.operation_id, &operation.input_fingerprint],
            ).await.map_err(unavailable)? == 1)
        }).await
    }

    async fn with_subject_body_native<T: Send + 'static>(
        self: &Arc<Self>,
        workspace: &str,
        account: &str,
        subject: &str,
        write: bool,
        action: impl FnOnce(
            &PostgresCatalog,
            &subjektiv::SubjektivStore,
            &str,
            &str,
            &str,
            &tokio::runtime::Handle,
        ) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        if workspace.contains('\0') || account.contains('\0') {
            return Err(Error::WorkspaceIdMismatch);
        }
        // Do not open a native store for an unauthorized caller. Check again in
        // the effect transaction after waiting for the native writer fence.
        self.pool()
            .transact(async |tx| authorize(tx, workspace, account, write).await)
            .await?;
        let placement = self
            .native_subjects
            .as_ref()
            .ok_or(Error::DbExecutorUnavailable)?;
        let executor = placement.executor()?;
        let workspace = workspace.to_owned();
        let account = account.to_owned();
        let subject = subject.to_owned();
        let catalog = self.clone();
        let handle = tokio::runtime::Handle::current();
        executor
            .run(move || {
                let placement = catalog
                    .native_subjects
                    .as_ref()
                    .ok_or(Error::DbExecutorUnavailable)?;
                placement.with_writer_fence(&workspace, |native| {
                    action(&catalog, native, &workspace, &account, &subject, &handle)
                })
            })
            .await
    }
}

async fn authorize(
    tx: &Transaction<'_>,
    workspace: &str,
    account: &str,
    write: bool,
) -> Result<bool> {
    if !workspace_access_in_transaction(tx, workspace, account).await? {
        return Err(Error::WorkspacePermissionDenied(
            "Workspace membership required".into(),
        ));
    }
    let owner: bool = tx.query_one(
        "SELECT owner_account_id=$2 FROM workspaces WHERE workspace_id=$1 AND state='active' FOR SHARE",
        &[&workspace, &account],
    ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
    if write && !owner {
        return Err(Error::WorkspacePermissionDenied(
            "Subject Body Start requires the active Workspace owner".into(),
        ));
    }
    Ok(owner)
}

fn require_active_subject(
    native: &subjektiv::SubjektivStore,
    subject: &str,
) -> Result<subjektiv::SubjectRecord> {
    let record = native
        .subject(subject)
        .map_err(subjektiv_store_error)?
        .ok_or_else(|| Error::SubjektivSubjectNotFound(subject.into()))?;
    if record.state != subjektiv::SubjectState::Active {
        return Err(Error::WorkspacePermissionDenied(
            "Subject is no longer active".into(),
        ));
    }
    Ok(record)
}

fn singleton_key(subject: &str) -> Result<String> {
    if subject.contains('\0') {
        return Err(Error::InvalidInput("invalid Subject identity".into()));
    }
    crate::subjektiv::subject_worker_singleton_key(subject)
        .map_err(|error| Error::InvalidInput(error.to_string()))
}

async fn current_lease(
    tx: &Transaction<'_>,
    workspace: &str,
    key: &str,
) -> Result<Option<WorkerSingletonLease>> {
    tx.query_opt(
        "SELECT runtime_id, worker_id, generation FROM worker_singleton_owners WHERE workspace_id=$1 AND singleton_key=$2",
        &[&workspace, &key],
    ).await.map_err(unavailable)?.map(|row| {
        let generation: i64 = row.try_get(2).map_err(unavailable)?;
        Ok(WorkerSingletonLease {
            key: key.into(),
            worker: RuntimeWorkerRef::new(row.try_get::<_, &str>(0).map_err(unavailable)?, row.try_get::<_, &str>(1).map_err(unavailable)?),
            generation: u64::try_from(generation).ok().filter(|value| *value > 0)
                .ok_or_else(|| Error::Store("Invalid Subject singleton generation".into()))?,
        })
    }).transpose()
}

// Completed Subject lifecycle evidence hides only its exact removed owner,
// not a pending intent, missing row, or successful observation of a successor.
async fn observed_lease(
    tx: &Transaction<'_>,
    workspace: &str,
    key: &str,
) -> Result<Option<WorkerSingletonLease>> {
    let Some(lease) = current_lease(tx, workspace, key).await? else {
        return Ok(None);
    };
    lock_worker_authority(tx, workspace, &lease.worker.worker_id).await?;
    require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(&lease)).await?;
    if current_lease(tx, workspace, key).await?.as_ref() != Some(&lease) {
        return Err(Error::RepositoryConflict(
            "Subject body changed during observation; reload its current state".into(),
        ));
    }
    let generation = i64::try_from(lease.generation)
        .map_err(|_| Error::Store("Invalid Subject singleton generation".into()))?;
    let removed = tx
        .query_opt(
            "SELECT create_fingerprint FROM worker_create_reservations
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND singleton_key=$4
           AND singleton_generation=$5 AND state='removed'",
            &[
                &workspace,
                &lease.worker.runtime_id,
                &lease.worker.worker_id,
                &key,
                &generation,
            ],
        )
        .await
        .map_err(unavailable)?;
    if let Some(row) = removed {
        let fingerprint: &str = row.try_get(0).map_err(unavailable)?;
        if completed_subject_lifecycle_intent(tx, workspace, &lease, fingerprint).await? {
            return Ok(None);
        }
    }
    Ok(Some(lease))
}

async fn has_history(tx: &Transaction<'_>, workspace: &str, key: &str) -> Result<bool> {
    Ok(tx.query_opt(
        "SELECT 1 FROM worker_create_reservations WHERE workspace_id=$1 AND singleton_key=$2 LIMIT 1",
        &[&workspace, &key],
    ).await.map_err(unavailable)?.is_some())
}

async fn admit_first(
    tx: &Transaction<'_>,
    native: &subjektiv::SubjektivStore,
    workspace: &str,
    subject: &str,
    key: &str,
    current: Option<&WorkerSingletonLease>,
) -> Result<()> {
    if current.is_some() {
        return Err(Error::SubjectBodySuperseded);
    }
    check_start_writer(native, subject, None)?;
    if has_history(tx, workspace, key).await? {
        return Err(Error::RepositoryConflict("Subject has a prior reservation; release or recovery and replacement are not available on this catalog".into()));
    }
    Ok(())
}

async fn registry(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Option<(WorkerRegistryRecord, String)>> {
    tx.query_opt(
        "SELECT w.*, k.resource_key FROM worker_registry w JOIN workspace_resource_keys k
           ON k.workspace_id=w.workspace_id AND k.resource_kind='worker' AND k.resource_id=$4
         WHERE w.workspace_id=$1 AND w.runtime_id=$2 AND w.worker_id=$3",
        &[
            &workspace,
            &worker.runtime_id,
            &worker.worker_id,
            &worker_resource_id(worker),
        ],
    )
    .await
    .map_err(unavailable)?
    .map(|row| {
        Ok((
            read_registry_record(&row)?,
            row.try_get("resource_key").map_err(unavailable)?,
        ))
    })
    .transpose()
}

async fn retained_failed_create(
    tx: &Transaction<'_>,
    workspace: &str,
    lease: &WorkerSingletonLease,
) -> Result<bool> {
    let generation = i64::try_from(lease.generation)
        .map_err(|_| Error::Store("Invalid Subject singleton generation".into()))?;
    Ok(tx
        .query_opt(
            "SELECT 1 FROM worker_create_reservations r
         WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3 AND r.singleton_key=$4
            AND r.singleton_generation=$5 AND r.state='removed'
            AND NOT EXISTS (SELECT 1 FROM worker_registry w WHERE w.workspace_id=r.workspace_id
                   AND w.runtime_id=r.runtime_id AND w.worker_id=r.worker_id)",
            &[
                &workspace,
                &lease.worker.runtime_id,
                &lease.worker.worker_id,
                &lease.key,
                &generation,
            ],
        )
        .await
        .map_err(unavailable)?
        .is_some())
}

#[allow(clippy::too_many_arguments)]
async fn replay(
    tx: &Transaction<'_>,
    native: &subjektiv::SubjektivStore,
    workspace: &str,
    subject: &str,
    key: &str,
    runtime_id: &str,
    binding_id: &str,
    operation: &WorkerControlOperation,
) -> Result<Option<SubjectBodyStartAdmission>> {
    let outcome = read_subject_feature_launch_replay(
        tx,
        workspace,
        key,
        &operation.operation_id,
        &operation.input_fingerprint,
    )
    .await?;
    Ok(Some(match outcome {
        SubjectFeatureLaunchReplay::Missing => return Ok(None),
        SubjectFeatureLaunchReplay::Removed { .. } => SubjectBodyStartAdmission::Removed,
        SubjectFeatureLaunchReplay::Unresolved => SubjectBodyStartAdmission::Unresolved,
        SubjectFeatureLaunchReplay::Current(saved) => {
            let lease = saved
                .reservation
                .singleton
                .as_ref()
                .ok_or(Error::SubjectBodySuperseded)?;
            require_unfenced_subject_use(tx, workspace, LegacySubjectUse::for_lease(lease)).await?;
            if lease.worker.runtime_id != runtime_id {
                return Err(Error::RepositoryConflict(
                    "Subject Body Start belongs to a different Runtime".into(),
                ));
            }
            require_launch_binding(tx, workspace, runtime_id, binding_id).await?;
            check_start_writer(native, subject, Some(lease))?;
            if registry(tx, workspace, &lease.worker).await?.is_none() {
                return Ok(Some(SubjectBodyStartAdmission::Unresolved));
            }
            SubjectBodyStartAdmission::Completed
        }
    }))
}
