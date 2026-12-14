// Reuse the conversation Runtime fixture. A real participant is available, but
// neither a result nor its replay should turn into a request to that participant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn implementation_result_recovery_does_not_target_conversation_members() {
    let (_dir, api, execution) = runtime_fixture().await;
    let (recipient, _) = live_subject(&api, "result-participant").await;
    let (_, reporter) = live_subject(&api, "result-reporter").await;
    let (_, post) = saved_runtime_comment(&api, "participant-post", &[&recipient]);
    assert_eq!(
        dispatch_post(&api, &post),
        vec![(recipient, DeliveryOutcome::Accepted)]
    );
    let spawns = execution.spawns.load(Ordering::SeqCst);
    let submitted = execution.inputs.lock().unwrap().len();
    let report = server_api::TicketImplementationResultRequest {
        operation_key: "report".into(),
        kind: server_api::TicketImplementationResultKind::Result,
        body: "Implementation evidence".into(),
        merge_request: None,
    };
    let binding = api
        .store
        .get_workspace_runtime_binding(WS, &reporter.runtime_id)
        .await
        .unwrap()
        .unwrap();
    let save = || {
        api.config_store
            .record_implementation_result(
                WS,
                &post.ticket_id,
                &report,
                &reporter,
                &binding.binding_id,
            )
            .unwrap()
    };
    let receipt = save();
    notification_delivery::recover_ticket_notifications(&api);
    assert_eq!(save(), receipt);
    notification_delivery::recover_ticket_notifications(&api);
    assert_eq!(execution.inputs.lock().unwrap().len(), submitted);
    assert_eq!(execution.spawns.load(Ordering::SeqCst), spawns);
    let page = api
        .store
        .notification_diagnostics(
            WS,
            &server_api::NotificationDiagnosticsQuery {
                source_event_id: Some(format!("implementation-result:{}", receipt.result_id)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(page.items.len(), 1);
    let row = &page.items[0];
    assert_eq!(
        row.stage,
        server_api::NotificationDiagnosticStage::Suppressed
    );
    assert_eq!(row.reason.as_deref(), Some("no_recipient"));
    assert!(row.target_worker_id.is_none());
    assert!(!row.retry_candidate);
}
