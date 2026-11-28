//! StandaloneHostの公開起動・復元と通常Toolを通す実プロセスE2E。
//! 親のmodel transportのみ注入し、子は本番HTTP transportからloopback providerを使う。
//! 共有harnessがfixture・環境・process timeout・回収を所有する。外部providerは不要。
//! 実行: cargo test -p yoi-e2e --features e2e --test sub_worker_host_restart
//! helper二件は共有harnessからargvで明示選択する。任意OS crash耐性の検証ではない。

use std::fs;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agen::Item;
use agen::llm_client::client::LlmClient;
use agen::llm_client::error::ClientError;
use agen::llm_client::event::{Event as LlmEvent, StopReason};
use agen::llm_client::types::Request;
use async_trait::async_trait;
use client::Client;
use client::transport::in_process::Socket;
use futures::{Stream, stream};
use protocol::{Event, InternalWorkerSnapshot, Method, SessionSnapshotEntryData};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use standalone::{StandaloneHost, StandaloneLaunchConfig, WorkerId};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Respond, ResponseTemplate};
use yoi_e2e::ProcessFixture;

const WAIT: Duration = Duration::from_secs(45);
const CHILD: &str = "durable-child";
const FIRST: &str = "child-effect-committed";
const SECOND: &str = "child-ordinary-continuation";
const EFFECT: &str = "one-effect\n";

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Serialize, Deserialize)]
struct Fixture {
    root: PathBuf,
    provider_url: String,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    worker_id: WorkerId,
    parent_session_id: String,
    child: InternalWorkerSnapshot,
    pid: u32,
}

// Only transport responses are scripted. The host still resolves the Profile,
// installs real Features and checks actual delegation and command capabilities.
#[derive(Clone, Default)]
struct ParentModel {
    action: Arc<Mutex<Option<Action>>>,
}

struct Action {
    trigger: String,
    call_id: String,
    tool: String,
    input: Value,
}

impl ParentModel {
    fn arm(&self, trigger: &str, call_id: &str, tool: &str, input: Value) {
        *self.action.lock().unwrap() = Some(Action {
            trigger: trigger.into(),
            call_id: call_id.into(),
            tool: tool.into(),
            input,
        });
    }
}

