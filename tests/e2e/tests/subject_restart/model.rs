//! Driver-owned, loopback-only Anthropic Messages/SSE model for the restart test.
//!
//! The product still resolves its normal provider/model catalog and runs its real
//! transport and tool loop. Configure provider `codex-oauth` with scheme
//! `anthropic`, this server's base URL, auth `none`, and an empty models.toml.
//! This helper neither supplies credentials nor invents Host authority/receipts.
//! Full model inputs and tool results stay in memory; diagnostics contain only
//! bounded classifications/counts. `wait` witnesses a response written, not a
//! committed tool effect, Controller idle, or successful model consumption.

use serde_json::{Value, json};
use std::{
    error::Error,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_REQUESTS: usize = 160;
const MAX_BODY: usize = 2 * 1024 * 1024;
const MAX_HEADERS: usize = 32 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Call {
    pub id: String,
    pub tool: String,
    pub input: Value,
    pub error: bool,
}

#[derive(Clone)]
pub struct Observed {
    pub id: String,
    pub error: bool,
    pub content: String,
}

// Debug is intentionally payload-free: parent assertions can report progress
// without accidentally persisting a full tool response in test logs.
impl std::fmt::Debug for Observed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observed")
            .field("id_bytes", &self.id.len())
            .field("error", &self.error)
            .field("content_bytes", &self.content.len())
            .finish()
    }
}

struct Dialog {
    marker: String,
    calls: Vec<Call>,
    emitted: usize,
    observed: Vec<Observed>,
    input: String,
    done: bool,
}

#[derive(Default)]
struct State {
    dialogs: Vec<Dialog>,
    failure: Option<String>,
    requests: usize,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    cancel: AtomicBool,
}

pub struct ModelServer {
    address: SocketAddr,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

fn fail(message: &'static str) -> io::Error {
    io::Error::other(message)
}

impl ModelServer {
    pub fn start() -> Result<Self, Box<dyn Error>> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared::default());
        let worker_shared = shared.clone();
        let thread = thread::Builder::new()
            .name("subject-restart-model".into())
            .spawn(move || {
                // Preserve wakeup/diagnostics even if a programming error panics.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve(listener, &worker_shared)
                }));
                let failure = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(format!("model server: {error}")),
                    Err(_) => Some("model server thread panicked".into()),
                };
                let mut state = worker_shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !worker_shared.cancel.load(Ordering::Acquire) {
                    state.failure = failure.or_else(|| Some("model server stopped".into()));
                }
                worker_shared.changed.notify_all();
            })?;
        Ok(Self {
            address,
            shared,
            thread: Some(thread),
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Register before submitting the corresponding human input. Markers must be
    /// unique, nonempty, and present literally in that input. IDs are unique per
    /// script; result matching is restricted to messages after the selected marker.
    pub fn script(&self, marker: &str, calls: Vec<Call>) {
        assert!(
            !marker.is_empty() && marker.len() <= 256,
            "invalid marker length"
        );
        assert!(calls.len() <= 64, "script exceeds call budget");
        assert!(
            calls
                .iter()
                .map(|call| call.input.to_string().len())
                .sum::<usize>()
                <= MAX_BODY,
            "script inputs exceed 2MiB total"
        );
        for (index, call) in calls.iter().enumerate() {
            assert!(
                !call.id.is_empty() && call.id.len() <= 256,
                "invalid call ID length"
            );
            assert!(
                !call.tool.is_empty() && call.tool.len() <= 256,
                "invalid tool name length"
            );
            assert!(
                call.input.to_string().len() <= MAX_BODY / 2,
                "tool input too large"
            );
            assert!(
                !calls[..index].iter().any(|other| other.id == call.id),
                "duplicate script call ID"
            );
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        assert!(state.dialogs.len() < 32, "too many scripts");
        assert!(
            !state.dialogs.iter().any(|dialog| dialog.marker == marker),
            "duplicate marker"
        );
        state.dialogs.push(Dialog {
            marker: marker.into(),
            calls,
            emitted: 0,
            observed: Vec::new(),
            input: String::new(),
            done: false,
        });
    }

    pub fn wait(&self, marker: &str) -> Result<Vec<Observed>, Box<dyn Error>> {
        // Journal work can precede this foreground marker after live restore.
        // Keep a finite total ceiling, and renew only the idle deadline on an
        // actual model request, never on a notification or a spurious wakeup.
        let total_deadline = Instant::now() + Duration::from_secs(120);
        let mut idle_deadline = Instant::now() + WAIT_TIMEOUT;
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut observed_requests = state.requests;
        loop {
            if state.requests != observed_requests {
                observed_requests = state.requests;
                idle_deadline = Instant::now() + WAIT_TIMEOUT;
            }
            let dialog = state
                .dialogs
                .iter()
                .find(|dialog| dialog.marker == marker)
                .ok_or_else(|| fail("wait references an unconfigured marker"))?;
            if let Some(failure) = &state.failure {
                return Err(io::Error::other(failure.clone()).into());
            }
            if dialog.done {
                return Ok(dialog.observed.clone());
            }
            let remaining = total_deadline
                .min(idle_deadline)
                .saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::other(format!(
                    "model marker exceeded 30s idle or 120s total; requests={}; emitted={}; observed={}",
                    state.requests,
                    dialog.emitted,
                    dialog.observed.len()
                ))
                .into());
            }
            let (next, _) = self
                .shared
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
        }
    }

    /// First actual request for this marker, before new observation-tool output
    /// can quote a denied notification from the child's Session. This isolates
    /// delivered reply context from data deliberately read later in the turn.
    /// Never print this value in failure messages.
    pub fn input(&self, marker: &str) -> String {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dialogs
            .iter()
            .find(|dialog| dialog.marker == marker)
            .map(|dialog| dialog.input.clone())
            .unwrap_or_default()
    }
}

