#[test]
fn subject_delete_store_rejects_missing_exclusion_field_malformed_receipt_and_workspace_owner() {
    for invalid in 0..4 {
        let (_temp, store, _worker, _path) = canonical_worker_store();
        let root = store.root.clone();
        let id = WorkerId::now_v7();
        let request = serde_json::json!({"workspace_id": "workspace-a", "worker_id": id,
            "create_fingerprint": "fenced-create", "operation_id": "delete-1"});
        let mut response = request.clone();
        response["originals_absent"] = false.into();
        let mut runtime = serde_json::json!({"schema_version": SCHEMA_VERSION,
            "display_name": "retained", "backend": "fs_store", "status": "running", "next_diagnostic_id": 1,
            "workspace_owners": {"workspace-a": "server-a"}, "diagnostics": [],
            "subject_delete_worker_fences": { id.to_string(): {"request": request, "response": response} }});
        match invalid {
            0 => {
                runtime
                    .as_object_mut()
                    .unwrap()
                    .remove("subject_delete_worker_fences");
            }
            1 => {
                runtime["subject_delete_worker_fences"][id.to_string()]["response"]["create_fingerprint"] =
                    "different".into()
            }
            2 => runtime["workspace_owners"] = serde_json::json!({}),
            _ => {
                runtime["subject_delete_worker_fences"][id.to_string()]["request"]["worker_id"] =
                    WorkerId::now_v7().to_string().into()
            }
        }
        let bytes = serde_json::to_vec(&runtime).unwrap();
        fs::write(root.join(RUNTIME_FILE), &bytes).unwrap();
        drop(store);
        assert!(FsRuntimeStore::open_or_create(root.clone(), "test-runtime").is_err());
        assert_eq!(fs::read(root.join(RUNTIME_FILE)).unwrap(), bytes);
    }
}
