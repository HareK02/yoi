// Exercise the real owner-locked store migration and canonical reader. Historical
// snapshots remain receipt evidence, never the current execution's observation.

fn receipt_sequence_document(worker: &PersistedWorkerRecord) -> serde_json::Value {
    let mut document = serde_json::to_value(WorkerAggregateRecord::from_persisted(worker)).unwrap();
    let snapshot = serde_json::json!({
        "last_command_id": 37,
        "last_finished_submission_request_id": "retained-finished-input",
        "flow": {"kind": "unavailable"},
        "state": {"kind": "idle"}
    });
    let history_key = "stop_results";
    document["restore_guard"][history_key]["retained-stop"] = serde_json::json!({
        "request": {"reason": "original reason", "stop_intent": {
            "request_id": "retained-stop",
            "expected_observation_token": document["restore_guard"]["observation_token"]
        }},
        "receipt": {
            "worker_ref": worker.worker_ref, "status": "stopped", "lifecycle": "stopped",
            "replayed": false, "worker_state": snapshot,
            "command": {"kind": "acknowledged", "acknowledgement": {
                "command_id": 37, "command": "shutdown", "disposition": "accepted",
                "state": snapshot
            }}
        }
    });

    document
}

#[test]
fn current_receipt_decoder_requires_sequence_without_legacy_defaults() {
    let (_temp, store, worker, path) = canonical_worker_store();
    let document = receipt_sequence_document(&worker);
    fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let before = fs::read(&path).unwrap();
    let error = store.read_worker_record(&worker.worker_ref).unwrap_err();
    assert!(error.to_string().contains("state_sequence"));
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn current_receipt_history_roundtrips_without_stop_operation_identity() {
    let (_temp, store, worker, path) = canonical_worker_store();
    let mut document = receipt_sequence_document(&worker);
    let receipt = &mut document["restore_guard"]["stop_results"]["retained-stop"]["receipt"];
    receipt["worker_state"]["state_sequence"] = serde_json::json!(91);
    receipt["command"]["acknowledgement"]["state"]["state_sequence"] = serde_json::json!(91);
    fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let saved = store.read_worker_record(&worker.worker_ref).unwrap();
    store.write_worker_record(&saved).unwrap();
    let disk: serde_json::Value = read_json(&path, "read current receipt history").unwrap();
    assert_eq!(
        disk["restore_guard"]["stop_results"],
        document["restore_guard"]["stop_results"]
    );
    assert!(disk["restore_guard"].get("stop_owners").is_none());
    assert!(
        disk["restore_guard"]["stop_results"]["retained-stop"]
            .get("operation_id")
            .is_none()
    );
    store.read_worker_record(&worker.worker_ref).unwrap();
}

#[test]
fn current_decoder_rejects_stop_owner_and_history_operation_identity() {
    for legacy_owner in [false, true] {
        let (_temp, store, worker, path) = canonical_worker_store();
        let mut document = receipt_sequence_document(&worker);
        let receipt = &mut document["restore_guard"]["stop_results"]["retained-stop"]["receipt"];
        receipt["worker_state"]["state_sequence"] = serde_json::json!(91);
        receipt["command"]["acknowledgement"]["state"]["state_sequence"] = serde_json::json!(91);
        document["restore_guard"]["stop_results"]["retained-stop"]["operation_id"] =
            serde_json::json!(WorkerLifecycleOperationId::new());
        if legacy_owner {
            let guard = document["restore_guard"].as_object_mut().unwrap();
            let history = guard.remove("stop_results").unwrap();
            guard.insert("stop_owners".into(), history);
        }
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(store.read_worker_record(&worker.worker_ref).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}