impl Drop for ModelServer {
    fn drop(&mut self) {
        self.shared.cancel.store(true, Ordering::Release);
        // Blocking accept has no polling/sleep. A bounded loopback connection
        // wakes it; in-progress connections have a five-second I/O deadline.
        let _ = TcpStream::connect_timeout(&self.address, IO_TIMEOUT);
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(listener: TcpListener, shared: &Shared) -> io::Result<()> {
    for number in 0..MAX_REQUESTS {
        let (mut stream, peer) = listener
            .accept()
            .map_err(|_| fail("loopback accept failed"))?;
        if shared.cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        if !peer.ip().is_loopback() {
            return Err(fail("non-loopback peer rejected"));
        }
        let body = read_request(&mut stream)?;
        let request: Value =
            serde_json::from_slice(&body).map_err(|_| fail("invalid request JSON"))?;
        if request["stream"] != true || !request["messages"].is_array() {
            return Err(fail("expected streaming Anthropic Messages request"));
        }
        eprintln!(
            "MODEL_HTTP ts_ms={} n={} bytes={} journal={} memory={}",
            super::now_ms(),
            number,
            body.len(),
            has_tool(&request, "ReadJournalState"),
            has_tool(&request, "SubmitMemorySurface")
                || has_tool(&request, "SubmitBackendJobResult")
        );
        let raw = String::from_utf8(body).map_err(|_| fail("request is not UTF-8"))?;
        let view = View::new(&request)?;
        let (answer, completed) = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.requests = number + 1;
            choose(&request, &view, raw, &mut state)?
        };
        match &answer {
            Answer::Tool { id, name, .. } => eprintln!(
                "MODEL_ANSWER ts_ms={} n={} call={} tool={}",
                super::now_ms(),
                number,
                id,
                name
            ),
            Answer::Text(_) => eprintln!(
                "MODEL_ANSWER ts_ms={} n={} text_end_turn=true",
                super::now_ms(),
                number
            ),
        }
        write_response(&mut stream, &request, answer, number)?;
        eprintln!("MODEL_SSE_WRITTEN ts_ms={} n={}", super::now_ms(), number);
        if let Some(index) = completed {
            shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .dialogs[index]
                .done = true;
        }
        shared.changed.notify_all();
    }
    Err(fail("model request budget exhausted (160)"))
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(fail("model I/O deadline exceeded"))
    } else {
        Ok(remaining)
    }
}

