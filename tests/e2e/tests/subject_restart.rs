//! Explicit `e2e` target: genuine Subject with Embedded or Remote children across a real Server
//! process restart, using the shared isolated process harness and normal binaries.
//! Only external model I/O is replaced by a bounded loopback Anthropic endpoint.
//! Positive ownership transitions use public Subject/Journal APIs and real tools.
//! One canonical management-grant revocation is negative-case fault injection;
//! SQLite inspection is read-only and never installs an owner or connection.
#[path = "subject_restart/forensics.rs"]
mod forensics;
#[path = "subject_restart/model.rs"]
mod model;

use std::error::Error;
use std::fs;
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

use model::{Call, ModelServer, Observed};
use protocol::{Event, WorkerState};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket, client::IntoClientRequest};
use workdir::workspace::RuntimeWorkerRef;
use yoi_e2e::WorkerE2eEnvironment;
use yoi_workspace_server::store::{ControlPlaneStore, SqliteWorkspaceStore};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;
const EMBEDDED: &str = "embedded-worker-runtime";

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

fn api(e: &WorkerE2eEnvironment, method: &str, suffix: &str, body: Value) -> Result<Value> {
    let started = Instant::now();
    eprintln!("PUBLIC_STEP {method} {suffix}");
    eprintln!("PUBLIC_BEGIN ts_ms={} {method} {suffix}", now_ms());
    let result = api_inner(e, method, suffix, body);
    eprintln!(
        "PUBLIC_END ts_ms={} elapsed_ms={} ok={} {method} {suffix}",
        now_ms(),
        started.elapsed().as_millis(),
        result.is_ok()
    );
    result
}

