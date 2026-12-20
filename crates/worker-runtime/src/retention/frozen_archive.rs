//! Collect producer-owned external Session members under the parent publication fence.

use super::*;

impl FsWorkerRetentionProvider {
    /// Subject release includes branch originals; removal uses the ordinary
    /// active canonical recording scope for its fixed-end comparison.
    pub(crate) fn capture_external_recording_members(
        &self,
        owner: &Path,
        workspace: &str,
        parent: &session_store::retention::SessionRetentionGuard,
        include_branches: bool,
    ) -> Result<Vec<WorkerRemovalSessionMember>, RuntimeError> {
        if aggregate_session_id(owner)? != Some(parent.session_id()) {
            return Err(RuntimeError::InvalidRequest(
                "External Session owner changed".into(),
            ));
        }
        let bindings = external_session_bindings(owner, workspace)?;
        let mut sessions = bindings
            .iter()
            .filter_map(|binding| binding.session_id)
            .collect::<Vec<_>>();
        if sessions.contains(&parent.session_id()) {
            return Err(RuntimeError::InvalidRequest(
                "External Session aliases its parent".into(),
            ));
        }
        sessions.sort();
        let retention = runtime_session_retention(&self.runtime_root);
        let guards = sessions
            .iter()
            .map(|session| retention.lock_live(*session))
            .collect::<Result<Vec<_>, _>>()
            .map_err(retention_error)?;
        let mut members = Vec::new();
        for binding in bindings {
            let Some(session) = binding.session_id else {
                continue;
            };
            let guard = &guards[sessions
                .binary_search(&session)
                .expect("locked external Session")];
            let descriptors = match binding.active_segment_id {
                Some(segment) if binding.materialized => {
                    let root = binding.aggregate(owner).join("session");
                    let result = if include_branches {
                        session_store::capture::recording_union_catalog_worker_guarded(
                            &root,
                            session,
                            segment,
                            Default::default(),
                            guard,
                        )
                    } else {
                        session_store::capture::recording_catalog_worker_guarded(
                            &root,
                            session,
                            segment,
                            Default::default(),
                            guard,
                            |descriptors| descriptors.to_vec(),
                        )
                    };
                    result.map_err(|error| RuntimeError::RecordingSourceUnavailable {
                        message: error.to_string(),
                    })?
                }
                None if !binding.materialized => Vec::new(),
                _ => {
                    return Err(RuntimeError::InvalidRequest(
                        "External Session active lineage missing".into(),
                    ));
                }
            };
            members.push(WorkerRemovalSessionMember {
                session_id: session,
                active_segment_id: binding.active_segment_id,
                materialized: binding.materialized,
                end: session_store::capture::RecordingPosition {
                    canonical_order: descriptors.len() as u64,
                    byte_offset: 0,
                },
                descriptors,
            });
        }
        members.sort_by_key(|member| member.session_id);
        Ok(members)
    }
}
