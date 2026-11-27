//! Post-commit acknowledgement loss at the human body/start boundary. Feature
//! initialization and saved operation replay are real; a gateway response hides
//! the accepted result only after it exists. Reopening SQLite is not process restart.
use super::spawn_repair::{creation, receipts};
use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_successor_start_lost_response_replays_without_duplicate_connections() {
    let mut f = ConnectedBody::with_model(ManagementModel).await;
    let (subject, parent) = start_parent(&mut f).await;
    let child = spawn(&f, &parent, &child_request("lost-start-child")).await;
    let issued = execution(&f, &child);
    let child_creation = creation(&f.connected.api.config_store, &child);
    let original_receipts = receipts(&f.connected.api.config_store, &child);
    assert_eq!(original_receipts.len(), 2);
    assert!(
        original_receipts
            .iter()
            .all(|(_, _, _, receipt)| receipt.is_some())
    );
    let original = [(&parent, &child), (&child, &parent)].map(|(source, target)| {
        f.connected
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, source, target)
            .unwrap()
            .unwrap()
    });
    let released = f
        .ok(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"lost-start-release"}),
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    assert!(f.read(&subject).await["current"].is_null());
    let request = absent_start("lost-start-successor");
    f.lose_start_ack.store(true, Ordering::SeqCst);
    let (status, _) = f
        .request(
            "POST",
            &format!("{}/start", body_path(&subject)),
            request.clone(),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "accepted acknowledgement is hidden from caller"
    );
    assert!(!f.lose_start_ack.load(Ordering::SeqCst));
    let current = f.read(&subject).await;
    let next = RuntimeWorkerRef::new(
        CONNECTED_RUNTIME,
        current["current"]["worker_id"].as_str().unwrap(),
    );
    assert_ne!(next, parent);
    assert_eq!(f.worker_count(), 3);
    let owner_key = format!("{}{}", subjektiv::SUBJECT_WORKER_SINGLETON_PREFIX, subject);
    let owner = f
        .connected
        .api
        .config_store
        .management_owner_connection(TEST_WORKSPACE_ID, &owner_key)
        .unwrap()
        .unwrap();
    assert_eq!(
        owner.controller, next,
        "normal Feature initialization committed before lost ACK"
    );
    let next_creation = creation(&f.connected.api.config_store, &next);
    assert_eq!(next_creation.as_array().unwrap().len(), 1);
    assert_eq!(next_creation[0]["state"], "created");
    assert!(next_creation[0]["initialization"].as_str().is_some());

    // The original absent-current request, not a fresh intent using current P2.
    for _ in 0..2 {
        let replay = f.mutate(&subject, "/start", request.clone()).await;
        assert_eq!(replay["disposition"], "accepted");
        assert_eq!(f.read(&subject).await["current"], current["current"]);
        assert_eq!(f.worker_count(), 3);
    }
    let reopened = SqliteWorkspaceStore::open(&f.connected.api.config.database_path).unwrap();
    assert_eq!(
        reopened
            .management_owner_connection(TEST_WORKSPACE_ID, &owner_key)
            .unwrap(),
        Some(owner)
    );
    assert_eq!(creation(&reopened, &next), next_creation);
    assert_eq!(creation(&reopened, &child), child_creation);
    assert_eq!(receipts(&reopened, &child), original_receipts);
    for grant in &original {
        assert_eq!(
            reopened
                .get_worker_control_grant(TEST_WORKSPACE_ID, &grant.grant_id)
                .unwrap(),
            Some(grant.clone())
        );
    }
    let active = reopened
        .list_active_worker_control_grants(TEST_WORKSPACE_ID, &next, 10)
        .unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].grant_id, original[0].grant_id);
    assert_eq!(
        reopened
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &child, &next)
            .unwrap()
            .unwrap()
            .grant_id,
        original[1].grant_id
    );
    assert!(
        reopened
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &parent, &child)
            .unwrap()
            .is_none()
    );
    assert_eq!(execution(&f, &child), issued);
    let list = public_list(&f, &next).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let (status, detail) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &next,
        "GET",
        &format!(
            "{}/{}/{}",
            control_path(),
            child.runtime_id,
            child.worker_id
        ),
        &Value::Null,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "current public observation: {detail}"
    );
    let (status, denial) = connected_worker_request(
        &f.connected.backend_url,
        &f.connected.identity,
        &parent,
        "POST",
        &control_path(),
        &child_request("lost-start-old-request"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "old body cannot regain effects: {denial}"
    );
    assert_eq!(f.worker_count(), 3);
    assert_eq!(receipts(&reopened, &child), original_receipts);
    assert_eq!(execution(&f, &child), issued);
    eprintln!(
        "MANAGEMENT_REPLAY_FACTS accepted Feature initialization then hidden start ACK=502; exact absent-current operation replay twice preserves P2/one allocation/two original receipts/provenance/execution; SQLite reopen/current public detail=200/old spawn=401; not a process restart or a delivery-unknown reclassification"
    );
    let current = f.read(&subject).await;
    stop_management_body(&f, &subject, current).await;
}
