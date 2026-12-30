//! Frozen Feature-owned create evidence. An operation alias names an existing
//! reservation; it is not a grant, launch receipt, or Subject-body admission.

use protocol::feature_initialization::FeatureInitializations;
use subjektiv_api::worker_initialization::{
    FEATURE_ID, ResolvedWorkerConnection, VERSION, WorkerConnectionKind,
};
use tokio_postgres::{Row, Transaction};
use worker::feature::contracts::WorkerManagementOwnerConnection;
use worker_runtime::{
    config_bundle::ConfigBundle,
    identity::{RuntimeWorkerRef, WorkerId},
};

use super::{
    subject_lifecycle::{LegacySubjectUse, require_unfenced_subject_use},
    subject_plugin_read::load_worker_plugin_plan,
    unavailable,
    worker_lifecycle::lock_worker_authority,
};
use crate::{
    Error, Result,
    auth::now_rfc3339,
    store::{
        WorkerCreateReservation, WorkerSingletonLease,
        feature_initialization::{CreateEvidence, decode_saved, require_binding},
        validate_identifier, validate_worker_singleton_key, worker_resource_id,
    },
    subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct BoundFeatureWorkerProfile {
    pub(super) allocation_key: String,
    pub(super) profile: String,
    pub(super) bundle: ConfigBundle,
}

impl BoundFeatureWorkerProfile {
    /// Semantic equality at replay admission. Binding also checks the exact
    /// persisted JSON bytes, as in SQLite.
    pub(super) fn require_same_profile(&self, profile: &str, bundle: &ConfigBundle) -> Result<()> {
        if self.profile != profile || &self.bundle != bundle {
            return Err(Error::RepositoryConflict(
                "Worker create operation has different frozen Profile input; reread the saved launch"
                    .into(),
            ));
        }
        Ok(())
    }
}

/// Resolve an alias before falling back to the input verbatim. This does not
/// check the fingerprint or reservation state and must not admit a replay.
pub(super) async fn allocation_for_operation(
    tx: &Transaction<'_>,
    workspace: &str,
    operation_or_allocation: &str,
) -> Result<String> {
    tx.query_opt(
        "SELECT allocation_key FROM worker_create_operation_bindings
         WHERE workspace_id=$1 AND operation_id=$2",
        &[&workspace, &operation_or_allocation],
    )
    .await
    .map_err(unavailable)?
    .map_or_else(
        || Ok(operation_or_allocation.to_owned()),
        |row| row.try_get(0).map_err(unavailable),
    )
}

/// A public operation aliases frozen evidence, not a new grant or an allow.
#[derive(Debug)]
pub(super) struct SavedFeatureWorkerLaunch {
    pub(super) profile: BoundFeatureWorkerProfile,
    pub(super) initialization: FeatureInitializations,
}

/// Read the exact alias and its original reservation together, including when
/// a second public operation reused the same singleton. A caller must still
/// recheck identity and current authority under admission.
pub(super) async fn saved_feature_worker_launch(
    tx: &Transaction<'_>,
    workspace: &str,
    operation: &str,
    caller_fingerprint: &str,
) -> Result<Option<SavedFeatureWorkerLaunch>> {
    let Some(row) = tx
        .query_opt(
            "SELECT r.runtime_id,r.worker_id,r.state,r.request_fingerprint,r.create_fingerprint,
                    r.initialization_binding,r.feature_initialization_json,r.subjektiv_memory_language,
                    b.allocation_key,b.caller_fingerprint,b.profile,b.config_bundle_json
             FROM worker_create_operation_bindings b
             LEFT JOIN worker_create_reservations r
               ON r.workspace_id=b.workspace_id AND r.allocation_key=b.allocation_key
             WHERE b.workspace_id=$1 AND b.operation_id=$2",
            &[&workspace, &operation],
        )
        .await
        .map_err(unavailable)?
    else {
        return Ok(None);
    };
    let saved_caller: &str = row.try_get(9).map_err(unavailable)?;
    if saved_caller != caller_fingerprint {
        return Err(Error::RepositoryConflict(
            "creation operation reused with different full input".into(),
        ));
    }
    let state: Option<&str> = row.try_get(2).map_err(unavailable)?;
    if state.is_none() {
        return Err(Error::Store(
            "saved Feature launch has no create reservation".into(),
        ));
    }
    // As in SQLite, deny an unbound initialization before returning any
    // frozen Profile evidence for replay.
    let initialization = decode_initialization(tx, workspace, &row, false).await?;
    let profile = decode_profile(
        workspace,
        row.try_get(8).map_err(unavailable)?,
        row.try_get(10).map_err(unavailable)?,
        row.try_get(11).map_err(unavailable)?,
        "saved Feature launch Profile",
    )?;
    Ok(Some(SavedFeatureWorkerLaunch {
        profile,
        initialization,
    }))
}

/// Read the frozen Profile for the exact Worker, not proof that it is the
/// current Subject body. Compare all distinct bindings in one snapshot; aliases
/// with inconsistent allocation/Profile/JSON cannot select a launch by order.
pub(super) async fn bound_feature_worker_profile(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Option<BoundFeatureWorkerProfile>> {
    let rows = tx
        .query(
            "SELECT DISTINCT r.allocation_key,b.profile,b.config_bundle_json
             FROM worker_create_reservations r
             JOIN worker_create_operation_bindings b
               ON b.workspace_id=r.workspace_id AND b.allocation_key=r.allocation_key
             WHERE r.workspace_id=$1 AND r.runtime_id=$2 AND r.worker_id=$3 AND r.state<>'removed'
             LIMIT 2",
            &[&workspace, &worker.runtime_id, &worker.worker_id],
        )
        .await
        .map_err(unavailable)?;
    match rows.as_slice() {
        [] => Ok(None),
        [row] => decode_profile(
            workspace,
            row.try_get(0).map_err(unavailable)?,
            row.try_get(1).map_err(unavailable)?,
            row.try_get(2).map_err(unavailable)?,
            "bound Feature Worker Profile",
        )
        .map(Some),
        _ => Err(Error::Store(
            "inconsistent bound Feature Worker Profile evidence".into(),
        )),
    }
}

/// Recover frozen initialization from the canonical saved allocation, not
/// the public alias. The caller must still verify current launch authority.
pub(super) async fn saved_worker_feature_initialization(
    tx: &Transaction<'_>,
    workspace: &str,
    allocation: &str,
) -> Result<Option<FeatureInitializations>> {
    let saved = tx
        .query_opt(
            "SELECT runtime_id,worker_id,state,request_fingerprint,create_fingerprint,
                initialization_binding,feature_initialization_json,subjektiv_memory_language
         FROM worker_create_reservations WHERE workspace_id=$1 AND allocation_key=$2",
            &[&workspace, &allocation],
        )
        .await
        .map_err(unavailable)?;
    match saved {
        Some(row) => decode_initialization(tx, workspace, &row, false)
            .await
            .map(Some),
        None => Ok(None),
    }
}

/// Immutable Worker origin evidence. A removed origin is not replay authority.
pub(super) async fn worker_feature_initializations(
    tx: &Transaction<'_>,
    workspace: &str,
    worker: &RuntimeWorkerRef,
) -> Result<Option<FeatureInitializations>> {
    let saved = tx.query_opt(
        "SELECT runtime_id,worker_id,state,request_fingerprint,create_fingerprint,
                initialization_binding,feature_initialization_json,subjektiv_memory_language
         FROM worker_create_reservations
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 AND feature_initialization_json IS NOT NULL",
        &[&workspace, &worker.runtime_id, &worker.worker_id],
    ).await.map_err(unavailable)?;
    match saved {
        Some(row) => decode_initialization(tx, workspace, &row, true)
            .await
            .map(Some),
        None => Ok(None),
    }
}

async fn decode_initialization(
    tx: &Transaction<'_>,
    workspace: &str,
    row: &Row,
    retained: bool,
) -> Result<FeatureInitializations> {
    if !retained {
        require_non_removed(row.try_get(2).map_err(unavailable)?)?;
    }
    let request: &str = row
        .try_get::<_, Option<&str>>(3)
        .map_err(unavailable)?
        .ok_or_else(|| Error::Store("original Worker create request fingerprint missing".into()))?;
    let worker = RuntimeWorkerRef::new(
        row.try_get::<_, &str>(0).map_err(unavailable)?,
        row.try_get::<_, &str>(1).map_err(unavailable)?,
    );
    let (initialization, canonical) = decode_saved(row.try_get(6).map_err(unavailable)?)?;
    // As in SQLite, both missing and sealed empty selections contribute no
    // fingerprint here. A Released plan still binds the original evidence.
    let plan = load_worker_plugin_plan(tx, workspace, &worker.runtime_id, &worker.worker_id)
        .await?
        .flatten();
    let expected = CreateEvidence {
        workspace,
        worker: &worker,
        request,
        create: row.try_get(4).map_err(unavailable)?,
        initialization: &canonical,
        memory_language: row.try_get(7).map_err(unavailable)?,
        plugin_plan: plan.as_ref().map(|plan| plan.fingerprint.as_str()),
    }
    .fingerprint();
    require_binding(row.try_get(5).map_err(unavailable)?, &expected)?;
    Ok(initialization)
}

/// A currently held reservation and its frozen Feature evidence. This is not
/// a Runtime liveness observation or permission to send a create command.
#[derive(Debug)]
pub(super) struct CurrentSubjectFeatureLaunch {
    pub(super) profile: BoundFeatureWorkerProfile,
    pub(super) request_fingerprint: String,
    pub(super) reservation: WorkerCreateReservation,
}

/// Compare the exact lease admitted by the caller to both stored rows, while
/// holding the same Worker fence as PG lifecycle writes. No owner discovery or
/// successor selection here: a changed owner/generation requires readmission.
pub(super) async fn current_subject_feature_launch(
    tx: &Transaction<'_>,
    workspace: &str,
    expected: &WorkerSingletonLease,
) -> Result<CurrentSubjectFeatureLaunch> {
    validate_subject_singleton_key(&expected.key)?;
    let generation = i64::try_from(expected.generation)
        .ok()
        .filter(|generation| *generation > 0)
        .ok_or_else(|| Error::InvalidInput("Invalid Subject singleton generation".into()))?;
    let worker = &expected.worker;
    let worker_id = worker.worker_id.parse::<WorkerId>().map_err(|_| {
        Error::InvalidInput("Subject singleton lease must name a UUIDv7 Worker".into())
    })?;
    if worker_id.to_string() != worker.worker_id {
        return Err(Error::InvalidInput(
            "Subject singleton lease must use the canonical Worker ID".into(),
        ));
    }
    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
    let row = tx
        .query_opt(
            "SELECT r.runtime_id,r.worker_id,r.state,r.request_fingerprint,r.create_fingerprint,
                    r.initialization_binding,r.feature_initialization_json,r.subjektiv_memory_language,
                    r.allocation_key
             FROM worker_singleton_owners o
             JOIN worker_create_reservations r
               ON r.workspace_id=o.workspace_id AND r.runtime_id=o.runtime_id AND r.worker_id=o.worker_id
               AND r.singleton_key=o.singleton_key AND r.singleton_generation=o.generation
             WHERE o.workspace_id=$1 AND o.singleton_key=$2 AND o.runtime_id=$3 AND o.worker_id=$4
               AND o.generation=$5
             FOR NO KEY UPDATE OF r, o",
            &[
                &workspace,
                &expected.key,
                &worker.runtime_id,
                &worker.worker_id,
                &generation,
            ],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| Error::RepositoryConflict(
            "worker_singleton_fenced: exact Subject lease or reservation is no longer current".into(),
        ))?;
    require_non_removed(row.try_get(2).map_err(unavailable)?)?;
    let allocation: &str = row.try_get(8).map_err(unavailable)?;
    if !allocation.starts_with("manual:") {
        return Err(Error::RepositoryConflict(
            "Subject singleton does not own a manual Feature create reservation".into(),
        ));
    }
    // Do not retrofit a Profile onto a live legacy owner that has none.
    let profile = bound_feature_worker_profile(tx, workspace, worker)
        .await?
        .filter(|profile| profile.allocation_key == allocation)
        .ok_or_else(|| Error::RepositoryConflict(
            "worker_create_legacy_profile_missing: live Subject singleton has no original frozen Backend Profile evidence".into(),
        ))?;
    let initialization = decode_initialization(tx, workspace, &row, false).await?;
    require_subject_body_initialization(workspace, &expected.key, &initialization)?;
    let request_fingerprint = row
        .try_get::<_, Option<String>>(3)
        .map_err(unavailable)?
        .ok_or_else(|| Error::Store("original Worker create request fingerprint missing".into()))?;
    let settings = row
        .try_get::<_, Option<String>>(7)
        .map_err(unavailable)?
        .map(|language| {
            if !manifest::is_normalized_subjektiv_memory_language(&language) {
                return Err(Error::Store(
                    "saved Subjektiv Memory language is invalid".into(),
                ));
            }
            Ok(manifest::SubjektivMemorySettingsSnapshot {
                workspace_id: workspace.into(),
                language,
            })
        })
        .transpose()?;
    Ok(CurrentSubjectFeatureLaunch {
        profile,
        request_fingerprint,
        reservation: WorkerCreateReservation {
            worker_id,
            create_fingerprint: row.try_get(4).map_err(unavailable)?,
            subjektiv_memory_settings: settings,
            feature_initialization: initialization,
            singleton: Some(expected.clone()),
        },
    })
}

/// An exact operation can only replay its original allocation, not the current
/// body of the same Subject if the lease was replaced. Missing alias is not
/// evidence that a pending/unknown launch failed or may be sent again.
pub(super) async fn replay_subject_feature_launch(
    tx: &Transaction<'_>,
    workspace: &str,
    expected: &WorkerSingletonLease,
    operation: &str,
    caller_fingerprint: &str,
) -> Result<Option<CurrentSubjectFeatureLaunch>> {
    let Some(saved) =
        saved_feature_worker_launch(tx, workspace, operation, caller_fingerprint).await?
    else {
        return Ok(None);
    };
    let current = current_subject_feature_launch(tx, workspace, expected).await?;
    require_same_subject_launch(&current, &saved)?;
    Ok(Some(current))
}

/// Durable operation evidence only. `Missing` is an absent alias, not proof
/// that an earlier attempt had no side effects. `Current` is saved `created`
/// evidence for the exact owner, not a Runtime liveness observation.
#[derive(Debug)]
pub(super) enum SubjectFeatureLaunchReplay {
    Missing,
    Current(CurrentSubjectFeatureLaunch),
    Removed {
        allocation_key: String,
        worker: RuntimeWorkerRef,
    },
    Unresolved,
}

/// Inspect the original alias without first knowing its Worker ID. Never
/// follows a successor or turns a reserved/unknown attempt into a dispatch.
pub(super) async fn read_subject_feature_launch_replay(
    tx: &Transaction<'_>,
    workspace: &str,
    singleton_key: &str,
    operation: &str,
    caller_fingerprint: &str,
) -> Result<SubjectFeatureLaunchReplay> {
    validate_subject_singleton_key(singleton_key)?;
    let Some(alias) = tx
        .query_opt(
            "SELECT b.allocation_key,b.caller_fingerprint,r.runtime_id,r.worker_id
         FROM worker_create_operation_bindings b
         LEFT JOIN worker_create_reservations r
           ON r.workspace_id=b.workspace_id AND r.allocation_key=b.allocation_key
         WHERE b.workspace_id=$1 AND b.operation_id=$2",
            &[&workspace, &operation],
        )
        .await
        .map_err(unavailable)?
    else {
        return Ok(SubjectFeatureLaunchReplay::Missing);
    };
    if alias.try_get::<_, &str>(1).map_err(unavailable)? != caller_fingerprint {
        return Err(Error::RepositoryConflict(
            "creation operation reused with different full input".into(),
        ));
    }
    let allocation_key: String = alias.try_get(0).map_err(unavailable)?;
    let saved_runtime: Option<&str> = alias.try_get(2).map_err(unavailable)?;
    let saved_worker: Option<&str> = alias.try_get(3).map_err(unavailable)?;
    let (Some(saved_runtime), Some(saved_worker)) = (saved_runtime, saved_worker) else {
        return Ok(SubjectFeatureLaunchReplay::Unresolved);
    };
    let worker = RuntimeWorkerRef::new(saved_runtime, saved_worker);
    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
    let Some(row) = tx
        .query_opt(
            "SELECT r.state,r.singleton_key,r.singleton_generation,
                EXISTS (SELECT 1 FROM worker_singleton_owners o
                        WHERE o.workspace_id=r.workspace_id AND o.singleton_key=r.singleton_key
                          AND o.runtime_id=r.runtime_id AND o.worker_id=r.worker_id
                          AND o.generation=r.singleton_generation)
         FROM worker_create_reservations r
         WHERE r.workspace_id=$1 AND r.allocation_key=$2 AND r.runtime_id=$3 AND r.worker_id=$4
         FOR NO KEY UPDATE OF r",
            &[
                &workspace,
                &allocation_key,
                &worker.runtime_id,
                &worker.worker_id,
            ],
        )
        .await
        .map_err(unavailable)?
    else {
        return Ok(SubjectFeatureLaunchReplay::Unresolved);
    };
    if !allocation_key.starts_with("manual:")
        || row.try_get::<_, Option<&str>>(1).map_err(unavailable)? != Some(singleton_key)
    {
        return Err(Error::RepositoryConflict(
            "Worker create operation reused with different reservation input".into(),
        ));
    }
    let Some(generation) = row
        .try_get::<_, Option<i64>>(2)
        .map_err(unavailable)?
        .and_then(|generation| u64::try_from(generation).ok())
        .filter(|generation| *generation > 0)
    else {
        return Ok(SubjectFeatureLaunchReplay::Unresolved);
    };
    let state: &str = row.try_get(0).map_err(unavailable)?;
    if state == "removed" {
        return Ok(SubjectFeatureLaunchReplay::Removed {
            allocation_key,
            worker,
        });
    }
    if state != "created" || !row.try_get::<_, bool>(3).map_err(unavailable)? {
        return Ok(SubjectFeatureLaunchReplay::Unresolved);
    }
    // An absent row is unknown legacy evidence, never a sealed empty selection.
    // Either saved selection can prove completion; replay verifies the binding
    // below and does not dispatch or admit the plan.
    if tx
        .query_opt(
            "SELECT 1 FROM worker_plugin_launches
         WHERE workspace_id=$1 AND runtime_id=$2 AND worker_id=$3 FOR SHARE",
            &[&workspace, &worker.runtime_id, &worker.worker_id],
        )
        .await
        .map_err(unavailable)?
        .is_none()
    {
        return Ok(SubjectFeatureLaunchReplay::Unresolved);
    }
    let expected = WorkerSingletonLease {
        key: singleton_key.into(),
        generation,
        worker,
    };
    let Some(current) =
        replay_subject_feature_launch(tx, workspace, &expected, operation, caller_fingerprint)
            .await?
    else {
        return Ok(SubjectFeatureLaunchReplay::Unresolved);
    };
    if current.profile.allocation_key != allocation_key {
        return Err(Error::RepositoryConflict(
            "Worker create operation reused with different reservation input".into(),
        ));
    }
    Ok(SubjectFeatureLaunchReplay::Current(current))
}

/// Fence the exact old management-owner identity and its canonical allocation
/// until the surrounding transaction ends. Does not authorize or adopt children.
pub(super) async fn require_subject_management_owner(
    tx: &Transaction<'_>,
    workspace: &str,
    owner: &WorkerManagementOwnerConnection,
) -> Result<WorkerSingletonLease> {
    validate_subject_singleton_key(&owner.owner_key)?;
    let generation = i64::try_from(owner.owner_generation)
        .ok()
        .filter(|generation| *generation > 0)
        .ok_or_else(|| Error::InvalidInput("Invalid Subject singleton generation".into()))?;
    let worker = &owner.controller;
    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
    require_unfenced_subject_use(
        tx,
        workspace,
        LegacySubjectUse {
            singleton_key: Some(&owner.owner_key),
            worker: Some(worker),
            allocation_key: Some(&owner.allocation_key),
            ..LegacySubjectUse::default()
        },
    )
    .await?;
    if tx.query_opt(
        "SELECT 1 FROM worker_singleton_owners o
         JOIN worker_create_reservations r
           ON r.workspace_id=o.workspace_id AND r.runtime_id=o.runtime_id AND r.worker_id=o.worker_id
           AND r.singleton_key=o.singleton_key AND r.singleton_generation=o.generation
         WHERE o.workspace_id=$1 AND o.singleton_key=$2 AND o.runtime_id=$3 AND o.worker_id=$4
           AND o.generation=$5 AND r.allocation_key=$6 AND r.state IN ('reserved','created')
         FOR NO KEY UPDATE OF r, o",
        &[&workspace, &owner.owner_key, &worker.runtime_id, &worker.worker_id, &generation, &owner.allocation_key],
    ).await.map_err(unavailable)?.is_none() {
        return Err(Error::WorkspacePermissionDenied(
            "Management connection differs from its current lease or create allocation".into(),
        ));
    }
    Ok(WorkerSingletonLease {
        key: owner.owner_key.clone(),
        generation: owner.owner_generation,
        worker: worker.clone(),
    })
}

fn require_same_subject_launch(
    current: &CurrentSubjectFeatureLaunch,
    saved: &SavedFeatureWorkerLaunch,
) -> Result<()> {
    if saved.profile != current.profile
        || saved.initialization != current.reservation.feature_initialization
    {
        return Err(Error::RepositoryConflict(
            "Worker create operation reused with different reservation input".into(),
        ));
    }
    Ok(())
}

pub(super) struct SubjectFeatureLaunchInput<'a> {
    pub(super) operation: &'a str,
    pub(super) caller_fingerprint: &'a str,
    pub(super) request_fingerprint: &'a str,
    pub(super) profile: &'a str,
    pub(super) bundle: &'a ConfigBundle,
    pub(super) initialization: &'a FeatureInitializations,
}

/// Reserve by reusing the exact current manual Feature-owned allocation. All
/// Subject admission/lifecycle checks belong to the caller; they must remain
/// fenced through this READ COMMITTED transaction. Propagate any error to
/// roll back the transaction. Only the public alias can be added here.
pub(super) async fn reserve_current_subject_feature_launch(
    tx: &Transaction<'_>,
    workspace: &str,
    expected: &WorkerSingletonLease,
    input: &SubjectFeatureLaunchInput<'_>,
) -> Result<WorkerCreateReservation> {
    let current = current_subject_feature_launch(tx, workspace, expected).await?;
    require_unfenced_subject_use(
        tx,
        workspace,
        LegacySubjectUse {
            allocation_key: Some(&current.profile.allocation_key),
            ..LegacySubjectUse::for_lease(expected)
        },
    )
    .await?;
    if let Some(saved) =
        saved_feature_worker_launch(tx, workspace, input.operation, input.caller_fingerprint)
            .await?
    {
        require_same_subject_launch(&current, &saved)?;
    }
    if current.request_fingerprint != input.request_fingerprint {
        return Err(Error::RepositoryConflict(
            "Worker create operation reused with different reservation input".into(),
        ));
    }
    current
        .profile
        .require_same_profile(input.profile, input.bundle)?;
    if &current.reservation.feature_initialization != input.initialization {
        return Err(Error::RepositoryConflict(
            "Worker create allocation already has different resolved Feature initialization; reuse the saved resolution, not current defaults".into(),
        ));
    }
    bind_feature_worker_operation(
        tx,
        workspace,
        input.operation,
        input.caller_fingerprint,
        &current.profile.allocation_key,
        input.profile,
        input.bundle,
    )
    .await?;
    Ok(current.reservation)
}

/// Prepared only by the trusted create caller while holding current Subject
/// lifecycle admission. The create fingerprint is the existing SQLite
/// `bound_worker_create_fingerprint` result for these exact inputs.
pub(super) struct NewSubjectFeatureReservation<'a> {
    pub(super) runtime: &'a str,
    pub(super) worker_id: WorkerId,
    pub(super) singleton_key: &'a str,
    pub(super) create_fingerprint: &'a str,
    pub(super) memory_settings: &'a manifest::SubjektivMemorySettingsSnapshot,
}

