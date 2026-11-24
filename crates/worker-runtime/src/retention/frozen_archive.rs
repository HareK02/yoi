//! Publish a verified copy before transferring recording responsibility. This is
//! not a removal receipt: the source, its ingress fence and all Session pins stay
//! owned by their existing contracts until Backend completes the handoff.

use super::*;

impl FsWorkerRetentionProvider {
    /// Capture generic external slots while the caller keeps the parent locked.
    /// The producer freeze must adopt these members before saving its scope;
    /// archive publication must never silently enlarge an already saved freeze.
    pub(crate) fn capture_external_removal_members(
        &self,
        owner: &Path,
        workspace: &str,
        parent: &session_store::retention::SessionRetentionGuard,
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
                    session_store::capture::recording_union_catalog_worker_guarded(
                        &binding.aggregate(owner).join("session"),
                        session,
                        segment,
                        Default::default(),
                        guard,
                    )
                    .map_err(|error| {
                        RuntimeError::RecordingSourceUnavailable {
                            message: error.to_string(),
                        }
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

    pub(crate) fn publish_frozen_archive(
        &self,
        request: &WorkerRetentionExecutionRequest,
        freeze: &WorkerRemovalFreeze,
    ) -> Result<WorkerSessionArchiveManifest, RuntimeError> {
        validate_request(request)?;
        if request.session_disposition != SessionDisposition::Archive
            || freeze.operation_id != request.operation_id
            || freeze.input_fingerprint != request.input_fingerprint
            || freeze.workspace_id != request.workspace_id
            || freeze.source_runtime_id != request.source_runtime_id
            || freeze.worker_id != request.worker_id
            || freeze.members.is_empty()
        {
            return Err(RuntimeError::InvalidRequest(
                "Frozen archive publication identity mismatch".into(),
            ));
        }
        let archive_id = request.archive_id.as_deref().ok_or_else(|| {
            RuntimeError::InvalidRequest("Frozen archive identity is missing".into())
        })?;
        let retention = runtime_session_retention(&self.runtime_root);
        let mut sessions = freeze
            .members
            .iter()
            .map(|m| m.session_id)
            .collect::<Vec<_>>();
        sessions.sort();
        sessions.dedup();
        if sessions.len() != freeze.members.len() {
            return Err(RuntimeError::InvalidRequest(
                "Duplicate frozen Session".into(),
            ));
        }
        let worker_dir = self.worker_dir(request.worker_id);
        let primary = if worker_dir.is_dir() {
            aggregate_session_id(&worker_dir)?.ok_or_else(|| {
                RuntimeError::InvalidRequest("Frozen parent Session missing".into())
            })?
        } else {
            self.session_archive_identity(archive_id)?
                .0
                .source_session_id
                .parse()
                .map_err(|_| {
                    RuntimeError::InvalidRequest("Invalid archived parent Session".into())
                })?
        };
        if !sessions.contains(&primary) {
            return Err(RuntimeError::InvalidRequest(
                "Frozen parent Session omitted".into(),
            ));
        }
        // External publishers acquire the parent before children, regardless of
        // UUID ordering. Preserve that order across inventory, copy and readers.
        // Publication keeps every existing pin; it is not a deletion.
        let mut guards = vec![retention.lock_live(primary).map_err(retention_error)?];
        if worker_dir.is_dir() {
            let mut actual = vec![primary];
            actual.extend(
                retained_bindings(&self.runtime_root, &worker_dir, &request.workspace_id)?
                    .into_iter()
                    .map(|binding| binding.session_id),
            );
            actual.extend(
                external_session_bindings(&worker_dir, &request.workspace_id)?
                    .into_iter()
                    .filter_map(|binding| binding.session_id),
            );
            actual.sort();
            if actual != sessions {
                return Err(RuntimeError::InvalidRequest(
                    "Frozen live Session set mismatch".into(),
                ));
            }
        }
        guards.extend(
            sessions
                .iter()
                .filter(|session| **session != primary)
                .map(|session| retention.lock_live(*session))
                .collect::<Result<Vec<_>, _>>()
                .map_err(retention_error)?,
        );
        let manifest = if worker_dir.is_dir() {
            commit_session_archive(self, request, &worker_dir)?
        } else {
            // Exact replay after source removal reads the already published copy;
            // absence of the source is never interpreted as an empty recording.
            let (manifest, _) = self.session_archive_identity(archive_id)?;
            validate_existing_archive(&self.archive_dir(archive_id)?, &manifest, false)?
        };
        if manifest.archive_id != archive_id
            || manifest.workspace_id != request.workspace_id
            || manifest.source_runtime_id != request.source_runtime_id
            || manifest.source_worker_id != request.worker_id
            || manifest.operation_id != request.operation_id
            || manifest.input_fingerprint != request.input_fingerprint
            || manifest.source_created_at != request.source_created_at
            || manifest.removed_at != request.removed_at
            || manifest.effective_profile != request.effective_profile
            || manifest.retention_class != request.retention_class
            || manifest.policy_id != request.policy_id
        {
            return Err(RuntimeError::InvalidRequest(
                "Frozen archive receipt mismatch".into(),
            ));
        }
        let archive_dir = self.archive_dir(archive_id)?;
        let archive_root = archive_dir.join("session");
        let external = archive_external_bindings(&archive_dir, &manifest)?;
        let mut archived_sessions = vec![primary];
        archived_sessions.extend(
            manifest
                .retained_sessions
                .iter()
                .map(|binding| binding.session_id),
        );
        archived_sessions.extend(external.iter().filter_map(|binding| binding.session_id));
        archived_sessions.sort();
        if archived_sessions != sessions || manifest.source_session_id != primary.to_string() {
            return Err(RuntimeError::InvalidRequest(
                "Frozen archive Session set mismatch".into(),
            ));
        }
        for member in &freeze.members {
            let guard = guards
                .iter()
                .find(|guard| guard.session_id() == member.session_id)
                .expect("locked member");
            let primary = member.session_id.to_string() == manifest.source_session_id;
            let child = external
                .iter()
                .find(|binding| binding.session_id == Some(member.session_id));
            let active = if primary {
                manifest.source_active_segment_id
            } else if let Some(child) = child {
                child.active_segment_id
            } else {
                manifest
                    .retained_sessions
                    .iter()
                    .find(|binding| binding.session_id == member.session_id)
                    .map(|binding| binding.active_segment_id)
            };
            let materialized = child.map_or(active.is_some(), |binding| binding.materialized);
            if active != member.active_segment_id || materialized != member.materialized {
                return Err(RuntimeError::InvalidRequest(
                    "Frozen archive lineage mismatch".into(),
                ));
            }
            let descriptors = match active {
                Some(segment) if primary => {
                    session_store::capture::recording_union_catalog_worker_guarded(
                        &archive_root,
                        member.session_id,
                        segment,
                        Default::default(),
                        guard,
                    )
                    .map_err(|error| {
                        RuntimeError::RecordingSourceUnavailable {
                            message: error.to_string(),
                        }
                    })?
                }
                Some(segment) if child.is_some() => {
                    session_store::capture::recording_union_catalog_worker_guarded(
                        &child
                            .expect("external route")
                            .aggregate(&archive_root)
                            .join("session"),
                        member.session_id,
                        segment,
                        Default::default(),
                        guard,
                    )
                    .map_err(|error| {
                        RuntimeError::RecordingSourceUnavailable {
                            message: error.to_string(),
                        }
                    })?
                }
                Some(segment) => session_store::capture::recording_union_catalog_fs_guarded(
                    &archive_root.join("retained-sessions"),
                    member.session_id,
                    segment,
                    Default::default(),
                    guard,
                )
                .map_err(|error| RuntimeError::RecordingSourceUnavailable {
                    message: error.to_string(),
                })?,
                None if !member.materialized && member.descriptors.is_empty() => Vec::new(),
                None => {
                    return Err(RuntimeError::InvalidRequest(
                        "Frozen archive source is missing".into(),
                    ));
                }
            };
            if descriptors != member.descriptors
                || member.end.byte_offset != 0
                || member.end.canonical_order != descriptors.len() as u64
            {
                return Err(RuntimeError::InvalidRequest(
                    "Archived originals do not match the complete frozen recording scope".into(),
                ));
            }
        }
        Ok(manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real Host storage and archive readers; lifecycle/Backend adoption is outside
    // this component fixture. The opaque registry is never a source of ownership.
    #[test]
    fn frozen_external_union_preserves_history_pending_members_and_pins() {
        use session_store::retention::SessionRetentionPin;
        use session_store::{Store, WorkerMetadataStore};
        let root = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let parent = session_store::new_session_id();
        let request = super::super::tests::request(worker, SessionDisposition::Archive);
        let provider = FsWorkerRetentionProvider::new(root.path());
        let owner = provider.worker_dir(worker);
        let mut metadata = session_store::WorkerMetadata::new(
            worker.to_string(),
            Some(session_store::WorkerActiveSegmentRef::pending_segment(
                parent,
            )),
        );
        metadata.workspace_id = Some(request.workspace_id.clone());
        super::super::tests::write_json(&owner.join("metadata.json"), &metadata);
        let retention = runtime_session_retention(root.path());
        let storage = session_store::external_storage::FeatureExternalStorage::open(
            owner.join("external/builtin.sub-worker"),
        )
        .unwrap()
        .with_parent_retention(retention.clone(), parent);
        storage.publish_registry(b"\xffopaque registry").unwrap();
        let mut child_sessions = Vec::new();
        for materialized in [true, false] {
            let session = session_store::new_session_id();
            child_sessions.push(session);
            let child = storage
                .child_store(uuid::Uuid::now_v7(), "child", true)
                .unwrap();
            let mut active = None;
            if materialized {
                for _ in 0..2 {
                    let segment = session_store::new_segment_id();
                    child.create_segment(session, segment, &[session_store::LogEntry::AnnotatedSegmentStart {
                        ts: 1, session_id: session, system_prompt: None,
                        config: Default::default(),
                        history: vec![session_store::LoggedHistoryEntry {
                            item: session_store::LoggedItem::Message {
                                role: session_store::LoggedRole::User,
                                content: vec![session_store::LoggedContentPart::Text { text: segment.to_string() }],
                            },
                            metadata: session_store::LoggedSessionHistoryMetadata {
                                entry_id: session_store::LoggedSessionHistoryEntryId(uuid::Uuid::now_v7().to_string()),
                                origin: session_store::LoggedSessionHistoryOrigin::LocalHumanInput,
                                derivation: None, input_metadata: None,
                            },
                        }],
                        forked_from: None, compacted_from: None,
                    }]).unwrap();
                    active = Some(segment);
                }
            }
            let mut metadata = session_store::WorkerMetadata::new(
                "child",
                Some(session_store::WorkerActiveSegmentRef {
                    session_id: session,
                    segment_id: active,
                }),
            );
            metadata.workspace_id = Some(request.workspace_id.clone());
            child.write(&metadata).unwrap();
        }
        let pin = SessionRetentionPin(uuid::Uuid::now_v7());
        for session in std::iter::once(parent).chain(child_sessions.iter().copied()) {
            retention.retain_before_publication(session, pin).unwrap();
        }
        let parent_guard = retention.lock_live(parent).unwrap();
        let mut members = provider
            .capture_external_removal_members(&owner, &request.workspace_id, &parent_guard)
            .unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(
            members
                .iter()
                .find(|member| member.materialized)
                .unwrap()
                .descriptors
                .len(),
            2
        );
        members.push(WorkerRemovalSessionMember {
            session_id: parent,
            active_segment_id: None,
            materialized: false,
            end: Default::default(),
            descriptors: Vec::new(),
        });
        drop(parent_guard);
        let freeze = WorkerRemovalFreeze {
            operation_id: request.operation_id.clone(),
            input_fingerprint: request.input_fingerprint.clone(),
            workspace_id: request.workspace_id.clone(),
            source_runtime_id: request.source_runtime_id.clone(),
            worker_id: worker,
            members,
        };
        let mut incomplete = freeze.clone();
        incomplete
            .members
            .retain(|member| member.session_id != child_sessions[0]);
        assert!(
            provider
                .publish_frozen_archive(&request, &incomplete)
                .is_err()
        );
        assert!(
            !provider
                .archive_dir(request.archive_id.as_ref().unwrap())
                .unwrap()
                .exists()
        );
        let manifest = provider.publish_frozen_archive(&request, &freeze).unwrap();
        assert!(manifest.retained_sessions.is_empty());
        let mut truncated = freeze.clone();
        let member = truncated
            .members
            .iter_mut()
            .find(|member| member.materialized)
            .unwrap();
        member.descriptors.pop();
        member.end.canonical_order = member.descriptors.len() as u64;
        assert!(
            provider
                .publish_frozen_archive(&request, &truncated)
                .is_err()
        );
        drop(storage);
        fs::remove_dir_all(&owner).unwrap();
        assert_eq!(
            provider.publish_frozen_archive(&request, &freeze).unwrap(),
            manifest
        );
        for session in std::iter::once(parent).chain(child_sessions.iter().copied()) {
            assert_eq!(retention.pins(session).unwrap(), [pin]);
        }
        assert!(
            provider
                .publish_frozen_archive(&request, &incomplete)
                .is_err()
        );
    }

    // Storage-only crash-window test. Runtime Stop/freeze authority is exercised
    // by worker_backend::removal_tests, not by this supplied provider fixture.
    #[test]
    fn frozen_archive_replay_preserves_attested_unmaterialized_session_but_rejects_missing_archive()
    {
        let root = tempfile::tempdir().unwrap();
        let worker = WorkerId::now_v7();
        let session = session_store::new_session_id();
        let request = super::super::tests::request(worker, SessionDisposition::Archive);
        let provider = FsWorkerRetentionProvider::new(root.path());
        let mut metadata = session_store::WorkerMetadata::new(
            worker.to_string(),
            Some(session_store::WorkerActiveSegmentRef::pending_segment(
                session,
            )),
        );
        metadata.workspace_id = Some(request.workspace_id.clone());
        super::super::tests::write_json(
            &provider.worker_dir(worker).join("metadata.json"),
            &metadata,
        );
        let freeze = WorkerRemovalFreeze {
            operation_id: request.operation_id.clone(),
            input_fingerprint: request.input_fingerprint.clone(),
            workspace_id: request.workspace_id.clone(),
            source_runtime_id: request.source_runtime_id.clone(),
            worker_id: worker,
            members: vec![WorkerRemovalSessionMember {
                session_id: session,
                active_segment_id: None,
                materialized: false,
                end: Default::default(),
                descriptors: Vec::new(),
            }],
        };
        let manifest = provider.publish_frozen_archive(&request, &freeze).unwrap();
        assert_eq!(manifest.content_file_count, 0);
        assert!(provider.worker_dir(worker).exists());
        std::fs::remove_dir_all(provider.worker_dir(worker)).unwrap();
        assert_eq!(
            provider.publish_frozen_archive(&request, &freeze).unwrap(),
            manifest
        );
        std::fs::remove_dir_all(
            provider
                .archive_dir(request.archive_id.as_ref().unwrap())
                .unwrap(),
        )
        .unwrap();
        assert!(provider.publish_frozen_archive(&request, &freeze).is_err());
    }
}
