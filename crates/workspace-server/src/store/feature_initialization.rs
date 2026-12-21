//! Resolved Feature data belongs to the create reservation, not caller intent.
//! NULL is retained legacy evidence, never an implicit empty connection set.
use super::*;

pub(super) const MIGRATION_NAME: &str = "Worker create resolved Feature initialization binding";

impl SqliteWorkspaceStore {
    pub(crate) fn worker_feature_initializations(
        &self,
        workspace: &str,
        worker: &RuntimeWorkerRef,
    ) -> Result<Option<FeatureInitializations>> {
        self.with_conn(|conn| {
            let saved = conn.query_row(
                "SELECT allocation_key,feature_initialization_json FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3 AND feature_initialization_json IS NOT NULL",
                params![workspace,worker.runtime_id,worker.worker_id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
            let Some((allocation,_))=saved else { return Ok(None); };
            // Retained initialization is immutable origin evidence even after the
            // controller was removed. It does not authorize replay of that create.
            read_saved_with_retention(conn,workspace,&allocation,true)

        })
    }

    /// Host-only saved evidence for replay before resolving current defaults.
    /// This neither authorizes creation nor checks caller input; the caller must
    /// validate the original operation and current owner/domain authority.
    pub(crate) fn saved_worker_feature_initialization(
        &self,
        workspace: &str,
        allocation: &str,
    ) -> Result<Option<FeatureInitializations>> {
        self.with_conn(|conn| read_saved(conn, workspace, allocation))
    }
}

pub(super) fn read_saved(
    conn: &Connection,
    workspace: &str,
    allocation: &str,
) -> Result<Option<FeatureInitializations>> {
    read_saved_with_retention(conn, workspace, allocation, false)
}

/// Offline imports may only expose a completed create as readable when its
/// original, still-bound initialization is readable by the SQLite store.
#[cfg(all(
    unix,
    feature = "test-support",
    feature = "postgres-catalog-validation"
))]
pub(crate) fn validate_imported_worker_initialization(
    conn: &Connection,
    workspace: &str,
    allocation: &str,
) -> Result<()> {
    read_saved(conn, workspace, allocation)?
        .map(|_| ())
        .ok_or_else(|| Error::Store("saved launch has no create reservation".into()))
}

fn read_saved_with_retention(
    conn: &Connection,
    workspace: &str,
    allocation: &str,
    retained: bool,
) -> Result<Option<FeatureInitializations>> {
    let saved = conn.query_row(
        "SELECT request_fingerprint,create_fingerprint,initialization_binding,feature_initialization_json,state,runtime_id,worker_id
         FROM worker_create_reservations WHERE workspace_id=?1 AND allocation_key=?2",
        params![workspace, allocation],
        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?, row.get::<_, Option<String>>(3)?, row.get::<_, String>(4)?,
            row.get::<_, String>(5)?, row.get::<_, String>(6)?)),
    ).optional()?;
    let Some((request, create, _binding, initialization, state, runtime, worker)) = saved else {
        return Ok(None);
    };
    if state == "removed" && !retained {
        return Err(Error::RepositoryConflict(
            "original Worker create allocation was terminally removed".into(),
        ));
    }
    let request = request
        .ok_or_else(|| Error::Store("original Worker create request fingerprint missing".into()))?;
    read_bound(
        conn,
        &RuntimeWorkerRef::new(runtime, worker),
        initialization.as_deref(),
        &request,
        workspace,
        &create,
    )
    .map(Some)
}

pub(super) fn read_bound(
    conn: &Connection,
    worker: &RuntimeWorkerRef,
    saved: Option<&str>,
    request_fingerprint: &str,
    workspace: &str,
    create_fingerprint: &str,
) -> Result<FeatureInitializations> {
    let (initialization, canonical) = decode_saved(saved)?;
    let expected = memory_retirement::evidence_fingerprint(
        conn,
        workspace,
        worker,
        request_fingerprint,
        create_fingerprint,
        &canonical,
    )?;
    let binding: Option<String> = conn.query_row("SELECT initialization_binding FROM worker_create_reservations WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3",params![workspace,worker.runtime_id,worker.worker_id],|r|r.get(0))?;
    require_binding(binding.as_deref(), &expected)?;
    Ok(initialization)
}

/// Decode and canonicalize the saved envelope before comparing its binding.
pub(crate) fn decode_saved(saved: Option<&str>) -> Result<(FeatureInitializations, String)> {
    let saved = saved.ok_or_else(|| Error::RepositoryConflict(
        "worker_create_legacy_initialization_missing: original resolved Feature connections are unavailable; preserve the allocation and reconcile with its owner before replay; no replacement grant was issued".into(),
    ))?;
    let initialization: FeatureInitializations = serde_json::from_str(saved)
        .map_err(|_| Error::Store("saved Worker Feature initialization is invalid".into()))?;
    let canonical = serde_json::to_string(&initialization).map_err(|_| {
        Error::Store("saved Worker Feature initialization could not be encoded".into())
    })?;
    Ok((initialization, canonical))
}

pub(crate) fn require_binding(binding: Option<&str>, expected: &str) -> Result<()> {
    if binding != Some(expected) {
        return Err(Error::RepositoryConflict(
            "saved Worker create fingerprint does not bind its resolved Feature initialization"
                .into(),
        ));
    }
    Ok(())
}

/// Generic create evidence in the format already stored by SQLite. Both
/// backends must compare all available components in the original order.
pub(crate) struct CreateEvidence<'a> {
    pub(crate) workspace: &'a str,
    pub(crate) worker: &'a RuntimeWorkerRef,
    pub(crate) request: &'a str,
    pub(crate) create: &'a str,
    pub(crate) initialization: &'a str,
    pub(crate) memory_language: Option<&'a str>,
    pub(crate) plugin_plan: Option<&'a str>,
}

impl CreateEvidence<'_> {
    pub(crate) fn fingerprint(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(b"workspace-worker-evidence-v1\0");
        for part in [
            self.workspace,
            &self.worker.runtime_id,
            &self.worker.worker_id,
            self.request,
            self.create,
            self.initialization,
            self.memory_language.unwrap_or(""),
            self.plugin_plan.unwrap_or(""),
        ] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
        format!(
            "sha256:{}",
            digest
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    }
}

pub(super) fn require_same(
    saved: &FeatureInitializations,
    resolved: &FeatureInitializations,
) -> Result<()> {
    if saved != resolved {
        return Err(Error::RepositoryConflict(
            "Worker create allocation already has different resolved Feature initialization; reuse the saved resolution, not current defaults".into(),
        ));
    }
    Ok(())
}
