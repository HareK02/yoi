//! Normal Server lib integration: authenticated Subject routes and signed Worker
//! HTTP enter the production Embedded factory/dispatcher, Controller and SQLite/FS.
//! Only model I/O is scripted, including real Journal/Memory Jobs. This is neither
//! Remote Runtime HTTP nor a process restart; the sibling suite covers Remote.
use super::*;
use crate::server::tests::subjektiv_journal_tests::connected::ConnectedJournalModel;
use agen::llm_client::LlmClient;

#[derive(Clone)]
struct EmbeddedManagementModel {
    inputs: tokio::sync::mpsc::Sender<String>,
    jobs: ConnectedJournalModel,
}

#[async_trait::async_trait]
impl LlmClient for EmbeddedManagementModel {
    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    async fn stream(
        &self,
        request: agen::llm_client::Request,
    ) -> std::result::Result<agen::llm_client::client::ResponseStream, agen::llm_client::ClientError>
    {
        if !request.tools.iter().any(|tool| {
            matches!(
                tool.name.as_str(),
                "ReadJournalState" | "SubmitBackendJobResult" | "SubmitMemorySurface"
            )
        }) {
            self.inputs
                .send(format!("{:?}", request.items))
                .await
                .unwrap();
        }
        self.jobs.stream(request).await
    }
}

struct EmbeddedBody {
    api: WorkspaceApi,
    base: String,
    owner: String,
    inputs: tokio::sync::mpsc::Receiver<String>,
    _server: AuthorizationCallbackServer,
    _dir: tempfile::TempDir,
}

impl EmbeddedBody {
    async fn new() -> Self {
        let dir = super::super::super::restored_parent_control_tests::connected_restore_tempdir();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut config = test_server_config(dir.path());
        config.repositories.clear();
        config.backend_base_url = Some(base.clone());
        let control = Arc::new(test_control_store(&config));
        seed_test_registered_workspace(control.as_ref(), &config)
            .await
            .unwrap();
        let (inputs, received) = tokio::sync::mpsc::channel(8);
        let model = EmbeddedManagementModel {
            inputs,
            jobs: ConnectedJournalModel::default(),
        };
        // Use the normal Embedded assembly, not the deterministic RuntimeFixture
        // and not the Remote fixture's unregister/preference workaround.
        let api = WorkspaceApi::new_with_embedded_configurators(
            config,
            control,
            HostExecutors::default(),
            |factory| factory.with_spawn_model_client_factory(move || Box::new(model.clone())),
            |_| {},
        )
        .await
        .unwrap();
        let owner =
            seed_test_workspace_owner_token(api.store.as_ref(), "embedded-body-owner").await;
        let server = AuthorizationCallbackServer::start(listener, build_router(api.clone()));
        Self {
            api,
            base,
            owner,
            inputs: received,
            _server: server,
            _dir: dir,
        }
    }

