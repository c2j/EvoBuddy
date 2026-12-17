//! Real ACP (Agent Client Protocol v1) backend factory (FEAT#55 §9, P1).
//!
//! The kernel may not depend on `crates/plugins/eb-plugin-acp-agent` (it pulls
//! the GTK-side host and tokio), so this is an independent spawn path aligned
//! with that plugin's protocol semantics: JSON-RPC over the child's stdio,
//! `initialize` → (`authenticate`) → `session/new` → `session/prompt`, the
//! `session/update` stream, `session/request_permission` answering, an
//! unacknowledged `session/cancel`, and a silence watchdog that kills the
//! direct child.
//!
//! What this factory refuses to claim:
//! - client `fs/*` and `terminal/*` methods are declared unsupported, so an
//!   agent that calls one gets a JSON-RPC error plus a visible event — never a
//!   silent success;
//! - `session/cancel` has no acknowledgement, so `cancel_confirm` is false;
//! - ACP has no read-only mode, so `workspace_constraint` is NOT claimed: the
//!   kernel refuses read-only directory sharing for this backend instead of
//!   trusting a boundary that cannot be enforced;
//! - session resume is not implemented (`resume_session: false`).
//!
//! What it does stand behind: `structured_events` (typed `session/update`),
//! `permission_approval` (asks become kernel approvals) and `exit_probe` (this
//! side owns the child, so `try_wait` is a real answer).

use crate::agent::{
    AgentCapabilities, AgentFactory, ApprovalReply, WorkerEvent, WorkerEventSink, WorkerHandle,
    WorkerLiveness, WorkerSpec,
};
use crate::approvals::ApprovalScope;
use crate::states::DispatchOutcome;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Ceiling on the assistant text kept for `DispatchOutcome::Succeeded`.
const OUTPUT_CAP: usize = 1_000_000;
/// How many stderr lines are kept for diagnostics.
const STDERR_TAIL: usize = 20;
/// JSON-RPC code for a client method this side does not serve.
const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC code for a request this side could not handle at all.
const INTERNAL_ERROR: i64 = -32603;

/// How to launch and supervise one ACP agent process.
#[derive(Clone, Debug)]
pub struct AcpConfig {
    /// Executable to spawn; no default — the host must name the agent.
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// `authenticate` method id sent after `initialize`, when set.
    pub auth_method: Option<String>,
    /// Ceiling on one handshake request (`initialize`, `authenticate`,
    /// `session/new`). The prompt turn is bounded by the watchdog instead.
    pub request_timeout: Duration,
    /// Silence before the direct child is killed. Paused while a permission
    /// ask is outstanding: then the agent is blocked on us, not silent.
    pub inactivity_timeout: Duration,
    /// How long a `session/request_permission` ask may stay unanswered.
    pub approval_ttl: Duration,
    /// How long the child may outlive its closed stdin before it is killed.
    pub exit_timeout: Duration,
    pub debug: bool,
}

impl AcpConfig {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            auth_method: None,
            request_timeout: Duration::from_secs(120),
            inactivity_timeout: Duration::from_secs(180),
            approval_ttl: Duration::from_secs(300),
            exit_timeout: Duration::from_secs(5),
            debug: false,
        }
    }

    /// `EVOBUDDY_ACP_PROGRAM` plus optional `EVOBUDDY_ACP_ARGS` (JSON array or
    /// whitespace separated), `EVOBUDDY_ACP_AUTH_METHOD`,
    /// `EVOBUDDY_ACP_TIMEOUT_SECS` and `EVOBUDDY_ACP_DEBUG`.
    pub fn from_env() -> Option<Self> {
        let program = std::env::var("EVOBUDDY_ACP_PROGRAM")
            .ok()
            .filter(|value| !value.trim().is_empty())?;
        let mut config = Self::new(program);
        if let Ok(raw) = std::env::var("EVOBUDDY_ACP_ARGS") {
            config.args = parse_args(&raw);
        }
        config.auth_method = std::env::var("EVOBUDDY_ACP_AUTH_METHOD")
            .ok()
            .filter(|value| !value.trim().is_empty());
        if let Some(secs) = std::env::var("EVOBUDDY_ACP_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            config.inactivity_timeout = Duration::from_secs(secs);
        }
        config.debug = std::env::var("EVOBUDDY_ACP_DEBUG").is_ok();
        Some(config)
    }
}