fn api_inner(e: &WorkerE2eEnvironment, method: &str, suffix: &str, body: Value) -> Result<Value> {
    if suffix.starts_with("/config/adoption") || suffix.ends_with("/body/start") {
        // StartはJournal保持処理を含み、実測で共有20秒枠を超えた。
        // 当該fixtureだけ有限枠を分け、timeout後も新しい開始要求は作らない。
        let is_start = suffix.ends_with("/body/start");
        let authorized = e.worker_protocol_request("unused")?;
        let (base, workspace) = e.backend_target()?;
        let response = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(if is_start { 60 } else { 15 }))
            .build()?
            .request(
                reqwest::Method::from_bytes(method.as_bytes())?,
                format!("{base}/api/w/{workspace}{suffix}"),
            )
            .headers(authorized.headers().clone())
            .json(&body)
            .send()?
            .error_for_status()?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(response, 4 * 1024 * 1024 + 1),
            &mut bytes,
        )?;
        assert!(
            bytes.len() <= 4 * 1024 * 1024,
            "configuration response exceeds budget"
        );
        return Ok(serde_json::from_slice(&bytes)?);
    }
    Ok(e.request_backend_json(
        method,
        &format!("/api/w/{}{suffix}", e.workspace_id.as_deref().unwrap()),
        (!body.is_null()).then_some(&body),
    )?)
}
fn body(e: &WorkerE2eEnvironment, subject: &str) -> Result<Value> {
    api(
        e,
        "GET",
        &format!("/subjektiv/subjects/{subject}/body"),
        Value::Null,
    )
}
fn start(e: &WorkerE2eEnvironment, subject: &str, operation: &str) -> Result<Value> {
    let before = body(e, subject)?;
    let request = json!({"request_id":operation,"expected_current":before["current"],
        "expected_observation_token":before["observation"]["worker"]["restore_observation_token"]});
    let suffix = format!("/subjektiv/subjects/{subject}/body/start");
    let first = api(e, "POST", &suffix, request.clone());
    let result = match first {
        Ok(result) if result["disposition"] != "unknown" => result,
        unconfirmed => {
            if let Err(error) = &unconfirmed {
                if !error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout)
                {
                    return unconfirmed;
                }
            }
            // GETは現在の観測であり、開始receiptの成功証拠にはしない。
            // 公開Startのexact replayが同じ予約/Restore要求を照合する。
            let observed = body(e, subject)?;
            eprintln!(
                "START_UNCONFIRMED ts_ms={} request_id={operation} current={} state={}",
                now_ms(),
                observed["current"],
                observed["observation"]["worker"]["state"]
            );
            api(e, "POST", &suffix, request)?
        }
    };
    assert_eq!(result["request_id"], operation);
    assert_eq!(result["disposition"], "accepted", "{result}");
    let observed = body(e, subject)?;
    assert_eq!(result["body"]["current"], observed["current"]);
    assert!(!observed["current"].is_null());
    eprintln!(
        "START_CONFIRMED ts_ms={} request_id={operation} current={} state={}",
        now_ms(),
        observed["current"],
        observed["observation"]["worker"]["state"]
    );
    Ok(observed)
}
fn subject(e: &WorkerE2eEnvironment, operation: &str) -> Result<(String, Value, String)> {
    let created = api(
        e,
        "POST",
        "/subjektiv/subjects",
        json!({"operation_id":operation,"role":"restart-check","behavior_md":""}),
    )?;
    let id = created["id"].as_str().unwrap().to_owned();
    let state = start(e, &id, &format!("{operation}-start"))?;
    let conversation = api(
        e,
        "POST",
        "/chat/conversations",
        json!({"operation_id":format!("{operation}-chat"),"subject_id":id}),
    )?;
    Ok((id, state, conversation["id"].as_str().unwrap().to_owned()))
}
fn worker(state: &Value) -> RuntimeWorkerRef {
    RuntimeWorkerRef::new(EMBEDDED, state["current"]["worker_id"].as_str().unwrap())
}
fn target(w: &RuntimeWorkerRef) -> Value {
    json!({"kind":"runtime_worker","runtime_id":w.runtime_id,"worker_id":w.worker_id})
}
fn call(id: &str, tool: &str, input: Value, error: bool) -> Call {
    Call {
        id: id.into(),
        tool: tool.into(),
        input,
        error,
    }
}
fn output(values: &[Observed], id: &str) -> Value {
    let observed = values
        .iter()
        .find(|o| o.id == id)
        .unwrap_or_else(|| panic!("missing {id}"));
    assert!(!observed.error, "{}", observed.content);
    // Worker tools retain their public JSON output in a human-readable wrapper.
    serde_json::from_str(&observed.content).unwrap_or_else(|_| {
        let start = observed.content.find('{').expect("tool JSON start");
        let end = observed.content.rfind('}').expect("tool JSON end");
        serde_json::from_str(&observed.content[start..=end]).expect("tool JSON")
    })
}

