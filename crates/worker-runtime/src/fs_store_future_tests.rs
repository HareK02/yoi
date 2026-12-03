//! Test-only schema append through the production tree publisher. Real files,
//! owner lock, retained converters, validation, sync and rename are connected;
//! only the next schema's planner/converter/decoder and deterministic faults
//! are test-local. No production reader admits the test schema.
use super::*;
use serde_json::{Value, json};

const NEXT_SCHEMA: u32 = SCHEMA_VERSION + 1;

fn tree_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, at: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, files);
            } else {
                files.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path).unwrap(),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(root, root, &mut files);
    files
}

fn fixture(source: u32) -> (tempfile::TempDir, PathBuf, WorkerRef) {
    let (temp, store, worker, path) = super::tests::canonical_worker_store();
    let root = store.root.clone();
    let mut document: Value = read_json(&path, "fixture").unwrap();
    document["schema_version"] = json!(source);
    if matches!(
        source,
        MEMORY_RETIREMENT_SCHEMA_VERSION | FEATURE_INITIALIZATION_SCHEMA_VERSION
    ) {
        document.as_object_mut().unwrap().remove("cancel_results");
    }
    atomic_write_json(&path, &document, "fixture").unwrap();
    super::tests::write_empty_schema_v21_store(&root);
    let runtime_path = root.join(RUNTIME_FILE);
    let mut runtime: Value = read_json(&runtime_path, "fixture").unwrap();
    runtime["schema_version"] = json!(source);
    runtime["workspace_owners"] = json!({"workspace-a":"owner-a"});
    let request = json!({"workspace_id":"workspace-a", "worker_id":worker.worker_id,
        "create_fingerprint":"frozen-create", "operation_id":"frozen-recovery"});
    runtime["subject_create_recovery_fences"] = json!({worker.worker_id.to_string(): {
        "request":request, "response":request
    }});
    atomic_write_json(&runtime_path, &runtime, "fixture").unwrap();
    super::tests::write_current_session(
        &path.parent().unwrap().join("session"),
        session_store::new_session_id(),
    );
    fs::write(root.join("auth.toml"), b"opaque auth evidence\n").unwrap();
    drop(store);
    (temp, root, worker.worker_ref)
}

// The new field has a real conversion, not just a bumped version number. The
// next decoder checks its contract before reusing current payload validation.
fn validate_next(root: &Path) -> Result<(), RuntimeError> {
    let path = root.join(RUNTIME_FILE);
    let mut document: Value = read_json(&path, "read next Runtime")?;
    let owners = document["workspace_owners"]
        .as_object()
        .ok_or_else(|| runtime_store_corrupt(&path, "missing Workspace owners".into()))?;
    let expected = owners
        .iter()
        .map(|(workspace, owner)| json!({"workspace_id":workspace, "owner":owner}))
        .collect::<Vec<_>>();
    if document["schema_version"] != NEXT_SCHEMA
        || document["workspace_owner_index"] != json!(expected)
        || document["migration_receipts"] != json!(["owner-index-v24"])
    {
        return Err(runtime_store_corrupt(
            &path,
            "invalid next Runtime schema".into(),
        ));
    }
    // In-memory payload projection only; the published next marker is never
    // downgraded on disk or made acceptable to the production reader.
    document["schema_version"] = json!(SCHEMA_VERSION);
    let snapshot: RuntimeSnapshot = serde_json::from_value(document)
        .map_err(|error| runtime_store_corrupt(&path, error.to_string()))?;
    snapshot.validate(&path)?;
    for entry in fs::read_dir(root.join(WORKERS_DIR)).unwrap() {
        let path = entry.unwrap().path().join(WORKER_FILE);
        let mut document: Value = read_json(&path, "read next Worker")?;
        if document["schema_version"] != NEXT_SCHEMA {
            return Err(runtime_store_corrupt(
                &path,
                "invalid next Worker schema".into(),
            ));
        }
        document["schema_version"] = json!(SCHEMA_VERSION);
        let worker: WorkerAggregateRecord = serde_json::from_value(document)
            .map_err(|error| runtime_store_corrupt(&path, error.to_string()))?;
        worker.validate(&path)?;
    }
    Ok(())
}