/// JSON array when the raw value parses as one, whitespace split otherwise.
fn parse_args(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        if let Ok(args) = serde_json::from_str::<Vec<String>>(trimmed) {
            return args;
        }
    }
    trimmed.split_whitespace().map(str::to_string).collect()
}

// ---------- transport ----------

type RpcResult = Result<Value, String>;

/// Outbound half plus the pending-request table. Every write goes through the
/// mutex so the cancel path and a permission answer can never interleave a
/// line.
struct Rpc {
    stdin: Mutex<Option<ChildStdin>>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::Sender<RpcResult>>>,
}

impl Rpc {
    fn write(&self, value: &Value) -> Result<(), String> {
        let line = serde_json::to_string(value).map_err(|e| format!("acp: encode failed: {e}"))?;
        let mut guard = self.stdin.lock().unwrap();
        let Some(stdin) = guard.as_mut() else {
            return Err("acp: agent stdin is closed".into());
        };
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("acp: write to agent failed: {e}"))
    }

    fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    fn respond(&self, id: Value, result: Value) -> Result<(), String> {
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    fn respond_error(&self, id: Value, code: i64, message: &str) -> Result<(), String> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }))
    }

    /// `None` waits until the connection closes or the watchdog fires — the
    /// prompt turn has no wall-clock ceiling, only a silence one.
    fn request(&self, method: &str, params: Value, timeout: Option<Duration>) -> RpcResult {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let written = self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }));
        if let Err(error) = written {
            self.pending.lock().unwrap().remove(&id);
            return Err(error);
        }
        let received = match timeout {
            Some(timeout) => rx.recv_timeout(timeout).map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => {
                    format!("acp: {method} timed out after {}s", timeout.as_secs())
                }
                mpsc::RecvTimeoutError::Disconnected => {
                    format!("acp: {method} failed: agent connection closed")
                }
            }),
            None => rx.recv().map_err(|_| {
                format!("acp: {method} failed: agent connection closed")
            }),
        };
        self.pending.lock().unwrap().remove(&id);
        received.and_then(|result| result)
    }

    fn close_stdin(&self) {
        let _ = self.stdin.lock().unwrap().take();
    }

    /// Wake every waiting request — used when the agent is gone or killed.
    fn fail_all(&self, reason: &str) {
        let senders: Vec<mpsc::Sender<RpcResult>> = {
            let mut pending = self.pending.lock().unwrap();
            pending.drain().map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.send(Err(reason.to_string()));
        }
    }
}

/// What the reader thread hands to the dispatcher.
enum Inbound {
    Message(Value),
    /// A line that is not JSON: surfaced, not fatal (agents print banners).
    Invalid(String),
    /// stdout ended or failed — the agent is gone.
    Closed(String),
}

/// Everything the threads and the handle share for one attempt.
struct Shared {
    config: AcpConfig,
    child: Mutex<Child>,
    /// `Some(code)` once the child has been reaped; `code` is `None` when it
    /// died from a signal.
    exit: Mutex<Option<Option<i32>>>,
    rpc: Rpc,
    session_id: Mutex<Option<String>>,
    cancel_requested: AtomicBool,
    outstanding_asks: AtomicUsize,
    output: Mutex<String>,
    output_truncated: AtomicBool,
    stderr_tail: Mutex<Vec<String>>,
    kill_reason: Mutex<Option<String>>,
}

