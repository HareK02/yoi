// Included in store::tests to reuse the existing hermetic Workspace fixtures.
fn tracking_store_source() -> TicketAssignmentTrackingSourceContext {
    TicketAssignmentTrackingSourceContext {
        actor: "authenticated-worker:r/worker".into(),
        runtime_id: "r".into(),
        worker_id: "worker".into(),
        subject_id: "tracking-subject".into(),
        authentication_binding_id: "tracking-binding".into(),
    }
}

async fn tracking_store_fixture() -> (tempfile::TempDir, SqliteWorkspaceStore) {
    let (directory, store) = manual_worker_start_store().await;
    seed_manual_start_ticket(&store, "tracking", "open");
    store.with_conn(|conn| {
        conn.execute("INSERT INTO workspace_runtime_bindings(workspace_id,runtime_id,display_name,base_url,public_key,public_key_fingerprint,binding_id,authentication_mode,created_at,updated_at) VALUES('w','r','Runtime','https://runtime.invalid','verified-fixture-key','verified-fixture-fingerprint','tracking-binding','workspace_identity','1','1')",[])?;
        conn.execute("INSERT INTO worker_singleton_owners(workspace_id,singleton_key,runtime_id,worker_id,generation,created_at,updated_at) VALUES('w',?1,'r','worker',1,'1','1')",["subjektiv:tracking-subject"])?;
        conn.execute("INSERT INTO worker_registry(workspace_id,runtime_id,worker_id,display_name,retention_state,created_at,updated_at) VALUES('w','r','replacement','Replacement','normal','1','1')",[])?;
        conn.execute("INSERT INTO worker_create_reservations(workspace_id,allocation_key,worker_id,runtime_id,create_fingerprint,state,created_at,updated_at,singleton_key,singleton_generation) VALUES('w','tracking-body','worker','r','tracking-body','created','1','1','subjektiv:tracking-subject',1)",[])?;
        Ok(())
    }).unwrap();
    (directory, store)
}

fn tracking_store_assign(
    store: &SqliteWorkspaceStore,
    id: &str,
    operation: &str,
) -> TicketRoleAssignmentRecord {
    let assignment = TicketRoleAssignmentRecord {
        assignment_id: id.into(),
        role: TicketAssignmentRole::Orchestrator,
        principal: TicketAssignmentPrincipal::Subject {
            subject_id: "tracking-subject".into(),
        },
        ..manual_worker_assignment("tracking", id)
    };
    store
        .set_current_ticket_role_assignment(
            &assignment,
            None,
            &format!("event-{operation}"),
            operation,
            false,
        )
        .unwrap()
}
fn tracking_store_input(id: &str, event: &str, key: &str) -> TicketAssignmentTrackingUpdate {
    TicketAssignmentTrackingUpdate {
        assignment_id: id.into(),
        expected_last_event_id: event.into(),
        operation_key: key.into(),
        tracking: TicketAssignmentTracking {
            status: TicketAssignmentTrackingStatus::Done,
            waiting_reason: None,
            progress: None,
            next_action: None,
            result: Some("Returned alternatives".into()),
        },
    }
}