struct Session(WebSocket<TcpStream>);
impl Session {
    fn connect(e: &WorkerE2eEnvironment, w: &RuntimeWorkerRef) -> Result<Self> {
        // Retain the fresh user bearer for either actual Runtime target.
        let authorized = e.worker_protocol_request(&w.worker_id)?;
        let mut url = authorized.url().clone();
        url.set_path(&url.path().replace(&e.runtime_id, &w.runtime_id));
        url.set_scheme("ws").map_err(|_| "protocol URL")?;
        let mut request = url.as_str().into_client_request()?;
        request.headers_mut().extend(authorized.headers().clone());
        let address = url
            .socket_addrs(|| None)?
            .into_iter()
            .find(|a| a.ip().is_loopback())
            .ok_or("not loopback")?;
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))?;
        stream.set_read_timeout(Some(Duration::from_secs(35)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let (socket, _) = tungstenite::client(request, stream)?;
        let mut session = Self(socket);
        match session.event(Instant::now() + Duration::from_secs(10))? {
            Event::Snapshot { state, .. } => match state.state {
                WorkerState::Busy(_) => {
                    // An accepted child reply may already have started a genuine
                    // parent run. Observe its successful end and Idle before the
                    // next explicit input; do not treat delivery as completion.
                    session.finish()?;
                }
                state => assert_eq!(state, WorkerState::Idle),
            },
            other => panic!("expected initial snapshot: {other:?}"),
        }
        Ok(session)
    }
    fn event(&mut self, deadline: Instant) -> Result<Event> {
        loop {
            self.0.get_mut().set_read_timeout(Some(
                deadline
                    .checked_duration_since(Instant::now())
                    .ok_or("protocol deadline")?,
            ))?;
            match self.0.read()? {
                Message::Text(text) => return Ok(serde_json::from_str(&text)?),
                Message::Ping(_) => self.0.flush()?,
                Message::Pong(_) => {}
                _ => return Err("protocol closed before completion".into()),
            }
        }
    }
    fn finish(&mut self) -> Result {
        let deadline = Instant::now() + Duration::from_secs(35);
        let mut ended = false;
        loop {
            match self.event(deadline)? {
                Event::RunEnd { result } => {
                    assert_eq!(result, protocol::RunResult::Finished);
                    ended = true;
                }
                Event::WorkerState { snapshot } if ended && snapshot.state == WorkerState::Idle => {
                    return Ok(());
                }
                Event::Error { message, .. } => return Err(message.into()),
                _ => {}
            }
        }
    }
}
fn turn(
    e: &WorkerE2eEnvironment,
    m: &ModelServer,
    conversation: &str,
    w: &RuntimeWorkerRef,
    marker: &str,
    calls: Vec<Call>,
) -> Result<Vec<Observed>> {
    eprintln!("TURN_BEGIN ts_ms={} marker={marker}", now_ms());
    m.script(marker, calls);
    let mut session = Session::connect(e, w)?;
    eprintln!("TURN_SNAPSHOT_IDLE ts_ms={} marker={marker}", now_ms());
    let sent = api(
        e,
        "POST",
        &format!("/chat/conversations/{conversation}/messages"),
        json!({"operation_id":marker,"text":marker}),
    )?;
    let consuming = marker == "RESTART_CONSUME";
    let mut receipt = Value::Null;
    if consuming {
        assert!(matches!(
            sent["delivery"]["state"].as_str(),
            Some("accepted" | "unknown")
        ));
        assert_eq!(sent["message"]["operation_id"], marker);
        assert_eq!(sent["message"]["text"], marker);
        let sequence = sent["message"]["sequence"]
            .as_u64()
            .ok_or("message sequence")?;
        let page = api(
            e,
            "GET",
            &format!(
                "/chat/conversations/{conversation}/messages?after_sequence={}&limit=1",
                sequence
                    .checked_sub(1)
                    .ok_or("message sequence starts at one")?
            ),
            Value::Null,
        )?;
        assert_eq!(
            page["messages"][0], sent["message"],
            "original message must be publicly saved"
        );
        receipt = json!({"operation_id":marker,"message_id":sent["message"]["id"],"submission_request_id":format!("chat-message:{}",sent["message"]["id"].as_str().ok_or("message id")?),"notification_source":null,"public_saved":true,"delivery_state":sent["delivery"]["state"],"model_response_written":false,"protocol_finished_idle":false});
        fs::write(
            e.artifacts_dir.join("consume-observation.json"),
            serde_json::to_vec_pretty(&receipt)?,
        )?;
    } else {
        assert_eq!(sent["delivery"]["state"], "accepted", "{sent}");
    }
    eprintln!(
        "TURN_DELIVERY_OBSERVED ts_ms={} marker={marker} state={}",
        now_ms(),
        sent["delivery"]["state"]
    );
    // Observe the original input only. Unknown is never replayed or relabelled.
    let observed = m.wait(marker);
    if consuming {
        receipt["model_response_written"] = json!(observed.is_ok());
        receipt["first_request_has_original_input"] = json!(m.input(marker).contains(marker));
        receipt["first_request_has_reply"] = json!(m.input(marker).contains("RESTART_CHILD_REPLY"));
        fs::write(
            e.artifacts_dir.join("consume-observation.json"),
            serde_json::to_vec_pretty(&receipt)?,
        )?;
    }
    let observed = observed?;
    eprintln!(
        "TURN_SSE_WRITTEN ts_ms={} marker={marker} observed_results={}",
        now_ms(),
        observed.len()
    );
    session.finish()?;
    if consuming {
        receipt["protocol_finished_idle"] = json!(true);
        fs::write(
            e.artifacts_dir.join("consume-observation.json"),
            serde_json::to_vec_pretty(&receipt)?,
        )?;
    }
    eprintln!(
        "TURN_PROTOCOL_FINISHED_IDLE ts_ms={} marker={marker}",
        now_ms()
    );
    Ok(observed)
}
fn restore(e: &WorkerE2eEnvironment, w: &RuntimeWorkerRef, request: &str) -> Result {
    let suffix = format!("/runtimes/{}/workers/{}", w.runtime_id, w.worker_id);
    let before = api(e, "GET", &suffix, Value::Null)?;
    assert_eq!(
        before["state"], "stopped",
        "restart must not silently start children: {before}"
    );
    let token = before["restore_observation_token"]
        .as_str()
        .ok_or("missing restore fence")?;
    let restored = api(
        e,
        "POST",
        &format!("{suffix}/restore"),
        json!({"request_id":request,"expected_observation_token":token}),
    )?;
    assert_eq!(restored["result"]["state"], "accepted", "{restored}");
    Ok(())
}