impl Shared {
    /// Cache first, then a real `try_wait` — a second `waitpid` on an already
    /// reaped child would error and read as "unknown", which must never be
    /// reported for a process this side already reaped.
    fn poll_exit(&self) -> WorkerLiveness {
        if let Some(code) = *self.exit.lock().unwrap() {
            return WorkerLiveness::Exited { code };
        }
        let mut child = self.child.lock().unwrap();
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status.code();
                *self.exit.lock().unwrap() = Some(code);
                WorkerLiveness::Exited { code }
            }
            Ok(None) => WorkerLiveness::Running,
            Err(_) => WorkerLiveness::Unknown,
        }
    }

    fn kill_and_wait(&self, reason: &str) -> Option<i32> {
        {
            let mut slot = self.kill_reason.lock().unwrap();
            if slot.is_none() {
                *slot = Some(reason.to_string());
            }
        }
        let mut child = self.child.lock().unwrap();
        if let Some(code) = *self.exit.lock().unwrap() {
            return code;
        }
        let _ = child.kill();
        let code = child.wait().ok().and_then(|status| status.code());
        *self.exit.lock().unwrap() = Some(code);
        code
    }

    /// Wait for exit after stdin closed, killing a child that outstays
    /// `timeout`. Never holds the child lock across a sleep.
    fn reap(&self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.poll_exit() {
                WorkerLiveness::Exited { code } => return code,
                WorkerLiveness::Running => {}
                WorkerLiveness::Unknown => break,
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.kill_and_wait("agent did not exit after its stdin closed")
    }

    fn stderr_context(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap();
        if tail.is_empty() {
            String::new()
        } else {
            format!(" (agent stderr: {})", tail.join(" | "))
        }
    }
}

// ---------- protocol mapping (pure) ----------

/// The kernel-side scope a `session/request_permission` ask becomes. The path
/// is the tool call's own location when the agent reported one; without it the
/// scope stays unconstrained and says so, so the user sees what is unknown.
fn scope_from_permission(params: &Value) -> ApprovalScope {
    let tool = params.get("toolCall").cloned().unwrap_or(Value::Null);
    let kind = tool.get("kind").and_then(Value::as_str).unwrap_or("other");
    let title = tool.get("title").and_then(Value::as_str).unwrap_or("tool call");
    let tool_class = match kind {
        "edit" | "delete" | "move" => "fs.write",
        "execute" => "terminal.exec",
        "read" | "search" => "fs.read",
        "fetch" => "net.fetch",
        _ => "acp.other",
    };
    let path = tool
        .pointer("/locations/0/path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| {
            tool.pointer("/rawInput/path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
        });
    let description = match &path {
        Some(path) => format!("{title} ({kind}) at {}", path.display()),
        None => format!("{title} ({kind}) — the agent reported no path"),
    };
    ApprovalScope { tool_class: tool_class.into(), path_prefix: path, description }
}

/// Permission response for an answer. The narrowest option that expresses the
/// answer wins (`*_once` before `*_always`); when no option expresses it, the
/// outcome is `cancelled` rather than an invented option id.
fn permission_outcome(params: &Value, allow: bool) -> Value {
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let preferred: &[&str] = if allow {
        &["allow_once", "allow_always"]
    } else {
        &["reject_once", "reject_always"]
    };
    for kind in preferred {
        let option = options
            .iter()
            .find(|option| option.get("kind").and_then(Value::as_str) == Some(*kind));
        if let Some(option_id) = option.and_then(|o| o.get("optionId")).and_then(Value::as_str) {
            return json!({
                "outcome": { "outcome": "selected", "optionId": option_id }
            });
        }
    }
    json!({ "outcome": { "outcome": "cancelled" } })
}

/// How a finished turn settles.
enum SessionOutcome {
    Settled(DispatchOutcome),
    /// The agent acknowledged a cancel this side asked for: no result is
    /// reported, the process exit is the proof the kernel acts on.
    Cancelled,
    Failed(String),
}

fn outcome_for_stop_reason(stop: &str, output: String, cancel_requested: bool) -> SessionOutcome {
    match stop {
        "end_turn" => SessionOutcome::Settled(DispatchOutcome::Succeeded { output }),
        "cancelled" if cancel_requested => SessionOutcome::Cancelled,
        "refusal" => SessionOutcome::Failed("acp: the agent refused the turn".into()),
        other => SessionOutcome::Failed(format!("acp: turn ended with stopReason={other}")),
    }
}

fn text_of(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    let items = content.as_array()?;
    let joined: String = items
        .iter()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect();
    (!joined.is_empty()).then_some(joined)
}

fn first_line(value: &str, max: usize) -> String {
    let line = value.lines().next().unwrap_or("");
    if line.chars().count() <= max {
        line.to_string()
    } else {
        let head: String = line.chars().take(max).collect();
        format!("{head}…")
    }
}