#[tokio::test]
async fn tracking_store_every_replay_fences_current_singleton_and_authenticated_binding_under_write_lock()
 {
    for change in [
        "replacement",
        "revoke",
        "binding-change",
        "generation",
        "reservation-removed",
        "subject-deleted",
        "remove",
    ] {
        let (directory, store) = tracking_store_fixture().await;
        tracking_store_assign(&store, "a", "assign-a");
        let source = tracking_store_source();
        let input = tracking_store_input("a", "event-assign-a", "result-a");
        let result = store
            .update_ticket_assignment_tracking("w", "tracking", &input, &source)
            .unwrap();
        assert_eq!(
            store
                .update_ticket_assignment_tracking("w", "tracking", &input, &source)
                .unwrap(),
            result
        );
        // Model the authority change after authenticated source capture, before
        // BEGIN IMMEDIATE on a second connection. Receipt presence cannot bypass it.
        let second =
            SqliteWorkspaceStore::open_for_test(directory.path().join("workspace.db")).unwrap();
        second.with_conn_mut(|conn| {
            let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match change {
                "replacement" => {tx.execute("UPDATE worker_singleton_owners SET worker_id='replacement',generation=2 WHERE workspace_id='w'",[])?;},
                "revoke" => {tx.execute("UPDATE workspace_runtime_bindings SET revoked_at='revoked' WHERE workspace_id='w'",[])?;},
                "binding-change" => {tx.execute("UPDATE workspace_runtime_bindings SET binding_id='new-binding' WHERE workspace_id='w'",[])?;},
                "generation" => {tx.execute("UPDATE worker_create_reservations SET singleton_generation=2 WHERE workspace_id='w'",[])?;},
                "reservation-removed" => {tx.execute("UPDATE worker_create_reservations SET state='removed' WHERE workspace_id='w'",[])?;},
                "subject-deleted" => {tx.execute("INSERT INTO subject_deletions(workspace_id,subject_id,operation_id) VALUES('w','tracking-subject','delete-subject')",[])?;},
                _ => {tx.execute("DELETE FROM worker_singleton_owners WHERE workspace_id='w'",[])?;},
            }
            tx.commit()?;Ok(())
        }).unwrap();
        assert!(
            matches!(
                store.update_ticket_assignment_tracking("w", "tracking", &input, &source),
                Err(Error::WorkspacePermissionDenied(_))
            ),
            "reject receipt after {change}"
        );
        let next = tracking_store_input(
            "a",
            result.last_event_id.as_deref().unwrap(),
            "fresh-after-change",
        );
        assert!(
            matches!(
                store.update_ticket_assignment_tracking("w", "tracking", &next, &source),
                Err(Error::WorkspacePermissionDenied(_))
            ),
            "reject fresh input after {change}"
        );
        assert_eq!(
            store
                .list_ticket_assignment_tracking_history("w", "tracking", "a")
                .unwrap()
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn tracking_store_same_principal_reissue_and_exact_retries_keep_original_result_and_release_audit()
 {
    let (directory, store) = tracking_store_fixture().await;
    let first = tracking_store_assign(&store, "a", "assign-a");
    let input = tracking_store_input("a", "event-assign-a", "result-a");
    let source = tracking_store_source();
    let result = store
        .update_ticket_assignment_tracking("w", "tracking", &input, &source)
        .unwrap();
    let second = tracking_store_assign(&store, "b", "assign-b");
    assert_eq!(
        store
            .set_current_ticket_role_assignment(
                &second,
                None,
                "ignored-retry-event",
                "assign-b",
                false
            )
            .unwrap(),
        second
    );
    assert_eq!(
        store
            .set_current_ticket_role_assignment(
                &first,
                None,
                "ignored-original-retry",
                "assign-a",
                false
            )
            .unwrap(),
        first
    );
    let old = store
        .get_ticket_assignment_tracking("w", "tracking", "a")
        .unwrap()
        .unwrap();
    assert!(!old.current);
    assert_eq!(old.tracking, result.tracking);
    assert_eq!(old.assigned_by, first.assigned_by);
    assert_eq!(old.assigned_at, first.assigned_at);
    assert_eq!(old.role, "orchestrator");
    let release = old.release.as_ref().unwrap();
    assert_eq!(
        release.action,
        ticket::TicketAssignmentReleaseAction::Replaced
    );
    assert_eq!(release.replacement_assignment_id.as_deref(), Some("b"));
    assert_eq!(release.operation_key.as_deref(), Some("assign-b"));
    assert_eq!(release.last_tracking, old.tracking);
    assert_eq!(
        store
            .update_ticket_assignment_tracking("w", "tracking", &input, &source)
            .unwrap(),
        result
    );
    assert!(
        store
            .update_ticket_assignment_tracking(
                "w",
                "tracking",
                &tracking_store_input("a", result.last_event_id.as_deref().unwrap(), "stale-new"),
                &source
            )
            .is_err()
    );
    let current = store
        .get_ticket_assignment_tracking("w", "tracking", "b")
        .unwrap()
        .unwrap();
    assert_eq!(
        current.tracking.as_ref().unwrap().status,
        TicketAssignmentTrackingStatus::Waiting
    );
    assert!(
        store
            .clear_current_ticket_role_assignment(
                "w",
                "tracking",
                TicketAssignmentRole::Orchestrator,
                "b",
                "unassign-event",
                "unassign-op",
                "human",
                "3",
                Some("Returned to human")
            )
            .unwrap()
    );
    let removed = store
        .get_ticket_assignment_tracking("w", "tracking", "b")
        .unwrap()
        .unwrap();
    assert_eq!(
        removed.release.as_ref().unwrap().action,
        ticket::TicketAssignmentReleaseAction::Unassigned
    );
    assert_eq!(
        removed.release.as_ref().unwrap().reason.as_deref(),
        Some("Returned to human")
    );
    assert_eq!(removed.tracking, current.tracking);
    assert!(
        store
            .update_ticket_assignment_tracking(
                "w",
                "tracking",
                &tracking_store_input("b", "event-assign-b", "removed-new"),
                &source
            )
            .is_err()
    );
    drop(store);
    let reopened =
        SqliteWorkspaceStore::open_for_test(directory.path().join("workspace.db")).unwrap();
    assert_eq!(
        reopened
            .get_ticket_assignment_tracking("w", "tracking", "a")
            .unwrap()
            .unwrap(),
        old
    );
    reopened
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM ticket_worker_assignments", [], |r| {
                    r.get::<_, i64>(0)
                })?,
                2
            );
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM ticket_assignment_operations",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                3
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn tracking_store_close_reopen_and_tracking_done_never_restore_grants_or_work_release() {
    let (_directory, store) = tracking_store_fixture().await;
    tracking_store_assign(&store, "a", "assign-a");
    let source = tracking_store_source();
    store.with_conn(|conn| {conn.execute("UPDATE typed_tickets SET workflow_state='closed' WHERE workspace_id='w' AND ticket_id='tracking'",[])?;Ok(())}).unwrap();
    let input = tracking_store_input("a", "event-assign-a", "closed-result");
    let done = store
        .update_ticket_assignment_tracking("w", "tracking", &input, &source)
        .unwrap();
    store.with_conn(|conn| {assert_eq!(conn.query_row("SELECT workflow_state FROM typed_tickets WHERE ticket_id='tracking'",[],|r|r.get::<_,String>(0))?,"closed");conn.execute("UPDATE typed_tickets SET workflow_state='open' WHERE workspace_id='w' AND ticket_id='tracking'",[])?;assert_eq!(conn.query_row("SELECT COUNT(*) FROM ticket_assignment_work_releases WHERE assignment_id='a'",[],|r|r.get::<_,i64>(0))?,1);assert_eq!(conn.query_row("SELECT COUNT(*) FROM worker_control_grants",[],|r|r.get::<_,i64>(0))?,0);Ok(())}).unwrap();
    assert!(
        store
            .get_active_ticket_role_assignment("w", "tracking", TicketAssignmentRole::Orchestrator)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .get_ticket_assignment_tracking("w", "tracking", "a")
            .unwrap()
            .unwrap(),
        done
    );
    assert_eq!(
        store
            .update_ticket_assignment_tracking("w", "tracking", &input, &source)
            .unwrap(),
        done
    );
}





fn orchestrator_mutation_runtime_source() -> TicketOrchestratorAssignmentSourceContext {
    TicketOrchestratorAssignmentSourceContext::Runtime {
        runtime_id: "r".into(),
        worker_id: "worker".into(),
        agent_key: "tracking-subject".into(),
        authentication_binding_id: "tracking-binding".into(),
    }
}
fn orchestrator_mutation_record(id: &str) -> TicketRoleAssignmentRecord {
    TicketRoleAssignmentRecord {
        assignment_id: id.into(),
        role: TicketAssignmentRole::Orchestrator,
        principal: TicketAssignmentPrincipal::Subject {
            subject_id: "tracking-subject".into(),
        },
        assigned_by: "readable Backend attribution".into(),
        ..manual_worker_assignment("tracking", id)
    }
}

#[tokio::test]
async fn orchestrator_assignment_receipts_bind_verified_source_even_when_readable_actor_is_unchanged()
 {
    let (_directory, store) = tracking_store_fixture().await;
    let source = orchestrator_mutation_runtime_source();
    let record = orchestrator_mutation_record("source-a");
    assert!(matches!(
        store.set_current_ticket_orchestrator_assignment(
            &record,
            None,
            "fresh-event",
            "fresh-runtime-assign",
            false,
            &source
        ),
        Err(Error::TicketAssignmentConflict(_))
    ));
    assert!(
        store
            .get_ticket_assignment_operation("w", "fresh-runtime-assign")
            .unwrap()
            .is_none()
    );
    let assigned = store
        .seed_legacy_subject_assignment(
            &record,
            None,
            "source-event",
            "source-assign",
            false,
            &source,
        )
        .unwrap();
    assert_eq!(
        store
            .set_current_ticket_orchestrator_assignment(
                &orchestrator_mutation_record("ignored-result-id"),
                None,
                "ignored-event",
                "source-assign",
                false,
                &source
            )
            .unwrap(),
        assigned
    );
    assert!(
        store
            .clear_current_ticket_orchestrator_assignment(
                "w",
                "tracking",
                "source-a",
                "source-clear-event",
                "source-clear",
                "readable clear actor",
                "3",
                Some("Returned"),
                &source
            )
            .unwrap()
    );
    let second = orchestrator_mutation_record("source-b");
    store
        .seed_legacy_subject_assignment(
            &second,
            None,
            "second-event",
            "second-assign",
            false,
            &source,
        )
        .unwrap();
    // Exact old operations preserve original results after assignment movement.
    assert_eq!(
        store
            .set_current_ticket_orchestrator_assignment(
                &record,
                None,
                "ignored-event",
                "source-assign",
                false,
                &source
            )
            .unwrap(),
        assigned
    );
    assert!(
        store
            .clear_current_ticket_orchestrator_assignment(
                "w",
                "tracking",
                "source-a",
                "ignored-clear-event",
                "source-clear",
                "readable clear actor",
                "later-time",
                Some("Returned"),
                &source
            )
            .unwrap()
    );
    assert!(
        !store
            .clear_current_ticket_orchestrator_assignment(
                "w",
                "tracking",
                "source-a",
                "new-stale-event",
                "new-stale-clear",
                "readable clear actor",
                "later-time",
                Some("Returned"),
                &source
            )
            .unwrap()
    );
    assert!(
        store
            .get_ticket_assignment_operation("w", "new-stale-clear")
            .unwrap()
            .is_none()
    );
    store.with_conn(|conn| {conn.execute("UPDATE workspace_runtime_bindings SET binding_id='replacement-binding' WHERE workspace_id='w' AND runtime_id='r'",[])?;Ok(())}).unwrap();
    let new_source = TicketOrchestratorAssignmentSourceContext::Runtime {
        authentication_binding_id: "replacement-binding".into(),
        runtime_id: "r".into(),
        worker_id: "worker".into(),
        agent_key: "tracking-subject".into(),
    };
    assert!(matches!(
        store.set_current_ticket_orchestrator_assignment(
            &record,
            None,
            "ignored-event",
            "source-assign",
            false,
            &new_source
        ),
        Err(Error::TicketAssignmentConflict(_))
    ));
    assert!(matches!(
        store.clear_current_ticket_orchestrator_assignment(
            "w",
            "tracking",
            "source-a",
            "ignored-event",
            "source-clear",
            "readable clear actor",
            "later-time",
            Some("Returned"),
            &new_source
        ),
        Err(Error::TicketAssignmentConflict(_))
    ));
    assert!(matches!(
        store.set_current_ticket_orchestrator_assignment(
            &record,
            None,
            "ignored-event",
            "source-assign",
            false,
            &source
        ),
        Err(Error::WorkspacePermissionDenied(_))
    ));
    assert!(matches!(
        store.clear_current_ticket_orchestrator_assignment(
            "w",
            "tracking",
            "source-a",
            "ignored-event",
            "source-clear",
            "readable clear actor",
            "later-time",
            Some("Returned"),
            &source
        ),
        Err(Error::WorkspacePermissionDenied(_))
    ));
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row("SELECT COUNT(*) FROM ticket_worker_assignments", [], |r| {
                    r.get::<_, i64>(0)
                })?,
                2
            );
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM ticket_worker_assignment_events",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                3
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn orchestrator_assignment_all_runtime_retries_fence_singleton_and_binding_in_write_transaction()
 {
    for change in ["replace", "revoke", "remove"] {
        let (directory, store) = tracking_store_fixture().await;
        let source = orchestrator_mutation_runtime_source();
        let record = orchestrator_mutation_record("source-a");
        store
            .seed_legacy_subject_assignment(
                &record,
                None,
                "assigned-event",
                "assigned-operation",
                false,
                &source,
            )
            .unwrap();
        store
            .clear_current_ticket_orchestrator_assignment(
                "w",
                "tracking",
                "source-a",
                "clear-event",
                "clear-operation",
                "human-readable actor",
                "3",
                None,
                &source,
            )
            .unwrap();
        let second =
            SqliteWorkspaceStore::open_for_test(directory.path().join("workspace.db")).unwrap();
        second.with_conn_mut(|conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;match change {
            "replace" => {tx.execute("UPDATE worker_singleton_owners SET worker_id='replacement',generation=2 WHERE workspace_id='w'",[])?;},
            "revoke" => {tx.execute("UPDATE workspace_runtime_bindings SET revoked_at='revoked' WHERE workspace_id='w'",[])?;},
            _ => {tx.execute("DELETE FROM worker_singleton_owners WHERE workspace_id='w'",[])?;},
        }tx.commit()?;Ok(())}).unwrap();
        assert!(
            matches!(
                store.set_current_ticket_orchestrator_assignment(
                    &record,
                    None,
                    "retry-event",
                    "assigned-operation",
                    false,
                    &source
                ),
                Err(Error::WorkspacePermissionDenied(_))
            ),
            "assign after {change}"
        );
        assert!(
            matches!(
                store.clear_current_ticket_orchestrator_assignment(
                    "w",
                    "tracking",
                    "source-a",
                    "retry-clear-event",
                    "clear-operation",
                    "human-readable actor",
                    "4",
                    None,
                    &source
                ),
                Err(Error::WorkspacePermissionDenied(_))
            ),
            "clear after {change}"
        );
    }
}