/// First reservation only. The caller allocates the ordinary Worker resource
/// key under `lock_worker_authority` in this same transaction. The exact
/// Subject admission must stay fenced through commit, and the caller must
/// already have verified there are no Plugin selections. Propagate any
/// rejection to roll back all writes; do not fall back to fresh reservation
/// after an unknown result or a replay rejection.
pub(super) async fn reserve_new_subject_feature_launch(
    tx: &Transaction<'_>,
    workspace: &str,
    new: &NewSubjectFeatureReservation<'_>,
    input: &SubjectFeatureLaunchInput<'_>,
) -> Result<WorkerCreateReservation> {
    validate_subject_singleton_key(new.singleton_key)?;
    validate_identifier("runtime_id", new.runtime)?;
    validate_identifier("request_fingerprint", input.request_fingerprint)?;
    validate_identifier("create_fingerprint", new.create_fingerprint)?;
    validate_feature_operation(
        workspace,
        input.operation,
        input.caller_fingerprint,
        input.profile,
        input.bundle,
    )?;
    let worker = RuntimeWorkerRef::new(new.runtime, new.worker_id.to_string());
    lock_worker_authority(tx, workspace, &worker.worker_id).await?;
    let allocation = format!("manual:{}", input.operation);
    require_unfenced_subject_use(
        tx,
        workspace,
        LegacySubjectUse {
            singleton_key: Some(new.singleton_key),
            worker: Some(&worker),
            allocation_key: Some(&allocation),
            ..LegacySubjectUse::default()
        },
    )
    .await?;
    if saved_feature_worker_launch(tx, workspace, input.operation, input.caller_fingerprint)
        .await?
        .is_some()
    {
        return Err(Error::RepositoryConflict(
            "Worker create operation already has a saved allocation; read the original reservation"
                .into(),
        ));
    }
    if tx.query_opt(
        "SELECT 1 FROM workspace_resource_keys k
         WHERE k.workspace_id=$1 AND k.resource_kind='worker' AND k.resource_id=$2
           AND NOT EXISTS (SELECT 1 FROM worker_registry r WHERE r.workspace_id=k.workspace_id AND r.worker_id=$3)",
        &[&workspace, &worker_resource_id(&worker), &worker.worker_id],
    ).await.map_err(unavailable)?.is_none() {
        return Err(Error::RepositoryConflict(
            "Worker resource key is missing or the new Subject Worker is already registered".into(),
        ));
    }
    require_subject_body_initialization(workspace, new.singleton_key, input.initialization)?;
    let settings = new.memory_settings;
    let language = settings.language.as_str();
    if settings.workspace_id != workspace
        || !manifest::is_normalized_subjektiv_memory_language(language)
    {
        return Err(Error::InvalidInput(
            "Invalid Subjektiv Memory settings snapshot".into(),
        ));
    }
    if tx.query_opt(
        "SELECT 1 FROM subjektiv_memory_settings WHERE workspace_id=$1 AND language=$2 FOR SHARE",
        &[&workspace, &language],
    ).await.map_err(unavailable)?.is_none() {
        return Err(Error::RepositoryConflict("Subjektiv Memory settings changed before reservation".into()));
    }
    let initialization_json = serde_json::to_string(input.initialization)
        .map_err(|_| Error::Store("Feature initialization could not be encoded".into()))?;
    let binding = CreateEvidence {
        workspace,
        worker: &worker,
        request: input.request_fingerprint,
        create: new.create_fingerprint,
        initialization: &initialization_json,
        memory_language: Some(language),
        plugin_plan: None,
    }
    .fingerprint();
    let now = now_rfc3339();
    if tx
        .execute(
            "INSERT INTO worker_singleton_owners
         (workspace_id,singleton_key,runtime_id,worker_id,generation,created_at,updated_at)
         VALUES ($1,$2,$3,$4,1,$5,$5) ON CONFLICT DO NOTHING",
            &[
                &workspace,
                &new.singleton_key,
                &new.runtime,
                &worker.worker_id,
                &now,
            ],
        )
        .await
        .map_err(unavailable)?
        != 1
    {
        return Err(Error::RepositoryConflict(
            "worker_singleton_owned: Subject already has a singleton lease".into(),
        ));
    }
    // Read after claiming the unique owner key, in a new READ COMMITTED
    // snapshot. Even if a concurrent predecessor released its owner row, its
    // retained reservation history must not be treated as a first create.
    if tx.query_opt(
        "SELECT 1 FROM worker_create_reservations WHERE workspace_id=$1 AND singleton_key=$2 LIMIT 1",
        &[&workspace, &new.singleton_key],
    ).await.map_err(unavailable)?.is_some() {
        return Err(Error::RepositoryConflict(
            "worker_singleton_release_required: Subject has a prior reservation; lifecycle proof is required for replacement".into(),
        ));
    }
    // A first launch cannot inherit management edges, including revoked
    // history. Retained continuation records may outlive their controller.
    if tx
        .query_opt(
            "SELECT 1 FROM worker_control_grants g
         WHERE g.workspace_id=$1 AND (g.continuation_key=$2 OR
           (g.controller_runtime_id=$3 AND g.controller_worker_id=$4
            AND g.relation='spawned' AND g.origin='worker_spawn'))
         LIMIT 1",
            &[
                &workspace,
                &new.singleton_key,
                &new.runtime,
                &worker.worker_id,
            ],
        )
        .await
        .map_err(unavailable)?
        .is_some()
    {
        return Err(Error::RepositoryConflict(
            "Subject has existing management child history; first launch cannot adopt it".into(),
        ));
    }
    if tx.execute(
        "INSERT INTO worker_create_reservations
         (workspace_id,allocation_key,runtime_id,worker_id,create_fingerprint,state,created_at,updated_at,
          request_fingerprint,initialization_binding,singleton_key,singleton_generation,
          feature_initialization_json,subjektiv_memory_language)
         VALUES ($1,$2,$3,$4,$5,'reserved',$6,$6,$7,$8,$9,1,$10,$11) ON CONFLICT DO NOTHING",
        &[&workspace, &allocation, &new.runtime, &worker.worker_id, &new.create_fingerprint, &now,
          &input.request_fingerprint, &binding, &new.singleton_key, &initialization_json, &language],
    ).await.map_err(unavailable)? != 1 {
        return Err(Error::RepositoryConflict("Worker create allocation or Worker ID is already reserved".into()));
    }
    // Only first creation writes this row. An explicit NULL is the admitted
    // empty selection, distinct from a missing row on an older reservation.
    tx.execute(
        "INSERT INTO worker_plugin_launches (workspace_id,worker_id,runtime_id,plan_id)
         VALUES ($1,$2,$3,NULL)",
        &[&workspace, &worker.worker_id, &new.runtime],
    )
    .await
    .map_err(unavailable)?;
    bind_feature_worker_operation(
        tx,
        workspace,
        input.operation,
        input.caller_fingerprint,
        &allocation,
        input.profile,
        input.bundle,
    )
    .await?;
    Ok(WorkerCreateReservation {
        worker_id: new.worker_id,
        create_fingerprint: new.create_fingerprint.into(),
        subjektiv_memory_settings: Some(settings.clone()),
        feature_initialization: input.initialization.clone(),
        singleton: Some(WorkerSingletonLease {
            key: new.singleton_key.into(),
            generation: 1,
            worker,
        }),
    })
}