    async fn human(&self, method: &str, path: &str, body: Value, expected: StatusCode) -> Value {
        let response = reqwest::Client::builder()
            .timeout(DEADLINE)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .unwrap()
            .request(
                method.parse::<reqwest::Method>().unwrap(),
                format!("{}{path}", self.base),
            )
            .bearer_auth(&self.owner)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.bytes().await.unwrap();
        assert!(bytes.len() <= 2 * 1024 * 1024);
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            status.as_u16(),
            expected.as_u16(),
            "{method} {path}: {value}"
        );
        value
    }

    async fn worker(
        &self,
        source: &RuntimeWorkerRef,
        method: &str,
        path: &str,
        body: Value,
        expected: StatusCode,
    ) -> Value {
        let (status, value) = connected_worker_request(
            &self.base,
            &EMBEDDED_RUNTIME_REQUEST_IDENTITY,
            source,
            method,
            path,
            &body,
        )
        .await;
        assert_eq!(status, expected, "{method} {path}: {value}");
        value
    }

    async fn subject(&self, operation: &str) -> (String, RuntimeWorkerRef) {
        let created = self
            .human(
                "POST",
                &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/subjects"),
                json!({"operation_id":operation,"role":"embedded-management","behavior_md":""}),
                StatusCode::CREATED,
            )
            .await;
        let subject = created["id"].as_str().unwrap().to_owned();
        let worker = self.start(&subject, operation).await;
        (subject, worker)
    }

    async fn start(&self, subject: &str, operation: &str) -> RuntimeWorkerRef {
        let result = self
            .human(
                "POST",
                &format!("{}/start", body_path(subject)),
                absent_start(operation),
                StatusCode::OK,
            )
            .await;
        assert_eq!(result["disposition"], "accepted");
        let current = self
            .human("GET", &body_path(subject), Value::Null, StatusCode::OK)
            .await;
        let worker = RuntimeWorkerRef::new(
            current["current"]["runtime_id"].as_str().unwrap(),
            current["current"]["worker_id"].as_str().unwrap(),
        );
        assert_eq!(worker.runtime_id, EMBEDDED_WORKER_RUNTIME_ID);
        assert!(matches!(
            self.api.runtime.observation_source(&worker).unwrap(),
            RuntimeObservationSource::Embedded(_)
        ));
        worker
    }

    async fn subscribe(&self, worker: &RuntimeWorkerRef) -> WorkspaceWorkerProtocolConnection {
        let mut connection = connect_workspace_worker_protocol(&self.api, worker, None)
            .await
            .unwrap();
        let event = tokio::time::timeout(DEADLINE, connection.events.recv())
            .await
            .unwrap()
            .unwrap();
        let protocol::Event::Snapshot { greeting, .. } = event else {
            panic!("real Controller snapshot: {event:?}")
        };
        assert_eq!(
            greeting.worker_name,
            format!("worker-runtime-{}", worker.worker_id)
        );
        assert_ne!(greeting.provider, "deterministic-workspace-server-test");
        connection
    }

    async fn finish(
        &mut self,
        connection: &mut WorkspaceWorkerProtocolConnection,
        marker: &str,
    ) -> String {
        let input = tokio::time::timeout(DEADLINE, self.inputs.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(input.contains(marker), "actual model input: {input}");
        tokio::time::timeout(DEADLINE, async {
            let mut ended = false;
            loop {
                match connection
                    .events
                    .recv()
                    .await
                    .expect("Controller connection")
                {
                    protocol::Event::Error { code, message } => {
                        panic!("Embedded turn failed: {code:?}: {message}")
                    }
                    protocol::Event::RunEnd { .. } => ended = true,
                    protocol::Event::WorkerState { snapshot }
                        if ended && snapshot.state == protocol::WorkerState::Idle =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("real completed Embedded turn");
        input
    }

    fn core(&self, child: &RuntimeWorkerRef) -> Value {
        serde_json::to_value(
            self.api
                .config_store
                .with_conn(|conn| {
                    crate::launch_policy::core_grant(
                        conn,
                        TEST_WORKSPACE_ID,
                        &child.runtime_id,
                        &child.worker_id,
                    )
                })
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    }
}

impl Drop for EmbeddedBody {
    fn drop(&mut self) {
        // Only this isolated fixture's Embedded allocation. Keep the callback
        // server/root alive until Controllers have been asked to stop on unwind.
        if let Ok(workers) = self
            .api
            .runtime
            .list_workers_for_runtime(EMBEDDED_WORKER_RUNTIME_ID, 100)
        {
            for worker in workers.items {
                let target = worker.worker;
                let result = self
                    .api
                    .runtime
                    .stop_worker(&target, crate::hosts::WorkerLifecycleRequest::default());
                eprintln!("EMBEDDED_FIXTURE_STOP {target:?}: {result:?}");
            }
        }
    }
}

fn control_path() -> String {
    format!("/api/w/{TEST_WORKSPACE_ID}/worker-control/workers")
}
fn target_path(worker: &RuntimeWorkerRef) -> String {
    format!(
        "{}/{}/{}",
        control_path(),
        worker.runtime_id,
        worker.worker_id
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn subject_embedded_successor_preserves_direct_child_management_and_rejects_old_foreign_revoked()
 {
    let mut f = EmbeddedBody::new().await;
    let (subject, parent) = f.subject("embedded-parent").await;
    super::super::chat_tests::adopt_chat_defaults(&f.api, &f.owner).await;
    let conversation = f
        .human(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/chat/conversations"),
            json!({"operation_id":"embedded-conversation","subject_id":subject}),
            StatusCode::OK,
        )
        .await;
    let messages = format!(
        "/api/w/{TEST_WORKSPACE_ID}/chat/conversations/{}/messages",
        conversation["id"].as_str().unwrap()
    );
    let mut parent_events = f.subscribe(&parent).await;
    let delivered = f
        .human(
            "POST",
            &messages,
            json!({"operation_id":"embedded-parent-warmup","text":"EMBEDDED_PARENT_WARMUP"}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(delivered["delivery"]["state"], "accepted");
    f.finish(&mut parent_events, "EMBEDDED_PARENT_WARMUP").await;
    drop(parent_events);

    let store = open_subjektiv_store(&f.api).unwrap();
    let policy = store.current_subject_policy(&subject).unwrap().unwrap();
    let mut children = Vec::new();
    for operation in ["embedded-child", "embedded-revoked-child"] {
        let request = CreateWorkspaceWorkerRequest {
            runtime_id: EMBEDDED_WORKER_RUNTIME_ID.into(),
            display_name: operation.into(),
            singleton_key: None,
            profile: Some("builtin:companion".into()),
            initial_submit: vec![],
            workdir_attachments: vec![],
            feature_connections: Default::default(),
            control_operation_id: Some(operation.into()),
            authorization: server_api::launch_policy::WorkerCreationAuthorization::Assignment {
                assignment: Some(key_assignment(&["worker.messaging"])),
            },
        };
        let created = f
            .worker(
                &parent,
                "POST",
                &control_path(),
                serde_json::to_value(request).unwrap(),
                StatusCode::OK,
            )
            .await;
        let child = RuntimeWorkerRef::new(
            created["runtime_id"].as_str().unwrap(),
            created["worker_id"].as_str().unwrap(),
        );
        assert_eq!(child.runtime_id, EMBEDDED_WORKER_RUNTIME_ID);
        let forward = f
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &parent, &child)
            .unwrap()
            .unwrap();
        let reply = f
            .api
            .store
            .get_active_worker_control_grant(TEST_WORKSPACE_ID, &child, &parent)
            .unwrap()
            .unwrap();
        assert_eq!(forward.relation, "spawned");
        assert_eq!(reply.relation, "reply");
        assert_eq!(reply.permissions, vec!["notify"]);
        let core = f.core(&child);
        children.push((child, forward, reply, core));
    }
    let stamp = now_registry_timestamp();
    assert!(
        f.api
            .store
            .revoke_worker_control_grant(TEST_WORKSPACE_ID, &children[1].1.grant_id, &stamp)
            .unwrap()
    );
    children[1].1.revoked_at = Some(stamp);
    let released = f
        .human(
            "POST",
            &format!("/api/w/{TEST_WORKSPACE_ID}/subjektiv/journal/release"),
            json!({"worker":parent,"operation_id":"embedded-release-parent"}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(released["state"], "disconnected");
    assert!(
        f.human("GET", &body_path(&subject), Value::Null, StatusCode::OK)
            .await["current"]
            .is_null()
    );
    let successor = f.start(&subject, "embedded-successor").await;
    assert_ne!(successor, parent);
    assert_eq!(
        f.start(&subject, "embedded-successor").await,
        successor,
        "exact start replay"
    );
    let (_foreign_subject, foreign) = f.subject("embedded-foreign").await;
    let child = &children[0].0;
    let revoked = &children[1].0;
    let list = f
        .worker(
            &successor,
            "GET",
            &control_path(),
            Value::Null,
            StatusCode::OK,
        )
        .await;
    let listed = list["items"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|item| item["subject"]["worker_id"] == child.worker_id)
    );
    assert!(
        !listed
            .iter()
            .any(|item| item["subject"]["worker_id"] == revoked.worker_id)
    );
    f.worker(
        &successor,
        "GET",
        &target_path(child),
        Value::Null,
        StatusCode::OK,
    )
    .await;
    for (source, target, expected) in [
        (&parent, child, StatusCode::UNAUTHORIZED),
        (&foreign, child, StatusCode::NOT_FOUND),
        (&successor, revoked, StatusCode::NOT_FOUND),
    ] {
        f.worker(source, "GET", &target_path(target), Value::Null, expected)
            .await;
        f.worker(
            source,
            "POST",
            &format!("{}/input", target_path(target)),
            json!({"content":"EMBEDDED_DENIED_INPUT"}),
            expected,
        )
        .await;
    }
    let mut child_events = f.subscribe(child).await;
    let sent = f
        .worker(
            &successor,
            "POST",
            &format!("{}/input", target_path(child)),
            json!({"content":"EMBEDDED_SUCCESSOR_CHILD_INPUT"}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(sent["state"], "accepted");
    let input = f
        .finish(&mut child_events, "EMBEDDED_SUCCESSOR_CHILD_INPUT")
        .await;
    assert!(!input.contains("EMBEDDED_DENIED_INPUT"));
    let capture = f.worker(&successor, "POST", &format!("/api/w/{TEST_WORKSPACE_ID}/worker-observation/session"), json!({"kind":"runtime_worker","runtime_id":child.runtime_id,"worker_id":child.worker_id}), StatusCode::OK).await;
    let captured: server_api::WorkerObservationCaptureResponse =
        serde_json::from_value(capture).unwrap();
    assert_eq!(captured.session.entries.iter().filter(|entry| matches!(&entry.data, protocol::SessionSnapshotEntryData::UserInput { segments } if segments == &vec![protocol::Segment::text("EMBEDDED_SUCCESSOR_CHILD_INPUT")])).count(), 1);
    assert!(
        !serde_json::to_string(&captured)
            .unwrap()
            .contains("EMBEDDED_DENIED_INPUT")
    );
    // Explicit old-Worker Notify stays fixed, never silently forwarded to P2.
    f.worker(child, "POST", &format!("{}/input", target_path(&parent)), json!({"kind":"notify","content":"EMBEDDED_FIXED_OLD_TARGET","submission_request_id":"embedded-fixed-old"}), StatusCode::NOT_FOUND).await;
    let reply = f.worker(child, "POST", &format!("{}/input", target_path(&successor)), json!({"kind":"notify","content":"EMBEDDED_CHILD_REPLY","submission_request_id":"embedded-reply"}), StatusCode::OK).await;
    assert_eq!(reply["disposition"], "accepted");
    let observed = f
        .human("GET", &body_path(&subject), Value::Null, StatusCode::OK)
        .await;
    assert_eq!(
        observed["observation"]["worker"]["state"], "idle",
        "reply acceptance does not start the body"
    );
    let mut successor_events = f.subscribe(&successor).await;
    let delivered = f
        .human(
            "POST",
            &messages,
            json!({"operation_id":"embedded-process-reply","text":"EMBEDDED_PROCESS_REPLY"}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(delivered["delivery"]["state"], "accepted");
    let input = f
        .finish(&mut successor_events, "EMBEDDED_PROCESS_REPLY")
        .await;
    assert!(input.contains("EMBEDDED_CHILD_REPLY"));
    assert!(!input.contains("EMBEDDED_FIXED_OLD_TARGET"));
    for (child, forward, reply, core) in &children {
        assert_eq!(
            f.api
                .store
                .get_worker_control_grant(TEST_WORKSPACE_ID, &forward.grant_id)
                .unwrap()
                .as_ref(),
            Some(forward)
        );
        assert_eq!(
            f.api
                .store
                .get_worker_control_grant(TEST_WORKSPACE_ID, &reply.grant_id)
                .unwrap()
                .as_ref(),
            Some(reply)
        );
        assert_eq!(
            forward.controller, parent,
            "do not rewrite the original spawn issuer"
        );
        assert_eq!(
            f.core(child),
            *core,
            "execution grant and issuance ceiling unchanged"
        );
    }
    assert_eq!(
        store.current_subject_policy(&subject).unwrap().unwrap(),
        policy
    );
    eprintln!(
        "EMBEDDED_CONTINUITY_FACTS actual Embedded P->P2; spawn/List/Details/Input/committed Session/reply model consumption; old401 foreign404 revoked404; fixed old Notify404; original grant/core/policy unchanged"
    );
}
