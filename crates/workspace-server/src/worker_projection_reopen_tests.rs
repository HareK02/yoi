//! Server observation-store/service reopen through the real embedded broker and
//! Runtime snapshot path. Only execution is substituted; no model or Browser is
//! needed for this persistence boundary. Runtime reconstruction/owner fencing and
//! native sidebar rendering have separate connected tests.
use super::*;
use crate::store::{
    AccountRecord, ControlPlaneStore, SqliteWorkspaceStore, WorkerCatalogChange,
    WorkerRegistryProjectionRecord, WorkerRegistryRecord, WorkspaceRecord,
};
use crate::worker_projection::{WorkerProjectionService, WorkerProjectionSubscription};
use protocol::subscription::SubscriptionWorkerAvailability;
use std::sync::Arc;
use worker_runtime::identity::RuntimeWorkerRef;

async fn next_worker(
    subscription: &mut WorkerProjectionSubscription,
    identity: &RuntimeWorkerRef,
) -> WorkerRegistryProjectionRecord {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for change in subscription.recv().await.unwrap().changes {
                if let WorkerCatalogChange::Upsert(record) = change {
                    if &record.registry.worker == identity {
                        return record;
                    }
                }
            }
        }
    })
    .await
    .expect("ordered observation did not reach the durable consumer")
}

