//! A -> B uses ordinary production spawns and real child stores. Only model
//! transport is scripted; no registry insertion or Session identity is fabricated.
use super::*;
use crate::feature::builtin::sub_worker::persistence::RetainedSubWorkerView;

const LEAF_INPUT: &str = "Commit the stopped-subtree leaf input and result.";
const RESULT: &str = "stopped-subtree durable result";

#[derive(Clone)]
struct SubtreeModel {
    audit: ModelAudit,
    spawned_leaf: Arc<AtomicBool>,
}

#[async_trait]
impl LlmClient for SubtreeModel {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        self.audit.calls.fetch_add(1, Ordering::SeqCst);
        self.audit.requests.lock().unwrap().push(request);
        let mut events = if !self.spawned_leaf.swap(true, Ordering::SeqCst) {
            // This is A's installed SubWorkerSpawn, not a test-side invocation
            // with the root's broker/authority. B inherits A's actual routing.
            vec![
                LlmEvent::tool_use_start(0, uuid::Uuid::now_v7().to_string(), "SubWorkerSpawn"),
                LlmEvent::tool_input_delta(
                    0,
                    json!({"name":"leaf", "task":LEAF_INPUT, "profile":"inherit",
                        "scope":[{"target_workdir":"checkout", "target":".",
                            "permission":"read"}]})
                    .to_string(),
                ),
                LlmEvent::tool_use_stop(0),
            ]
        } else {
            vec![
                LlmEvent::text_block_start(0),
                LlmEvent::text_delta(0, RESULT),
                LlmEvent::text_block_stop(0, None),
            ]
        };
        events.push(LlmEvent::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }));
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

fn open_subtree(fixture: &PersistenceFixture, model: &SubtreeModel) -> ParentGeneration {
    let mut parent = fixture.open();
    // The explicit override drives A, while the ordinary inherited context
    // supplies B's model transport through production feature installation.
    parent.tool.workspace_context = parent
        .tool
        .workspace_context
        .clone()
        .with_internal_model_client(Box::new(model.clone()));
    parent.tool = parent.tool.with_internal_client(Box::new(model.clone()));
    parent
}

#[derive(Debug, PartialEq)]
struct StoredSession {
    child_id: uuid::Uuid,
    initial_input_id: String,
    session_id: String,
    segment_id: String,
    history: Value,
    inputs: usize,
    runs: usize,
}

fn stored_session(persistence: &RetainedSubWorkerView, id: uuid::Uuid) -> StoredSession {
    let row = persistence.row(id).unwrap();
    let store = persistence.child_store(id).unwrap();
    let active = store
        .read_by_name(&row.name)
        .unwrap()
        .unwrap()
        .active
        .unwrap();
    let segment = active.segment_id.unwrap();
    let entries = store.read_all(active.session_id, segment).unwrap();
    let state = session_store::collect_state(&entries);
    assert!(!state.last_run_interrupted);
    StoredSession {
        child_id: id,
        initial_input_id: row.initial_input_id,
        session_id: active.session_id.to_string(),
        segment_id: segment.to_string(),
        history: serde_json::to_value(state.annotated_history).unwrap(),
        inputs: entries
            .iter()
            .filter(|entry| matches!(entry, LogEntry::AnnotatedUserInput { .. }))
            .count(),
        runs: entries
            .iter()
            .filter(|entry| matches!(entry, LogEntry::RunCompleted { .. }))
            .count(),
    }
}

fn assert_canonical_subtree(parent: &ParentGeneration, a: &StoredSession, b: &StoredSession) {
    let view = parent.persistence.retained_view();
    assert_eq!(stored_session(&view, a.child_id), *a);
    let nested = view.child(a.child_id).unwrap();
    assert_eq!(nested.rows().unwrap().len(), 1);
    assert_eq!(stored_session(&nested, b.child_id), *b);
    // Exact equality is deliberately about canonical annotated history, input
    // and Run counts and durable identities, NOT lifecycle extensions, cursors,
    // protocol sequence numbers or other auxiliary reconnect projections.
}

