#[test]
fn current_decoder_rejects_legacy_intent_persisted_stop_and_bound_not_started() {
    for fault in ["intent", "unbound-stop", "not-started-bound"] {
        let (_temp, store, worker, path) = canonical_worker_store();
        let mut document =
            serde_json::to_value(WorkerAggregateRecord::from_persisted(&worker)).unwrap();
        match fault {
            "intent" => {
                document["execution_state"]["execution"]["restore_intent"] =
                    serde_json::json!("automatic")
            }
            "unbound-stop" => {
                document["execution_state"] = serde_json::json!({"state": "reconciliation_required", "execution": {"operation": "stop", "intent": {
                    "operation_id": WorkerLifecycleOperationId::new(), "pending_restore": null,
                    "request": document["execution_state"]["execution"]["request"], "binding": null,
                    "last_settled_status": document["status"], "progress": {"phase": "awaiting_termination"}
                }}});
            }
            "not-started-bound" => {
                document["status"] = serde_json::json!("stopped");
                document["execution_state"]["state"] = serde_json::json!("not_started");
            }
            _ => unreachable!(),
        }
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(
            store.read_worker_record(&worker.worker_ref).is_err(),
            "{fault}"
        );
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}