fn append_output(shared: &Arc<Shared>, text: &str) {
    let mut output = shared.output.lock().unwrap();
    if output.len() + text.len() > OUTPUT_CAP {
        shared.output_truncated.store(true, Ordering::SeqCst);
        return;
    }
    output.push_str(text);
}

fn emit_update(shared: &Arc<Shared>, sink: &WorkerEventSink, update: &Value) {
    let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
    let event = match kind {
        "agent_message_chunk" => match text_of(update.get("content")) {
            Some(text) => {
                append_output(shared, &text);
                WorkerEvent::Delta(text)
            }
            None => return,
        },
        "agent_thought_chunk" => match text_of(update.get("content")) {
            Some(text) => WorkerEvent::Status(format!("thinking: {}", first_line(&text, 200))),
            None => return,
        },
        "tool_call" | "tool_call_update" => {
            let title = update.get("title").and_then(Value::as_str).unwrap_or("tool call");
            let status = update.get("status").and_then(Value::as_str).unwrap_or("pending");
            WorkerEvent::Status(format!("tool: {title} [{status}]"))
        }
        "plan" => {
            let steps = update
                .get("entries")
                .and_then(Value::as_array)
                .map(|entries| entries.len())
                .unwrap_or(0);
            WorkerEvent::Status(format!("plan: {steps} step(s)"))
        }
        other => WorkerEvent::Status(format!("acp update: {other}")),
    };
    let _ = sink.emit(event);
}

fn handle_notification(shared: &Arc<Shared>, sink: &WorkerEventSink, method: &str, message: &Value) {
    // The vendor notification carries the spec payload shape; the plugin
    // treats it as an update for the same reason — an agent that streams only
    // through it must not look silent.
    if method == "session/update" || method == "_x.ai/session_notification" {
        let update = message.pointer("/params/update").cloned().unwrap_or(Value::Null);
        emit_update(shared, sink, &update);
        return;
    }
    let _ = sink.emit(WorkerEvent::Status(format!("acp: {method}")));
}

fn handle_client_request(
    shared: &Arc<Shared>,
    sink: &WorkerEventSink,
    method: String,
    id: Value,
    params: Value,
) {
    if method != "session/request_permission" {
        // Declared unsupported in `initialize`; a call is a protocol
        // violation this side refuses visibly.
        let _ = sink.emit(WorkerEvent::Status(format!(
            "acp: unsupported client method {method}"
        )));
        let _ = shared
            .rpc
            .respond_error(id, METHOD_NOT_FOUND, &format!("unsupported client method: {method}"));
        return;
    }
    shared.outstanding_asks.fetch_add(1, Ordering::SeqCst);
    let worker = shared.clone();
    let sink = sink.clone();
    let respond_id = id.clone();
    let spawned = std::thread::Builder::new()
        .name("eb-kernel-acp-permission".into())
        .spawn(move || {
            let scope = scope_from_permission(&params);
            let outcome = match worker.sink_ask(&sink, scope) {
                Some(ApprovalReply::Granted) => permission_outcome(&params, true),
                Some(ApprovalReply::Denied) => permission_outcome(&params, false),
                Some(ApprovalReply::Cancelled) | None => {
                    json!({ "outcome": { "outcome": "cancelled" } })
                }
            };
            let _ = worker.rpc.respond(respond_id, outcome);
            worker.outstanding_asks.fetch_sub(1, Ordering::SeqCst);
        });
    if spawned.is_err() {
        shared.outstanding_asks.fetch_sub(1, Ordering::SeqCst);
        let _ = shared
            .rpc
            .respond_error(id, INTERNAL_ERROR, "could not start the permission thread");
    }
}

impl Shared {
    /// `None` when the kernel is gone — the ask cannot be answered at all.
    fn sink_ask(&self, sink: &WorkerEventSink, scope: ApprovalScope) -> Option<ApprovalReply> {
        sink.ask_approval(scope, self.config.approval_ttl).ok()
    }
}