async fn assert_retained_subtree(
    parent: &ParentGeneration,
    a: &StoredSession,
    b: &StoredSession,
) -> String {
    assert_canonical_subtree(parent, a, b);
    assert!(parent.registry.get_internal("child").is_none());
    let retained = parent
        .registry
        .get_internal_observation("child", &a.session_id)
        .unwrap();
    assert_eq!(retained.durable_id, Some(a.child_id));
    assert_eq!(
        retained.session.status(),
        InternalWorkerSessionStatus::Stopped
    );
    assert!(retained.workdir_tool_scope.session_router().is_empty());
    assert!(retained.session.send("must not revive A").await.is_err());
    assert!(retained.child_registry.list_internal().is_empty());
    let leaf = retained
        .child_registry
        .get_internal_observation("leaf", &b.session_id)
        .expect("stopped A must retain B as observation, not as a runnable child");
    assert_eq!(leaf.durable_id, Some(b.child_id));
    assert_eq!(leaf.session.status(), InternalWorkerSessionStatus::Stopped);
    assert!(leaf.workdir_tool_scope.session_router().is_empty());
    assert!(leaf.session.send("must not revive B").await.is_err());

    // This is the immediate parent's reconnect projection, not a lookup of B
    // in a test-owned store. B must remain nested under the same stopped A.
    let snapshots = parent.registry.internal_worker_snapshots();
    assert_eq!(snapshots.len(), 1);
    let snapshot = &snapshots[0];
    assert_eq!(snapshot.worker.session_id, a.session_id);
    assert_eq!(snapshot.status, protocol::WorkerStatus::Stopped);
    assert_eq!(snapshot.internal_workers.len(), 1);
    let nested = &snapshot.internal_workers[0];
    assert_eq!(nested.worker.name, "leaf");
    assert_eq!(nested.worker.session_id, b.session_id);
    assert_eq!(
        nested.worker.parent_session_id.as_deref(),
        Some(a.session_id.as_str())
    );
    assert_eq!(nested.status, protocol::WorkerStatus::Stopped);
    let projected_history = serde_json::to_string(&nested.session).unwrap();
    assert!(projected_history.contains(LEAF_INPUT));
    assert!(projected_history.contains(RESULT));

    let tools = observation_tools(parent);
    let list = observation_call(&tools, "WorkerList", json!({}))
        .await
        .unwrap();
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "root control list must stay direct-only");
    assert_eq!(items[0]["state"], "stopped");
    let a_target = items[0]["target"].clone();
    assert_eq!(a_target["session_id"], a.session_id);
    let overview = observation_call(&tools, "ViewSessionOverview", json!({"target":a_target}))
        .await
        .unwrap();
    assert!(!overview["entries"].as_array().unwrap().is_empty());
    for (name, input) in [
        (
            "WorkerSendInput",
            json!({"target":a_target, "content":"must not run"}),
        ),
        ("WorkerStop", json!({"target":a_target})),
    ] {
        assert!(observation_call(&tools, name, input).await.is_err());
    }

    let leaf_tools = observation_tools_for_registry(retained.child_registry.clone());
    let leaf_list = observation_call(&leaf_tools, "WorkerList", json!({}))
        .await
        .unwrap();
    let leaf_items = leaf_list["items"].as_array().unwrap();
    assert_eq!(leaf_items.len(), 1);
    let b_target = leaf_items[0]["target"].clone();
    assert_eq!(b_target["name"], "leaf");
    assert_eq!(b_target["session_id"], b.session_id);
    assert_eq!(leaf_items[0]["state"], "stopped");
    assert!(
        observation_call(&tools, "ViewSessionOverview", json!({"target":b_target}))
            .await
            .is_err(),
        "root observation tools must not flatten descendants into direct children"
    );
    let search = observation_call(
        &leaf_tools,
        "SearchSessionEntries",
        json!({"target":b_target, "query":RESULT}),
    )
    .await
    .unwrap();
    let entry_ref = search["entries"][0]["entry_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let read = observation_call(
        &leaf_tools,
        "ReadSessionEntry",
        json!({"target":b_target, "entry_ref":entry_ref}),
    )
    .await
    .unwrap();
    assert!(
        read["entries"][0]["text"]
            .as_str()
            .unwrap()
            .contains(RESULT)
    );
    for (name, input) in [
        (
            "WorkerSendInput",
            json!({"target":b_target, "content":"must not run"}),
        ),
        ("WorkerStop", json!({"target":b_target})),
    ] {
        assert!(observation_call(&leaf_tools, name, input).await.is_err());
    }
    // Also attempt ordinary creation under the stopped A. Its retained registry
    // and empty routed scope cannot recreate an actor or admit fresh input.
    let stopped_spawn = SubWorkerSpawnTool::new(
        "child".into(),
        parent.tool.workspace_context.clone(),
        ParentNotificationTarget::Durable(Arc::new(|_| Ok(()))),
        parent.tool.runtime_base.clone(),
        parent.tool.workspace_root.clone(),
        Some(retained.workdir_tool_scope.broker_router()),
        retained.child_registry.clone(),
        parent.tool.spawner_manifest.clone(),
        parent.tool.prompt_loader.clone(),
        parent.tool.available_profiles.clone(),
    );
    assert!(
        stopped_spawn
            .execute(
                &json!({"name":"forbidden", "task":"must not create",
            "scope":[{"target_workdir":"checkout", "target":".", "permission":"read"}]})
                .to_string(),
                agen::tool::ToolExecutionContext::direct(),
            )
            .await
            .is_err()
    );
    assert!(retained.child_registry.list_internal().is_empty());
    assert_canonical_subtree(parent, a, b);
    entry_ref
}