#[tokio::test]
async fn orchestrator_assignment_account_receipt_replay_is_source_bound_and_fresh_assign_conflicts()
{
    let (_directory, store) = tracking_store_fixture().await;
    store
        .with_conn(|conn| {
            conn.execute("DELETE FROM worker_singleton_owners", [])?;
            conn.execute(
                "UPDATE workspace_runtime_bindings SET revoked_at='revoked'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let source = TicketOrchestratorAssignmentSourceContext::Account {
        account_id: "owner-account".into(),
        user_id: "authenticated-user".into(),
    };
    let record = orchestrator_mutation_record("account-a");
    let assigned = store
        .seed_legacy_subject_assignment(
            &record,
            None,
            "account-event",
            "account-assign",
            false,
            &source,
        )
        .unwrap();
    assert_eq!(assigned.assigned_by, "readable Backend attribution");
    assert!(matches!(
        store.set_current_ticket_orchestrator_assignment(
            &record,
            None,
            "fresh-event",
            "fresh-account-assign",
            false,
            &source
        ),
        Err(Error::TicketAssignmentConflict(_))
    ));
    assert!(
        store
            .get_ticket_assignment_operation("w", "fresh-account-assign")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .set_current_ticket_orchestrator_assignment(
                &record,
                None,
                "ignored-event",
                "account-assign",
                false,
                &source
            )
            .unwrap(),
        assigned
    );
    let different = TicketOrchestratorAssignmentSourceContext::Account {
        account_id: "owner-account".into(),
        user_id: "different-authenticated-user".into(),
    };
    assert!(matches!(
        store.set_current_ticket_orchestrator_assignment(
            &record,
            None,
            "ignored-event",
            "account-assign",
            false,
            &different
        ),
        Err(Error::TicketAssignmentConflict(_))
    ));
    assert!(
        store
            .clear_current_ticket_orchestrator_assignment(
                "w",
                "tracking",
                "account-a",
                "account-clear-event",
                "account-clear",
                "account display actor",
                "3",
                None,
                &source
            )
            .unwrap()
    );
    assert!(matches!(
        store.clear_current_ticket_orchestrator_assignment(
            "w",
            "tracking",
            "account-a",
            "ignored-event",
            "account-clear",
            "account display actor",
            "4",
            None,
            &different
        ),
        Err(Error::TicketAssignmentConflict(_))
    ));
}

#[tokio::test]
async fn tracking_history_pages_are_append_ordered_exact_scope_cursors_and_bounded_limits() {
    let (_directory, store) = tracking_store_fixture().await;
    tracking_store_assign(&store, "history-a", "history-assign-a");
    let mut expected = vec!["event-history-assign-a".to_owned()];
    store.with_conn_mut(|conn| {let tx=conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for index in 0..204 {
            let event=format!("reverse-event-{:03}",204-index);expected.push(event.clone());
            tx.execute("INSERT INTO typed_ticket_assignment_tracking_history VALUES('w','tracking','history-a',?1,?2,'{\"status\":\"waiting\"}','{\"kind\":\"fixture\"}','same-at')",params![event,format!("fixture-operation-{index}")])?;
        }tx.commit()?;Ok(())
    }).unwrap();
    let first = store
        .page_ticket_assignment_tracking_history("w", "tracking", "history-a", None, 100)
        .unwrap();
    assert_eq!(first.items.len(), 100);
    assert_eq!(
        first
            .items
            .iter()
            .map(|e| e.event_id.clone())
            .collect::<Vec<_>>(),
        expected[..100]
    );
    assert_eq!(first.next_event_id.as_deref(), Some(expected[99].as_str()));
    let second = store
        .page_ticket_assignment_tracking_history(
            "w",
            "tracking",
            "history-a",
            first.next_event_id.as_deref(),
            100,
        )
        .unwrap();
    assert_eq!(second.items.len(), 100);
    assert_eq!(
        second
            .items
            .iter()
            .map(|e| e.event_id.clone())
            .collect::<Vec<_>>(),
        expected[100..200]
    );
    let third = store
        .page_ticket_assignment_tracking_history(
            "w",
            "tracking",
            "history-a",
            second.next_event_id.as_deref(),
            100,
        )
        .unwrap();
    assert_eq!(
        third
            .items
            .iter()
            .map(|e| e.event_id.clone())
            .collect::<Vec<_>>(),
        expected[200..]
    );
    assert!(third.next_event_id.is_none());
    let after_last = store
        .page_ticket_assignment_tracking_history(
            "w",
            "tracking",
            "history-a",
            expected.last().map(String::as_str),
            1,
        )
        .unwrap();
    assert!(after_last.items.is_empty());
    assert!(after_last.next_event_id.is_none());
    let one = store
        .page_ticket_assignment_tracking_history("w", "tracking", "history-a", None, 1)
        .unwrap();
    assert_eq!(one.items.len(), 1);
    assert_eq!(one.next_event_id.as_deref(), Some(expected[0].as_str()));
    for limit in [0, 101, usize::MAX] {
        assert!(matches!(
            store.page_ticket_assignment_tracking_history(
                "w",
                "tracking",
                "history-a",
                None,
                limit
            ),
            Err(Error::InvalidInput(_))
        ));
    }
    assert!(matches!(
        store.page_ticket_assignment_tracking_history(
            "w",
            "tracking",
            "history-a",
            Some("missing"),
            10
        ),
        Err(Error::InvalidInput(_))
    ));
    tracking_store_assign(&store, "history-b", "history-assign-b");
    assert!(matches!(
        store.page_ticket_assignment_tracking_history(
            "w",
            "tracking",
            "history-a",
            Some("event-history-assign-b"),
            10
        ),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        store.page_ticket_assignment_tracking_history(
            "other",
            "tracking",
            "history-a",
            Some(&expected[0]),
            10
        ),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        store.page_ticket_assignment_tracking_history(
            "w",
            "wrong-ticket",
            "history-a",
            Some(&expected[0]),
            10
        ),
        Err(Error::InvalidInput(_))
    ));
    seed_manual_start_ticket(&store, "another-ticket", "open");
    let other_ticket = TicketRoleAssignmentRecord {
        role: TicketAssignmentRole::Orchestrator,
        principal: TicketAssignmentPrincipal::Subject {
            subject_id: "tracking-subject".into(),
        },
        ..manual_worker_assignment("another-ticket", "other-ticket-assignment")
    };
    store
        .set_current_ticket_role_assignment(
            &other_ticket,
            None,
            "other-ticket-cursor",
            "other-ticket-operation",
            false,
        )
        .unwrap();
    assert!(matches!(
        store.page_ticket_assignment_tracking_history(
            "w",
            "tracking",
            "history-a",
            Some("other-ticket-cursor"),
            10
        ),
        Err(Error::InvalidInput(_))
    ));
    store
        .upsert_workspace(&WorkspaceRecord {
            workspace_id: "other".into(),
            owner_account_id: "owner-account".into(),
            display_name: "Other".into(),
            state: "active".into(),
            created_at: "1".into(),
            updated_at: "1".into(),
        })
        .await
        .unwrap();
    store.with_conn(|conn| {conn.execute("INSERT INTO typed_tickets(workspace_id,ticket_id,slug,title,status,kind,priority,workflow_state,workflow_state_explicit) VALUES('other','tracking','tracking','Other','open','task','P2','open',1)",[])?;conn.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,event_ref,kind,body) VALUES('other','tracking',-1,'tracking:-1','comment','')",[])?;Ok(())}).unwrap();
    let other_workspace = TicketRoleAssignmentRecord {
        workspace_id: "other".into(),
        ..orchestrator_mutation_record("history-a")
    };
    store
        .set_current_ticket_role_assignment(
            &other_workspace,
            None,
            "other-workspace-cursor",
            "other-workspace-operation",
            false,
        )
        .unwrap();
    assert!(matches!(
        store.page_ticket_assignment_tracking_history(
            "w",
            "tracking",
            "history-a",
            Some("other-workspace-cursor"),
            10
        ),
        Err(Error::InvalidInput(_))
    ));
    // Retained history can still be read after assignment replacement.
    assert_eq!(
        store
            .page_ticket_assignment_tracking_history("w", "tracking", "history-a", None, 100)
            .unwrap(),
        first
    );
}

#[tokio::test]
async fn tracking_history_sql_limit_does_not_deserialize_unrequested_lifetime_rows() {
    let (_directory, store) = tracking_store_fixture().await;
    tracking_store_assign(&store, "history-a", "history-assign-a");
    store.with_conn(|conn| {
        conn.execute("INSERT INTO typed_ticket_assignment_tracking_history VALUES('w','tracking','history-a','safe-lookahead','safe-operation','{\"status\":\"waiting\"}','{}','same-at')",[])?;
        // Simulate a later imported/corrupt domain payload: valid SQLite JSON,
        // but not a tracking DTO. It must not poison an earlier bounded page.
        conn.execute("INSERT INTO typed_ticket_assignment_tracking_history VALUES('w','tracking','history-a','later-corrupt-event','later-corrupt-operation','{\"status\":\"not-a-tracking-status\"}','{}','same-at')",[])?;Ok(())
    }).unwrap();
    let page = store
        .page_ticket_assignment_tracking_history("w", "tracking", "history-a", None, 1)
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].event_id, "event-history-assign-a");
    assert_eq!(
        page.next_event_id.as_deref(),
        Some("event-history-assign-a")
    );
    assert!(
        store
            .page_ticket_assignment_tracking_history(
                "w",
                "tracking",
                "history-a",
                Some("safe-lookahead"),
                1
            )
            .is_err()
    );
}

#[tokio::test]
async fn orchestrator_clear_receipt_compares_nullable_reason_as_full_payload_not_only_readable_text()
 {
    let (_directory, store) = tracking_store_fixture().await;
    let source = orchestrator_mutation_runtime_source();
    let record = orchestrator_mutation_record("reason-a");
    store
        .seed_legacy_subject_assignment(
            &record,
            None,
            "reason-assign-event",
            "reason-assign",
            false,
            &source,
        )
        .unwrap();
    store
        .clear_current_ticket_orchestrator_assignment(
            "w",
            "tracking",
            "reason-a",
            "reason-clear-event",
            "reason-clear",
            "actor",
            "3",
            None,
            &source,
        )
        .unwrap();
    assert!(matches!(
        store.clear_current_ticket_orchestrator_assignment(
            "w",
            "tracking",
            "reason-a",
            "ignored-event",
            "reason-clear",
            "actor",
            "4",
            Some(""),
            &source
        ),
        Err(Error::TicketAssignmentConflict(_))
    ));
    assert!(
        store
            .clear_current_ticket_orchestrator_assignment(
                "w",
                "tracking",
                "reason-a",
                "ignored-event",
                "reason-clear",
                "actor",
                "4",
                None,
                &source
            )
            .unwrap()
    );
}

fn assignment_answer_input(key: &str) -> ticket::TicketAssignmentAnswer {
    ticket::TicketAssignmentAnswer {
        assignment_id: "answer-a".into(),
        expected_last_event_id: "event-answer-assign".into(),
        operation_key: key.into(),
        body: "Proceed with option B".into(),
    }
}
fn assignment_answer_source() -> TicketOrchestratorAssignmentSourceContext {
    TicketOrchestratorAssignmentSourceContext::Runtime {
        runtime_id: "r".into(),
        worker_id: "worker".into(),
        agent_key: "tracking-subject".into(),
        authentication_binding_id: "tracking-binding".into(),
    }
}

// Import immutable sent-input and receipt rows; never revive the retired writer.
fn seed_legacy_assignment_answer(
    store: &SqliteWorkspaceStore,
    input: &ticket::TicketAssignmentAnswer,
    source: &TicketOrchestratorAssignmentSourceContext,
    actor: &str,
) -> ticket::TicketAssignmentAnswerReceipt {
    store.with_conn_mut(|conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let index: i64 = tx.query_row("SELECT COALESCE(MAX(event_index),-1)+1 FROM typed_ticket_events WHERE workspace_id='w' AND ticket_id='tracking'", [], |r| r.get(0))?;
        let receipt = ticket::TicketAssignmentAnswerReceipt {
            assignment_id: input.assignment_id.clone(),
            input_event_id: format!("ticket-event:{index}"),
            event_index: index as u64,
        };
        let input_json = serde_json::to_string(&serde_json::json!({"kind":"assignment_answer", "answer":input})).unwrap();
        let source_json = serde_json::to_string(&serde_json::json!({"kind":"assignment_answer", "source":source, "actor":actor})).unwrap();
        tx.execute("INSERT INTO typed_ticket_events(workspace_id,ticket_id,event_index,kind,author,at,heading,body,event_ref) VALUES('w','tracking',?1,'comment',?2,'2026-10-12T00:00:00Z','Comment',?3,'tracking:' || ?1)", params![index,actor,input.body])?;
        tx.execute("INSERT INTO typed_ticket_assignment_comment_inputs(workspace_id,ticket_id,event_index,assignment_id,body) VALUES('w','tracking',?1,?2,?3)", params![index,input.assignment_id,input.body])?;
        for (key, value) in [
            ("orchestrator_assignment_id", input.assignment_id.as_str()),
            ("expected_last_event_id", input.expected_last_event_id.as_str()),
            ("operation_key", input.operation_key.as_str()),
            ("authenticated_source", source_json.as_str()),
        ] {
            tx.execute("INSERT INTO typed_ticket_event_attributes(workspace_id,ticket_id,event_index,key,value) VALUES('w','tracking',?1,?2,?3)", params![index,key,value])?;
        }
        tx.execute("INSERT INTO typed_ticket_assignment_tracking_operations(workspace_id,operation_key,ticket_id,input_json,source_context_json,result_json) VALUES('w',?1,'tracking',?2,?3,?4)", params![input.operation_key,input_json,source_json,serde_json::to_string(&receipt).unwrap()])?;
        tx.commit()?;
        Ok(receipt)
    }).unwrap()
}

