// Included in store::tests: real native writer contention and durable recovery,
// reusing the notification fixtures rather than mocking scan SQL or authority.
#[tokio::test]
async fn busy_notification_scans_preserve_offers_sources_and_connection_policy() {
    let (directory, store) = tracking_store_fixture().await;
    tracking_store_assign(&store, "scan-assignment", "scan-assign");
    lifecycle_grant(&store, "first");
    lifecycle_grant(&store, "second");
    for id in ["first", "second"] {
        store
            .capture_worker_lifecycle(
                "w",
                id,
                &lifecycle_event(id, WorkerLifecycleOutcome::Completed),
            )
            .unwrap();
    }
    let (_, job) = job_notice_fixture(&store, "scan-job", true);
    let first = store.lifecycle_scan_targets("w", 1).unwrap().remove(0);
    let snapshot = || {
        store
            .with_conn(|conn| {
                Ok([
                    "notification_sources",
                    "notification_decisions",
                    "notification_source_offers",
                    "worker_lifecycle_scan_offers",
                    "notification_acknowledgements",
                ]
                .map(|table| stored_fixture_rows(conn, table)))
            })
            .unwrap()
    };
    let before = snapshot();
    store
        .with_conn(|conn| {
            conn.busy_timeout(Duration::from_millis(137))?;
            Ok(())
        })
        .unwrap();
    let writer = Connection::open(directory.path().join("workspace.db")).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let scans = [
        store
            .list_pending_job_notifications("w", 10)
            .map(|v| v.len()),
        store.lifecycle_scan_targets("w", 10).map(|v| v.len()),
        store.pending_worker_lifecycle("w", 10).map(|v| v.len()),
        store
            .list_pending_ticket_worker_notifications("w", 10)
            .map(|v| v.len()),
        store
            .list_pending_ticket_assignment_deliveries("w", 10)
            .map(|v| v.len()),
        store
            .list_pending_subject_ticket_assignment_deliveries("w", "tracking-subject", 10)
            .map(|v| v.len()),
    ];
    for result in scans {
        assert!(
            matches!(result, Err(Error::Sqlite(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy))
        );
    }
    assert_eq!(
        snapshot(),
        before,
        "failed reservation must not advance offers or lose sources"
    );
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, u64>(0))?,
                137
            );
            Ok(())
        })
        .unwrap();
    // A normal binding read can complete while the competing writer remains
    // reserved; this is a storage read, not proof verification or effect authority.
    assert!(
        ControlPlaneStore::get_workspace_runtime_binding(&store, "w", "r")
            .await
            .unwrap()
            .is_some()
    );
    // JTI writes still contend, never report success or release replay ownership
    // just because opportunistic scans now defer their writer reservations.
    let jti = ControlPlaneStore::consume_worker_mutation_source_jti(
        &store, "w", "r", "scan-jti", 100, 1, "now",
    )
    .await;
    assert!(
        matches!(jti, Err(Error::Sqlite(error)) if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy))
    );
    writer.execute_batch("ROLLBACK").unwrap();
    let second = store.lifecycle_scan_targets("w", 1).unwrap().remove(0);
    assert_ne!(
        first.grant.grant_id, second.grant.grant_id,
        "deferred scan must retain fair next offer"
    );
    let pending = store.pending_worker_lifecycle("w", 10).unwrap();
    assert_eq!(pending.len(), 2);
    assert_ne!(pending[0].delivery_id, pending[1].delivery_id);
    assert!(
        store
            .list_pending_job_notifications("w", 10)
            .unwrap()
            .iter()
            .any(|v| v.delivery_id == job.delivery_id)
    );
    assert!(
        ControlPlaneStore::consume_worker_mutation_source_jti(
            &store, "w", "r", "scan-jti", 100, 1, "now"
        )
        .await
        .unwrap()
    );
    assert!(
        !ControlPlaneStore::consume_worker_mutation_source_jti(
            &store, "w", "r", "scan-jti", 100, 1, "now"
        )
        .await
        .unwrap()
    );
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row("PRAGMA busy_timeout", [], |r| r.get::<_, u64>(0))?,
                137
            );
            Ok(())
        })
        .unwrap();
}