fn next_plan(root: &Path) -> Result<FsRuntimeStoreMigrationPlan, RuntimeError> {
    let document: Value = read_json(&root.join(RUNTIME_FILE), "plan next Runtime")?;
    if document["schema_version"] == NEXT_SCHEMA {
        validate_next(root)?;
        return Ok(FsRuntimeStoreMigrationPlan {
            current_schema_version: NEXT_SCHEMA,
            target_schema_version: NEXT_SCHEMA,
            migration_required: false,
            worker_count: 0,
            archived_orphan_worker_count: 0,
            migrated_worker_aggregate_count: 0,
            migrated_diagnostic_worker_ref_count: 0,
            cleared_diagnostic_worker_ref_count: 0,
            mapping_digest: legacy_worker_identity_mapping_digest(&[]),
            mappings: vec![],
            excluded_ephemeral_paths: vec![],
        });
    }
    let (mut plan, _) = plan_runtime_store_migration(root, "test-runtime")?;
    plan.target_schema_version = NEXT_SCHEMA;
    plan.migration_required = true;
    Ok(plan)
}

fn append_next_step(staging: &Path) -> Result<FsRuntimeStoreMigrationPlan, RuntimeError> {
    let plan = next_plan(staging)?;
    // Retained steps finish first, including nested Session migration and
    // current Runtime/Worker admission, on the very same staging tree.
    migrate_runtime_store_in_place(staging, "test-runtime")?;
    validate_completed_migration_staging(staging)?;
    let path = staging.join(RUNTIME_FILE);
    let mut document: Value = read_json(&path, "convert next Runtime")?;
    document["workspace_owner_index"] = json!(
        document["workspace_owners"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(workspace, owner)| { json!({"workspace_id":workspace, "owner":owner}) })
            .collect::<Vec<_>>()
    );
    document["migration_receipts"] = json!(["owner-index-v24"]);
    document["schema_version"] = json!(NEXT_SCHEMA);
    atomic_write_json(&path, &document, "append next Runtime step")?;
    for entry in fs::read_dir(staging.join(WORKERS_DIR)).unwrap() {
        let path = entry.unwrap().path().join(WORKER_FILE);
        let mut document: Value = read_json(&path, "convert next Worker")?;
        document["schema_version"] = json!(NEXT_SCHEMA);
        atomic_write_json(&path, &document, "append next Worker step")?;
    }
    Ok(plan)
}

#[test]
fn appended_runtime_step_publishes_new_schema_once_preserving_owner_and_data() {
    for source in [
        MEMORY_RETIREMENT_SCHEMA_VERSION,
        FEATURE_INITIALIZATION_SCHEMA_VERSION,
        SCHEMA_VERSION,
    ] {
        let (_temp, root, worker) = fixture(source);
        let options = FsRuntimeStoreOptions::new(&root).with_runtime_id("test-runtime");
        let before = tree_bytes(&root);
        let owner = acquire_runtime_store_owner_lock(&root).unwrap();
        let plan = next_plan(&root).unwrap();
        assert_eq!(plan.current_schema_version, source);
        assert_eq!(plan.target_schema_version, NEXT_SCHEMA);
        assert_eq!(tree_bytes(&root), before, "planning must not mutate input");
        publish_runtime_store_migration(&root, plan, append_next_step, validate_next).unwrap();
        assert!(
            matches!(
                FsRuntimeStore::migrate(&options),
                Err(RuntimeError::RuntimeStoreAlreadyOpen { .. })
            ),
            "tree replacement must not replace the owner lock"
        );
        validate_next(&root).unwrap();
        let runtime: Value = read_json(&root.join(RUNTIME_FILE), "published next Runtime").unwrap();
        assert_eq!(runtime["schema_version"], NEXT_SCHEMA);
        assert_eq!(
            runtime["workspace_owner_index"],
            json!([{"workspace_id":"workspace-a", "owner":"owner-a"}])
        );
        let original: Value =
            serde_json::from_slice(&before[&PathBuf::from(RUNTIME_FILE)]).unwrap();
        for field in [
            "workspace_owners",
            "subject_create_recovery_fences",
            "display_name",
            "diagnostics",
        ] {
            assert_eq!(runtime[field], original[field], "lost {field}");
        }
        let worker_path = PathBuf::from(WORKERS_DIR)
            .join(worker.worker_id.to_string())
            .join(WORKER_FILE);
        let mut expected: Value = serde_json::from_slice(&before[&worker_path]).unwrap();
        expected["schema_version"] = json!(NEXT_SCHEMA);
        expected["cancel_results"] = json!({});
        assert_eq!(
            read_json::<Value>(&root.join(&worker_path), "published next Worker").unwrap(),
            expected
        );
        for (path, bytes) in &before {
            if path != Path::new(RUNTIME_FILE) && path != &worker_path {
                assert_eq!(
                    &fs::read(root.join(path)).unwrap(),
                    bytes,
                    "changed {}",
                    path.display()
                );
            }
        }
        let once = tree_bytes(&root);
        let plan = next_plan(&root).unwrap();
        assert!(!plan.migration_required);
        publish_runtime_store_migration(
            &root,
            plan,
            |_| panic!("step applied twice"),
            |_| panic!("noop publication"),
        )
        .unwrap();
        assert_eq!(tree_bytes(&root), once);
        drop(owner);
        // Reopen the test schema through its own decoder under a new owner;
        // production remains strict rather than silently initializing it.
        let _reopened = acquire_runtime_store_owner_lock(&root).unwrap();
        validate_next(&root).unwrap();
        assert!(plan_runtime_store_migration(&root, "test-runtime").is_err());
        assert_eq!(tree_bytes(&root), once);
    }
}