#[tokio::test]
async fn assignment_answer_replay_returns_saved_event_without_new_assignment_or_status_change() {
    let (dir, store) = tracking_store_fixture().await;
    tracking_store_assign(&store, "answer-a", "answer-assign");
    let input = assignment_answer_input("answer-key");
    let before = store
        .get_ticket_assignment_tracking("w", "tracking", "answer-a")
        .unwrap()
        .unwrap();
    let saved = seed_legacy_assignment_answer(
        &store,
        &input,
        &assignment_answer_source(),
        "authenticated-worker:r/worker",
    );
    drop(store);
    let store = SqliteWorkspaceStore::open(dir.path().join("workspace.db")).unwrap();
    assert_eq!(
        store
            .answer_ticket_assignment(
                "w",
                "tracking",
                &input,
                &assignment_answer_source(),
                "authenticated-worker:r/worker"
            )
            .unwrap(),
        saved
    );
    assert_eq!(
        store
            .get_ticket_assignment_tracking("w", "tracking", "answer-a")
            .unwrap()
            .unwrap(),
        before
    );
    let mut changed = input.clone();
    changed.body = "Different answer".into();
    assert!(
        store
            .answer_ticket_assignment(
                "w",
                "tracking",
                &changed,
                &assignment_answer_source(),
                "authenticated-worker:r/worker"
            )
            .is_err()
    );
    let pending = store
        .list_pending_ticket_assignment_deliveries("w", 100)
        .unwrap();
    assert_eq!(
        pending.len(),
        1,
        "self-answer preserves the receipt without waking the same Orchestrator"
    );
    assert!(
        pending
            .iter()
            .all(|p| p.input_event_id != saved.input_event_id)
    );
    store.with_conn(|conn| {
        let reason: String = conn.query_row("SELECT d.reason FROM notification_sources s JOIN notification_decisions d ON d.source_sequence=s.sequence WHERE s.workspace_id='w' AND s.assignment_id='answer-a' AND s.input_event_id=?1 AND s.role='orchestrator'", [&saved.input_event_id], |row| row.get(0))?;
        assert_eq!(reason, "self_notification");
        Ok(())
    }).unwrap();
    store
        .with_conn(|conn| {
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM typed_ticket_events WHERE kind='comment' AND event_index>=0",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            assert_eq!(
                conn.query_row(
                    "SELECT value FROM typed_ticket_event_attributes WHERE key='operation_key'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                "answer-key"
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn assignment_answer_fresh_input_conflicts_without_body_audit_or_ticket_touch() {
    let (_dir, store) = tracking_store_fixture().await;
    tracking_store_assign(&store, "answer-a", "answer-assign");
    let before: String = store
        .with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT updated_at FROM typed_tickets WHERE ticket_id='tracking'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(matches!(
        store.answer_ticket_assignment(
            "w",
            "tracking",
            &assignment_answer_input("fresh-key"),
            &assignment_answer_source(),
            "authenticated-worker:r/worker"
        ),
        Err(Error::TicketAssignmentConflict(_))
    ));
    store
        .with_conn(|conn| {
            assert_eq!(conn.query_row("SELECT count(*) FROM typed_ticket_assignment_tracking_operations WHERE operation_key='fresh-key'", [], |r| r.get::<_, i64>(0))?, 0);
            assert_eq!(conn.query_row("SELECT count(*) FROM typed_ticket_assignment_comment_inputs", [], |r| r.get::<_, i64>(0))?, 0);
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM typed_ticket_events WHERE kind='comment' AND event_index>=0",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            assert_eq!(
                conn.query_row(
                    "SELECT count(*) FROM typed_ticket_event_attributes WHERE key='operation_key'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            assert_eq!(
                conn.query_row(
                    "SELECT updated_at FROM typed_tickets WHERE ticket_id='tracking'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                before
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn assignment_answer_new_input_rejects_replaced_or_changed_handling_but_exact_retry_is_saved()
{
    let (_dir, store) = tracking_store_fixture().await;
    tracking_store_assign(&store, "answer-a", "answer-assign");
    let input = assignment_answer_input("saved-answer");
    let saved = seed_legacy_assignment_answer(
        &store,
        &input,
        &assignment_answer_source(),
        "actor",
    );
    let mut update = tracking_store_input("answer-a", "event-answer-assign", "next-status");
    update.tracking.status = TicketAssignmentTrackingStatus::Waiting;
    store
        .update_ticket_assignment_tracking("w", "tracking", &update, &tracking_store_source())
        .unwrap();
    assert!(
        store
            .answer_ticket_assignment(
                "w",
                "tracking",
                &assignment_answer_input("stale-answer"),
                &assignment_answer_source(),
                "actor"
            )
            .is_err()
    );
    let mut replacement = manual_worker_assignment("tracking", "answer-b");
    replacement.role = TicketAssignmentRole::Orchestrator;
    replacement.principal = TicketAssignmentPrincipal::Subject {
        subject_id: "tracking-subject".into(),
    };
    store
        .set_current_ticket_role_assignment(
            &replacement,
            Some("answer-a"),
            "replace-answer",
            "replace-answer-key",
            true,
        )
        .unwrap();
    assert!(
        store
            .answer_ticket_assignment(
                "w",
                "tracking",
                &assignment_answer_input("replaced-answer"),
                &assignment_answer_source(),
                "actor"
            )
            .is_err()
    );
    assert_eq!(
        store
            .answer_ticket_assignment(
                "w",
                "tracking",
                &input,
                &assignment_answer_source(),
                "actor"
            )
            .unwrap(),
        saved
    );
    store
        .with_conn(|conn| {
            conn.execute(
                "UPDATE worker_singleton_owners SET worker_id='replacement' WHERE workspace_id='w'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        store
            .answer_ticket_assignment(
                "w",
                "tracking",
                &input,
                &assignment_answer_source(),
                "actor"
            )
            .is_err()
    );
}

#[tokio::test]
async fn assignment_identity_pages_keep_release_and_last_status_separate_and_reject_foreign_cursor()
{
    let (_dir, store) = tracking_store_fixture().await;
    tracking_store_assign(&store, "z-first", "first");
    let mut replacement = manual_worker_assignment("tracking", "a-second");
    replacement.role = TicketAssignmentRole::Orchestrator;
    replacement.principal = TicketAssignmentPrincipal::Subject {
        subject_id: "tracking-subject".into(),
    };
    store
        .set_current_ticket_role_assignment(
            &replacement,
            Some("z-first"),
            "replacement-event",
            "replacement-key",
            true,
        )
        .unwrap();
    let page = store
        .page_ticket_assignments("w", "tracking", None, 1)
        .unwrap();
    assert_eq!(page.next_assignment_id.as_deref(), Some("z-first"));
    assert!(!page.items[0].current);
    assert_eq!(
        page.items[0].tracking.as_ref().unwrap().status,
        TicketAssignmentTrackingStatus::Waiting
    );
    assert_eq!(
        page.items[0].release.as_ref().unwrap().action,
        ticket::TicketAssignmentReleaseAction::Replaced
    );
    let next = store
        .page_ticket_assignments("w", "tracking", page.next_assignment_id.as_deref(), 1)
        .unwrap();
    assert_eq!(next.items[0].assignment_id, "a-second");
    assert!(next.items[0].current);
    assert!(next.next_assignment_id.is_none());
    assert!(
        store
            .page_ticket_assignments("other", "tracking", Some("z-first"), 1)
            .is_err()
    );
    assert!(
        store
            .page_ticket_assignments("w", "tracking", None, 101)
            .is_err()
    );
}

#[tokio::test]
async fn assignment_answer_concurrent_exact_retry_on_two_connections_preserves_one_event_and_receipt()
 {
    let (dir, store) = tracking_store_fixture().await;
    tracking_store_assign(&store, "answer-a", "answer-assign");
    let saved = seed_legacy_assignment_answer(
        &store,
        &assignment_answer_input("concurrent-answer"),
        &assignment_answer_source(),
        "actor",
    );
    let path = dir.path().join("workspace.db");
    let first = SqliteWorkspaceStore::open(&path).unwrap();
    let second = SqliteWorkspaceStore::open(&path).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let run = |store: &SqliteWorkspaceStore| {
            barrier.wait();
            store
                .answer_ticket_assignment(
                    "w",
                    "tracking",
                    &assignment_answer_input("concurrent-answer"),
                    &assignment_answer_source(),
                    "actor",
                )
                .unwrap()
        };
        let a = scope.spawn(move || run(&first));
        let b = scope.spawn(move || run(&second));
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_eq!(results.0, saved);
    assert_eq!(results.0, results.1);
    store.with_conn(|conn| {
        assert_eq!(conn.query_row("SELECT count(*) FROM typed_ticket_events WHERE kind='comment' AND event_index>=0",[],|r| r.get::<_,i64>(0))?,1);
        assert_eq!(conn.query_row("SELECT count(*) FROM typed_ticket_assignment_tracking_operations WHERE operation_key='concurrent-answer'",[],|r| r.get::<_,i64>(0))?,1);
        Ok(())
    }).unwrap();
}
