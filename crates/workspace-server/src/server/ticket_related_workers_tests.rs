// Real SQLite service/projection integration with retained registry identities.
// The shared test API replaces Runtime execution; this is not transport-auth or
// live-Worker coverage. Participation never needs the Runtime to be reachable.
use super::*;

#[tokio::test]
async fn related_workers_preserve_multiple_records_after_registry_removal_without_rebinding() {
    let dir = tempfile::tempdir().unwrap();
    let api = test_api(dir.path()).await;
    let first = seed_cleanup_worker(&api, 71, "normal");
    let second = seed_cleanup_worker(&api, 72, "normal");
    let ticket = "related-workers-service";
    seed_cleanup_worker_assignment(&api, &first, ticket);
    let conn = rusqlite::Connection::open(&api.config.database_path).unwrap();
    conn.execute("INSERT INTO workspace_resource_keys(workspace_id,resource_kind,resource_id,sequence,resource_key,allocated_at) VALUES(?1,'ticket',?2,100071,'T-100071','fixture')", rusqlite::params![TEST_WORKSPACE_ID,ticket]).unwrap();
    let before = browser_ticket_detail(&api, ticket).unwrap().0;
    let context = server_request_context(
        Some(test_owner_actor()),
        None,
        None,
        None,
        &HeaderMap::new(),
    );
    let request = ticket::TicketRelatedWorkerAddRequest {
        runtime_id: "runtime-test".into(),
        worker_id: second.clone(),
        operation_key: "related-second".into(),
    };
    let added =
        ticket_related_workers::add(&api, &context, TEST_WORKSPACE_ID, ticket, request.clone())
            .unwrap();
    assert_eq!(added.record.worker_id, second);
    assert!(added.worker_resource_key.is_some());
    let identity = RuntimeWorkerRef::new("runtime-test", &second);
    assert!(
        api.store
            .list_worker_workdir_links(TEST_WORKSPACE_ID, &identity)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        ticket_related_workers::add(&api, &context, TEST_WORKSPACE_ID, ticket, request.clone())
            .unwrap(),
        added
    );
    api.store
        .delete_worker_registry(TEST_WORKSPACE_ID, &identity)
        .unwrap();
    let saved = ticket_related_workers::query(
        &api,
        &context,
        TEST_WORKSPACE_ID,
        ticket,
        ticket::TicketRelatedWorkersQuery {
            limit: Some(100),
            cursor: None,
        },
    )
    .unwrap();
    assert_eq!(saved.items.len(), 2);
    assert!(saved.items.iter().any(|record| record == &added));
    let after = browser_ticket_detail(&api, ticket).unwrap().0;
    assert_eq!(before.body, after.body);
    assert_eq!(before.state, after.state);
    assert_eq!(before.assignments, after.assignments);
    assert_eq!(before.assignment_tracking, after.assignment_tracking);
    assert_eq!(after.related_workers.items, saved.items);
    assert_eq!(
        ticket_related_workers::add(&api, &context, TEST_WORKSPACE_ID, ticket, request).unwrap(),
        added
    );
    let wire = serde_json::to_value(saved).unwrap();
    for record in wire["items"].as_array().unwrap() {
        assert!(record.get("state").is_none());
        assert!(record.get("available").is_none());
        assert!(record.get("record_id").is_some());
        assert!(record.get("record").is_none());
    }
}

#[tokio::test]
async fn related_worker_service_rejects_unrecorded_workspace_identity_without_effects() {
    let dir = tempfile::tempdir().unwrap();
    let api = test_api(dir.path()).await;
    let worker = seed_cleanup_worker(&api, 73, "normal");
    let ticket = "related-workers-denial";
    seed_cleanup_worker_assignment(&api, &worker, ticket);
    let context = server_request_context(
        Some(test_owner_actor()),
        None,
        None,
        None,
        &HeaderMap::new(),
    );
    let query = || ticket::TicketRelatedWorkersQuery {
        cursor: None,
        limit: Some(100),
    };
    let before =
        ticket_related_workers::query(&api, &context, TEST_WORKSPACE_ID, ticket, query()).unwrap();
    assert!(
        ticket_related_workers::add(
            &api,
            &context,
            TEST_WORKSPACE_ID,
            ticket,
            ticket::TicketRelatedWorkerAddRequest {
                runtime_id: "foreign-runtime".into(),
                worker_id: worker,
                operation_key: "foreign".into()
            }
        )
        .is_err()
    );
    assert_eq!(
        ticket_related_workers::query(&api, &context, TEST_WORKSPACE_ID, ticket, query()).unwrap(),
        before
    );
    assert!(
        ticket_related_workers::query(&api, &context, "other-workspace", ticket, query()).is_err()
    );
}