/// Check data identity only; lifecycle admission stays with the caller.
fn require_subject_body_initialization(
    workspace: &str,
    key: &str,
    initialization: &FeatureInitializations,
) -> Result<()> {
    let subject = key
        .strip_prefix(SUBJECT_WORKER_SINGLETON_PREFIX)
        .filter(|subject| !subject.is_empty())
        .ok_or_else(|| Error::InvalidInput("Expected a Subject body singleton key".into()))?;
    let record = initialization
        .get(FEATURE_ID)
        .ok_or_else(|| Error::InvalidInput("Missing Subject body initialization".into()))?;
    let connection: ResolvedWorkerConnection = record
        .decode(FEATURE_ID, VERSION)
        .map_err(Error::InvalidInput)?;
    connection.validate().map_err(Error::InvalidInput)?;
    if connection.kind != WorkerConnectionKind::SubjectBody
        || connection.workspace_id != workspace
        || connection.subject_id.as_deref() != Some(subject)
    {
        return Err(Error::RepositoryConflict(
            "Subject body initialization does not match the Workspace and singleton key".into(),
        ));
    }
    Ok(())
}

fn validate_subject_singleton_key(key: &str) -> Result<()> {
    validate_worker_singleton_key(key)?;
    if !key
        .strip_prefix(SUBJECT_WORKER_SINGLETON_PREFIX)
        .is_some_and(|subject| !subject.is_empty())
    {
        return Err(Error::InvalidInput(
            "Expected a Subject body singleton key".into(),
        ));
    }
    Ok(())
}