fn read_request(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut bytes = Vec::new();
    let header_end = loop {
        stream
            .set_read_timeout(Some(remaining(deadline)?))
            .map_err(|_| fail("cannot set model read timeout"))?;
        let mut buffer = [0; 4096];
        let count = stream
            .read(&mut buffer)
            .map_err(|_| fail("model request read failed"))?;
        if count == 0 {
            return Err(fail("truncated HTTP headers"));
        }
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            if index + 4 > MAX_HEADERS {
                return Err(fail("HTTP headers exceed 32KiB"));
            }
            break index + 4;
        }
        if bytes.len() > MAX_HEADERS {
            return Err(fail("HTTP headers exceed 32KiB"));
        }
    };
    let header =
        std::str::from_utf8(&bytes[..header_end]).map_err(|_| fail("invalid HTTP headers"))?;
    let mut lines = header.split("\r\n");
    if lines.next() != Some("POST /v1/messages HTTP/1.1") {
        return Err(fail("expected POST /v1/messages HTTP/1.1"));
    }
    let mut length = None;
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| fail("malformed HTTP header"))?;
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(fail("chunked request bodies are not supported"));
        }
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err(fail("duplicate Content-Length"));
            }
            length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| fail("invalid Content-Length"))?,
            );
        }
    }
    let length = length.ok_or_else(|| fail("missing Content-Length"))?;
    if length > MAX_BODY {
        return Err(fail("request body exceeds 2MiB"));
    }
    if bytes.len() - header_end > length {
        return Err(fail("unexpected pipelined HTTP bytes"));
    }
    let mut body = bytes.split_off(header_end);
    while body.len() < length {
        stream
            .set_read_timeout(Some(remaining(deadline)?))
            .map_err(|_| fail("cannot set model read timeout"))?;
        let mut buffer = [0; 8192];
        let wanted = buffer.len().min(length - body.len());
        let count = stream
            .read(&mut buffer[..wanted])
            .map_err(|_| fail("model body read failed"))?;
        if count == 0 {
            return Err(fail("truncated HTTP body"));
        }
        body.extend_from_slice(&buffer[..count]);
    }
    Ok(body)
}

struct View<'a> {
    texts: Vec<(usize, &'a str)>,
    results: Vec<(usize, &'a Value)>,
}

impl<'a> View<'a> {
    fn new(request: &'a Value) -> io::Result<Self> {
        let mut view = Self {
            texts: Vec::new(),
            results: Vec::new(),
        };
        let mut position = 0;
        for message in request["messages"]
            .as_array()
            .ok_or_else(|| fail("missing messages"))?
        {
            // A marker inside an assistant tool input (e.g. a child initial
            // submit) must not select the child's script for the parent's turn.
            let user = message["role"] == "user";
            if let Some(text) = message["content"].as_str() {
                if user {
                    view.texts.push((position, text));
                }
                position += 1;
            } else if let Some(parts) = message["content"].as_array() {
                for part in parts {
                    if user && part["type"] == "text" {
                        if let Some(text) = part["text"].as_str() {
                            view.texts.push((position, text));
                        }
                    } else if user && part["type"] == "tool_result" {
                        view.results.push((position, part));
                    }
                    position += 1;
                }
            } else {
                return Err(fail("invalid message content"));
            }
        }
        Ok(view)
    }

    fn result(&self, id: &str, after: Option<usize>) -> Option<&'a Value> {
        self.results
            .iter()
            .rev()
            .find(|(position, part)| {
                after.is_none_or(|start| *position > start) && part["tool_use_id"] == id
            })
            .map(|(_, part)| *part)
    }

    fn input_json(&self) -> io::Result<Value> {
        let raw = self
            .texts
            .iter()
            .rev()
            .find_map(|(_, text)| {
                text.lines()
                    .find_map(|line| line.strip_prefix("input_json: "))
            })
            .ok_or_else(|| fail("missing rendered immutable Job input_json"))?;
        serde_json::from_str(raw).map_err(|_| fail("invalid frozen Job input_json"))
    }
}