fn route(shared: &Arc<Shared>, sink: &WorkerEventSink, message: Value) {
    let method = message.get("method").and_then(Value::as_str).map(str::to_string);
    let id = message.get("id").cloned();
    match (method, id) {
        (Some(method), Some(id)) => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            handle_client_request(shared, sink, method, id, params);
        }
        (None, Some(id)) => {
            let Some(numeric) = id.as_u64() else { return };
            let sender = shared.rpc.pending.lock().unwrap().remove(&numeric);
            if let Some(sender) = sender {
                let result = match message.get("error") {
                    Some(error) => Err(format!("acp: agent returned an error: {error}")),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = sender.send(result);
            }
        }
        (Some(method), None) => handle_notification(shared, sink, &method, &message),
        (None, None) => {}
    }
}

/// Routes everything the agent says, and enforces the silence watchdog.
fn dispatch_loop(shared: Arc<Shared>, rx: mpsc::Receiver<Inbound>, sink: WorkerEventSink) {
    let mut last_activity = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Inbound::Message(message)) => {
                last_activity = Instant::now();
                route(&shared, &sink, message);
            }
            Ok(Inbound::Invalid(reason)) => {
                last_activity = Instant::now();
                let _ = sink.emit(WorkerEvent::Status(reason));
            }
            Ok(Inbound::Closed(reason)) => {
                let reason = format!("{reason}{}", shared.stderr_context());
                shared.rpc.fail_all(&reason);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if shared.outstanding_asks.load(Ordering::SeqCst) > 0 {
                    last_activity = Instant::now();
                    continue;
                }
                if last_activity.elapsed() >= shared.config.inactivity_timeout {
                    let reason = format!(
                        "acp: no agent output for {}s",
                        shared.config.inactivity_timeout.as_secs()
                    );
                    shared.kill_and_wait(&reason);
                    shared.rpc.fail_all(&reason);
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                shared.rpc.fail_all("acp: agent connection closed");
                break;
            }
        }
    }
}

fn spawn_reader(stdout: ChildStdout) -> mpsc::Receiver<Inbound> {
    let (tx, rx) = mpsc::channel();
    let fallback = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("eb-kernel-acp-read".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Inbound::Closed("acp: agent closed stdout".into()));
                        return;
                    }
                    Ok(_) => {
                        let line = line.trim();
                        if line.is_empty() {
                            continue;
                        }
                        let inbound = match serde_json::from_str::<Value>(line) {
                            Ok(value) => Inbound::Message(value),
                            Err(error) => Inbound::Invalid(format!(
                                "acp: invalid JSON on agent stdout: {error}"
                            )),
                        };
                        if tx.send(inbound).is_err() {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = tx.send(Inbound::Closed(format!("acp: read failed: {error}")));
                        return;
                    }
                }
            }
        });
    if let Err(error) = spawned {
        // Nothing will ever wake the dispatcher; say so through the channel.
        let _ = fallback.send(Inbound::Closed(format!("acp: reader thread failed: {error}")));
    }
    rx
}

fn spawn_stderr_drain(shared: Arc<Shared>, stderr: std::process::ChildStderr) {
    let debug = shared.config.debug;
    let spawned = std::thread::Builder::new()
        .name("eb-kernel-acp-stderr".into())
        .spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if debug {
                    eprintln!("acp: {line}");
                }
                let mut tail = shared.stderr_tail.lock().unwrap();
                tail.push(first_line(&line, 200));
                if tail.len() > STDERR_TAIL {
                    tail.remove(0);
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("acp: stderr drain thread failed: {error}");
    }
}

// ---------- session ----------

