#[tokio::test]
async fn notification_diagnostics_detects_exact_missing_mr_event_after_earlier_capture() {
    use server_api::NotificationDiagnosticsQuery as Q;
    let (_dir, store) = tracking_store_fixture().await;
    mr_notification_fixture(&store);
    store.with_conn(|conn| {
        conn.execute("INSERT INTO merge_requests(workspace_id,merge_request_id,repository_id,state,selector_to,created_at,updated_at) SELECT workspace_id,'mr-diagnostic',repository_id,json_object('kind','implementation'),'develop','1','1' FROM repositories WHERE workspace_id='w' LIMIT 1",[])?;
        for (event,seq) in [("first",1),("missing",2)] {
            conn.execute("INSERT INTO merge_request_thread_events(workspace_id,merge_request_id,event_id,sequence,kind,payload_json,created_at) VALUES('w','mr-diagnostic',?1,?2,'review','{}','1')",params![event,seq])?;
        }
        conn.execute("INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,facts_json) SELECT workspace_id,ticket_id,'mr-event:mr-diagnostic:first',role,mr_owner_operation_id,'mr_review',json_set(facts_json,'$.merge_request_id','mr-diagnostic') FROM notification_sources WHERE mr_owner_operation_id='owner' LIMIT 1",[])?;
        Ok(())
    }).unwrap();
    let page = store
        .notification_diagnostics(
            "w",
            &Q {
                merge_request_id: Some("mr-diagnostic".into()),
                source_event_id: Some("mr-event:mr-diagnostic:missing".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(page.items.is_empty());
    assert!(page.source_checks[0].captured);
    assert_eq!(page.source_checks[1].origin_present, Some(true));
    assert!(!page.source_checks[1].captured);
}
#[tokio::test]
async fn notification_diagnostics_bounds_saved_reasons_without_returning_source_payloads() {
    use server_api::NotificationDiagnosticsQuery as Q;
    let (_dir, store) = tracking_store_fixture().await;
    mr_notification_fixture(&store);
    store.with_conn(|conn| {
        conn.execute("INSERT INTO notification_decisions(source_sequence,workspace_id,delivery_id,disposition,reason,purpose) SELECT sequence,workspace_id,'bounded-reason','suppress',?1,'attention' FROM notification_sources WHERE mr_owner_operation_id='owner' LIMIT 1",["長".repeat(2000)])?;
        Ok(())
    }).unwrap();
    let page = store
        .notification_diagnostics(
            "w",
            &Q {
                delivery_id: Some("bounded-reason".into()),
                ..Q::default()
            },
        )
        .unwrap();
    assert_eq!(page.items[0].reason.as_ref().unwrap().chars().count(), 512);
    assert!(!serde_json::to_string(&page).unwrap().contains("facts_json"));
}
#[tokio::test]
async fn notification_source_metadata_resolves_hashed_and_legacy_identities_without_job_body() {
    use server_api::authorization::PermissionResource;
    let (_dir, store) = tracking_store_fixture().await;
    let (_, source) = job_notice_fixture(&store, "metadata-only", false);
    let job = store
        .get_backend_job("w", "metadata-only")
        .unwrap()
        .unwrap();
    let retired = store
        .reclaim_backend_job_input(
            "w",
            "metadata-only",
            &job.input_digest,
            crate::backend_job::JobInputRetirementReason::ExplicitErasure,
        )
        .unwrap();
    assert!(retired.load_executable_request().is_err());
    store.with_conn(|conn| {
        // Retired protected input cannot execute, but notification ownership
        // remains resolvable from source metadata without restoring that input.
        for event in ["legacy-arbitrary-source", "mr-event:legacy-job:e"] {
            conn.execute("INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,facts_json) SELECT workspace_id,ticket_id,?2,role,mr_owner_operation_id,kind,facts_json FROM notification_sources WHERE input_event_id=?1", params![source.delivery_id,event])?;
        }
        Ok(())
    }).unwrap();
    for event in [
        source.delivery_id.as_str(),
        "legacy-arbitrary-source",
        "mr-event:legacy-job:e",
    ] {
        assert_eq!(
            store.notification_source_resource("w", event).unwrap(),
            Some(PermissionResource::Job {
                workspace_id: "w".into(),
                job_id: "metadata-only".into()
            })
        );
        let other = store.notification_source_resource("other", event).unwrap();
        if event == "mr-event:legacy-job:e" {
            assert_eq!(
                other,
                Some(PermissionResource::MergeRequest {
                    workspace_id: "other".into(),
                    merge_request_id: "legacy-job".into()
                })
            );
        } else {
            assert!(other.is_none());
        }
    }
    assert!(
        store
            .notification_source_resource("w", "unknown")
            .unwrap()
            .is_none()
    );
    mr_notification_fixture(&store);
    store.with_conn(|conn| {
        // A collision across distinct persisted owners must not select the first.
        conn.execute("INSERT INTO notification_sources(workspace_id,ticket_id,input_event_id,role,mr_owner_operation_id,kind,facts_json) SELECT workspace_id,ticket_id,?1,role,mr_owner_operation_id,kind,facts_json FROM notification_sources WHERE mr_owner_operation_id='owner' LIMIT 1", [&source.delivery_id])?;
        Ok(())
    }).unwrap();
    assert!(
        store
            .notification_source_resource("w", &source.delivery_id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn notification_diagnostics_pages_mr_evidence_without_routing_and_scopes_cursors() {
    use server_api::{NotificationDiagnosticStage as Stage, NotificationDiagnosticsQuery as Q};
    let (_dir, store) = tracking_store_fixture().await;
    mr_notification_fixture(&store);
    mr_notification_event(
        &store,
        "activity",
        "comment",
        serde_json::json!({"body":"Review"}),
    );
    let mut query = Q {
        assignment_id: Some("owner".into()),
        limit: Some(1),
        ..Default::default()
    };
    let first = store.notification_diagnostics("w", &query).unwrap();
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].stage, Stage::AwaitingRouting);
    assert!(first.next_cursor.is_some());
    query.cursor = first.next_cursor;
    let page = store.notification_diagnostics("w", &query).unwrap();
    assert_eq!(page.items[0].source_event_id, "mr-event:notify-mr:activity");
    assert_eq!(page.items[0].stage, Stage::AwaitingRouting);
    assert!(page.next_cursor.is_none());
    assert!(store.notification_diagnostics("other", &query).is_err());
    query.assignment_id = Some("foreign-owner".into());
    assert!(store.notification_diagnostics("w", &query).is_err());
    let pending = store
        .list_pending_ticket_worker_notifications("w", 100)
        .unwrap();
    assert_eq!(pending.len(), 1);
    let delivery_id = pending[0].delivery_id.clone();
    let target = TicketWorkerNotificationTarget {
        worker: pending[0].worker.clone(),
        authentication_binding_id: "tracking-binding".into(),
    };
    store
        .prepare_ticket_worker_notification_content("w", &delivery_id, "pinned", &target)
        .unwrap();
    store
        .record_notification_delivery_failure(
            "w",
            &NotificationDeliveryKey::WorkerNotification {
                delivery_id: delivery_id.clone(),
            },
            NotificationFailureCode::AcceptanceUnknown,
        )
        .unwrap();
    let inspect = || {
        store
            .notification_diagnostics(
                "w",
                &Q {
                    delivery_id: Some(delivery_id.clone()),
                    ..Default::default()
                },
            )
            .unwrap()
            .items
            .remove(0)
    };
    let uncertain = inspect();
    assert!(uncertain.acceptance_outcome_unknown && uncertain.retry_candidate);
    assert_eq!(uncertain.stage, Stage::AcceptanceUnknown);
    assert_eq!(uncertain.target_worker_id.as_deref(), Some("replacement"));
    store
        .ack_ticket_worker_notification("w", &delivery_id, &target)
        .unwrap();
    let accepted = inspect();
    assert_eq!(accepted.stage, Stage::RuntimeAccepted);
    assert!(!accepted.acceptance_outcome_unknown && !accepted.retry_candidate);
}

#[tokio::test]
async fn prepared_attention_rejection_preserves_only_prior_uncertainty() {
    use server_api::{NotificationDiagnosticStage as Stage, NotificationDiagnosticsQuery as Q};
    let (_dir, store) = tracking_store_fixture().await;
    mr_notification_fixture(&store);
    for id in ["first", "second"] {
        mr_notification_event(&store, id, "comment", serde_json::json!({"body":"Review"}));
    }
    let pending = store
        .list_pending_ticket_worker_notifications("w", 100)
        .unwrap();
    assert_eq!(pending.len(), 2);
    for (input, prior_unknown) in pending.iter().zip([true, false]) {
        let target = TicketWorkerNotificationTarget {
            worker: input.worker.clone(),
            authentication_binding_id: "tracking-binding".into(),
        };
        let id = &input.delivery_id;
        assert_eq!(id, &input.request_id);
        store
            .prepare_ticket_worker_notification_content("w", id, "private message", &target)
            .unwrap();
        let fail = |code| {
            store
                .record_notification_delivery_failure(
                    "w",
                    &NotificationDeliveryKey::WorkerNotification {
                        delivery_id: id.clone(),
                    },
                    code,
                )
                .unwrap()
        };
        if prior_unknown {
            fail(NotificationFailureCode::AcceptanceUnknown);
        }
        let inspect = || {
            store
                .notification_diagnostics(
                    "w",
                    &Q {
                        delivery_id: Some(id.clone()),
                        ..Default::default()
                    },
                )
                .unwrap()
                .items
                .remove(0)
        };
        // A later scan can fail before preparation without attempting input.
        for (failure, code, stage) in [
            (
                NotificationFailureCode::RuntimeRejected,
                "runtime_rejected",
                Stage::RuntimeRejected,
            ),
            (
                NotificationFailureCode::BeforeSendAdmissionDenied,
                "before_send_admission_denied",
                Stage::DeliveryFailed,
            ),
        ] {
            fail(failure);
            let item = inspect();
            let expected = if prior_unknown {
                Stage::AcceptanceUnknown
            } else {
                stage
            };
            assert_eq!(item.last_failure_code.as_deref(), Some(code));
            assert_eq!(item.stage, expected);
            assert_eq!(item.acceptance_outcome_unknown, prior_unknown);
            fail(NotificationFailureCode::BindingRevoked);
            let newer = inspect();
            assert_eq!(newer.last_failure_code.as_deref(), Some("binding_revoked"));
            assert_eq!(newer.stage, expected);
            assert_eq!(newer.acceptance_outcome_unknown, prior_unknown);
        }
    }
}