#[async_trait]
impl LlmClient for ParentModel {
    async fn stream(
        &self,
        request: Request,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<LlmEvent, ClientError>> + Send>>, ClientError>
    {
        let mut action = self.action.lock().unwrap();
        let matches = action.as_ref().is_some_and(|action| {
            request.items.iter().any(|item| {
                matches!(
                    item,
                    Item::Message {
                        role: agen::llm_client::types::Role::User,
                        ..
                    }
                ) && serde_json::to_string(item)
                    .unwrap()
                    .contains(&action.trigger)
            })
        });
        let events = if matches {
            let action = action.take().unwrap();
            vec![
                LlmEvent::tool_use_start(0, action.call_id, action.tool),
                LlmEvent::tool_input_delta(0, action.input.to_string()),
                LlmEvent::tool_use_stop(0),
            ]
        } else {
            vec![
                LlmEvent::text_block_start(0),
                LlmEvent::text_delta(0, "parent settled"),
                LlmEvent::text_block_stop(0, Some(StopReason::EndTurn)),
            ]
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }

    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }
}

// The server lives in the E2E parent across both Host OS processes. A restored
// child must submit its old ToolResult/output in the next real provider request.
#[derive(Clone, Default)]
struct ChildProvider {
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Respond for ChildProvider {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        self.requests.lock().unwrap().push(body.clone());
        let messages = body["messages"].as_array().unwrap();
        let continued = messages.iter().any(|message| {
            message["role"] == "user"
                && message["content"].to_string().contains("continue-normally")
        });
        let has_result = |id: &str| {
            messages.iter().any(|message| {
                message["content"].as_array().is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)
                })
            })
        };
        let (delta, finish) = if continued && !has_result("read-after-restart") {
            (
                tool_delta(
                    "read-after-restart",
                    "Read",
                    json!({"file_path":"effect.txt"}),
                ),
                "tool_calls",
            )
        } else if continued {
            (json!({"content":SECOND}), "stop")
        } else if !has_result("append-once") {
            (
                tool_delta(
                    "append-once",
                    "Bash",
                    json!({
                        "cwd":".",
                        "command":"printf 'one-effect\\n' >> effect.txt; printf 'effect-command-ok\\n'",
                        "timeout":10
                    }),
                ),
                "tool_calls",
            )
        } else {
            (json!({"content":FIRST}), "stop")
        };
        let tool = finish == "tool_calls";
        let start = if tool {
            json!({"type":"tool_use", "id":delta["id"], "name":delta["name"], "input":{}})
        } else {
            json!({"type":"text", "text":""})
        };
        let delta = if tool {
            json!({"type":"input_json_delta", "partial_json":delta["input"].to_string()})
        } else {
            json!({"type":"text_delta", "text":delta["content"]})
        };
        let events = [
            json!({"type":"message_start","message":{"id":"fixture-response","model":"host-restart-fixture","usage":{"input_tokens":1,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":start}),
            json!({"type":"content_block_delta","index":0,"delta":delta}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":if tool { "tool_use" } else { "end_turn" }},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ];
        let body = events
            .into_iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect::<String>();
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(body)
    }
}

fn tool_delta(id: &str, name: &str, input: Value) -> Value {
    json!({"id":id,"name":name,"input":input})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_process_restart_preserves_child_history_and_continues_without_repeating_effect()
-> TestResult {
    let process = ProcessFixture::new("sub-worker-host-restart")?;
    let server = MockServer::start().await;
    let provider = ChildProvider::default();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(provider.clone())
        .mount(&server)
        .await;
    fs::create_dir(process.root().join("project"))?;
    fs::write(process.root().join("fixture-key"), "fixture-not-a-secret")?;
    let fixture_path = process.root().join("fixture.json");
    fs::write(
        &fixture_path,
        serde_json::to_vec(&Fixture {
            root: process.root().to_owned(),
            provider_url: server.uri(),
        })?,
    )?;
    let binary = std::env::current_exe()?;
    let first_pid = process.run_test_helper(
        &binary,
        "host_before_restart",
        &fixture_path,
        "before",
        WAIT,
    )?;
    // run_test_helper confirms process exit/reap before the next launch.
    let before: Saved = serde_json::from_slice(&fs::read(process.root().join("before.json"))?)?;
    assert_eq!(before.pid, first_pid);
    assert_eq!(
        fs::read_to_string(process.root().join("project/effect.txt"))?,
        EFFECT
    );
    let second_pid =
        process.run_test_helper(&binary, "host_after_restart", &fixture_path, "after", WAIT)?;
    let after: Saved = serde_json::from_slice(&fs::read(process.root().join("after.json"))?)?;
    assert_eq!(after.pid, second_pid);
    assert_ne!(first_pid, second_pid, "two actual Host processes");
    assert_eq!(before.worker_id, after.worker_id);
    assert_eq!(before.parent_session_id, after.parent_session_id);
    assert_eq!(before.child.worker, after.child.worker);
    assert_prefix_preserved(&before.child, &after.child);
    assert_eq!(
        fs::read_to_string(process.root().join("project/effect.txt"))?,
        EFFECT
    );
    assert_child_history(&after.child, true);

    let requests = provider.requests.lock().unwrap();
    let continued = requests
        .iter()
        .filter(|request| {
            request["messages"]
                .to_string()
                .contains("continue-normally")
        })
        .collect::<Vec<_>>();
    assert!(
        !continued.is_empty(),
        "restored child reached production HTTP transport"
    );
    assert!(
        continued.iter().all(|request| {
            let messages = request["messages"].as_array().unwrap();
            messages.iter().any(|m| {
                m["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        block["type"] == "tool_result" && block["tool_use_id"] == "append-once"
                    })
                })
            }) && messages
                .iter()
                .any(|m| m["role"] == "assistant" && m["content"].to_string().contains(FIRST))
        }),
        "old committed ToolResult and output must reach the restored model"
    );
    fs::write(
        process.artifacts_dir().join("acceptance.json"),
        serde_json::to_vec_pretty(&json!({
            "host":"StandaloneHost", "first_pid":first_pid,"second_pid":second_pid,
            "worker_id":after.worker_id,"parent_session_id":after.parent_session_id,
            "child":after.child.worker,"effect_count":1,"provider_requests":requests.len(),
            "committed_entries":after.child.session.entries.len(),
        }))?,
    )?;
    drop(requests);
    process.cleanup()?;
    Ok(())
}

fn load_fixture() -> TestResult<Fixture> {
    let path = std::env::args()
        .find_map(|arg| arg.strip_prefix("fixture=").map(PathBuf::from))
        .ok_or("helper requires an explicit fixture= argv argument")?;
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

#[tokio::test]
#[ignore = "process helper selected by the shared E2E harness with explicit fixture argv"]
async fn host_before_restart() -> TestResult {
    let fixture = load_fixture()?;
    let model = ParentModel::default();
    let mut launch = StandaloneLaunchConfig::new(
        fixture.root.join("project"),
        fixture.root.join("host-state"),
        manifest::ProfileSelector::Default,
        "restart-parent",
    )
    .resolve()?;
    // Inline transport configuration is ordinary public launch input. Child
    // `inherit` selects it; no child client or persistence registry is injected.
    launch.profile.manifest.model = manifest::ModelManifest {
        scheme: Some(manifest::SchemeKind::Anthropic),
        model_id: Some("host-restart-fixture".into()),
        base_url: Some(fixture.provider_url),
        auth: Some(manifest::AuthRef::ApiKey {
            file: Some(fixture.root.join("fixture-key")),
        }),
        ..Default::default()
    };
    model.arm(
        "spawn-normally",
        "spawn-real-child",
        "SubWorkerSpawn",
        json!({
            "name":CHILD,"profile":"inherit","task":"append the effect once",
            "scope":[{"target":".","permission":"write"}],"command":true
        }),
    );
    let host = StandaloneHost::start_with_model_client(launch, model).await?;
    let mut client = host.connect();
    client
        .send(&Method::submit_text(
            protocol::new_submission_request_id(),
            "spawn-normally",
        ))
        .await?;
    drive(&mut client, "spawn-real-child", FIRST).await?;
    assert_parent_tool_result(&host, "spawn-real-child", "SubWorkerSpawn").await?;
    let child = child_snapshot(&host).await?;
    assert_child_history(&child, false);
    let saved = Saved {
        worker_id: host.worker_id(),
        parent_session_id: host.record().active_session_id.to_string(),
        child,
        pid: std::process::id(),
    };
    host.shutdown().await?;
    fs::write(
        fixture.root.join("before.json"),
        serde_json::to_vec(&saved)?,
    )?;
    Ok(())
}

#[tokio::test]
#[ignore = "process helper selected by the shared E2E harness with explicit fixture argv"]
async fn host_after_restart() -> TestResult {
    let fixture = load_fixture()?;
    let before: Saved = serde_json::from_slice(&fs::read(fixture.root.join("before.json"))?)?;
    let model = ParentModel::default();
    let host = Box::pin(StandaloneHost::restore_with_model_client(
        fixture.root.join("host-state"),
        before.worker_id,
        model.clone(),
    ))
    .await?;
    let restored = child_snapshot(&host).await?;
    assert_eq!(before.child.worker, restored.worker);
    assert_prefix_preserved(&before.child, &restored);
    assert_child_history(&restored, false);
    assert!(
        restored.error.is_none(),
        "child restore failed: {:?}",
        restored.error
    );
    assert_eq!(
        fs::read_to_string(fixture.root.join("project/effect.txt"))?,
        EFFECT
    );
    model.arm(
        "send-normally",
        "send-real-input",
        "WorkerSendInput",
        json!({
            "target":{"kind":"sub_worker","name":CHILD,"session_id":restored.worker.session_id},
            "content":"continue-normally"
        }),
    );
    let mut client = host.connect();
    client
        .send(&Method::submit_text(
            protocol::new_submission_request_id(),
            "send-normally",
        ))
        .await?;
    drive(&mut client, "send-real-input", SECOND).await?;
    assert_parent_tool_result(&host, "send-real-input", "WorkerSendInput").await?;
    let child = child_snapshot(&host).await?;
    assert_prefix_preserved(&before.child, &child);
    assert_child_history(&child, true);
    let saved = Saved {
        worker_id: host.worker_id(),
        parent_session_id: host.record().active_session_id.to_string(),
        child,
        pid: std::process::id(),
    };
    host.shutdown().await?;
    fs::write(fixture.root.join("after.json"), serde_json::to_vec(&saved)?)?;
    Ok(())
}

async fn drive(client: &mut Client<Socket>, call_id: &str, output: &str) -> TestResult {
    tokio::time::timeout(Duration::from_secs(35), async {
        let mut tool_ok = false;
        let mut child_text = false;
        let mut child_finished = false;
        let mut parent_finished = false;
        while !(tool_ok && child_text && child_finished && parent_finished) {
            let event = client
                .next_event()
                .await?
                .ok_or("Host stream closed before completion")?;
            eprintln!("Host event: {event:?}");
            match event {
                Event::ToolResult { id, is_error, .. } if id == call_id => {
                    assert!(!is_error, "parent Tool failed: {id}");
                    tool_ok = true;
                }
                Event::RunEnd { result } => {
                    assert_eq!(result, protocol::RunResult::Finished);
                    parent_finished = true;
                }
                Event::InternalWorker { worker, event } if worker.name == CHILD => match *event {
                    Event::TextDelta { text } if text.contains(output) => child_text = true,
                    Event::WorkerState { snapshot }
                        if child_text && snapshot.state == protocol::WorkerState::Idle =>
                    {
                        child_finished = true;
                    }
                    Event::RunEnd { result } => {
                        assert_eq!(result, protocol::RunResult::Finished);
                        child_finished = true;
                    }
                    Event::Error { message, .. } => panic!("child error: {message}"),
                    _ => {}
                },
                Event::Error { message, .. } => panic!("parent error: {message}"),
                _ => {}
            }
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .await??;
    Ok(())
}

async fn assert_parent_tool_result(host: &StandaloneHost, id: &str, tool: &str) -> TestResult {
    let mut client = host.connect();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::Snapshot { session, .. } = client.next_event().await?.ok_or("snapshot stream closed")? {
                assert!(session.entries.iter().any(|entry| matches!(&entry.data,
                    SessionSnapshotEntryData::ToolCall { call_id, name, .. } if call_id == id && name == tool)));
                assert!(session.entries.iter().any(|entry| matches!(&entry.data,
                    SessionSnapshotEntryData::ToolResult { call_id, is_error:false, .. } if call_id == id)));
                return Ok::<(), Box<dyn std::error::Error>>(());
            }
        }
    }).await??;
    Ok(())
}

async fn child_snapshot(host: &StandaloneHost) -> TestResult<InternalWorkerSnapshot> {
    let mut client = host.connect();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::Snapshot {
                internal_workers, ..
            } = client.next_event().await?.ok_or("snapshot stream closed")?
            {
                assert_eq!(internal_workers.len(), 1, "one child, not a replacement");
                return Ok(internal_workers.into_iter().next().unwrap());
            }
        }
    })
    .await?
}