// Only read the isolated fixture's canonical databases. Keep exact JSON/issuance
// bytes, not just permission counts, so a new ceiling or creator is detectable.
fn execution_snapshot(
    root: &Path,
    workspace: &str,
    children: &[RuntimeWorkerRef],
) -> Result<Value> {
    fn databases(path: &Path, out: &mut Vec<std::path::PathBuf>) -> Result {
        for item in fs::read_dir(path)? {
            let item = item?;
            if item.file_type()?.is_dir() {
                databases(&item.path(), out)?;
            } else if item
                .path()
                .extension()
                .is_some_and(|e| e == "db" || e == "sqlite")
            {
                out.push(item.path());
            }
        }
        Ok(())
    }
    let mut paths = vec![];
    databases(root, &mut paths)?;
    paths.sort();
    let mut rows = vec![];
    for path in paths {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let exists:i64=conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name='core_worker_execution_grants'",[],|r|r.get(0))?;
        if exists == 0 {
            continue;
        }
        for child in children {
            let mut statement=conn.prepare("SELECT grant_id,creation_operation_id,grant_json,policy_id,policy_authorization_key,revoked FROM core_worker_execution_grants WHERE workspace_id=?1 AND runtime_id=?2 AND worker_id=?3")?;
            let mapped=statement.query_map([workspace,&child.runtime_id,&child.worker_id],|r|Ok(json!({"grant_id":r.get::<_,String>(0)?,"operation":r.get::<_,String>(1)?,"grant":r.get::<_,String>(2)?,"policy":r.get::<_,Option<String>>(3)?,"authorization_key":r.get::<_,Option<String>>(4)?,"revoked":r.get::<_,i64>(5)?})))?;
            for row in mapped {
                rows.push(row?);
            }
        }
    }
    assert_eq!(
        rows.len(),
        children.len(),
        "one original execution grant per child"
    );
    Ok(Value::Array(rows))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestartPreparation {
    Stopped,
    Live,
}

#[test]
fn subject_successor_keeps_direct_child_authority_after_server_process_restart() -> Result {
    subject_restart(RestartPreparation::Stopped)
}

#[test]
fn live_subject_successor_keeps_direct_child_authority_after_server_process_restart() -> Result {
    subject_restart(RestartPreparation::Live)
}

fn subject_restart(preparation: RestartPreparation) -> Result {
    with_preserved_fixture(|e, model, owned_pids| {
        restart_scenario(e, model, preparation, false, owned_pids)
    })
}

#[test]
fn remote_child_keeps_subject_authority_after_server_process_restart() -> Result {
    with_preserved_fixture(|e, model, owned_pids| {
        restart_scenario(e, model, RestartPreparation::Live, true, owned_pids)
    })
}

#[test]
fn server_logging_targets_reach_real_child_before_restart() -> Result {
    with_preserved_fixture(|e, model, _| {
        prepare_subject_fixture(e, model, false)?;
        Ok(())
    })
}

fn with_preserved_fixture(
    scenario: impl FnOnce(&mut WorkerE2eEnvironment, &ModelServer, &mut Vec<u32>) -> Result,
) -> Result {
    let model = ModelServer::start()?;
    let mut e = WorkerE2eEnvironment::new()?;
    e.set_server_debug_targets(&["yoi::bound_authorization", "yoi::workspace_request_timing"])?;
    e.stream_server_diagnostic_files_until(
        std::time::Instant::now() + std::time::Duration::from_secs(230),
    )?;
    let mut owned_pids = Vec::new();
    let scenario = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scenario(&mut e, &model, &mut owned_pids)
    }));
    // This boundary runs on ordinary errors and assertion unwinds, while the
    // fixture root still exists. It cannot guarantee capture on process SIGKILL.
    owned_pids.extend(e.server_pid());
    owned_pids.extend(e.runtime_pid());
    let shutdown = e.shutdown();
    let absent = owned_pids.iter().copied().all(forensics::absent);
    let preserved = if absent {
        forensics::capture(&e, "stopped-after-scenario", true)
    } else {
        Err("owned process absence not verified; no stopped DB copy".into())
    };
    fs::write(
        e.artifacts_dir.join("scenario-preservation.json"),
        serde_json::to_vec_pretty(
            &json!({"ts_ms":now_ms(),"shutdown_success":shutdown.is_ok(),"owned_processes_absent":absent,"capture_success":preserved.is_ok(),"scenario_returned_ok":matches!(&scenario, Ok(Ok(())))}),
        )?,
    )?;
    let cleanup = e.cleanup();
    match scenario {
        Err(panic) => std::panic::resume_unwind(panic),
        Ok(result) => result?,
    }
    preserved?;
    shutdown?;
    let cleanup = cleanup?;
    assert!(!cleanup.fixture_root_exists_after, "{cleanup:?}");
    Ok(())
}