/// Bind the actual reservation chosen by the trusted caller. Call inside the
/// same READ COMMITTED transaction as reserve/reuse and propagate rejection to
/// roll back that transaction. This neither chooses a singleton nor allocates
/// a Worker. A reservation other than `manual:{operation}` must already have
/// exactly the original frozen Profile and JSON.
pub(super) async fn bind_feature_worker_operation(
    tx: &Transaction<'_>,
    workspace: &str,
    operation: &str,
    caller_fingerprint: &str,
    actual_allocation: &str,
    profile: &str,
    bundle: &ConfigBundle,
) -> Result<()> {
    validate_feature_operation(workspace, operation, caller_fingerprint, profile, bundle)?;
    let bundle_json = serde_json::to_string(bundle)
        .map_err(|e| Error::Store(format!("Feature Worker Profile bundle: {e}")))?;

    // Serialize alias writers for the same reservation even when no alias
    // exists yet. READ COMMITTED uses a fresh snapshot for the alias read
    // after waiting for this lock.
    let row = tx
        .query_opt(
            "SELECT state FROM worker_create_reservations
             WHERE workspace_id=$1 AND allocation_key=$2 FOR NO KEY UPDATE",
            &[&workspace, &actual_allocation],
        )
        .await
        .map_err(unavailable)?
        .ok_or_else(|| Error::Store("saved Feature launch has no create reservation".into()))?;
    require_non_removed(row.try_get(0).map_err(unavailable)?)?;
    let frozen = tx
        .query(
            "SELECT DISTINCT profile,config_bundle_json FROM worker_create_operation_bindings
             WHERE workspace_id=$1 AND allocation_key=$2 LIMIT 2",
            &[&workspace, &actual_allocation],
        )
        .await
        .map_err(unavailable)?;
    match frozen.as_slice() {
        [] if actual_allocation.strip_prefix("manual:") == Some(operation) => {}
        [] => {
            return Err(Error::RepositoryConflict(
                "worker_create_legacy_profile_missing: singleton has no original frozen Backend Profile evidence; preserve its allocation and reconcile before binding a public operation".into(),
            ));
        }
        [row] if same_frozen_profile(row, profile, &bundle_json)? => {}
        _ => {
            return Err(Error::RepositoryConflict(
                "singleton reuse must preserve its original frozen Profile bundle".into(),
            ));
        }
    }

    let inserted = tx
        .execute(
            "INSERT INTO worker_create_operation_bindings
             (workspace_id,operation_id,caller_fingerprint,allocation_key,profile,config_bundle_json)
             VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT (workspace_id,operation_id) DO NOTHING",
            &[
                &workspace,
                &operation,
                &caller_fingerprint,
                &actual_allocation,
                &profile,
                &bundle_json,
            ],
        )
        .await
        .map_err(unavailable)?;
    if inserted == 1 {
        return Ok(());
    }

    // A concurrent writer may have used a different reservation. Reread in a
    // new statement after the unique-key wait; never overwrite the winner.
    let saved = tx
        .query_opt(
            "SELECT profile,config_bundle_json,allocation_key,caller_fingerprint
             FROM worker_create_operation_bindings WHERE workspace_id=$1 AND operation_id=$2",
            &[&workspace, &operation],
        )
        .await
        .map_err(unavailable)?;
    if let Some(row) = saved {
        let saved_allocation: &str = row.try_get(2).map_err(unavailable)?;
        let saved_caller: &str = row.try_get(3).map_err(unavailable)?;
        if saved_allocation == actual_allocation
            && saved_caller == caller_fingerprint
            && same_frozen_profile(&row, profile, &bundle_json)?
        {
            return Ok(());
        }
    }
    Err(Error::RepositoryConflict(
        "Worker create operation already binds different full input or allocation".into(),
    ))
}