fn assert_prefix_preserved(before: &InternalWorkerSnapshot, after: &InternalWorkerSnapshot) {
    assert_eq!(before.worker, after.worker);
    // Timeline reconstruction groups auxiliary Invoke/Usage entries differently;
    // verify every old identity/content, and order of the caller-visible conversation.
    for entry in &before.session.entries {
        assert!(
            after.session.entries.contains(entry),
            "committed entry changed: {entry:?}"
        );
    }
    let conversation = |entry: &&protocol::SessionSnapshotEntry| {
        matches!(
            entry.data,
            SessionSnapshotEntryData::UserInput { .. }
                | SessionSnapshotEntryData::Message { .. }
                | SessionSnapshotEntryData::ToolCall { .. }
                | SessionSnapshotEntryData::ToolResult { .. }
        )
    };
    let before = before
        .session
        .entries
        .iter()
        .filter(conversation)
        .collect::<Vec<_>>();
    let after = after
        .session
        .entries
        .iter()
        .filter(conversation)
        .collect::<Vec<_>>();
    assert!(
        after.starts_with(&before),
        "committed conversation order changed"
    );
}

fn assert_child_history(child: &InternalWorkerSnapshot, continued: bool) {
    let entries = &child.session.entries;
    let tool_results = |id: &str| {
        entries
            .iter()
            .filter(|entry| {
                matches!(&entry.data,
        SessionSnapshotEntryData::ToolResult { call_id, is_error:false, .. } if call_id == id)
            })
            .count()
    };
    assert_eq!(
        tool_results("append-once"),
        1,
        "one committed successful effect result"
    );
    let calls = entries
        .iter()
        .filter(|entry| {
            matches!(&entry.data,
        SessionSnapshotEntryData::ToolCall { name, .. } if name == "Bash")
        })
        .count();
    assert_eq!(calls, 1, "restore must not replay Bash");
    let text = serde_json::to_string(&child.session).unwrap();
    assert!(text.contains(FIRST), "committed initial output missing");
    if continued {
        assert_eq!(tool_results("read-after-restart"), 1);
        assert!(text.contains(SECOND));
        assert!(entries.iter().any(|entry| matches!(&entry.data,
            SessionSnapshotEntryData::ToolResult { call_id, summary, content, is_error:false, .. }
                if call_id == "read-after-restart"
                    && format!("{summary}{}", content.as_deref().unwrap_or("")).contains("one-effect"))));
    }
}