#[tokio::test]
async fn reopened_observation_store_resyncs_from_runtime_without_aliasing_equal_local_ids() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("workspace.db");
    let open = || {
        Arc::new(
            SqliteWorkspaceStore::open_for_test(&database)
                .unwrap()
                .with_db_executor(crate::db_executor::DbExecutor::new(Default::default()).unwrap()),
        )
    };
    let store = open();
    store
        .upsert_account(&AccountRecord {
            account_id: "owner".into(),
            kind: "user".into(),
            handle: "owner".into(),
            display_name: "Owner".into(),
            created_at: "1".into(),
            updated_at: "1".into(),
        })
        .unwrap();
    store
        .upsert_workspace(&WorkspaceRecord {
            workspace_id: "local".into(),
            owner_account_id: "owner".into(),
            display_name: "Reopen".into(),
            state: "active".into(),
            created_at: "1".into(),
            updated_at: "1".into(),
        })
        .await
        .unwrap();
    let request = create_request("same local identity");
    let local_id = request.worker_id.to_string();
    let scope = worker_runtime::RuntimeWorkspaceScope::new("local", "local-token");
    let runtime = Runtime::with_execution_backend(
        worker_runtime::RuntimeOptions::default(),
        Arc::new(TestExecutionBackend),
    )
    .unwrap();
    let other = Runtime::with_execution_backend(
        worker_runtime::RuntimeOptions::default(),
        Arc::new(TestExecutionBackend),
    )
    .unwrap();
    let created = runtime
        .create_worker_scoped(&scope, request.clone())
        .unwrap();
    other.create_worker_scoped(&scope, request).unwrap();
    let identity = RuntimeWorkerRef::new("runtime-a", &local_id);
    let other_identity = RuntimeWorkerRef::new("runtime-b", &local_id);
    for worker in [&identity, &other_identity] {
        store
            .upsert_worker_registry(&WorkerRegistryRecord {
                workspace_id: "local".into(),
                worker: worker.clone(),
                display_name: worker.runtime_id.clone(),
                profile: None,
                retention_state: "normal".into(),
                transcript_ref: None,
                session_ref: None,
                summary_ref: None,
                diagnostics_ref: None,
                created_at: "1".into(),
                updated_at: "1".into(),
            })
            .unwrap();
    }
    let broker = RuntimeSubscriptionBroker::new("local");
    broker.register_embedded_runtime("runtime-a", runtime.clone());
    broker.register_embedded_runtime("runtime-b", other.clone());
    let service = WorkerProjectionService::new("local", store.clone());
    service.attach_runtime(&broker, "runtime-a").await.unwrap();
    service.attach_runtime(&broker, "runtime-b").await.unwrap();
    let mut consumer = service.subscribe_ordered_async(10).await.unwrap();
    let initial = consumer.take_snapshot();
    assert_eq!(initial.len(), 2);
    let other_before = initial
        .iter()
        .find(|r| r.registry.worker == other_identity)
        .unwrap()
        .clone();
    let state = |sequence, status: protocol::WorkerStatus| protocol::WorkerStateSnapshot {
        state_sequence: sequence,
        ..status.into()
    };
    runtime
        .observe_worker_event(
            &created.worker_ref,
            protocol::Event::WorkerState {
                snapshot: state(1, protocol::WorkerStatus::Running),
            },
        )
        .unwrap();
    let running = next_worker(&mut consumer, &identity).await;
    assert_eq!(
        running.observation.unwrap().worker.state,
        SubscriptionWorkerState::Running
    );

    service.shutdown_async().await;
    broker
        .unregister_embedded_runtime_and_join_for_test("runtime-a")
        .await;
    broker
        .unregister_embedded_runtime_and_join_for_test("runtime-b")
        .await;
    drop(service);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), consumer.recv())
            .await
            .unwrap(),
        Err(tokio::sync::broadcast::error::RecvError::Closed)
    ));
    drop(consumer);
    drop(broker);
    drop(store);
    // Advance the actual Runtime while no Server observation service exists.
    runtime
        .observe_worker_event(
            &created.worker_ref,
            protocol::Event::WorkerState {
                snapshot: state(2, protocol::WorkerStatus::Idle),
            },
        )
        .unwrap();
    let store = open();
    let persisted = store
        .worker_registry_projection_snapshot("local", 10)
        .unwrap();
    assert_eq!(persisted.len(), 2);
    assert_eq!(
        persisted
            .iter()
            .find(|r| r.registry.worker == identity)
            .unwrap()
            .observation
            .as_ref()
            .unwrap()
            .worker
            .state,
        SubscriptionWorkerState::Running
    );
    let service = WorkerProjectionService::new("local", store.clone());
    let broker = RuntimeSubscriptionBroker::new("local");
    broker.register_embedded_runtime("runtime-a", runtime.clone());
    broker.register_embedded_runtime("runtime-b", other);
    service.attach_runtime(&broker, "runtime-a").await.unwrap();
    service.attach_runtime(&broker, "runtime-b").await.unwrap();
    let mut consumer = service.subscribe_ordered_async(10).await.unwrap();
    let fresh = consumer.take_snapshot();
    assert_eq!(fresh.len(), 2);
    let primary = fresh
        .iter()
        .find(|r| r.registry.worker == identity)
        .unwrap();
    assert_eq!(
        primary.observation.as_ref().unwrap().availability,
        SubscriptionWorkerAvailability::Observed
    );
    assert_eq!(
        primary.observation.as_ref().unwrap().worker.state,
        SubscriptionWorkerState::Idle
    );
    let assert_other = |records: &[WorkerRegistryProjectionRecord]| {
        let record = records
            .iter()
            .find(|r| r.registry.worker == other_identity)
            .unwrap();
        assert_eq!(record.registry, other_before.registry);
        assert_eq!(record.resource_key, other_before.resource_key);
        assert_eq!(
            record.observation.as_ref().unwrap().worker,
            other_before.observation.as_ref().unwrap().worker
        );
        assert_eq!(
            record.observation.as_ref().unwrap().availability,
            SubscriptionWorkerAvailability::Observed
        );
    };
    assert_other(&fresh);
    assert_ne!(primary.resource_key, other_before.resource_key);
    for (sequence, status, expected) in [
        (
            3,
            protocol::WorkerStatus::Running,
            SubscriptionWorkerState::Running,
        ),
        (
            4,
            protocol::WorkerStatus::Idle,
            SubscriptionWorkerState::Idle,
        ),
    ] {
        runtime
            .observe_worker_event(
                &created.worker_ref,
                protocol::Event::WorkerState {
                    snapshot: state(sequence, status),
                },
            )
            .unwrap();
        assert_eq!(
            next_worker(&mut consumer, &identity)
                .await
                .observation
                .unwrap()
                .worker
                .state,
            expected
        );
    }
    let saved = store
        .worker_registry_projection_snapshot("local", 10)
        .unwrap();
    assert_other(&saved);
    service.shutdown_async().await;
    broker
        .unregister_embedded_runtime_and_join_for_test("runtime-a")
        .await;
    broker
        .unregister_embedded_runtime_and_join_for_test("runtime-b")
        .await;
}
