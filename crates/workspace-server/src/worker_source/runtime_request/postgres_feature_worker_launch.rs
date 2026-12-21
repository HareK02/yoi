//! Frozen Feature-owned create evidence. An operation alias names an existing
//! reservation; it is not a grant, launch receipt, or Subject-body admission.

use protocol::feature_initialization::FeatureInitializations;
use tokio_postgres::{Row, Transaction};
use worker_runtime::{config_bundle::ConfigBundle, identity::RuntimeWorkerRef};

use super::unavailable;
use crate::{
    Error, Result,
    store::feature_initialization::{CreateEvidence, decode_saved, require_binding},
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

/// Read the exact alias and original resolution from one statement snapshot,
/// including when a second public operation reused the same singleton. A
/// caller must still recheck identity and current authority under admission.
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
    let initialization = decode_initialization(workspace, &row, false)?;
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
    saved
        .map(|row| decode_initialization(workspace, &row, false))
        .transpose()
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
    saved
        .map(|row| decode_initialization(workspace, &row, true))
        .transpose()
}

fn decode_initialization(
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
    let expected = CreateEvidence {
        workspace,
        worker: &worker,
        request,
        create: row.try_get(4).map_err(unavailable)?,
        initialization: &canonical,
        memory_language: row.try_get(7).map_err(unavailable)?,
        // The current PG launch path has no Plugin plan. A binding that
        // included a plan fingerprint will fail, not bypass verification.
        plugin_plan: None,
    }
    .fingerprint();
    require_binding(row.try_get(5).map_err(unavailable)?, &expected)?;
    Ok(initialization)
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