#[tokio::test]
async fn stopped_subtree_retains_nested_history_live_and_across_two_full_reopens() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        let fixture = PersistenceFixture::new();
        let model = SubtreeModel {
            audit: fixture.model.clone(),
            spawned_leaf: Arc::default(),
        };
        // The fixture's conventional `child` is A; its model spawns `leaf` B.
        let (a, b, calls, entry_ref) = {
            let parent = open_subtree(&fixture, &model);
            parent.spawn("subtree-A", false).await.unwrap();
            idle(&parent).await;
            let (a, b, a_store, b_store) = {
                let a_record = parent.registry.get_internal("child").unwrap();
                let b_record = a_record
                    .child_registry
                    .get_internal("leaf")
                    .expect("A's production tool call must create B");
                assert_eq!(
                    b_record.session.wait_until_idle().await,
                    InternalWorkerSessionStatus::Idle
                );
                let view = parent.persistence.retained_view();
                let a = stored_session(&view, a_record.durable_id.unwrap());
                let nested = view.child(a.child_id).unwrap();
                let b = stored_session(&nested, b_record.durable_id.unwrap());
                assert_eq!((a.inputs, b.inputs), (1, 1));
                assert_eq!(
                    (a.runs, b.runs),
                    (2, 1),
                    "A completes its tool-use response and final response; B completes once"
                );
                assert!(b.history.to_string().contains(LEAF_INPUT));
                assert!(b.history.to_string().contains(RESULT));
                assert_eq!(b_record.session.session_id_string(), b.session_id);
                assert_eq!(
                    serde_json::to_value(
                        session_store::collect_state(&b_record.session.entries()).annotated_history
                    )
                    .unwrap(),
                    b.history
                );
                (
                    a,
                    b,
                    a_record.session.store_drop_witness(),
                    b_record.session.store_drop_witness(),
                )
            };
            let calls = fixture.calls();
            assert!(
                calls >= 3,
                "A tool call, A result and B result must reach the model"
            );
            let tools = observation_tools(&parent);
            let listed = observation_call(&tools, "WorkerList", json!({}))
                .await
                .unwrap();
            assert_eq!(listed["items"].as_array().unwrap().len(), 1);
            let target = listed["items"][0]["target"].clone();
            observation_call(&tools, "WorkerStop", json!({"target":target}))
                .await
                .unwrap();
            drop(tools);
            // B's completion may append an ordinary lifecycle notification to
            // A after A became Idle. Stop joins that activity; freeze A's exact
            // canonical baseline only now, without treating auxiliary extension
            // entries or that legitimate notification as history corruption.
            let stopped_a = stored_session(&parent.persistence.retained_view(), a.child_id);
            assert_eq!(stopped_a.session_id, a.session_id);
            assert_eq!(stopped_a.segment_id, a.segment_id);
            assert_eq!(stopped_a.initial_input_id, a.initial_input_id);
            assert_eq!((stopped_a.inputs, stopped_a.runs), (a.inputs, a.runs));
            assert!(
                stopped_a
                    .history
                    .as_array()
                    .unwrap()
                    .starts_with(a.history.as_array().unwrap())
            );
            let a = stopped_a;
            let entry_ref = assert_retained_subtree(&parent, &a, &b).await;
            assert_eq!(fixture.calls(), calls);
            parent.shutdown().await;
            assert_eq!(a_store.strong_count(), 0, "A's old Store owners must drop");
            assert_eq!(b_store.strong_count(), 0, "B's old Store owners must drop");
            (a, b, calls, entry_ref)
        };

        // Each generation drops every registry/tool/store owner; fixture model
        // audit and Workdir router survive, so neither replay nor routing reset
        // can conceal an execution or input recreation.
        for _ in 0..2 {
            let parent = open_subtree(&fixture, &model);
            parent.tool.restore_children().await.unwrap();
            assert_eq!(assert_retained_subtree(&parent, &a, &b).await, entry_ref);
            parent.tool.restore_children().await.unwrap();
            assert_eq!(assert_retained_subtree(&parent, &a, &b).await, entry_ref);
            assert_eq!(fixture.calls(), calls);
            parent.shutdown().await;
        }

        let parent = open_subtree(&fixture, &model);
        parent.tool.restore_children().await.unwrap();
        parent.spawn("replacement-A", false).await.unwrap();
        idle(&parent).await;
        let replacement = committed(&parent);
        assert_ne!(replacement.child_id, a.child_id);
        assert_ne!(replacement.session_id, a.session_id);
        let active = parent.registry.get_internal("child").unwrap();
        assert!(
            active.child_registry.list_observable_internal().is_empty(),
            "same-name new A must not adopt old B"
        );
        assert!(
            parent
                .persistence
                .child(replacement.child_id)
                .unwrap()
                .rows()
                .unwrap()
                .is_empty()
        );
        let snapshots = parent.registry.internal_worker_snapshots();
        assert_eq!(snapshots.len(), 2);
        let old = snapshots
            .iter()
            .find(|snapshot| snapshot.worker.session_id == a.session_id)
            .unwrap();
        assert_eq!(old.internal_workers.len(), 1);
        assert_eq!(old.internal_workers[0].worker.session_id, b.session_id);
        assert!(
            snapshots
                .iter()
                .find(|snapshot| snapshot.worker.session_id == replacement.session_id)
                .unwrap()
                .internal_workers
                .is_empty()
        );
        let tools = observation_tools(&parent);
        let listed = observation_call(&tools, "WorkerList", json!({}))
            .await
            .unwrap();
        let items = listed["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| item["target"]["name"] == "child"));
        let old_target = items
            .iter()
            .find(|item| item["target"]["session_id"] == a.session_id)
            .unwrap()["target"]
            .clone();
        let new_target = items
            .iter()
            .find(|item| item["target"]["session_id"] == replacement.session_id)
            .unwrap()["target"]
            .clone();
        assert!(
            observation_call(
                &tools,
                "WorkerSendInput",
                json!({"target":old_target, "content":"must not redirect to new A"})
            )
            .await
            .is_err()
        );
        let old_record = parent
            .registry
            .get_internal_observation("child", &a.session_id)
            .unwrap();
        let old_tools = observation_tools_for_registry(old_record.child_registry.clone());
        let leaf_list = observation_call(&old_tools, "WorkerList", json!({}))
            .await
            .unwrap();
        let leaf_target = leaf_list["items"][0]["target"].clone();
        let read = observation_call(
            &old_tools,
            "ReadSessionEntry",
            json!({"target":leaf_target, "entry_ref":entry_ref}),
        )
        .await
        .unwrap();
        assert!(
            read["entries"][0]["text"]
                .as_str()
                .unwrap()
                .contains(RESULT)
        );
        assert!(
            observation_call(
                &tools,
                "ReadSessionEntry",
                json!({"target":new_target, "entry_ref":entry_ref})
            )
            .await
            .is_err(),
            "B's Session-qualified entry must not select replacement A"
        );
        assert_canonical_subtree(&parent, &a, &b);
        assert_eq!(committed(&parent), replacement);
        assert_eq!(fixture.calls(), calls + 1);
        drop(old_tools);
        drop(old_record);
        drop(tools);
        drop(active);
        parent.shutdown().await;
    })
    .await
    .expect("stopped subtree observation must finish within the finite test timeout");
}