fn has_tool(request: &Value, name: &str) -> bool {
    request["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == name))
}

fn result_content(result: &Value) -> io::Result<String> {
    if let Some(text) = result["content"].as_str() {
        return Ok(text.into());
    }
    let parts = result["content"]
        .as_array()
        .ok_or_else(|| fail("invalid tool result content"))?;
    let mut text = String::new();
    for part in parts {
        if part["type"] != "text" {
            return Err(fail("non-text tool result"));
        }
        text.push_str(
            part["text"]
                .as_str()
                .ok_or_else(|| fail("missing tool result text"))?,
        );
    }
    Ok(text)
}

fn checked_result(view: &View<'_>, id: &str) -> io::Result<Option<Value>> {
    view.result(id, None)
        .map(|result| {
            if result["is_error"].as_bool().unwrap_or(false) {
                return Err(fail("Job tool unexpectedly returned is_error"));
            }
            // Anthropic's real request encoder emits summary + newline + content.
            // Decode the content, not the public display summary.
            let text = result_content(result)?;
            let content = text
                .split_once('\n')
                .map(|(_, content)| content)
                .unwrap_or(&text);
            serde_json::from_str(content).map_err(|_| fail("Job result content is not JSON"))
        })
        .transpose()
}

enum Answer {
    Tool {
        id: String,
        name: String,
        input: Value,
    },
    Text(&'static str),
}

fn tool(request: &Value, id: &str, name: &str, input: Value) -> io::Result<Answer> {
    if !has_tool(request, name) {
        return Err(fail("scripted tool missing from request catalog"));
    }
    Ok(Answer::Tool {
        id: id.into(),
        name: name.into(),
        input,
    })
}

fn choose(
    request: &Value,
    view: &View<'_>,
    raw: String,
    state: &mut State,
) -> io::Result<(Answer, Option<usize>)> {
    // Job requests must not consume dialog scripts even if their immutable
    // captures contain all the parent's/child's marker strings.
    if has_tool(request, "ReadJournalState") {
        return Ok((journal(request, view)?, None));
    }
    if has_tool(request, "SubmitMemorySurface") || has_tool(request, "SubmitBackendJobResult") {
        return Ok((memory(request, view)?, None));
    }
    let mut selected = None;
    for (position, text) in &view.texts {
        for (index, dialog) in state.dialogs.iter().enumerate() {
            if let Some(offset) = text.rfind(&dialog.marker) {
                let candidate = (*position, offset, index);
                if selected.is_none_or(|previous| candidate > previous) {
                    selected = Some(candidate);
                }
            }
        }
    }
    let Some((anchor, _, index)) = selected else {
        // Startup/no-action lifecycle input is not a scripted dialog.
        return Ok((Answer::Text("No scripted action for this input."), None));
    };
    let dialog = &mut state.dialogs[index];
    if dialog.input.is_empty() {
        dialog.input = raw;
    }
    eprintln!(
        "MODEL_DIALOG ts_ms={} marker={} emitted={} observed={}",
        super::now_ms(),
        dialog.marker,
        dialog.emitted,
        dialog.observed.len()
    );
    for (number, call) in dialog.calls.iter().enumerate() {
        let returned = view.result(&call.id, Some(anchor));
        if number < dialog.observed.len() {
            continue;
        }
        if let Some(result) = returned {
            if number >= dialog.emitted {
                return Err(fail("tool result preceded scripted emission"));
            }
            let error = result["is_error"].as_bool().unwrap_or(false);
            eprintln!(
                "MODEL_TOOL_RESULT ts_ms={} marker={} id={} is_error={}",
                super::now_ms(),
                dialog.marker,
                call.id,
                error
            );
            if error != call.error {
                return Err(fail("scripted is_error expectation mismatch"));
            }
            dialog.observed.push(Observed {
                id: call.id.clone(),
                error,
                content: result_content(result)?,
            });
        } else {
            if number < dialog.emitted {
                return Err(fail("emitted scripted call has no returned result"));
            }
            let answer = tool(request, &call.id, &call.tool, call.input.clone())?;
            dialog.emitted += 1;
            return Ok((answer, None));
        }
    }
    Ok((
        Answer::Text(
            "Scripted marker complete; no outcome beyond observed tool results is asserted.",
        ),
        Some(index),
    ))
}

fn memory(request: &Value, view: &View<'_>) -> io::Result<Answer> {
    if view.result("empty-memory", None).is_some() {
        // Some terminal acknowledgement tools return text rather than JSON.
        let result = view.result("empty-memory", None).unwrap();
        if result["is_error"].as_bool().unwrap_or(false) {
            return Err(fail("empty Memory acknowledgement failed"));
        }
        return Ok(Answer::Text("Empty Memory acknowledged."));
    }
    if has_tool(request, "SubmitMemorySurface") {
        tool(
            request,
            "empty-memory",
            "SubmitMemorySurface",
            json!({"points":[]}),
        )
    } else {
        let input = view.input_json()?;
        if input["candidate_ids"] != json!([]) || !input["subject_id"].is_string() {
            return Err(fail("Memory Job is not the expected empty candidate input"));
        }
        tool(
            request,
            "empty-memory",
            "SubmitBackendJobResult",
            json!({"result":{
                "subject_id":input["subject_id"],"candidate_ids":input["candidate_ids"]
            }}),
        )
    }
}

fn journal(request: &Value, view: &View<'_>) -> io::Result<Answer> {
    let frozen = view.input_json()?;
    let ranges = frozen
        .get("selected_ranges")
        .filter(|value| value.is_array())
        .ok_or_else(|| fail("frozen Journal input lacks selected ranges"))?;
    let entries = frozen
        .pointer("/capture/entries")
        .and_then(Value::as_array)
        .ok_or_else(|| fail("frozen Journal input lacks capture entries"))?;
    if frozen.get("initial_state_token").is_none()
        || (entries.is_empty() && ranges.as_array().is_some_and(|ranges| !ranges.is_empty()))
    {
        return Err(fail("incomplete frozen Journal input"));
    }
    if let Some(result) = view.result("submit", None) {
        if result["is_error"].as_bool().unwrap_or(false) {
            return Err(fail("Journal submission failed"));
        }
        return Ok(Answer::Text("Frozen Journal recording acknowledged."));
    }
    let state = checked_result(view, "state")?;
    if let Some(position) = checked_result(view, "position")? {
        let state = state
            .as_ref()
            .ok_or_else(|| fail("Journal position without read state"))?;
        let generation = state["value"]["generation_id"]
            .as_str()
            .ok_or_else(|| fail("Journal state lacks generation"))?;
        if checked_result(view, "checkpoint")?.is_some() {
            return tool(
                request,
                "submit",
                "SubmitBackendJobResult",
                json!({"result":{}}),
            );
        }
        return tool(
            request,
            "checkpoint",
            "CheckpointJournal",
            json!({
                "request_id":format!("checkpoint:{generation}"),
                "expected_state":position["value"]["state_token"],
                "action":{"action":"checkpoint","record_operation_ids":[format!("record:{generation}")]},
                "covered_ranges":ranges
            }),
        );
    }
    if let Some(record) = checked_result(view, "record")? {
        let state = state
            .as_ref()
            .ok_or_else(|| fail("Journal record without read state"))?;
        let generation = state["value"]["generation_id"]
            .as_str()
            .ok_or_else(|| fail("Journal state lacks generation"))?;
        return tool(
            request,
            "position",
            "UpdateJournalPosition",
            json!({
                "request_id":format!("position:{generation}"),
                "expected_state":record["value"]["state_token"],
                "action":{"action":"update_position","current_position":"Scripted restart capture recorded; test assertions remain external."},
                "covered_ranges":[]
            }),
        );
    }
    if let Some(state) = state {
        let state = &state["value"];
        if state["selected_ranges"] != *ranges
            || state["initial_journal"]["state_token"] != frozen["initial_state_token"]
        {
            return Err(fail("Journal read does not match rendered frozen input"));
        }
        let generation = state["generation_id"]
            .as_str()
            .ok_or_else(|| fail("Journal state lacks generation"))?;
        if entries.is_empty() {
            // Only an actually empty frozen capture supports this conclusion.
            return tool(
                request,
                "record",
                "ConfirmJournalUnchanged",
                json!({
                    "request_id":format!("record:{generation}"),
                    "expected_state":state["current_journal"]["state_token"],
                    "action":{"action":"confirm_unchanged"},"covered_ranges":ranges
                }),
            );
        }
        // The excerpt is actual immutable capture data, explicitly not a claim
        // that any requested work succeeded. Host validates ranges and tokens.
        let capture = serde_json::to_string(&frozen["capture"])
            .map_err(|_| fail("cannot serialize frozen capture"))?;
        let excerpt: String = capture.chars().take(6000).collect();
        let body = format!(
            "Scripted transport test: frozen source capture excerpt (possibly truncated; not an outcome judgment):\n{excerpt}"
        );
        let (name, action) = if state["current_open"].is_null() {
            (
                "CreateJournalEntry",
                json!({"action":"create","title":"Restart capture",
                "body":body,"ongoing":"Acceptance is determined by the test, not this model.",
                "state":"open","source_end":null,"correction_refs":[]}),
            )
        } else {
            (
                "RewriteJournalEntry",
                json!({"action":"rewrite","entry_id":state["current_open"]["id"],
                "title":"Restart capture","body":body,"ongoing":"Acceptance remains unconfirmed by this model."}),
            )
        };
        return tool(
            request,
            "record",
            name,
            json!({
                "request_id":format!("record:{generation}"),
                "expected_state":state["current_journal"]["state_token"],
                "action":action,"covered_ranges":ranges
            }),
        );
    }
    tool(request, "state", "ReadJournalState", json!({}))
}

fn event(output: &mut String, name: &str, value: Value) {
    output.push_str("event: ");
    output.push_str(name);
    output.push_str("\ndata: ");
    output.push_str(&value.to_string());
    output.push_str("\n\n");
}

fn write_response(
    stream: &mut TcpStream,
    request: &Value,
    answer: Answer,
    number: usize,
) -> io::Result<()> {
    let mut output = String::new();
    event(
        &mut output,
        "message_start",
        json!({"type":"message_start","message":{
            "id":format!("msg_restart_{number}"),"type":"message","role":"assistant",
            "model":request["model"],"content":[],"stop_reason":null,"stop_sequence":null,
            "usage":{"input_tokens":1,"output_tokens":0}
        }}),
    );
    let stop = match answer {
        Answer::Tool { id, name, input } => {
            event(
                &mut output,
                "content_block_start",
                json!({"type":"content_block_start","index":0,
                "content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}),
            );
            event(
                &mut output,
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,
                "delta":{"type":"input_json_delta","partial_json":input.to_string()}}),
            );
            "tool_use"
        }
        Answer::Text(text) => {
            event(
                &mut output,
                "content_block_start",
                json!({"type":"content_block_start","index":0,
                "content_block":{"type":"text","text":""}}),
            );
            event(
                &mut output,
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,
                "delta":{"type":"text_delta","text":text}}),
            );
            "end_turn"
        }
    };
    event(
        &mut output,
        "content_block_stop",
        json!({"type":"content_block_stop","index":0}),
    );
    event(
        &mut output,
        "message_delta",
        json!({"type":"message_delta",
        "delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":1}}),
    );
    event(&mut output, "message_stop", json!({"type":"message_stop"}));
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        output.len()
    );
    let response = [header.as_bytes(), output.as_bytes()].concat();
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut sent = 0;
    while sent < response.len() {
        stream
            .set_write_timeout(Some(remaining(deadline)?))
            .map_err(|_| fail("cannot set model write timeout"))?;
        let count = stream
            .write(&response[sent..])
            .map_err(|_| fail("model response write failed"))?;
        if count == 0 {
            return Err(fail("model response write returned zero"));
        }
        sent += count;
    }
    Ok(())
}