fn prepare_subject_fixture(
    e: &mut WorkerE2eEnvironment,
    model: &ModelServer,
    remote_children: bool,
) -> Result<(String, String, Value, String)> {
    eprintln!(
        "SUBJECT_RESTART_ROOT={} ARTIFACTS={}",
        e.root.display(),
        e.artifacts_dir.display()
    );
    let config = e.xdg_config_home.join("yoi");
    fs::write(
        config.join("providers.toml"),
        format!(
            "[[provider]]\nid = \"codex-oauth\"\ndisplay_name = \"Isolated scripted transport\"\nscheme = \"anthropic\"\nbase_url = {:?}\nauth_hint = {{ kind = \"none\" }}\n",
            model.base_url()
        ),
    )?;
    fs::write(config.join("models.toml"), "")?;
    e.start_backend()?;
    forensics::confirm_bound_logging(e)?;
    let workspace = e.workspace_id.clone().unwrap();
    let adoption: server_api::ConfigurationSourceResponse =
        serde_json::from_value(api(&e, "GET", "/config/adoption", Value::Null)?)?;
    api(
        &e,
        "POST",
        "/config/adoption/commit",
        json!({"operation_id":"restart-adopt","expected_head":adoption.history_head,"expected_catalog_digest":adoption.catalog_digest,"source":{"base_digest":adoption.state.snapshot.digest,"entrypoints":adoption.state.contract.entrypoints,"changes":[]}}),
    )?;
    if remote_children {
        e.stream_runtime_diagnostics_until(
            &["yoi::workspace_request_timing"],
            Instant::now() + Duration::from_secs(200),
        )?;
        e.start_runtime_with_seed(|_| Ok(()))?;
        e.assert_connected_and_empty()?;
    }
    let (subject_id, pstate, conversation) = subject(&e, "restart-parent")?;
    forensics::wait_for_debug_stage(e, "yoi::workspace_request_timing", "text_request_finished")?;
    fs::write(
        e.artifacts_dir.join("logging-confirmation.json"),
        serde_json::to_vec_pretty(
            &json!({"server_pid":e.server_pid(),"bound_authorization_debug":true,"workspace_request_timing_debug":true,"ts_ms":now_ms()}),
        )?,
    )?;
    Ok((workspace, subject_id, pstate, conversation))
}