fn same_frozen_profile(row: &Row, profile: &str, bundle_json: &str) -> Result<bool> {
    let saved_profile: &str = row.try_get(0).map_err(unavailable)?;
    let saved_bundle: &str = row.try_get(1).map_err(unavailable)?;
    Ok(saved_profile == profile && saved_bundle == bundle_json)
}

fn require_non_removed(state: &str) -> Result<()> {
    if state == "removed" {
        return Err(Error::RepositoryConflict(
            "original Worker create allocation was terminally removed".into(),
        ));
    }
    Ok(())
}

fn validate_feature_operation(
    workspace: &str,
    operation: &str,
    caller_fingerprint: &str,
    profile: &str,
    bundle: &ConfigBundle,
) -> Result<()> {
    if operation.trim().is_empty() || caller_fingerprint.trim().is_empty() {
        return Err(Error::InvalidInput(
            "Worker create operation and full caller fingerprint must be non-empty".into(),
        ));
    }
    if !valid_profile_bundle(workspace, profile, bundle) {
        return Err(Error::InvalidInput(
            "resolved Feature Worker Profile or bundle mismatch".into(),
        ));
    }
    Ok(())
}

fn valid_profile_bundle(workspace: &str, profile: &str, bundle: &ConfigBundle) -> bool {
    !profile.is_empty()
        && profile.trim() == profile
        && !profile.chars().any(char::is_control)
        && bundle.metadata.workspace_id == workspace
        && bundle.metadata.digest == bundle.computed_digest()
}