fn handshake_and_prompt(shared: &Arc<Shared>, spec: &WorkerSpec, sink: &WorkerEventSink) -> SessionOutcome {
    let timeout = Some(shared.config.request_timeout);
    let initialize = json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false
        },
        "clientInfo": {
            "name": "evobuddy-kernel",
            "title": "EvoBuddy kernel",
            "version": env!("CARGO_PKG_VERSION")
        }
    });
    let response = match shared.rpc.request("initialize", initialize, timeout) {
        Ok(response) => response,
        Err(error) => return SessionOutcome::Failed(error),
    };
    let version = response.get("protocolVersion").and_then(Value::as_u64);
    if version != Some(1) {
        return SessionOutcome::Failed(format!(
            "acp: agent speaks protocol version {version:?}, this side needs v1"
        ));
    }
    if let Some(name) = response.pointer("/agentInfo/name").and_then(Value::as_str) {
        let _ = sink.emit(WorkerEvent::Status(format!("acp: agent {name}")));
    }
    if let Some(method) = shared.config.auth_method.clone() {
        if let Err(error) = shared.rpc.request("authenticate", json!({ "methodId": method }), timeout) {
            return SessionOutcome::Failed(error);
        }
    }
    if shared.cancel_requested.load(Ordering::SeqCst) {
        return SessionOutcome::Cancelled;
    }

    let cwd = spec.workdir.to_string_lossy().to_string();
    let session = match shared.rpc.request(
        "session/new",
        json!({ "cwd": cwd, "mcpServers": [] }),
        timeout,
    ) {
        Ok(session) => session,
        Err(error) => return SessionOutcome::Failed(error),
    };
    let Some(session_id) = session.get("sessionId").and_then(Value::as_str).map(str::to_string)
    else {
        return SessionOutcome::Failed("acp: session/new returned no sessionId".into());
    };
    *shared.session_id.lock().unwrap() = Some(session_id.clone());
    if shared.cancel_requested.load(Ordering::SeqCst) {
        // A cancel that arrived before the session existed had nothing to
        // notify; now it does.
        let _ = shared.rpc.notify("session/cancel", json!({ "sessionId": session_id }));
    }
    let _ = sink.emit(WorkerEvent::Status("acp: session ready".into()));

    let prompt = match shared.rpc.request(
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": spec.prompt }]
        }),
        None,
    ) {
        Ok(response) => response,
        Err(error) => return SessionOutcome::Failed(error),
    };
    let stop = prompt.get("stopReason").and_then(Value::as_str).unwrap_or("");
    let mut output = shared.output.lock().unwrap().clone();
    if shared.output_truncated.load(Ordering::SeqCst) {
        output.push_str("\n[output truncated]");
    }
    outcome_for_stop_reason(stop, output, shared.cancel_requested.load(Ordering::SeqCst))
}

/// One attempt owns exactly one process: whatever happened, it is closed,
/// reaped and reported before the sink is dropped.
fn run_session(shared: Arc<Shared>, spec: WorkerSpec, sink: WorkerEventSink) {
    let _ = sink.emit(WorkerEvent::Status(format!(
        "acp: launching {}",
        shared.config.program
    )));
    if spec.read_only {
        let _ = sink.emit(WorkerEvent::Status(
            "acp: read_only is advisory — the protocol has no read-only mode".into(),
        ));
    }
    let outcome = handshake_and_prompt(&shared, &spec, &sink);
    match outcome {
        SessionOutcome::Settled(outcome) => {
            let _ = sink.emit(WorkerEvent::Result { outcome });
        }
        SessionOutcome::Failed(reason) => {
            let reason = format!("{reason}{}", shared.stderr_context());
            let _ = sink.emit(WorkerEvent::Result {
                outcome: DispatchOutcome::Failed { reason },
            });
        }
        // A cancel this side asked for reports no result: the exit below is
        // the proof the kernel acts on.
        SessionOutcome::Cancelled => {}
    }
    shared.rpc.close_stdin();
    let code = shared.reap(shared.config.exit_timeout);
    if let Some(reason) = shared.kill_reason.lock().unwrap().clone() {
        let _ = sink.emit(WorkerEvent::Status(format!("acp: {reason}")));
    }
    let _ = sink.emit(WorkerEvent::Exited { code });
}

// ---------- handle + factory ----------

struct AcpHandle {
    shared: Arc<Shared>,
}

impl WorkerHandle for AcpHandle {
    fn cancel(&self) {
        if self.shared.cancel_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        let session = self.shared.session_id.lock().unwrap().clone();
        if let Some(session_id) = session {
            // A notification with no acknowledgement: the kernel's cancel
            // grace, not this call, decides whether the cancel was confirmed.
            let _ = self
                .shared
                .rpc
                .notify("session/cancel", json!({ "sessionId": session_id }));
        }
    }

    fn poll_exit(&self) -> WorkerLiveness {
        self.shared.poll_exit()
    }
}

