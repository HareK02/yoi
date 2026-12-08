//! A legacy completed flag is only a candidate for current-state observation.
//! It never grants permission to send a historical Runtime replacement. Missing
//! ownership remains an explicit recovery blocker, not proof of nonattachment.
use super::*;

#[derive(Clone, PartialEq, Eq)]
pub struct LoadedLegacyCleanup {
    workspace: String,
    grant: String,
    provider: String,
    generation: u64,
    workdir: String,
    raw: Option<String>,
    owner_raw: Option<String>,
    snapshot: Option<CleanupResourceSnapshot>,
}

impl std::fmt::Debug for LoadedLegacyCleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedLegacyCleanup")
            .finish_non_exhaustive()
    }
}

impl LoadedLegacyCleanup {
    pub fn resource_target(&self) -> Option<&CleanupResourceTarget> {
        self.snapshot.as_ref().and_then(|s| s.target.as_ref())
    }
    pub fn resource_snapshot_known(&self) -> bool {
        self.snapshot.is_some()
    }
}

pub(crate) fn read_legacy_completed(
    conn: &Connection,
    workspace: &str,
    grant: &str,
) -> Result<Option<LoadedLegacyCleanup>> {
    let row = conn
        .query_row(
            "SELECT provider_instance_id,generation,workdir_id,cleanup_error,resource_owner
         FROM external_workdir_grants WHERE workspace_id=?1 AND grant_id=?2
           AND status IN ('revoked','expired') AND cleanup_state='completed'",
            params![workspace, grant],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, u64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((provider, generation, workdir, raw, owner_raw)) = row else {
        return Ok(None);
    };
    if !legacy_observation_only(raw.as_deref()) {
        return Ok(None);
    }
    let snapshot = current_resource_snapshot(conn, workspace, grant, &workdir, None)?;
    Ok(Some(LoadedLegacyCleanup {
        workspace: workspace.into(),
        grant: grant.into(),
        provider,
        generation,
        workdir,
        raw,
        owner_raw,
        snapshot,
    }))
}

/// Under the existing Worker lock, freeze only the owner to observe. Both the
/// legacy document and ownership preimage must still match inside this write.
/// Preserve old diagnostics and resume as pending until real release/absence is
/// confirmed; even a failed or restarted observation can never dispatch Runtime.
pub(crate) fn begin_legacy_observation(
    conn: &Connection,
    expected: &LoadedLegacyCleanup,
    request: &CleanupRequest,
    now: &str,
) -> Result<LoadedCleanupOperation> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if read_legacy_completed(&tx, &expected.workspace, &expected.grant)?.as_ref() != Some(expected)
        || !expected.resource_snapshot_known()
        || !valid_request(request)
        || request.workspace_id != expected.workspace
        || request.grant_id != expected.grant
        || request.provider_instance_id != expected.provider
        || request.grant_generation != expected.generation
        || request.working_directory_id != expected.workdir
    {
        return Err(conflict());
    }
    let proposed = request.target.as_ref().map(|t| CleanupResourceTarget {
        worker: t.worker.clone(),
        connection_id: t.connection_id.clone(),
        alias: t.alias.clone(),
    });
    if proposed.as_ref() != expected.resource_target() {
        return Err(conflict());
    }
    crate::store::managed_workdirs::require_managed_workdir_admission_on(
        &tx,
        &expected.workspace,
        request.target.as_ref().map(|t| &t.worker),
        &[expected.workdir.as_str()],
        None,
    )?;
    let operation = CleanupOperation {
        request: request.clone(),
        release_confirmed: false,
        runtime_dispatched: false,
        runtime_status: None,
        settled: false,
        resources_absent: false,
        observation_only: true,
        legacy_evidence: expected.raw.clone(),
        failures: expected
            .raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
            .unwrap_or_default(),
    };
    let raw = serde_json::to_string(&CleanupDocument::ExternalWorkdirCleanupV1(
        operation.clone(),
    ))
    .map_err(|_| {
        Error::RegistryInconsistency("Legacy cleanup observation encoding failed".into())
    })?;
    let changed = tx.execute(
        "UPDATE external_workdir_grants SET cleanup_state='pending',cleanup_error=?3,cleanup_updated_at=?4
         WHERE workspace_id=?1 AND grant_id=?2 AND cleanup_state='completed' AND cleanup_error IS ?5",
        params![expected.workspace,expected.grant,raw,now,expected.raw],
    )?;
    if changed != 1 {
        return Err(conflict());
    }
    tx.commit()?;
    Ok(LoadedCleanupOperation { operation, raw })
}
