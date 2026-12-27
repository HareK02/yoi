//! SQLite component tests: lifecycle proofs are supplied at the storage boundary;
//! real Controller acknowledgement is covered by the Server release integration suite.
use super::*;

fn seed(conn: &Connection) -> Result<()> {
    conn.execute_batch("INSERT INTO accounts(account_id,kind,handle,display_name,created_at,updated_at) VALUES('release-owner','user','release-owner','Owner','t','t');
        INSERT INTO workspaces(workspace_id,display_name,state,created_at,updated_at,owner_account_id) VALUES('release-workspace','W','active','t','t','release-owner');
        INSERT INTO worker_singleton_owners(workspace_id,singleton_key,runtime_id,worker_id,generation,created_at,updated_at) VALUES('release-workspace','subjektiv:subject','runtime','worker',1,'t','t');
        INSERT INTO worker_create_reservations(workspace_id,allocation_key,worker_id,runtime_id,create_fingerprint,state,created_at,updated_at,singleton_key,singleton_generation) VALUES('release-workspace','a','worker','runtime','fp','created','t','t','subjektiv:subject',1);")?;
    Ok(())
}
fn lease() -> WorkerSingletonLease {
    WorkerSingletonLease {
        worker: RuntimeWorkerRef::new("runtime", "worker"),
        key: "subjektiv:subject".into(),
        generation: 1,
    }
}
fn binding() -> WorkerInputHandoffBinding {
    WorkerInputHandoffBinding {
        subject_id: "subject".into(),
        writer_session_id: "session".into(),
        writer_binding_id: "binding".into(),
        database: feature_storage::DatabaseIdentity {
            scope: "workspace".into(),
            feature: "subjektiv".into(),
            physical: "physical".into(),
        },
    }
}
fn members() -> Vec<WorkerInputHandoffMember> {
    vec![WorkerInputHandoffMember {
        session_id: "session".into(),
        active_segment_id: None,
        materialized: false,
        end: session_store::capture::RecordingPosition {
            canonical_order: 0,
            byte_offset: 0,
        },
        descriptors: vec![],
        recording_end: None,
    }]
}

#[test]
fn release_input_handoff_preparation_cancel_reopen_and_admission_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.db");
    let store = SqliteWorkspaceStore::open_api_fixture(&path).unwrap();
    store.with_conn(seed).unwrap();
    let lease = lease();
    let binding = binding();
    let members = members();
    let workspace = "release-workspace";
    store
        .reserve_subject_release(workspace, &lease, "binding", "cancel")
        .unwrap();
    let cancelled = store
        .prepare_subject_release_input_handoff(workspace, &lease, "cancel", &binding, &members)
        .unwrap();
    assert!(!cancelled.released);
    assert!(
        store
            .list_pending_subject_release_input_handoffs(workspace, None, 100)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .update_subject_release_input_handoff(&cancelled, InputHandoffStatus::Admitted, None)
            .is_err()
    );
    store
        .cancel_subject_release(workspace, &lease, "binding", "cancel")
        .unwrap();
    assert!(
        store
            .get_subject_release_input_handoff(workspace, &lease.worker)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .prepare_subject_release_input_handoff(workspace, &lease, "cancel", &binding, &members)
            .is_err()
    );
    store
        .reserve_subject_release(workspace, &lease, "binding", "release")
        .unwrap();
    let prepared = store
        .prepare_subject_release_input_handoff(workspace, &lease, "release", &binding, &members)
        .unwrap();
    assert_eq!(
        store
            .prepare_subject_release_input_handoff(workspace, &lease, "release", &binding, &members)
            .unwrap(),
        prepared
    );
    let mut different = binding.clone();
    different.database.physical = "other".into();
    assert!(
        store
            .prepare_subject_release_input_handoff(
                workspace, &lease, "release", &different, &members
            )
            .is_err()
    );
    drop(store);
    let store = SqliteWorkspaceStore::open_for_test(&path).unwrap();
    assert_eq!(
        store
            .get_subject_release_input_handoff(workspace, &lease.worker)
            .unwrap(),
        Some(prepared.clone())
    );
    store
        .confirm_subject_release_proof(workspace, &lease, "binding", "release", false)
        .unwrap();
    store
        .release_subject_singleton(workspace, &lease, "binding", "release")
        .unwrap();
    assert!(
        store
            .update_subject_release_input_handoff(&prepared, InputHandoffStatus::Admitted, None)
            .is_err(),
        "stale pre-release observation cannot admit input"
    );
    let released = store
        .get_subject_release_input_handoff(workspace, &lease.worker)
        .unwrap()
        .unwrap();
    assert!(released.released && released.handoff.handoff_status == InputHandoffStatus::Pending);
    assert_eq!(
        store
            .list_pending_subject_release_input_handoffs(workspace, None, 100)
            .unwrap(),
        vec![released.clone()]
    );
    store
        .update_subject_release_input_handoff(
            &released,
            InputHandoffStatus::Pending,
            Some(WorkerInputHandoffCause::JobFailed),
        )
        .unwrap();
    assert!(
        store
            .update_subject_release_input_handoff(&released, InputHandoffStatus::Admitted, None)
            .is_err()
    );
    let failed = store
        .get_subject_release_input_handoff(workspace, &lease.worker)
        .unwrap()
        .unwrap();
    store
        .update_subject_release_input_handoff(&failed, InputHandoffStatus::Admitted, None)
        .unwrap();
    assert!(
        store
            .list_pending_subject_release_input_handoffs(workspace, None, 100)
            .unwrap()
            .is_empty()
    );
    let admitted = store
        .get_subject_release_input_handoff(workspace, &lease.worker)
        .unwrap()
        .unwrap();
    assert!(
        store
            .update_subject_release_input_handoff(&admitted, InputHandoffStatus::Pending, None)
            .is_err()
    );
    store.with_conn(|conn| {
        assert!(conn.execute("UPDATE subject_worker_releases SET binding_id='different' WHERE operation_id='release'", []).is_err());
        assert!(conn.execute("UPDATE subject_worker_releases SET recording_json=json_set(recording_json,'$.members',json('[]')) WHERE operation_id='release'", []).is_err());
        Ok(())
    }).unwrap();
}