impl Drop for AcpHandle {
    fn drop(&mut self) {
        if !matches!(self.shared.poll_exit(), WorkerLiveness::Exited { .. }) {
            self.shared.kill_and_wait("worker handle dropped");
        }
    }
}

/// Factory that really spawns an ACP agent per attempt.
pub struct AcpFactory {
    config: AcpConfig,
}

impl AcpFactory {
    pub fn new(config: AcpConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &AcpConfig {
        &self.config
    }
}

impl AgentFactory for AcpFactory {
    fn id(&self) -> &str {
        "acp"
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            resume_session: false,
            structured_events: true,
            // Deliberately NOT claimed: read-only sharing would be admitted on
            // a boundary this protocol cannot enforce.
            workspace_constraint: false,
            permission_approval: true,
            cancel_confirm: false,
            // This side owns the child, so `try_wait` is a real answer.
            exit_probe: true,
            // No backend-declared ceiling; the kernel does not enforce one.
            max_concurrent: None,
            notes: vec![
                "cwd is passed to session/new and used as the process cwd — a request, not a sandbox: the agent may write outside it".into(),
                "read_only is advisory: ACP has no read-only mode, so read-only directory sharing is refused for this backend".into(),
                "session/cancel is a notification with no acknowledgement; an unconfirmed cancel surfaces as review".into(),
                "client fs/* and terminal/* methods are declared unsupported; an agent that calls one gets a JSON-RPC error".into(),
                format!(
                    "a silent agent is killed after {}s (the watchdog pauses while a permission ask is open)",
                    self.config.inactivity_timeout.as_secs()
                ),
                "no session resume: each attempt starts a fresh session in a fresh process".into(),
                "orphan reaping after an owner crash is not implemented (pid hints are not trusted)".into(),
            ],
        }
    }

    fn spawn(&self, spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String> {
        if self.config.program.trim().is_empty() {
            return Err("acp: no agent program configured".into());
        }
        let mut command = Command::new(&self.config.program);
        command
            .args(&self.config.args)
            .envs(self.config.env.iter().map(|(key, value)| (key, value)))
            .current_dir(&spec.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("acp: could not launch '{}': {error}", self.config.program))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("acp: agent pipes were not created".into());
        };

        let shared = Arc::new(Shared {
            config: self.config.clone(),
            child: Mutex::new(child),
            exit: Mutex::new(None),
            rpc: Rpc {
                stdin: Mutex::new(Some(stdin)),
                next_id: AtomicU64::new(0),
                pending: Mutex::new(HashMap::new()),
            },
            session_id: Mutex::new(None),
            cancel_requested: AtomicBool::new(false),
            outstanding_asks: AtomicUsize::new(0),
            output: Mutex::new(String::new()),
            output_truncated: AtomicBool::new(false),
            stderr_tail: Mutex::new(Vec::new()),
            kill_reason: Mutex::new(None),
        });

        if let Some(stderr) = stderr {
            spawn_stderr_drain(shared.clone(), stderr);
        }
        let rx = spawn_reader(stdout);
        {
            let dispatcher_shared = shared.clone();
            let sink = sink.clone();
            let started = std::thread::Builder::new()
                .name("eb-kernel-acp-dispatch".into())
                .spawn(move || dispatch_loop(dispatcher_shared, rx, sink));
            if let Err(error) = started {
                // `Err` from spawn means "no worker exists" to the kernel, so
                // the child must not survive this return.
                shared.kill_and_wait("acp: dispatcher thread could not start");
                return Err(format!("acp: could not start the dispatcher: {error}"));
            }
        }
        let thread_name = format!("eb-kernel-acp-session-{}", spec.dispatch_id);
        let session_shared = shared.clone();
        let started = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || run_session(session_shared, spec, sink));
        if let Err(error) = started {
            shared.kill_and_wait("acp: session thread could not start");
            return Err(format!("acp: could not start the session thread: {error}"));
        }

