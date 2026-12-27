//! Retain the operation fence for the dedicated Subject Body Start route. No
//! imported alias is an execution grant, proof of Runtime liveness, or a command
//! to dispatch an unresolved reservation.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};
use server_api::authorization::SUBJECT_CONVERSATION_PROFILE;
use subjektiv_api::worker_initialization::{
    FEATURE_ID, ResolvedWorkerConnection, VERSION, WorkerConnectionKind,
};
use worker_runtime::{
    catalog::ProfileSelector,
    config_bundle::ConfigBundle,
    identity::{RuntimeWorkerRef, WorkerId},
};

use super::{Kind, Source, Table, decode_worker_json, reject};
use crate::{
    Result,
    store::{
        bound_worker_create_fingerprint,
        feature_initialization::{CreateEvidence, decode_saved, require_binding},
        validate_worker_singleton_key, worker_resource_id,
    },
    subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX,
};

pub(super) const TABLES: &[Table] = &[
    table!(worker_create_operation_bindings: workspace_id Text, operation_id Text, caller_fingerprint Text, allocation_key Text, profile Text, config_bundle_json Text),
];

pub(super) fn validate(conn: &Connection) -> Result<BTreeMap<String, BTreeSet<String>>> {
    for (sql, reason) in [
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_create_operation_bindings b
                WHERE NOT EXISTS (SELECT 1 FROM main.worker_create_reservations r
                    WHERE (r.workspace_id,r.allocation_key)=(b.workspace_id,b.allocation_key))
                   OR NOT EXISTS (SELECT 1 FROM main.worker_create_operation_bindings root
                    WHERE (root.workspace_id,root.allocation_key)=(b.workspace_id,b.allocation_key)
                      AND 'manual:' || root.operation_id=b.allocation_key))",
            "SQLite Feature create alias has no reservation or original root operation",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_create_operation_bindings b
                JOIN main.worker_create_reservations r USING (workspace_id,allocation_key)
                WHERE EXISTS (SELECT 1 FROM main.core_worker_launch_bindings l
                    WHERE l.workspace_id=b.workspace_id AND (l.worker_id=r.worker_id
                       OR l.operation_id IN (b.operation_id,b.allocation_key)))
                   OR EXISTS (SELECT 1 FROM main.core_worker_execution_grants g
                    WHERE g.workspace_id=b.workspace_id AND (g.worker_id=r.worker_id
                       OR g.creation_operation_id IN (b.operation_id,b.allocation_key)))
                   OR EXISTS (SELECT 1 FROM main.worker_create_reservations other
                    WHERE other.workspace_id=b.workspace_id AND other.allocation_key<>b.allocation_key
                      AND other.allocation_key IN (b.operation_id,'manual:' || b.operation_id)))",
            "SQLite Feature create alias or Worker identity collides with another allocation or Core evidence",
        ),
        (
            "SELECT EXISTS(SELECT 1 FROM main.worker_create_operation_bindings b
                JOIN main.worker_create_operation_bindings root
                   ON (root.workspace_id,root.allocation_key)=(b.workspace_id,b.allocation_key)
                  AND 'manual:' || root.operation_id=b.allocation_key
                WHERE (b.profile,b.config_bundle_json)<>(root.profile,root.config_bundle_json))",
            "SQLite Feature create aliases disagree on the original frozen Profile or bundle bytes",
        ),
    ] {
        if conn.query_row(sql, [], |r| r.get::<_, bool>(0))? {
            return Err(reject(reason));
        }
    }

    // The generic PG account Worker Create path does not consult Feature
    // aliases. An old human-worker operation could be reused there with changed
    // input and acquire a new Core reservation. Only the dedicated Start route
    // fences both the original public key and subsequent starts for the Subject.
    let mut aliases = conn.prepare(
        "SELECT operation_id,caller_fingerprint FROM main.worker_create_operation_bindings",
    )?;
    let mut rows = aliases.query([])?;
    while let Some(row) = rows.next()? {
        let operation: String = row.get(0)?;
        let caller: String = row.get(1)?;
        if !has_digest(&operation, "subject-body-start:") || !has_digest(&caller, "sha256:") {
            return Err(reject(
                "SQLite Feature create alias is not a dedicated Subject Body Start operation",
            ));
        }
    }

    let mut active_subjects = BTreeMap::<String, BTreeSet<String>>::new();
    let mut roots = conn.prepare(
        "SELECT r.workspace_id,r.runtime_id,r.worker_id,r.state,r.request_fingerprint,
                r.create_fingerprint,r.singleton_key,r.singleton_generation,r.initialization_binding,
                r.feature_initialization_json,r.subjektiv_memory_language,b.profile,b.config_bundle_json
           FROM main.worker_create_operation_bindings b
           JOIN main.worker_create_reservations r USING (workspace_id,allocation_key)
          WHERE 'manual:' || b.operation_id=b.allocation_key",
    )?;
    let mut rows = roots.query([])?;
    while let Some(row) = rows.next()? {
        let workspace: String = row.get(0)?;
        let worker = RuntimeWorkerRef::new(row.get::<_, String>(1)?, row.get::<_, String>(2)?);
        let state: String = row.get(3)?;
        let request: Option<String> = row.get(4)?;
        let create: String = row.get(5)?;
        let singleton: Option<String> = row.get(6)?;
        let generation: Option<i64> = row.get(7)?;
        let binding: Option<String> = row.get(8)?;
        let saved: Option<String> = row.get(9)?;
        let language: Option<String> = row.get(10)?;
        let profile: String = row.get(11)?;
        let raw_bundle: String = row.get(12)?;

        let Some(request) = request.as_deref().filter(|s| has_digest(s, "sha256:")) else {
            return Err(reject(
                "SQLite Feature create request fingerprint is missing or invalid",
            ));
        };
        let invalid_lease =
            || reject("invalid SQLite Subject Body Start identity or singleton lease");
        let key = singleton.as_deref().ok_or_else(invalid_lease)?;
        validate_worker_singleton_key(key).map_err(|_| invalid_lease())?;
        let subject = key
            .strip_prefix(SUBJECT_WORKER_SINGLETON_PREFIX)
            .filter(|subject| !subject.is_empty())
            .ok_or_else(invalid_lease)?;
        if !generation.is_some_and(|g| g > 0)
            || !worker
                .worker_id
                .parse::<WorkerId>()
                .is_ok_and(|id| id.to_string() == worker.worker_id)
        {
            return Err(invalid_lease());
        }

        let invalid_initialization =
            || reject("invalid SQLite Subject Body Start initialization evidence");
        let (initialization, canonical) =
            decode_saved(saved.as_deref()).map_err(|_| invalid_initialization())?;
        let connection: ResolvedWorkerConnection = initialization
            .get(FEATURE_ID)
            .ok_or_else(invalid_initialization)?
            .decode(FEATURE_ID, VERSION)
            .map_err(|_| invalid_initialization())?;
        connection
            .validate()
            .map_err(|_| invalid_initialization())?;
        if initialization.iter().count() != 1
            || connection.kind != WorkerConnectionKind::SubjectBody
            || connection.workspace_id != workspace
            || connection.subject_id.as_deref() != Some(subject)
        {
            return Err(invalid_initialization());
        }
        let settings = manifest::SubjektivMemorySettingsSnapshot {
            workspace_id: workspace.clone(),
            language: language
                .filter(|s| manifest::is_normalized_subjektiv_memory_language(s))
                .ok_or_else(invalid_initialization)?,
        };
        if bound_worker_create_fingerprint(request, &workspace, Some(&settings), &canonical)
            != create
        {
            return Err(reject(
                "SQLite Subject Body Start create fingerprint contradicts its resolved input",
            ));
        }
        let expected = CreateEvidence {
            workspace: &workspace,
            worker: &worker,
            request,
            create: &create,
            initialization: &canonical,
            memory_language: Some(&settings.language),
            plugin_plan: None,
        }
        .fingerprint();
        require_binding(binding.as_deref(), &expected).map_err(|_| invalid_initialization())?;

        let bundle: ConfigBundle = decode_worker_json(
            &raw_bundle,
            "worker_create_operation_bindings.config_bundle_json",
        )?;
        let invalid_profile = || reject("invalid SQLite Subject Body Start frozen Profile bundle");
        if profile != SUBJECT_CONVERSATION_PROFILE
            || bundle.metadata.workspace_id != workspace
            || bundle.metadata.digest != bundle.computed_digest()
            || !bundle.contains_profile(&ProfileSelector::Builtin(profile.clone()))
        {
            return Err(invalid_profile());
        }
        let manifest =
            crate::profile_settings::resolve_profile_manifest_from_config_bundle(&bundle, &profile)
                .map_err(|_| invalid_profile())?;
        if !manifest.feature.subjektiv.profile.enabled || !manifest.plugins.selections.is_empty() {
            return Err(reject(
                "unsupported SQLite Subject Body Start Profile or Plugin selection",
            ));
        }

        let (runtime_bound, registered, keyed, empty_selection, pinned_plan, projected_removed): (bool, bool, bool, bool, bool, bool) = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.workspace_runtime_bindings WHERE workspace_id=?1 AND runtime_id=?2),
                    EXISTS(SELECT 1 FROM main.worker_registry WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3),
                    EXISTS(SELECT 1 FROM main.workspace_resource_keys WHERE workspace_id=?1 AND resource_kind='worker' AND resource_id=?4),
                    EXISTS(SELECT 1 FROM main.worker_plugin_launches WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND plan_id IS NULL),
                    EXISTS(SELECT 1 FROM main.worker_plugin_launches WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND plan_id IS NOT NULL),
                    EXISTS(SELECT 1 FROM main.worker_registry_projection_removals WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3)",
            params![workspace, worker.runtime_id, worker.worker_id, worker_resource_id(&worker)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )?;
        // A reserved row can retain partial projections. PG treats it as
        // unresolved, not as completion or permission to redispatch. A removed
        // row fences the original operation even when its singleton has moved.
        if !runtime_bound
            || pinned_plan
            || !match state.as_str() {
                "created" => registered && keyed && empty_selection && !projected_removed,
                "reserved" => true,
                "removed" => !registered,
                _ => false,
            }
        {
            return Err(reject(
                "SQLite Subject Body Start state lacks compatible reservation, Runtime, registry or Plugin evidence",
            ));
        }
        // A removed operation remains a replay fence even after the native
        // Subject is deleted. Only nonterminal reservations require that body.
        if state != "removed" {
            active_subjects
                .entry(workspace)
                .or_default()
                .insert(subject.to_owned());
        }
    }
    Ok(active_subjects)
}

fn has_digest(value: &str, prefix: &str) -> bool {
    value.strip_prefix(prefix).is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}