#[test]
fn appended_runtime_step_failure_discards_staging_and_retry_preserves_identity() {
    for fail_validation in [false, true] {
        let (_temp, root, _) = fixture(MEMORY_RETIREMENT_SCHEMA_VERSION);
        let _owner = acquire_runtime_store_owner_lock(&root).unwrap();
        let before = tree_bytes(&root);
        let plan = next_plan(&root).unwrap();
        let error = publish_runtime_store_migration(
            &root,
            plan,
            |staging| {
                let plan = append_next_step(staging)?;
                if fail_validation {
                    let path = staging.join(RUNTIME_FILE);
                    let mut document: Value = read_json(&path, "inject invalid next schema")?;
                    document["workspace_owner_index"] = Value::Null;
                    atomic_write_json(&path, &document, "inject invalid next schema")?;
                    Ok(plan)
                } else {
                    Err(runtime_store_corrupt(
                        staging,
                        "injected next converter failure after writes".into(),
                    ))
                }
            },
            validate_next,
        )
        .unwrap_err();
        assert!(error.to_string().contains(if fail_validation {
            "invalid next Runtime schema"
        } else {
            "injected next converter failure"
        }));
        assert_eq!(
            tree_bytes(&root),
            before,
            "failed append changed canonical input"
        );
        for suffix in ["schema-v13-staging", "pre-schema-v13-backup"] {
            assert!(!migration_sibling(&root, suffix).unwrap().exists());
        }
        publish_runtime_store_migration(
            &root,
            next_plan(&root).unwrap(),
            append_next_step,
            validate_next,
        )
        .unwrap();
        validate_next(&root).unwrap();
        let runtime: Value = read_json(&root.join(RUNTIME_FILE), "retried next Runtime").unwrap();
        let original: Value =
            serde_json::from_slice(&before[&PathBuf::from(RUNTIME_FILE)]).unwrap();
        assert_eq!(
            runtime["subject_create_recovery_fences"],
            original["subject_create_recovery_fences"]
        );
        assert_eq!(runtime["workspace_owners"], original["workspace_owners"]);
        assert!(!next_plan(&root).unwrap().migration_required);
    }
}