fn restart_scenario(
    e: &mut WorkerE2eEnvironment,
    model: &ModelServer,
    preparation: RestartPreparation,
    remote_children: bool,
    owned_pids: &mut Vec<u32>,
) -> Result {
    let (workspace, subject_id, pstate, conversation) =
        prepare_subject_fixture(e, model, remote_children)?;
    let parent = worker(&pstate);
    let child_runtime = if remote_children {
        e.runtime_id.as_str()
    } else {
        EMBEDDED
    };
    let remote_pid = e.runtime_pid();
    let assignment=server_api::authorization::CurrentSubjectPolicy::from_legacy(serde_json::from_value(json!({"change_id":"restart-fixture","execution":[{"operation":"worker.messaging","resource":{"kind":"workspace","workspace_id":workspace}}],"delegation":[]}))?)?.execution;
    let spawned=turn(&e,&model,&conversation,&parent,"RESTART_SPAWN",["restart-child","restart-revoked"].into_iter().map(|id|call(id,"WorkerSpawn",json!({"runtime_id":child_runtime,"operation_id":id,"profile":"builtin:companion","initial_submit":[],"workdir_attachments":[],"authorization":{"kind":"assignment","assignment":assignment}}),false)).collect())?;
    let children: Vec<_> = ["restart-child", "restart-revoked"]
        .into_iter()
        .map(|id| {
            let o = output(&spawned, id);
            RuntimeWorkerRef::new(
                o["runtime_id"].as_str().unwrap(),
                o["worker_id"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(children.iter().all(|c| c.runtime_id == child_runtime));
    let child = &children[0];
    let revoked = &children[1];
    let store = SqliteWorkspaceStore::open(e.server_data_dir.join("server.db"))?;
    let forward = store
        .get_active_worker_control_grant(&workspace, &parent, child)?
        .ok_or("forward grant")?;
    let reverse = store
        .get_active_worker_control_grant(&workspace, child, &parent)?
        .ok_or("reply grant")?;
    let revoked_forward = store
        .get_active_worker_control_grant(&workspace, &parent, revoked)?
        .ok_or("revocation grant")?;
    // Explicit negative-case revocation through the canonical store operation.
    assert!(store.revoke_worker_control_grant(
        &workspace,
        &revoked_forward.grant_id,
        "2026-11-25T00:00:00Z"
    )?);
    let execution = execution_snapshot(&e.server_data_dir, &workspace, &children)?;
    let released = api(
        &e,
        "POST",
        "/subjektiv/journal/release",
        json!({"worker":parent,"operation_id":"restart-release"}),
    )?;
    assert_eq!(released["state"], "disconnected", "{released}");
    assert!(body(&e, &subject_id)?["current"].is_null());
    let successor_state = start(&e, &subject_id, "restart-successor")?;
    let successor = worker(&successor_state);
    assert_ne!(parent, successor);
    turn(
        &e,
        &model,
        &conversation,
        &successor,
        "RESTART_BEFORE",
        vec![
            call("before-list", "WorkerList", json!({}), false),
            call(
                "before-details",
                "WorkerDetails",
                json!({"target":target(child)}),
                false,
            ),
            call(
                "before-revoked",
                "WorkerDetails",
                json!({"target":target(revoked)}),
                true,
            ),
        ],
    )?;
    if preparation == RestartPreparation::Stopped {
        // Select explicit restoration, not startup's live-execution recovery.
        let stopping = body(&e, &subject_id)?;
        let stop_request = json!({"request_id":"restart-stop-successor","expected_current":stopping["current"],"expected_observation_token":stopping["observation"]["worker"]["restore_observation_token"]});
        let stopped = api(
            &e,
            "POST",
            &format!("/subjektiv/subjects/{subject_id}/body/stop"),
            stop_request.clone(),
        )?;
        // A dispatched Stop can lose its terminal acknowledgement. Reconcile that
        // same request/token once; only the saved Stopped outcome permits restart.
        eprintln!(
            "STOP_DISPOSITION ts_ms={} value={}",
            now_ms(),
            stopped["disposition"]
        );
        assert!(
            matches!(
                stopped["disposition"].as_str(),
                Some("accepted" | "unknown")
            ),
            "{stopped}"
        );
        let stopped = api(
            &e,
            "POST",
            &format!("/subjektiv/subjects/{subject_id}/body/stop/outcome"),
            stop_request,
        )?;
        assert_eq!(stopped["outcome"], "stopped");
        // The released former body retains its Journal release fence; do not issue
        // a generic unfenced Stop for that retained Subject singleton.
        for w in [child, revoked] {
            api(
                &e,
                "POST",
                &format!("/runtimes/{EMBEDDED}/workers/{}/stop", w.worker_id),
                json!({}),
            )?;
            let state = api(
                &e,
                "GET",
                &format!("/runtimes/{EMBEDDED}/workers/{}", w.worker_id),
                Value::Null,
            )?;
            assert_eq!(state["state"], "stopped");
        }
    }
    let before_pid = e.server_pid().unwrap();
    owned_pids.push(before_pid);
    if preparation == RestartPreparation::Live {
        forensics::capture(&e, "before-live-restart", false)?;
    }
    let restarted = e.restart_backend();
    owned_pids.extend(e.server_pid());
    if preparation == RestartPreparation::Live {
        forensics::capture(&e, "after-live-restart", false)?;
        if restarted.is_err() {
            let failed_pid = e.server_pid();
            let shutdown = e.shutdown();
            let absent = failed_pid.is_none_or(forensics::absent) && forensics::absent(before_pid);
            fs::write(
                e.artifacts_dir.join("live-restart-shutdown.json"),
                serde_json::to_vec_pretty(
                    &json!({"ts_ms":now_ms(),"shutdown_success":shutdown.is_ok(),"owned_processes_absent":absent}),
                )?,
            )?;
            if absent {
                forensics::capture(&e, "stopped-after-live-failure", true)?;
            }
        }
    }
    restarted?;
    let after_pid = e.server_pid().unwrap();
    assert_eq!(
        e.runtime_pid(),
        remote_pid,
        "Server restart must not restart the Remote Runtime"
    );
    if remote_children {
        assert!(remote_pid.is_some());
        e.assert_connected()?;
    }
    assert_ne!(before_pid, after_pid);
    assert_eq!(
        body(&e, &subject_id)?["current"],
        successor_state["current"]
    );
    if preparation == RestartPreparation::Stopped {
        assert_eq!(
            body(&e, &subject_id)?["observation"]["worker"]["state"],
            "stopped"
        );
    }
    assert_eq!(
        execution_snapshot(&e.server_data_dir, &workspace, &children)?,
        execution
    );
    let restored = if preparation == RestartPreparation::Stopped {
        let restored = start(&e, &subject_id, "restart-same-successor")?;
        restore(&e, child, "restart-restore-child")?;
        restore(&e, revoked, "restart-restore-revoked")?;
        restored
    } else {
        body(&e, &subject_id)?
    };
    assert_eq!(
        restored["current"], successor_state["current"],
        "same identity and singleton generation"
    );
    let (_, foreign_state, foreign_conversation) = subject(&e, "restart-foreign")?;
    turn(
        &e,
        &model,
        &foreign_conversation,
        &worker(&foreign_state),
        "RESTART_FOREIGN",
        vec![call(
            "foreign-details",
            "WorkerDetails",
            json!({"target":target(child)}),
            true,
        )],
    )?;
    let checks = turn(
        &e,
        &model,
        &conversation,
        &successor,
        "RESTART_AFTER",
        vec![
            call("after-list", "WorkerList", json!({}), false),
            call(
                "after-details",
                "WorkerDetails",
                json!({"target":target(child)}),
                false,
            ),
            call(
                "after-session",
                "ViewSessionOverview",
                json!({"target":target(child),"limit":10}),
                false,
            ),
            call(
                "after-revoked",
                "WorkerDetails",
                json!({"target":target(revoked)}),
                true,
            ),
            call(
                "after-revoked-input",
                "WorkerSendInput",
                json!({"target":target(revoked),"content":"MUST_NOT_EXECUTE"}),
                true,
            ),
        ],
    )?;
    let list = output(&checks, "after-list");
    assert!(list.to_string().contains(&child.worker_id));
    assert!(!list.to_string().contains(&revoked.worker_id));
    // Fixed old-target Notify is denied; the explicit reply target is the actual
    // current successor returned by public List, never an implicit forwarding rule.
    model.script(
        "RESTART_CHILD_INPUT",
        vec![
            call(
                "fixed-old",
                "WorkerNotify",
                json!({"target":target(&parent),"content":"MUST_NOT_FORWARD_OLD"}),
                true,
            ),
            call(
                "current-reply",
                "WorkerNotify",
                json!({"target":target(&successor),"content":"RESTART_CHILD_REPLY"}),
                false,
            ),
        ],
    );
    let mut child_session = Session::connect(&e, child)?;
    turn(
        &e,
        &model,
        &conversation,
        &successor,
        "RESTART_SEND",
        vec![call(
            "send-child",
            "WorkerSendInput",
            json!({"target":target(child),"content":"RESTART_CHILD_INPUT"}),
            false,
        )],
    )?;
    model.wait("RESTART_CHILD_INPUT")?;
    child_session.finish()?;
    turn(
        &e,
        &model,
        &conversation,
        &successor,
        "RESTART_CONSUME",
        vec![call(
            "observed-child-session",
            "ViewSessionOverview",
            json!({"target":target(child),"limit":10}),
            false,
        )],
    )?;
    let input = model.input("RESTART_CONSUME");
    assert!(
        input.contains("RESTART_CHILD_REPLY"),
        "accepted reply must be consumed by the successor model"
    );
    assert!(
        !input.contains("MUST_NOT_FORWARD_OLD"),
        "fixed old-target Notify must not forward"
    );
    // An explicit old-body activation cannot revive its released Subject binding.
    let old = api(
        &e,
        "GET",
        &format!("/runtimes/{EMBEDDED}/workers/{}", parent.worker_id),
        Value::Null,
    )?;
    let old_request = json!({"request_id":"restart-released-parent","expected_observation_token":old["restore_observation_token"]});
    let old_restore = api(
        &e,
        "POST",
        &format!("/runtimes/{EMBEDDED}/workers/{}/restore", parent.worker_id),
        old_request,
    );
    assert!(
        match &old_restore {
            Err(_) => true,
            Ok(value) => value["result"]["state"] == "rejected",
        },
        "released body cannot restore authority: {old_restore:?}"
    );
    assert_eq!(
        execution_snapshot(&e.server_data_dir, &workspace, &children)?,
        execution
    );
    assert_eq!(
        store.get_worker_control_grant(&workspace, &forward.grant_id)?,
        Some(forward)
    );
    assert_eq!(
        store.get_worker_control_grant(&workspace, &reverse.grant_id)?,
        Some(reverse)
    );
    assert!(
        store
            .get_active_worker_control_grant(&workspace, &successor, revoked)?
            .is_none()
    );
    fs::write(
        e.artifacts_dir.join("subject-restart-evidence.json"),
        serde_json::to_vec_pretty(
            &json!({"before_pid":before_pid,"after_pid":after_pid,"remote_runtime_pid":remote_pid,"remote_children":remote_children,"subject":subject_id,"parent":parent,"successor":successor,"children":children,"execution_grants":execution,"same_current":restored["current"],"reply_model_consumed":true,"fixed_notify_forwarded":false,"old_restore_error":old_restore.err().map(|e|e.to_string())}),
        )?,
    )?;
    drop(store);
    Ok(())
}