fn decode_profile(
    workspace: &str,
    allocation_key: String,
    profile: String,
    raw: &str,
    context: &str,
) -> Result<BoundFeatureWorkerProfile> {
    let bundle =
        serde_json::from_str(raw).map_err(|e| Error::Store(format!("{context} bundle: {e}")))?;
    if !valid_profile_bundle(workspace, &profile, &bundle) {
        return Err(Error::Store(format!(
            "{context} bundle does not match its workspace or digest"
        )));
    }
    Ok(BoundFeatureWorkerProfile {
        allocation_key,
        profile,
        bundle,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use worker_runtime::config_bundle::{ConfigBundleMetadata, ConfigBundleProvenance};

    pub(super) fn frozen_bundle() -> ConfigBundle {
        let mut bundle = ConfigBundle {
            metadata: ConfigBundleMetadata {
                id: "frozen-profile".into(),
                digest: String::new(),
                workspace_id: "workspace-a".into(),
                created_at: "1".into(),
                provenance: ConfigBundleProvenance {
                    source: "test".into(),
                    detail: None,
                },
            },
            profiles: vec![],
            declarations: vec![],
            prompt_catalog: None,
            profile_source_archive: None,
            profile_source_archive_handle: None,
        };
        bundle.metadata.digest = bundle.computed_digest();
        bundle
    }

    fn decode(workspace: &str, profile: &str, raw: &str) -> Result<BoundFeatureWorkerProfile> {
        decode_profile(
            workspace,
            "manual:original".into(),
            profile.into(),
            raw,
            "bound Feature Worker Profile",
        )
    }

    #[test]
    fn subject_body_initialization_must_name_the_exact_workspace_and_subject() {
        use protocol::feature_initialization::FeatureInitialization;

        let record = FeatureInitialization::encode(
            FEATURE_ID,
            VERSION,
            &ResolvedWorkerConnection {
                workspace_id: "workspace-a".into(),
                subject_id: Some("subject-a".into()),
                kind: WorkerConnectionKind::SubjectBody,
            },
        )
        .unwrap();
        let initialization = FeatureInitializations::new(vec![record]).unwrap();
        let key = format!("{SUBJECT_WORKER_SINGLETON_PREFIX}subject-a");
        require_subject_body_initialization("workspace-a", &key, &initialization).unwrap();
        assert!(require_subject_body_initialization("workspace-b", &key, &initialization).is_err());
        let other = format!("{SUBJECT_WORKER_SINGLETON_PREFIX}subject-b");
        assert!(
            require_subject_body_initialization("workspace-a", &other, &initialization).is_err()
        );
        assert!(
            require_subject_body_initialization(
                "workspace-a",
                &key,
                &FeatureInitializations::default()
            )
            .is_err()
        );
    }

    #[test]
    fn saved_profile_validates_workspace_digest_and_selector() {
        let bundle = frozen_bundle();
        let raw = serde_json::to_string(&bundle).unwrap();
        let frozen = decode("workspace-a", "builtin:coder", &raw).unwrap();
        assert_eq!(frozen.allocation_key, "manual:original");
        frozen
            .require_same_profile("builtin:coder", &bundle)
            .unwrap();
        assert!(matches!(
            frozen.require_same_profile("builtin:reviewer", &bundle),
            Err(Error::RepositoryConflict(_))
        ));
        let mut changed = bundle.clone();
        changed.metadata.id = "new-default-profile".into();
        changed.metadata.digest = changed.computed_digest();
        assert!(matches!(
            frozen.require_same_profile("builtin:coder", &changed),
            Err(Error::RepositoryConflict(_))
        ));
        for (workspace, profile) in [
            ("workspace-b", "builtin:coder"),
            ("workspace-a", " builtin:coder"),
            ("workspace-a", "builtin:\tcoder"),
        ] {
            assert!(matches!(
                decode(workspace, profile, &raw),
                Err(Error::Store(_))
            ));
        }
        changed.metadata.digest = "corrupt".into();
        let corrupt = serde_json::to_string(&changed).unwrap();
        assert!(matches!(
            decode("workspace-a", "builtin:coder", &corrupt),
            Err(Error::Store(_))
        ));
        assert!(matches!(
            decode("workspace-a", "builtin:coder", "{}"),
            Err(Error::Store(_))
        ));
    }
}

#[cfg(test)]
#[path = "postgres_feature_initialization_tests.rs"]
mod initialization_tests;