#[test]
fn retained_runtime_startup_composes_manifest_and_session_version_boundaries() {
    use session_store::{LogEntry, WorkerSessionStore};
    // Representative crossings, not the Cartesian product. Local Manifest and
    // Session suites own their version matrices; this tests their Runtime caller.
    for (runtime_schema, manifest_schema, session_schema) in [(21, 3, 5), (22, 4, 6), (23, 5, 4)] {
        let (_temp, root, worker) = fixture(runtime_schema);
        let aggregate = root.join(WORKERS_DIR).join(worker.worker_id.to_string());
        let session_root = aggregate.join("session");
        let session_path = session_root.join("session.json");
        let mut session_document: Value = read_json(&session_path, "fixture").unwrap();
        let session = session_document["session_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let segment_path = fs::read_dir(session_root.join("segments"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .unwrap();
        let segment = segment_path
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let current = fs::read_to_string(&segment_path).unwrap();
        let frozen = match session_schema {
            4 => include_str!("retention/fixtures/system-input-v4.jsonl"),
            5 => include_str!(
                "../../session-store/src/legacy_session_log/tests/fixtures/v5-role-metadata.jsonl"
            ),
            _ => "",
        };
        fs::write(
            &segment_path,
            format!("{}\n{frozen}", current.lines().next().unwrap()),
        )
        .unwrap();
        session_document["schema_version"] = json!(session_schema);
        atomic_write_json(&session_path, &session_document, "frozen Session marker").unwrap();

        let mut config = manifest::WorkerManifestConfig::resolution_defaults();
        config.worker.name = Some(runtime_worker_name(worker.worker_id));
        let mut manifest = manifest::WorkerManifest::try_from(config).unwrap();
        manifest.feature.subjektiv.profile.enabled = true;
        manifest
            .feature
            .subjektiv
            .bind_workspace_settings(manifest::SubjektivMemorySettingsSnapshot {
                workspace_id: "workspace-a".into(),
                language: "日本語".into(),
            })
            .unwrap();
        let mut snapshot = manifest::write_persisted_worker_manifest_snapshot(&manifest).unwrap();
        snapshot["schema_version"] = json!(manifest_schema);
        if manifest_schema == 3 {
            snapshot["manifest"]["feature"]["subjektiv"]["workspace_settings"]["settings_revision"] =
                json!(99);
        }
        if manifest_schema <= 4 {
            snapshot["manifest"]["feature"]["merge_request"]["readiness_check"] = json!(true);
        }
        let mut metadata = session_store::WorkerMetadata::new(
            runtime_worker_name(worker.worker_id),
            Some(session_store::WorkerActiveSegmentRef::active_segment(
                session, segment,
            )),
        );
        metadata.workspace_id = Some("workspace-a".into());
        metadata.resolved_manifest_snapshot = Some(snapshot);
        let metadata_path = aggregate.join(WORKER_METADATA_FILE);
        atomic_write_json(&metadata_path, &metadata, "frozen Manifest metadata").unwrap();
        let before = tree_bytes(&root);
        let options = FsRuntimeStoreOptions::new(&root).with_runtime_id("test-runtime");
        let plan = FsRuntimeStore::migration_plan(&options).unwrap();
        assert!(plan.migration_required);
        assert_eq!(
            plan.migrated_worker_aggregate_count,
            usize::from(manifest_schema < 5)
        );
        assert_eq!(tree_bytes(&root), before);
        let opened = FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap();
        opened.store.read_worker_record(&worker).unwrap();
        let metadata: session_store::WorkerMetadata =
            read_json(&metadata_path, "migrated metadata").unwrap();
        let snapshot = metadata.resolved_manifest_snapshot.unwrap();
        if manifest_schema == 5 {
            assert_eq!(
                fs::read(&metadata_path).unwrap(),
                before[&metadata_path.strip_prefix(&root).unwrap().to_path_buf()]
            );
        }
        assert_eq!(snapshot["schema_version"], 5);
        assert_eq!(
            snapshot["manifest"]["worker"]["name"],
            runtime_worker_name(worker.worker_id)
        );
        assert_eq!(
            snapshot["manifest"]["feature"]["subjektiv"]["workspace_settings"],
            json!({"workspace_id":"workspace-a", "language":"日本語"})
        );
        assert!(
            snapshot["manifest"]["feature"]["merge_request"]
                .get("readiness_check")
                .is_none()
        );
        let session_store = WorkerSessionStore::open_read_only(&session_root).unwrap();
        let entries = session_store.read_all_read_only(session, segment).unwrap();
        assert_eq!(entries.len(), 1 + frozen.lines().count());
        for (entry, old) in entries[1..].iter().zip(frozen.lines()) {
            let old: Value = serde_json::from_str(old).unwrap();
            let new = serde_json::to_value(entry).unwrap();
            assert_eq!(new["ts"], old["ts"]);
            for field in ["entry_id", "origin", "derivation"] {
                assert_eq!(
                    new["entry"]["metadata"][field],
                    old["entry"]["metadata"][field]
                );
            }
            if session_schema == 5 {
                assert_eq!(new["entry"]["item"], old["entry"]["item"]);
            } else {
                let LogEntry::AnnotatedSystemItem { entry, .. } = entry else {
                    panic!("lost system input")
                };
                assert_eq!(
                    entry.item.history_text(),
                    old["entry"]["item"]["body"].as_str().unwrap()
                );
            }
        }
        let runtime: Value = read_json(&root.join(RUNTIME_FILE), "published Runtime").unwrap();
        let original: Value =
            serde_json::from_slice(&before[&PathBuf::from(RUNTIME_FILE)]).unwrap();
        assert_eq!(runtime["workspace_owners"], original["workspace_owners"]);
        assert_eq!(
            runtime["subject_create_recovery_fences"],
            original["subject_create_recovery_fences"]
        );
        drop(opened);
        let once = tree_bytes(&root);
        assert!(
            !FsRuntimeStore::migration_plan(&options)
                .unwrap()
                .migration_required
        );
        drop(FsRuntimeStore::open_or_create(root.clone(), "test-runtime").unwrap());
        assert_eq!(tree_bytes(&root), once);
    }
}