        Ok(Box::new(AcpHandle { shared }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Value {
        json!({
            "options": [
                { "optionId": "allow-always", "name": "Always", "kind": "allow_always" },
                { "optionId": "allow-once", "name": "Once", "kind": "allow_once" },
                { "optionId": "reject-once", "name": "No", "kind": "reject_once" }
            ]
        })
    }

    #[test]
    fn an_allow_answer_picks_the_narrowest_option() {
        assert_eq!(
            permission_outcome(&options(), true),
            json!({ "outcome": { "outcome": "selected", "optionId": "allow-once" } })
        );
    }

    #[test]
    fn a_deny_answer_picks_a_reject_option() {
        assert_eq!(
            permission_outcome(&options(), false),
            json!({ "outcome": { "outcome": "selected", "optionId": "reject-once" } })
        );
    }

    #[test]
    fn an_answer_no_option_expresses_becomes_cancelled() {
        let params = json!({ "options": [{ "optionId": "x", "kind": "other" }] });
        assert_eq!(
            permission_outcome(&params, true),
            json!({ "outcome": { "outcome": "cancelled" } })
        );
    }

    #[test]
    fn a_permission_ask_becomes_a_scope_the_kernel_can_bound() {
        let scope = scope_from_permission(&json!({
            "toolCall": {
                "title": "Write file",
                "kind": "edit",
                "locations": [{ "path": "/w/a.txt" }]
            }
        }));
        assert_eq!(scope.tool_class, "fs.write");
        assert_eq!(scope.path_prefix, Some(PathBuf::from("/w/a.txt")));
        assert!(scope.description.contains("Write file"));
    }

    #[test]
    fn an_ask_without_a_path_says_so_instead_of_guessing_one() {
        let scope = scope_from_permission(&json!({
            "toolCall": { "title": "Run tests", "kind": "execute" }
        }));
        assert_eq!(scope.tool_class, "terminal.exec");
        assert_eq!(scope.path_prefix, None);
        assert!(scope.description.contains("no path"));
    }

    #[test]
    fn stop_reasons_settle_honestly() {
        assert!(matches!(
            outcome_for_stop_reason("end_turn", "hi".into(), false),
            SessionOutcome::Settled(DispatchOutcome::Succeeded { .. })
        ));
        assert!(matches!(
            outcome_for_stop_reason("refusal", String::new(), false),
            SessionOutcome::Failed(_)
        ));
        assert!(matches!(
            outcome_for_stop_reason("max_tokens", String::new(), false),
            SessionOutcome::Failed(_)
        ));
        // A cancel this side asked for reports no result: the exit is the proof.
        assert!(matches!(
            outcome_for_stop_reason("cancelled", String::new(), true),
            SessionOutcome::Cancelled
        ));
        // An agent that cancels on its own is not a kernel cancel.
        assert!(matches!(
            outcome_for_stop_reason("cancelled", String::new(), false),
            SessionOutcome::Failed(_)
        ));
    }

    #[test]
    fn args_parse_from_json_or_whitespace() {
        assert_eq!(parse_args("[\"--a\", \"b c\"]"), vec!["--a", "b c"]);
        assert_eq!(parse_args("  --a   b  "), vec!["--a", "b"]);
        assert!(parse_args("").is_empty());
    }

    #[test]
    fn capabilities_do_not_claim_what_is_not_served() {
        let caps = AcpFactory::new(AcpConfig::new("agent")).capabilities();
        assert!(caps.structured_events);
        assert!(caps.permission_approval);
        assert!(caps.exit_probe);
        assert!(!caps.resume_session);
        assert!(!caps.cancel_confirm);
        assert!(!caps.workspace_constraint);
        assert_eq!(caps.max_concurrent, None);
        assert!(caps.notes.iter().any(|note| note.contains("not a sandbox")));
    }

    #[test]
    fn a_factory_without_a_program_refuses_to_spawn() {
        let factory = AcpFactory::new(AcpConfig::new("  "));
        let (sink, _rx) = WorkerEventSink::channel(1);
        let spec = WorkerSpec {
            worker_id: crate::id::WorkerId::new(),
            dispatch_id: crate::id::DispatchId::new(),
            prompt: "hi".into(),
            workdir: std::env::temp_dir(),
            read_only: false,
            auth: crate::agent::AuthContext::default(),
            meta: Value::Null,
        };
        assert!(factory.spawn(spec, sink).is_err());
    }
}
