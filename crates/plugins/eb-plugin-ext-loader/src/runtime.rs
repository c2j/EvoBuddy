//! The stdio NDJSON JSON-RPC 2.0 channel to one external plugin process.
//!
//! One reader thread owns the child's stdout and dispatches every frame:
//! responses go to a pending map keyed by request id (concurrent RPCs never
//! serialize), `event.emit` notifications go to the host's event sink, and
//! `host.action` frames go to the host-action handler. One writer thread owns
//! the child's stdin; callers only ever queue into a bounded channel with a
//! send deadline, so a plugin that stops reading its stdin is refused rather
//! than holding the transport lock — and therefore `shutdown` — forever.
//! Payloads above [`spool::INLINE_LIMIT`] cross as [`spool`] file references,
//! so a frame never has to approach [`MAX_FRAME`].

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use eb_api::process::{ProcessSupervisor, SidecarSpec};
use serde_json::{json, Value};

use crate::manifest::Discovered;
use crate::spool;

/// One NDJSON frame may not exceed this; larger payloads must go through a
/// file reference, not the pipe (a blocked writer stalls the reader thread).
pub const MAX_FRAME: usize = 8 * 1024 * 1024;
/// How long `invoke` waits for a `Ready` plugin that is still starting.
pub const READY_WAIT: Duration = Duration::from_secs(5);
/// `system.init` handshake budget.
pub const INIT_TIMEOUT: Duration = Duration::from_secs(15);
/// Per-RPC response budget.
pub const RPC_TIMEOUT: Duration = Duration::from_secs(60);
/// `system.shutdown` courtesy window before the process group is killed.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Host→plugin frames queue through the writer thread. Shallow on purpose:
/// `WRITE_QUEUE * MAX_FRAME` is the worst-case bytes parked in the host, and a
/// plugin that cannot drain its stdin should be refused, not buffered forever.
const WRITE_QUEUE: usize = 8;
/// How long a caller may wait for a queue slot. Kept well below
/// [`SHUTDOWN_TIMEOUT`] so a backed-up plugin still gets its courtesy window
/// and the kill that follows it.
const WRITE_DEADLINE: Duration = Duration::from_millis(500);
/// How often a running plugin's *process* is checked, apart from its pipes.
/// `read_loop` already reports an exit as soon as stdout closes; this covers the
/// one case it cannot see — a plugin that leaves stdout open in a child of its
/// own, which otherwise holds `Ready` over a dead process forever. Half a second
/// is far below what a user notices and costs one wakeup per running plugin.
const LIVENESS_POLL: Duration = Duration::from_millis(500);

/// Protocol version this host speaks. Negotiated in `system.init`.
pub const PROTOCOL_VERSION: u64 = 1;

/// What the host can do, announced in `system.init` and gated by the
/// handshake result. Only capabilities that actually change behaviour are
/// listed: `file.ref` and `host.action` are enforced in this runtime, and
/// `rpc.invoke` / `event.emit` are the two methods a plugin implements.
/// `host.invoke` is not negotiated here: its authorization is the six-step
/// gate in [`crate::host_invoke`]. The page's SSE channel is host-side and
/// unconditional (§3), so it is not here.
pub const HOST_CAPABILITIES: &[&str] = &["rpc.invoke", "event.emit", "host.action", "file.ref"];

/// What stays available when the plugin speaks another protocol version: the
/// two plugin-facing methods every version has always had. `system.init` and
/// `system.shutdown` are host courtesy, never negotiated.
pub const BASELINE_CAPABILITIES: &[&str] = &["rpc.invoke", "event.emit"];

#[derive(Clone, Debug)]
pub enum Phase {
    Stopped,
    Starting,
    Ready,
    /// Alive but speaking a different protocol version: only
    /// [`BASELINE_CAPABILITIES`] are in effect. The string is shown to the user.
    Degraded(String),
    /// Process gone or protocol broken; the string is shown to the user.
    Dead(String),
}

/// The handshake result: what version the plugin actually speaks and which of
/// the host's capabilities both sides support.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Negotiation {
    pub protocol: u64,
    pub capabilities: Vec<String>,
}

impl Negotiation {
    pub fn has(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }
}

/// A plugin's `system.init` answer, turned into a capability decision.
enum Outcome {
    /// Same protocol version: full intersection.
    Ready(Negotiation),
    /// Other protocol version: keep the baseline and tell the user why. The
    /// negotiation carries the plugin's own version, so the host can show both.
    Degraded(Negotiation),
}

/// Interpret a `system.init` result. Never a hard failure: an unknown protocol
/// version degrades to the baseline instead of killing the plugin, so the page
/// keeps working and the reason stays visible.
fn negotiate(init: &Value) -> Outcome {
    let plugin_protocol = init
        .get("supported_protocol")
        .and_then(Value::as_u64)
        .unwrap_or(PROTOCOL_VERSION);
    let declared: Option<Vec<String>> = init.get("capabilities").and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    });
    if plugin_protocol != PROTOCOL_VERSION {
        return Outcome::Degraded(Negotiation {
            protocol: plugin_protocol,
            capabilities: intersect(declared, BASELINE_CAPABILITIES),
        });
    }
    Outcome::Ready(Negotiation {
        protocol: plugin_protocol,
        capabilities: intersect(declared, HOST_CAPABILITIES),
    })
}

/// Keep the host's declaration order, drop anything the plugin did not claim
/// (and anything unknown). No `capabilities` member means a plugin older than
/// capability negotiation: assume the full host set.
fn intersect(declared: Option<Vec<String>>, allowed: &[&str]) -> Vec<String> {
    let Some(declared) = declared else {
        return allowed.iter().map(|c| c.to_string()).collect();
    };
    allowed
        .iter()
        .filter(|capability| declared.iter().any(|declared| declared == *capability))
        .map(|capability| capability.to_string())
        .collect()
}

/// The user-visible explanation of a downgrade, shown by the status badge and
/// carried in the `plugin.degraded` event.
fn degrade_reason(negotiated: &Negotiation) -> String {
    let capabilities = if negotiated.capabilities.is_empty() {
        "无".to_string()
    } else {
        negotiated.capabilities.join(" / ")
    };
    format!(
        "插件声明协议 {}，宿主只懂 {PROTOCOL_VERSION}；已降级为基线能力（{capabilities}），file.ref 与 host.action 停用",
        negotiated.protocol
    )
}

/// A plugin `host.action` frame, validated against the announced type set.
/// `Err` carries the reason the event sink is told about.
enum HostAction {
    DraftChatPrompt(String),
    OpenEbAction(String),
}

fn parse_host_action(params: &Value) -> Result<HostAction, String> {
    let kind = params.get("type").and_then(Value::as_str).unwrap_or("");
    if !crate::HOST_ACTION_TYPES.contains(&kind) {
        return Err(format!(
            "未知的 host.action type '{kind}'，宿主只认 {}",
            crate::HOST_ACTION_TYPES.join(" / ")
        ));
    }
    if kind == "draft_chat_prompt" {
        let prompt = params
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|prompt| !prompt.is_empty())
            .ok_or("draft_chat_prompt 缺少非空的 prompt 字符串")?;
        return Ok(HostAction::DraftChatPrompt(prompt.to_string()));
    }
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .filter(|uri| !uri.is_empty())
        .ok_or("open_eb_action 缺少非空的 uri 字符串")?;
    // The grammar itself is the shell's job (`parse_eb_action_uri`); the host
    // only refuses anything that is not an `eb-action:` URI here.
    if !uri.starts_with("eb-action:") {
        return Err(format!("open_eb_action 的 uri 必须以 eb-action: 开头，收到 '{uri}'"));
    }
    Ok(HostAction::OpenEbAction(uri.to_string()))
}

/// One decision from the reader's next pass over the plugin's stdout.
#[derive(Debug)]
enum Frame {
    /// Frame bytes, newline excluded. A short final frame that ends at EOF is
    /// complete too; the JSON step decides whether it is usable.
    Complete(Vec<u8>),
    /// stdout is finished.
    Eof,
    /// The plugin wrote more than the frame limit without a newline.
    TooLarge,
}

/// Reads one NDJSON line, bounding the *read* and not merely the check after
/// it. `take(limit + 1)` means an unterminated stream costs the host at most
/// `limit + 1` bytes: a plugin that writes a gigabyte with no newline used to
/// grow the buffer until the host was killed, because `read_until` only returns
/// once a newline arrives. The newline separates frames rather than counting as
/// payload, so a frame of exactly `limit` bytes is legal — the extra byte is
/// what distinguishes a full frame from an over-long one.
fn next_frame<R: Read>(reader: &mut BufReader<R>, limit: usize) -> Frame {
    let mut buf = Vec::new();
    let read = {
        let mut limited = reader.take(limit as u64 + 1);
        let read = limited.read_until(b'\n', &mut buf).unwrap_or(0);
        // Drop the `Take` before returning so the borrow of `reader` ends.
        drop(limited);
        read
    };
    if read == 0 {
        return Frame::Eof;
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        return if buf.len() > limit {
            Frame::TooLarge
        } else {
            Frame::Complete(buf)
        };
    }
    if buf.len() > limit {
        Frame::TooLarge
    } else {
        Frame::Complete(buf)
    }
}

pub struct PluginRuntime {
    pub discovered: Discovered,
    supervisor: Arc<dyn ProcessSupervisor>,
    phase: Mutex<Phase>,
    changed: Condvar,
    /// Present exactly while a child process is alive.
    transport: Mutex<Option<Transport>>,
    pending: Mutex<HashMap<u64, Sender<Result<Value, RpcFailure>>>>,
    next_id: AtomicU64,
    /// The plugin's private directories: what `system.init` announces and the
    /// one directory a file reference may point into.
    paths: RuntimePaths,
    /// The handshake result, present once `system.init` has been answered.
    negotiated: Mutex<Option<Negotiation>>,
    /// Self-handle for the reader/start threads, which must own an `Arc`.
    weak: Weak<PluginRuntime>,
}

/// The live half of a plugin channel. The child's stdin itself lives on the
/// writer thread, so this holds only its queue and the pid to kill: taking the
/// transport lock can never wait on a pipe.
struct Transport {
    writer: SyncSender<Vec<u8>>,
    managed: eb_api::process::ManagedPid,
}

#[derive(Clone, Debug)]
pub struct RpcFailure {
    pub code: i64,
    pub message: String,
}

impl PluginRuntime {
    pub fn new(discovered: Discovered, supervisor: Arc<dyn ProcessSupervisor>) -> Arc<Self> {
        let paths = RuntimePaths::for_plugin(&discovered.manifest.id);
        Self::with_paths(discovered, supervisor, paths)
    }

    pub(crate) fn with_paths(
        discovered: Discovered,
        supervisor: Arc<dyn ProcessSupervisor>,
        paths: RuntimePaths,
    ) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            discovered,
            supervisor,
            phase: Mutex::new(Phase::Stopped),
            changed: Condvar::new(),
            transport: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            paths,
            negotiated: Mutex::new(None),
            weak: weak.clone(),
        })
    }

    /// The capability set agreed at handshake, empty before `system.init`.
    pub fn capabilities(&self) -> Vec<String> {
        self.negotiated
            .lock()
            .unwrap()
            .as_ref()
            .map(|negotiation| negotiation.capabilities.clone())
            .unwrap_or_default()
    }

    fn capability_on(&self, capability: &str) -> bool {
        self.negotiated
            .lock()
            .unwrap()
            .as_ref()
            .map(|negotiation| negotiation.has(capability))
            .unwrap_or(false)
    }

    pub fn phase(&self) -> Phase {
        self.phase.lock().unwrap().clone()
    }

    fn set_phase(&self, phase: Phase) {
        *self.phase.lock().unwrap() = phase;
        self.changed.notify_all();
    }

    /// Ends a start, and only a start: the phase moves out of `Starting` exactly
    /// once. A stop or a crash that landed while the handshake was in flight
    /// owns the state, so the start thread reports `false` and must not publish
    /// `Ready` (no transport behind it) or a `Dead` reason that blocks every
    /// later restart.
    fn finish_start(&self, next: Phase) -> bool {
        let mut phase = self.phase.lock().unwrap();
        if !matches!(*phase, Phase::Starting) {
            return false;
        }
        *phase = next;
        drop(phase);
        self.changed.notify_all();
        true
    }

    /// `Ready` with no live process is the residue the pre-CAS start path left
    /// behind, and it is permanent: every call fails "plugin is not running"
    /// while nothing considers the plugin stopped. Both lock orderings here are
    /// `phase` then `transport`, matching nowhere else a nested pair.
    fn reclaim_wedged_ready(&self) -> bool {
        let mut phase = self.phase.lock().unwrap();
        if !matches!(*phase, Phase::Ready | Phase::Degraded(_)) {
            return false;
        }
        if self.transport.lock().unwrap().is_some() {
            return false;
        }
        *phase = Phase::Stopped;
        drop(phase);
        self.changed.notify_all();
        true
    }

    /// Non-blocking spawn+handshake on a helper thread; the first `invoke`
    /// or SSE connect waits for the result.
    pub fn warm(self: &Arc<Self>) {
        let runtime = Arc::clone(self);
        std::thread::Builder::new()
            .name(format!("evobuddy-plugin-{}", self.discovered.manifest.id))
            .spawn(move || {
                let _ = runtime.ensure_started();
            })
            .expect("spawn plugin warm thread");
    }

    /// Bring the plugin to `Ready` (or `Degraded`), waiting up to
    /// `READY_WAIT` when another thread is already starting it. `Err` carries
    /// the dead reason.
    pub fn ensure_started(&self) -> Result<(), String> {
        let deadline = Instant::now() + READY_WAIT;
        loop {
            let phase = self.phase();
            match phase {
                Phase::Ready | Phase::Degraded(_) => {
                    if !self.reclaim_wedged_ready() {
                        return Ok(());
                    }
                    // Bookkeeping said running, the transport says otherwise:
                    // fall through so this pass restarts the plugin.
                }
                Phase::Dead(reason) => return Err(reason),
                Phase::Stopped => {
                    if self.begin_start().is_err() {
                        // Another thread won the Stopped -> Starting race.
                    }
                }
                Phase::Starting => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("plugin is still starting".to_string());
            }
            let guard = self.phase.lock().unwrap();
            let (guard, _) = self
                .changed
                .wait_timeout(guard, remaining.min(Duration::from_millis(100)))
                .unwrap();
            drop(guard);
        }
    }

    /// Stopped -> Starting, exactly once. Returns Err when someone else is
    /// already starting.
    fn begin_start(&self) -> Result<(), String> {
        let mut phase = self.phase.lock().unwrap();
        if !matches!(*phase, Phase::Stopped) {
            return Err("not stopped".to_string());
        }
        *phase = Phase::Starting;
        drop(phase);
        self.changed.notify_all();
        let runtime = self.this();
        std::thread::Builder::new()
            .name(format!("evobuddy-plugin-start-{}", self.discovered.manifest.id))
            .spawn(move || runtime.do_start())
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Weak-free self handle: runtimes are always held in the registry's
    /// Arc, so an upgrade inside a spawned thread is safe to expect.
    fn this(&self) -> Arc<Self> {
        // SAFETY-FREE hack avoided: callers hold Arc<PluginRuntime>; we store
        // a Weak at construction instead.
        self.weak.upgrade().expect("plugin runtime dropped")
    }

    fn do_start(&self) {
        let result = self.start_inner();
        match result {
            Ok(None) => {
                if !self.finish_start(Phase::Ready) {
                    // Stopped mid-start: this child belongs to nobody.
                    self.kill_transport();
                }
            }
            Ok(Some(negotiated)) => {
                let reason = degrade_reason(&negotiated);
                if self.finish_start(Phase::Degraded(reason.clone())) {
                    crate::emit_event(
                        &self.discovered.manifest.id,
                        "plugin.degraded",
                        json!({
                            "reason": reason,
                            "host_protocol": PROTOCOL_VERSION,
                            "plugin_protocol": negotiated.protocol,
                            "capabilities": negotiated.capabilities,
                        }),
                    );
                } else {
                    self.kill_transport();
                }
            }
            Err(reason) => {
                // A failed handshake can leave a live child behind, so the kill
                // happens whether or not this start still owns the phase.
                self.kill_transport();
                // Only a start that is still authoritative may report a crash:
                // a plugin the user stopped on purpose is not a crash, and a
                // `Dead` reason also blocks every later `ensure_started`.
                if self.finish_start(Phase::Dead(reason.clone())) {
                    crate::emit_event(&self.discovered.manifest.id, "plugin.crashed", json!({ "reason": reason }));
                }
            }
        }
    }

    /// `Ok(None)` for a full handshake, `Ok(Some)` with the downgrade decision
    /// when the plugin speaks another protocol version.
    fn start_inner(&self) -> Result<Option<Negotiation>, String> {
        let backend = self
            .discovered
            .manifest
            .backend
            .clone()
            .ok_or("plugin declares no backend")?;
        std::fs::create_dir_all(&self.paths.data_dir)
            .map_err(|e| format!("cannot create data dir {}: {e}", self.paths.data_dir.display()))?;
        spool::ensure(&self.paths.spool_dir)?;
        // Anything a previous session never claimed is collected here; a
        // file still in flight is younger than the TTL by construction.
        spool::sweep(&self.paths.spool_dir, spool::SPOOL_TTL);
        let child = self.supervisor.spawn_channel(
            &self.discovered.manifest.id,
            SidecarSpec {
                name: format!("plugin-{}", self.discovered.manifest.id),
                program: backend.command.clone(),
                args: backend.args.clone(),
                env: Vec::new(),
                // The manifest's `backend.command` is plugin-root relative, so
                // the child must run there too rather than in the host's cwd.
                cwd: Some(self.discovered.root.clone()),
                kill_on_host_exit: true,
            },
        )?;
        let stdin = child.stdin.ok_or("plugin stdin was not piped")?;
        let stdout = child.stdout.ok_or("plugin stdout was not piped")?;
        self.attach_transport(stdin, child.pid);
        self.spawn_reader(stdout);
        let init = self
            .request(
                "system.init",
                json!({
                    "data_dir": self.paths.data_dir,
                    "spool_dir": self.paths.spool_dir,
                    "inline_limit": spool::INLINE_LIMIT,
                    "host_version": env!("CARGO_PKG_VERSION"),
                    "protocol_version": PROTOCOL_VERSION,
                    "capabilities": HOST_CAPABILITIES,
                }),
                INIT_TIMEOUT,
            )
            .map_err(|failure| failure.message)?;
        match negotiate(&init) {
            Outcome::Ready(negotiated) => {
                *self.negotiated.lock().unwrap() = Some(negotiated);
                Ok(None)
            }
            // Not a failure: the plugin keeps its baseline so the page still
            // works, and the reason reaches the status badge and the event bus.
            Outcome::Degraded(negotiated) => {
                *self.negotiated.lock().unwrap() = Some(negotiated.clone());
                Ok(Some(negotiated))
            }
        }
    }

    /// Publishes the child's stdin as a queue served by one thread. The writer
    /// thread owns the pipe: a blocked `write_all` sits on its own stack, so
    /// every other transport operation stays reachable, kill included.
    fn attach_transport(&self, stdin: ChildStdin, managed: eb_api::process::ManagedPid) {
        let (writer, queue) = mpsc::sync_channel::<Vec<u8>>(WRITE_QUEUE);
        let runtime = self.this();
        let name = self.discovered.manifest.id.clone();
        std::thread::Builder::new()
            .name(format!("evobuddy-plugin-write-{name}"))
            .spawn(move || runtime.write_loop(stdin, queue))
            .expect("spawn plugin writer");
        *self.transport.lock().unwrap() = Some(Transport { writer, managed });
        self.spawn_liveness_poller(managed);
    }

    /// Watches the process rather than the pipes. A plugin that forks something
    /// inheriting its stdout keeps `read_loop` blocked on a read that never
    /// returns EOF, so the phase would stay `Ready` with no process behind it and
    /// every later call would wait out the RPC timeout. `die` ignores a phase that
    /// is already `Stopped`/`Dead`, so an ordinary shutdown just ends this thread.
    ///
    /// KNOWN RACE, kept as a note rather than a fix (review 留档): the identity
    /// guard and the death verdict are separate lock acquisitions. A pass can read
    /// `transport_holds(managed)` as true, then lose the transport to a stop, then
    /// still reach `die()` — and `die()` cannot filter that out on the phase,
    /// because after a stop the phase is `Stopped` (it does nothing, which is the
    /// lucky case) or, if a start won, `Starting`/`Ready` again, which it acts on.
    /// What saves the child today is object identity, not this loop: a hot
    /// replacement builds a *new* `PluginRuntime` and retires the old one
    /// (`Registry::sync`), so the stale verdict lands on an object that owns no
    /// live transport, at worst emitting a `plugin.crashed` event for a plugin the
    /// user replaced. If this runtime were ever restarted in place — `shutdown()`
    /// then `warm()` on the same `Arc`, which nothing in this file prevents — the
    /// same sliver tears down the new session instead. Closing it means carrying
    /// `managed` into `die()` and re-checking `transport_holds` under the phase
    /// lock, and deciding what a poller that loses should report.
    fn spawn_liveness_poller(&self, managed: eb_api::process::ManagedPid) {
        let runtime = self.this();
        std::thread::Builder::new()
            .name(format!("evobuddy-plugin-reap-{}", self.discovered.manifest.id))
            .spawn(move || loop {
                std::thread::sleep(LIVENESS_POLL);
                // A stop or a hot replacement took the transport, so this pass is
                // the last one worth running. The replacement being a *different*
                // runtime is what keeps a stale verdict off a healthy child; see
                // the KNOWN RACE note on `spawn_liveness_poller`.
                if !runtime.transport_holds(managed) {
                    return;
                }
                match runtime.supervisor.poll_managed(managed) {
                    Some(false) => {
                        runtime.die("plugin process exited");
                        return;
                    }
                    Some(true) => {}
                    // No answer is not evidence of death; asking again would be
                    // a poll loop with nothing to learn.
                    None => return,
                }
            })
            .expect("spawn plugin liveness poller");
    }

    /// Whether the published transport is still the one carrying `managed`.
    fn transport_holds(&self, managed: eb_api::process::ManagedPid) -> bool {
        self.transport
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|transport| transport.managed == managed)
    }

    fn write_loop(&self, mut stdin: ChildStdin, queue: Receiver<Vec<u8>>) {
        while let Ok(frame) = queue.recv() {
            if stdin
                .write_all(&frame)
                .and_then(|()| stdin.flush())
                .is_err()
            {
                // Either the child died or its stdin was closed. Nothing queued
                // can be delivered any more, so take the plugin down properly
                // instead of quietly dropping later frames.
                self.die("plugin stdin write failed");
                break;
            }
        }
    }

    fn spawn_reader(&self, stdout: std::process::ChildStdout) {
        let runtime = self.this();
        std::thread::Builder::new()
            .name(format!("evobuddy-plugin-read-{}", self.discovered.manifest.id))
            .spawn(move || runtime.read_loop(stdout))
            .expect("spawn plugin reader");
    }

    fn read_loop(&self, stdout: std::process::ChildStdout) {
        let mut reader = BufReader::new(stdout);
        loop {
            let frame = match next_frame(&mut reader, MAX_FRAME) {
                Frame::Eof => break,
                Frame::TooLarge => {
                    self.die("plugin exceeded the 8 MiB frame limit");
                    return;
                }
                Frame::Complete(line) => line,
            };
            let text = String::from_utf8_lossy(&frame);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
                continue; // non-JSON noise on stdout is ignored, not fatal
            };
            self.dispatch(message);
        }
        self.die("plugin closed stdout");
    }

    fn dispatch(&self, message: Value) {
        let id = message.get("id").and_then(Value::as_u64);
        // `host.invoke` frames are handled before file-reference inlining: the
        // protocol rejects any `$eb_file` in params.params as `-32602`.
        if crate::host_invoke::is_invoke_candidate(&message) {
            if let Some(response) =
                crate::handle_host_invoke_frame(&self.discovered.manifest.id, &message)
            {
                let _ = self.write_frame(&response);
            }
            return;
        }
        // References are inlined before anything looks at the frame, so a
        // payload larger than MAX_FRAME still arrives intact.
        let message = match self.inline_references(message) {
            Ok(message) => message,
            Err(reason) => {
                self.reject_frame(id, reason);
                return;
            }
        };
        let has_method = message.get("method").is_some();
        let has_id = message.get("id").is_some();
        if has_method && has_id {
            // A request *from* the plugin.
            let id = message.get("id").cloned().unwrap_or(Value::Null);
            // The protocol defines no other host-answered methods; refuse politely.
            let _ = self.write_frame(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "host accepts no plugin requests" }
            }));
            return;
        }
        if has_id {
            // A response to one of our requests.
            let id = message.get("id").and_then(Value::as_u64).unwrap_or(0);
            let result = if let Some(error) = message.get("error") {
                Err(RpcFailure {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("plugin error")
                        .to_string(),
                })
            } else {
                Ok(message.get("result").cloned().unwrap_or(Value::Null))
            };
            if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
                let _ = tx.send(result);
            }
            return;
        }
        if has_method {
            let method = message.get("method").and_then(Value::as_str).unwrap_or("");
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            match method {
                "event.emit" => {
                    let topic = params.get("topic").and_then(Value::as_str).unwrap_or("");
                    let payload = params.get("payload").cloned().unwrap_or(Value::Null);
                    crate::emit_event(&self.discovered.manifest.id, topic, payload);
                }
                "host.action" => self.apply_action(params),
                _ => {}
            }
        }
    }

    /// Validate a `host.action` against the negotiated capability set and the
    /// announced type list, then hand the host only the fields it expects.
    /// Anything rejected is reported back as a `plugin.action_rejected` event
    /// so a plugin page can surface its own mistake instead of going quiet.
    fn apply_action(&self, params: Value) {
        let kind = params.get("type").and_then(Value::as_str).unwrap_or("");
        let outcome = if self.capability_on("host.action") {
            parse_host_action(&params)
        } else {
            Err("握手结果不含 host.action 能力，宿主忽略该动作".to_string())
        };
        let (action_kind, delivered) = match outcome {
            Ok(HostAction::DraftChatPrompt(prompt)) => {
                ("draft_chat_prompt", json!({ "prompt": prompt }))
            }
            Ok(HostAction::OpenEbAction(uri)) => ("open_eb_action", json!({ "uri": uri })),
            Err(reason) => {
                crate::emit_event(
                    &self.discovered.manifest.id,
                    "plugin.action_rejected",
                    json!({ "type": kind, "reason": reason }),
                );
                return;
            }
        };
        crate::apply_host_action(&self.discovered.manifest.id, action_kind, &delivered);
    }

    /// Inline every file reference in an inbound frame — but only when the
    /// handshake granted `file.ref`, so a plugin cannot smuggle a payload past
    /// a downgrade by ignoring the negotiated capability set.
    fn inline_references(&self, message: Value) -> Result<Value, String> {
        if !self.capability_on("file.ref") {
            return if spool::has_reference(&message) {
                Err("插件发来 file-ref，但握手结果不含 file.ref 能力".to_string())
            } else {
                Ok(message)
            };
        }
        spool::resolve(&self.paths.spool_dir, message)
    }

    /// A response whose payload cannot be inlined fails its waiter; a
    /// notification is dropped. Either way the plugin stays up — one bad
    /// reference is not a broken channel.
    fn reject_frame(&self, id: Option<u64>, reason: String) {
        let Some(id) = id else { return };
        if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
            let _ = tx.send(Err(RpcFailure {
                code: -32000,
                message: reason,
            }));
        }
    }

    /// Send a request and wait for its response. Concurrent callers get
    /// independent ids and independent waiters. The plugin's JSON-RPC error
    /// code survives in [`RpcFailure`]. Members above [`spool::INLINE_LIMIT`]
    /// travel as a file reference instead of inline in the frame.
    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcFailure> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let params = match self.spill_params(params) {
            Ok(params) => params,
            Err(error) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(RpcFailure {
                    code: -32603,
                    message: error,
                });
            }
        };
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(error) = self.check_frame_size(&frame) {
            self.pending.lock().unwrap().remove(&id);
            spool::discard(&self.paths.spool_dir, &params);
            return Err(RpcFailure {
                code: -32000,
                message: error,
            });
        }
        if let Err(error) = self.write_frame(&frame) {
            self.pending.lock().unwrap().remove(&id);
            spool::discard(&self.paths.spool_dir, &params);
            return Err(RpcFailure {
                code: -32603,
                message: error,
            });
        }
        match rx.recv_timeout(timeout) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(failure)) => Err(RpcFailure {
                code: failure.code,
                message: format!("{method}: {}", failure.message),
            }),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().unwrap().remove(&id);
                Err(RpcFailure {
                    code: -32000,
                    message: format!("{method} timed out"),
                })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RpcFailure {
                code: -32000,
                message: format!("{method}: plugin channel closed"),
            }),
        }
    }

    /// `rpc.invoke` for the frontend bridge. Waits for `Ready` up to
    /// `READY_WAIT`; a `Dead` plugin fails with its recorded reason.
    pub fn invoke(&self, cmd: &str, args: Value) -> Result<Value, RpcFailure> {
        if let Err(reason) = self.ensure_started() {
            return Err(RpcFailure {
                code: -32000,
                message: reason,
            });
        }
        match self.request(
            "rpc.invoke",
            json!({ "cmd": cmd, "args": args }),
            RPC_TIMEOUT,
        ) {
            Ok(value) => {
                if let Some(error) = value.get("error") {
                    Err(RpcFailure {
                        code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                        message: error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("plugin error")
                            .to_string(),
                    })
                } else {
                    Ok(value.get("result").cloned().unwrap_or(value))
                }
            }
            Err(failure) => Err(failure),
        }
    }

    /// Best-effort `system.shutdown`, then kill the process group.
    pub fn shutdown(&self) {
        if matches!(
            self.phase(),
            Phase::Ready | Phase::Starting | Phase::Degraded(_)
        ) {
            let _ = self.request("system.shutdown", json!({}), SHUTDOWN_TIMEOUT);
        }
        self.kill_transport();
        self.set_phase(Phase::Stopped);
    }

    fn die(&self, reason: &str) {
        // Only a live phase becomes Dead; Stopped (post-shutdown) stays put.
        let mut phase = self.phase.lock().unwrap();
        if matches!(
            *phase,
            Phase::Ready | Phase::Starting | Phase::Degraded(_)
        ) {
            *phase = Phase::Dead(reason.to_string());
            drop(phase);
            self.changed.notify_all();
            self.kill_transport();
            self.fail_all_pending("plugin channel closed");
            crate::emit_event(
                &self.discovered.manifest.id,
                "plugin.crashed",
                json!({ "reason": reason }),
            );
        }
    }

    fn kill_transport(&self) {
        let transport = self.transport.lock().unwrap().take();
        // A restart has to renegotiate: the next process is not bound by the
        // capabilities a previous one agreed to.
        *self.negotiated.lock().unwrap() = None;
        if let Some(transport) = transport {
            let _ = self.supervisor.stop_managed(transport.managed);
        }
        self.fail_all_pending("plugin channel closed");
    }

    fn fail_all_pending(&self, reason: &str) {
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(RpcFailure {
                code: -32000,
                message: reason.to_string(),
            }));
        }
    }

    /// Keep the routing members inline: `rpc.invoke` spills only `args`, so a
    /// plugin can still dispatch on `cmd` without opening a file. Params
    /// without an `args` member are spilled whole. Spilling is the `file.ref`
    /// capability, so a degraded plugin is never handed a reference it was told
    /// not to expect.
    fn spill_params(&self, params: Value) -> Result<Value, String> {
        if !self.capability_on("file.ref") {
            return Ok(params);
        }
        let Value::Object(mut members) = params else {
            return spool::maybe_spill(&self.paths.spool_dir, params);
        };
        if let Some(args) = members.remove("args") {
            let args = spool::maybe_spill(&self.paths.spool_dir, args)?;
            members.insert("args".to_string(), args);
            return Ok(Value::Object(members));
        }
        spool::maybe_spill(&self.paths.spool_dir, Value::Object(members))
    }

    /// Without `file.ref` the frame limit is a wall: fail this one request
    /// instead of writing a line the plugin cannot read.
    fn check_frame_size(&self, frame: &Value) -> Result<(), String> {
        if self.capability_on("file.ref") {
            return Ok(());
        }
        let bytes = serde_json::to_string(frame)
            .map(|line| line.len())
            .map_err(|error| error.to_string())?;
        if bytes > MAX_FRAME {
            return Err(format!(
                "请求 {bytes} 字节，超过 {MAX_FRAME} 字节帧上限，且握手未授予 file.ref 能力"
            ));
        }
        Ok(())
    }

    fn write_frame(&self, frame: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(frame).map_err(|e| e.to_string())?;
        line.push('\n');
        self.write_line(&line)
    }

    fn write_line(&self, line: &str) -> Result<(), String> {
        // Clone the sender out of the lock and release it before queueing: the
        // transport lock is held for the duration of a `Mutex::lock`, never for
        // a pipe write, so `kill_transport` stays reachable while a plugin is
        // ignoring its stdin.
        let writer = self
            .transport
            .lock()
            .unwrap()
            .as_ref()
            .map(|transport| transport.writer.clone());
        let Some(writer) = writer else {
            return Err("plugin is not running".to_string());
        };
        // `SyncSender::send_timeout` is unstable, so the deadline is polled.
        // The sleep only happens on the contended path.
        let deadline = Instant::now() + WRITE_DEADLINE;
        let mut frame = line.as_bytes().to_vec();
        loop {
            match writer.try_send(std::mem::take(&mut frame)) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Full(rejected)) => {
                    frame = rejected;
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "plugin stdin is backed up: no queue slot within {} ms",
                            WRITE_DEADLINE.as_millis()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                // The writer thread retired with the transport.
                Err(mpsc::TrySendError::Disconnected(rejected)) => {
                    let _ = rejected;
                    return Err("plugin is not running".to_string());
                }
            }
        }
    }
}

/// The plugin's private directories. Nothing else may be written on a plugin's
/// behalf, and a file reference is only honoured inside [`RuntimePaths::spool_dir`].
pub(crate) struct RuntimePaths {
    /// Handed to the child as `data_dir`.
    data_dir: PathBuf,
    /// `<data_dir>/spool` — the only directory a reference may point into.
    spool_dir: PathBuf,
}

impl RuntimePaths {
    fn for_plugin(id: &str) -> Self {
        Self::under(&default_data_root(), id)
    }

    pub(crate) fn under(base: &Path, id: &str) -> Self {
        let data_dir = base.join(id);
        let spool_dir = spool::spool_dir(&data_dir);
        Self { data_dir, spool_dir }
    }
}

fn default_data_root() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".evobuddy").join("plugin-data")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest;
    use eb_api::process::{ManagedProcessInfo, SidecarSpec};
    use std::collections::HashMap as Map;
    use std::process::{Child, Command};
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    /// A supervisor with the same contract as the host's (piped stdio,
    /// drained stderr) but no process groups — enough for protocol tests.
    struct TestSupervisor {
        children: Mutex<Map<ManagedPidU, Child>>,
        stderr_lines: Arc<AtomicUsize>,
    }

    // Local alias so the map key reads clearly in tests.
    type ManagedPidU = eb_api::process::ManagedPid;

    impl TestSupervisor {
        fn new() -> Self {
            Self {
                children: Mutex::new(Map::new()),
                stderr_lines: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn spawn(&self, spec: SidecarSpec, keep_stdio: bool) -> (ManagedPidU, Option<ChildStdin>, Option<std::process::ChildStdout>) {
            let mut command = Command::new(&spec.program);
            command
                .args(&spec.args)
                .envs(spec.env.iter().map(|(k, v)| (k, v)))
                .stdin(if keep_stdio { Stdio::piped() } else { Stdio::null() })
                .stdout(if keep_stdio { Stdio::piped() } else { Stdio::null() })
                .stderr(Stdio::piped());
            let mut child = command.spawn().expect("spawn fixture");
            if let Some(stderr) = child.stderr.take() {
                let counter = self.stderr_lines.clone();
                std::thread::spawn(move || {
                    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                        counter.fetch_add(1, Ordering::SeqCst);
                        let _ = line;
                    }
                });
            }
            let stdin = if keep_stdio { child.stdin.take() } else { None };
            let stdout = if keep_stdio { child.stdout.take() } else { None };
            let pid = {
                let mut children = self.children.lock().unwrap();
                let id = eb_api::process::ManagedPid(children.len() as u64 + 1);
                children.insert(id, child);
                id
            };
            (pid, stdin, stdout)
        }
    }

    use std::process::Stdio;

    impl ProcessSupervisor for TestSupervisor {
        fn spawn_managed(&self, _plugin_id: &str, spec: SidecarSpec) -> Result<ManagedPidU, String> {
            Ok(self.spawn(spec, false).0)
        }
        fn spawn_channel(&self, _plugin_id: &str, spec: SidecarSpec) -> Result<eb_api::process::ManagedChild, String> {
            let (pid, stdin, stdout) = self.spawn(spec, true);
            Ok(eb_api::process::ManagedChild { pid, stdin, stdout })
        }
        fn stop_managed(&self, pid: ManagedPidU) -> Result<(), String> {
            let child = self.children.lock().unwrap().remove(&pid);
            if let Some(mut child) = child {
                let _ = child.kill();
                let _ = child.wait();
            }
            Ok(())
        }
        fn list_managed(&self, _plugin_id: &str) -> Vec<ManagedProcessInfo> {
            Vec::new()
        }
        fn poll_managed(&self, pid: ManagedPidU) -> Option<bool> {
            let mut children = self.children.lock().unwrap();
            let Some(child) = children.get_mut(&pid) else {
                return Some(false);
            };
            let exited = child.try_wait().ok().flatten().is_some();
            if exited {
                children.remove(&pid);
            }
            Some(!exited)
        }
    }

    fn fixture_runtime() -> (Arc<PluginRuntime>, Arc<TestSupervisor>) {
        fixture_runtime_from("ext-fixture")
    }

    /// One data/spool root per runtime: the file-reference tests assert on what
    /// a channel leaves behind, which a shared directory would make meaningless
    /// — and a second fixture must not inherit the first plugin's spills.
    fn fixture_runtime_from(dir: &str) -> (Arc<PluginRuntime>, Arc<TestSupervisor>) {
        static SEQUENCES: AtomicUsize = AtomicUsize::new(0);
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(dir);
        // Tests are debug builds; make sure the fixture script is executable
        // regardless of how the checkout materialized its mode bits.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = root.join("backend").join("ndjson_plugin.sh");
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        let text = std::fs::read_to_string(root.join("plugin.json")).unwrap();
        let discovered = manifest::parse(&root, &text).unwrap();
        let supervisor = Arc::new(TestSupervisor::new());
        let base = std::env::temp_dir().join(format!(
            "eb-runtime-{}-{}-{}",
            dir,
            std::process::id(),
            SEQUENCES.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&base);
        let paths = RuntimePaths::under(&base, &discovered.manifest.id);
        let runtime = PluginRuntime::with_paths(discovered, supervisor.clone(), paths);
        (runtime, supervisor)
    }

    fn invoke(runtime: &PluginRuntime, cmd: &str) -> Result<Value, RpcFailure> {
        runtime.invoke(cmd, serde_json::json!({}))
    }

    struct IsolatedState {
        base: std::path::PathBuf,
    }

    impl IsolatedState {
        fn new(tag: &str) -> Self {
            static SEQUENCES: AtomicUsize = AtomicUsize::new(0);
            let base = std::env::temp_dir().join(format!(
                "eb-runtime-state-{tag}-{}-{}",
                std::process::id(),
                SEQUENCES.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&base);
            crate::test_reset_registry(base.join("plugin-state.json"));
            Self { base }
        }
    }

    impl Drop for IsolatedState {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// These tests spawn real plugin processes; running them in parallel
    /// makes process startup dominate the timing assertions. Serialize them,
    /// and serialize with the lib's global approval-state tests too.
    use crate::TEST_SERIAL as SERIAL;

    #[test]
    fn a_version_mismatch_clips_the_declared_capabilities_to_the_baseline() {
        let negotiated = match negotiate(&json!({
            "supported_protocol": 99,
            "capabilities": ["rpc.invoke", "event.emit", "file.ref", "host.action"]
        })) {
            Outcome::Degraded(negotiated) => negotiated,
            Outcome::Ready(_) => panic!("a foreign version must degrade, never die"),
        };
        assert_eq!(negotiated.protocol, 99);
        assert_eq!(
            negotiated.capabilities,
            vec!["rpc.invoke".to_string(), "event.emit".to_string()]
        );
        assert!(!negotiated.has("file.ref"));
        // The reason is what the badge shows, so it has to name both sides.
        let reason = degrade_reason(&negotiated);
        assert!(reason.contains("99"), "{reason}");
        assert!(reason.contains(&PROTOCOL_VERSION.to_string()), "{reason}");
    }

    #[test]
    fn a_matching_handshake_intersects_and_reorders_to_the_host_list() {
        let negotiated = match negotiate(&json!({
            "supported_protocol": PROTOCOL_VERSION,
            "capabilities": ["file.ref", "telepathy", "rpc.invoke"]
        })) {
            Outcome::Ready(negotiated) => negotiated,
            Outcome::Degraded(_) => panic!("same version is not a downgrade"),
        };
        // Host order, nothing the plugin did not claim, nothing unknown.
        assert_eq!(
            negotiated.capabilities,
            vec!["rpc.invoke".to_string(), "file.ref".to_string()]
        );
        assert!(!negotiated.has("host.action"));
    }

    #[test]
    fn a_handshake_without_capabilities_assumes_the_full_host_set() {
        // Plugins written before capability negotiation must not lose features.
        let negotiated = match negotiate(&json!({ "supported_protocol": PROTOCOL_VERSION })) {
            Outcome::Ready(negotiated) => negotiated,
            Outcome::Degraded(_) => panic!("no version means this version"),
        };
        assert_eq!(
            negotiated.capabilities,
            HOST_CAPABILITIES
                .iter()
                .map(|capability| capability.to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn handshake_then_invoke() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        let result = invoke(&runtime, "ping").expect("invoke");
        assert_eq!(result.get("ok").and_then(Value::as_bool), Some(true));
        assert!(matches!(runtime.phase(), Phase::Ready));
        runtime.shutdown();
    }

    #[test]
    fn concurrent_rpc_does_not_block() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        let slow_runtime = Arc::clone(&runtime);
        let slow = std::thread::spawn(move || invoke(&slow_runtime, "slow"));
        // Give the slow request a head start so it is in flight.
        std::thread::sleep(Duration::from_millis(50));
        let start = Instant::now();
        let fast = invoke(&runtime, "ping").expect("fast invoke");
        let elapsed = start.elapsed();
        assert_eq!(fast.get("ok").and_then(Value::as_bool), Some(true));
        // The slow command sleeps 1s; a serial channel would make the fast
        // invoke wait for it.
        assert!(elapsed < Duration::from_millis(900), "fast invoke blocked: {elapsed:?}");
        let slow = slow.join().unwrap().expect("slow invoke");
        assert_eq!(slow.get("slow").and_then(Value::as_bool), Some(true));
        runtime.shutdown();
    }

    #[test]
    fn stderr_flood_does_not_deadlock() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, supervisor) = fixture_runtime();
        let result = invoke(&runtime, "flood").expect("flood invoke");
        assert_eq!(result.get("flooded").and_then(Value::as_bool), Some(true));
        // The drain thread saw the noise — proof stderr was consumed, not
        // left to fill the pipe.
        let lines = supervisor.stderr_lines.load(Ordering::SeqCst);
        assert!(lines > 1000, "expected drained stderr lines, got {lines}");
        runtime.shutdown();
    }

    #[test]
    fn plugin_error_surfaces_code_and_message() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        let failure = invoke(&runtime, "boom").unwrap_err();
        assert_eq!(failure.code, -32001);
        assert!(failure.message.ends_with("boom"), "{}", failure.message);
        runtime.shutdown();
    }

    #[test]
    fn an_unknown_command_still_returns_method_not_found() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        let failure = invoke(&runtime, "unknown_cmd").unwrap_err();
        assert_eq!(failure.code, -32601);
        assert!(!failure.message.is_empty());
        runtime.shutdown();
    }

    #[test]
    fn event_emit_reaches_sink() {
        let _serial = SERIAL.lock().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
        let sink_seen = Arc::clone(&seen);
        crate::set_event_sink(Arc::new(move |plugin, topic, payload| {
            sink_seen.lock().unwrap().push((plugin.to_string(), topic.to_string(), payload));
        }));
        let (runtime, _sup) = fixture_runtime();
        invoke(&runtime, "emit").expect("emit invoke");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            {
                let events = seen.lock().unwrap();
                if events.iter().any(|(_, topic, _)| topic == "fixture.ping") {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "event.emit never arrived");
            std::thread::sleep(Duration::from_millis(20));
        }
        runtime.shutdown();
    }

    #[test]
    fn plugin_exit_marks_dead_and_fails_invokes() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        // "exit" makes the fixture quit without responding; the reader sees
        // EOF and the runtime goes Dead.
        let _ = invoke(&runtime, "exit");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(runtime.phase(), Phase::Dead(_)) {
            assert!(Instant::now() < deadline, "runtime never went Dead");
            std::thread::sleep(Duration::from_millis(20));
        }
        let failure = invoke(&runtime, "ping").unwrap_err();
        assert_eq!(failure.code, -32000);
    }

    /// The case `read_loop` cannot see: the plugin exits but leaves its stdout
    /// open in a child, so no EOF ever arrives. Only the process poll moves it off
    /// `Ready` — no rescan, no shutdown, and no 60-second RPC timeout in between.
    #[test]
    fn a_child_that_exits_with_open_pipes_is_reaped_without_a_rescan() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, sup) = fixture_runtime();
        runtime.ensure_started().expect("fixture starts");
        let managed = runtime
            .transport
            .lock()
            .unwrap()
            .as_ref()
            .map(|transport| transport.managed)
            .expect("transport after start");
        // Not `invoke`, which would sit on RPC_TIMEOUT waiting for a frame that
        // this branch deliberately never sends.
        let _ = runtime.request(
            "rpc.invoke",
            json!({ "cmd": "leak", "args": {} }),
            Duration::from_millis(300),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Phase::Dead(reason) = runtime.phase() {
                assert!(reason.contains("exited"), "{reason}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the poller never took the plugin off Ready: {:?}",
                runtime.phase()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            runtime.transport.lock().unwrap().is_none(),
            "the dead channel is closed"
        );
        assert_eq!(
            sup.poll_managed(managed),
            Some(false),
            "and the process was reaped rather than left behind"
        );
    }

    /// A stop that lands while a start is in flight used to be overwritten: the
    /// start thread published its own phase unconditionally, so the plugin came
    /// back `Ready` with nothing behind it — or `Dead`, with a `plugin.crashed`
    /// event for a plugin the user stopped on purpose, and `Dead` refuses every
    /// later start. Only a phase still `Starting` may be finished.
    #[test]
    fn a_finished_start_cannot_overwrite_a_stop() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        runtime.set_phase(Phase::Starting);
        runtime.shutdown();
        assert!(matches!(runtime.phase(), Phase::Stopped));
        assert!(
            !runtime.finish_start(Phase::Ready),
            "a superseded start must not publish Ready"
        );
        assert!(
            !runtime.finish_start(Phase::Dead("stale reason".to_string())),
            "and must not publish a dead reason either"
        );
        assert!(matches!(runtime.phase(), Phase::Stopped), "the stop stands");
        // The slot is reusable, which is what `Dead` would have blocked.
        invoke(&runtime, "ping").expect("restart after a superseded start");
        assert!(matches!(runtime.phase(), Phase::Ready));
        finish(&runtime);
    }

    /// The other half: the shape the old race left behind must not be a dead
    /// end. `Ready` with no transport restarts instead of failing every call
    /// with "plugin is not running" forever.
    #[test]
    fn a_ready_runtime_with_no_transport_starts_again() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        runtime.set_phase(Phase::Ready);
        invoke(&runtime, "ping").expect("a Ready with no child must restart, not stall");
        assert!(matches!(runtime.phase(), Phase::Ready));
        assert!(
            invoke(&runtime, "ping").is_ok(),
            "and the restarted channel keeps working"
        );
        finish(&runtime);
    }

    /// A plugin that never reads its stdin used to be able to stop the host:
    /// `write_line` held the transport lock across `write_all`, so once the pipe
    /// filled, the writer blocked holding the lock `kill_transport` needs — and
    /// `shutdown` hung forever. Stdin now belongs to a writer thread behind a
    /// bounded queue, so the caller is refused and the kill stays reachable.
    #[test]
    fn a_plugin_that_never_reads_stdin_cannot_wedge_the_host() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, supervisor) = fixture_runtime_from("ext-fixture");
        // `sleep` never touches its stdin: after ~64 KiB the pipe is full for
        // the lifetime of the child.
        let (pid, stdin, _stdout) = supervisor.spawn(
            SidecarSpec {
                name: "wedged".to_string(),
                program: PathBuf::from("/bin/sleep"),
                args: vec!["120".to_string()],
                env: Vec::new(),
                cwd: None,
                kill_on_host_exit: true,
            },
            true,
        );
        runtime.attach_transport(stdin.expect("piped stdin"), pid);
        runtime.set_phase(Phase::Ready);

        let frame = "x".repeat(256 * 1024);
        let start = Instant::now();
        let mut refused = 0;
        for _ in 0..WRITE_QUEUE + 4 {
            if runtime.write_line(&frame).is_err() {
                refused += 1;
            }
        }
        assert!(refused > 0, "an unbounded queue would accept everything");
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "queueing waited {:?} instead of honouring the write deadline",
            start.elapsed()
        );

        // The point of the change: teardown still reaches the process.
        let killed = Instant::now();
        runtime.shutdown();
        assert!(
            killed.elapsed() < SHUTDOWN_TIMEOUT + Duration::from_secs(2),
            "shutdown took {:?}",
            killed.elapsed()
        );
        assert!(
            !supervisor.children.lock().unwrap().contains_key(&pid),
            "the wedged child must still be stopped"
        );
        assert!(
            matches!(runtime.phase(), Phase::Stopped),
            "shutdown leaves the plugin stopped"
        );
        assert_eq!(
            runtime.write_line("late\n").unwrap_err(),
            "plugin is not running",
            "a retired transport refuses instead of queueing into nothing"
        );
        let _ = std::fs::remove_dir_all(&runtime.paths.data_dir);
    }

    /// The write path is also a liveness signal: a frame that cannot be
    /// delivered means the child is gone, and the plugin must go `Dead` instead
    /// of quietly accepting frames nobody will ever read.
    #[test]
    fn a_closed_stdin_marks_the_plugin_dead() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, supervisor) = fixture_runtime_from("ext-fixture");
        let (pid, stdin, _stdout) = supervisor.spawn(
            SidecarSpec {
                name: "gone".to_string(),
                program: PathBuf::from("/bin/sleep"),
                args: vec!["120".to_string()],
                env: Vec::new(),
                cwd: None,
                kill_on_host_exit: true,
            },
            true,
        );
        runtime.attach_transport(stdin.expect("piped stdin"), pid);
        runtime.set_phase(Phase::Ready);
        // Somebody kills the child behind the runtime's back — a crash, or an
        // operator. The next write finds out.
        supervisor.stop_managed(pid).unwrap();
        runtime.write_line("{\"jsonrpc\":\"2.0\"}\n").unwrap_or(());

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Phase::Dead(reason) = runtime.phase() {
                assert!(reason.contains("stdin"), "{reason}");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "a write to a dead child never reported Dead (phase {:?})",
                runtime.phase()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&runtime.paths.data_dir);
    }

    /// A stream that never writes a newline used to be checked only *after*
    /// `read_until` returned, which is never: the limit decided the size of the
    /// host's buffer, not the other way round. A 4 MiB flood must cost the host
    /// `limit + 1` bytes and nothing more.
    #[test]
    fn an_unterminated_stream_costs_the_host_only_the_frame_limit() {
        struct Counted<'a> {
            inner: &'a [u8],
            taken: Arc<AtomicUsize>,
        }

        impl Read for Counted<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = Read::read(&mut self.inner, buf)?;
                self.taken.fetch_add(n, Ordering::SeqCst);
                Ok(n)
            }
        }

        const LIMIT: usize = 64;
        let flood = vec![b'a'; 4 * 1024 * 1024];
        let taken = Arc::new(AtomicUsize::new(0));
        // Capacity 1 so the counter sees exactly what the frame reader consumed,
        // not one BufReader fill.
        let mut reader = BufReader::with_capacity(1, Counted { inner: &flood, taken: taken.clone() });
        assert!(matches!(next_frame(&mut reader, LIMIT), Frame::TooLarge));
        assert_eq!(
            taken.load(Ordering::SeqCst),
            LIMIT + 1,
            "the read itself must stop at the limit"
        );
    }

    /// The newline separates frames; it is not payload. A frame of exactly the
    /// limit is legal, and one byte more is not.
    #[test]
    fn a_frame_of_exactly_the_limit_is_a_frame() {
        let mut exact = BufReader::new(&b"12345678\n"[..]);
        match next_frame(&mut exact, 8) {
            Frame::Complete(bytes) => assert_eq!(bytes, b"12345678".to_vec()),
            other => panic!("exactly the limit must not overflow: {other:?}"),
        }
        let mut over = BufReader::new(&b"123456789\n"[..]);
        assert!(
            matches!(next_frame(&mut over, 8), Frame::TooLarge),
            "one byte past the limit has to be refused"
        );
    }

    /// A child killed mid-write leaves a final frame with no newline behind. It
    /// is complete as far as the stream goes, and the pass after it is EOF.
    #[test]
    fn a_final_frame_without_a_newline_is_still_delivered() {
        let mut reader = BufReader::new(&b"{\"id\":1}"[..]);
        match next_frame(&mut reader, 64) {
            Frame::Complete(bytes) => assert_eq!(bytes, b"{\"id\":1}".to_vec()),
            other => panic!("a short final frame is not an overflow: {other:?}"),
        }
        assert!(matches!(next_frame(&mut reader, 64), Frame::Eof));
        let mut empty = BufReader::new(&b""[..]);
        assert!(matches!(next_frame(&mut empty, 64), Frame::Eof));
    }

    fn spool_entries(runtime: &PluginRuntime) -> usize {
        std::fs::read_dir(&runtime.paths.spool_dir)
            .map(|entries| entries.count())
            .unwrap_or(0)
    }

    /// Stop the fixture and drop the per-runtime data dir.
    fn finish(runtime: &PluginRuntime) {
        runtime.shutdown();
        let _ = std::fs::remove_dir_all(&runtime.paths.data_dir);
    }

    #[test]
    fn args_beyond_the_frame_limit_cross_as_a_file_reference() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        // 12 MiB: inline, this frame would blow MAX_FRAME and kill the plugin.
        let args = json!({ "blob": "a".repeat(12 * 1024 * 1024) });
        let expected = serde_json::to_string(&args).unwrap().len() as u64;
        let result = runtime.invoke("big_echo", args).expect("big_echo");
        assert_eq!(result.get("spilled").and_then(Value::as_bool), Some(true));
        assert_eq!(result.get("bytes").and_then(Value::as_u64), Some(expected));
        assert_eq!(spool_entries(&runtime), 0, "the reader must claim the spill");
        finish(&runtime);
    }

    #[test]
    fn a_large_result_crosses_as_a_file_reference() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        let result = invoke(&runtime, "big_result").expect("big_result");
        let blob = result.get("blob").and_then(Value::as_str).expect("blob");
        assert_eq!(blob.len(), 3_000_000);
        assert_eq!(spool_entries(&runtime), 0, "the host must claim the spill");
        finish(&runtime);
    }

    #[test]
    fn a_large_event_payload_crosses_as_a_file_reference() {
        let _serial = SERIAL.lock().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
        let sink_seen = Arc::clone(&seen);
        crate::set_event_sink(Arc::new(move |plugin, topic, payload| {
            sink_seen.lock().unwrap().push((plugin.to_string(), topic.to_string(), payload));
        }));
        let (runtime, _sup) = fixture_runtime();
        invoke(&runtime, "big_event").expect("big_event");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let events = seen.lock().unwrap();
                if let Some((_, _, payload)) = events.iter().find(|(_, topic, _)| topic == "fixture.big") {
                    let blob = payload.get("blob").and_then(Value::as_str).expect("blob");
                    assert_eq!(blob.len(), 2_000_000);
                    break;
                }
            }
            assert!(Instant::now() < deadline, "the spooled event never arrived");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(spool_entries(&runtime), 0);
        finish(&runtime);
    }

    #[test]
    fn a_reference_outside_the_spool_fails_only_that_rpc() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        let failure = invoke(&runtime, "ref_outside").unwrap_err();
        assert_eq!(failure.code, -32000);
        assert!(
            failure.message.contains("outside the spool dir"),
            "{}",
            failure.message
        );
        assert!(std::path::Path::new("/etc/hosts").is_file());
        // One bad reference is not a broken channel.
        assert_eq!(
            invoke(&runtime, "ping").unwrap().get("ok").and_then(Value::as_bool),
            Some(true)
        );
        finish(&runtime);
    }

    #[test]
    fn a_reference_with_a_wrong_byte_count_fails_only_that_rpc() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        let failure = invoke(&runtime, "ref_bad_bytes").unwrap_err();
        assert_eq!(failure.code, -32000);
        assert!(failure.message.contains("declared"), "{}", failure.message);
        assert_eq!(
            invoke(&runtime, "ping").unwrap().get("ok").and_then(Value::as_bool),
            Some(true)
        );
        finish(&runtime);
    }

    #[test]
    fn a_bad_reference_in_a_notification_is_dropped() {
        let _serial = SERIAL.lock().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
        let sink_seen = Arc::clone(&seen);
        crate::set_event_sink(Arc::new(move |plugin, topic, payload| {
            sink_seen.lock().unwrap().push((plugin.to_string(), topic.to_string(), payload));
        }));
        let (runtime, _sup) = fixture_runtime();
        invoke(&runtime, "ref_bad_event").expect("ref_bad_event");
        // The notification precedes the response on the same stream, so it has
        // already been dispatched by the time the invoke returns.
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !seen.lock().unwrap().iter().any(|(_, topic, _)| topic == "fixture.bad"),
            "a notification with an unusable reference must not reach the sink"
        );
        assert!(matches!(runtime.phase(), Phase::Ready));
        finish(&runtime);
    }

    #[test]
    fn stale_spool_files_are_swept_when_the_plugin_starts() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime();
        std::fs::create_dir_all(&runtime.paths.spool_dir).unwrap();
        let stale = runtime.paths.spool_dir.join("stale.json");
        std::fs::write(&stale, "{}").unwrap();
        let expired = std::time::SystemTime::now() - spool::SPOOL_TTL - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(expired)
            .unwrap();
        invoke(&runtime, "ping").expect("ping");
        assert!(!stale.exists(), "an expired spill must be swept at start");
        finish(&runtime);
    }

    /// Install a capture sink for `event.emit`-style host notifications. The
    /// slot is process-wide and these tests hold `SERIAL`, so a fixture never
    /// sees another test's events in a fresh capture.
    /// What the host's event sink saw: `(plugin_id, topic, payload)`.
    type Emitted = Arc<Mutex<Vec<(String, String, Value)>>>;

    fn capture_events() -> Emitted {
        let seen = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
        let sink_seen = Arc::clone(&seen);
        crate::set_event_sink(Arc::new(move |plugin, topic, payload| {
            sink_seen
                .lock()
                .unwrap()
                .push((plugin.to_string(), topic.to_string(), payload));
        }));
        seen
    }

    fn rejections(seen: &Emitted) -> Vec<Value> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(_, topic, _)| topic == "plugin.action_rejected")
            .map(|(_, _, payload)| payload.clone())
            .collect()
    }

    /// Notifications travel on the reader thread, so an assertion about one has
    /// to wait for it rather than assume the frame already landed.
    fn wait_for_rejections(seen: &Emitted, want: usize) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let found = rejections(seen);
            if found.len() >= want {
                return found;
            }
            assert!(
                Instant::now() < deadline,
                "only {}/{} rejections arrived: {found:?}",
                found.len(),
                want
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_protocol_mismatch_degrades_to_the_baseline_instead_of_dying() {
        let _serial = SERIAL.lock().unwrap();
        let seen = capture_events();
        let (runtime, _sup) = fixture_runtime_from("ext-degraded");
        // Starting is lazy; the handshake happens with the first call.
        assert_eq!(invoke(&runtime, "ping").expect("ping")["ok"], json!(true));
        let phase = runtime.phase();
        assert!(
            matches!(phase, Phase::Degraded(_)),
            "a foreign protocol version must stay alive: {phase:?}"
        );
        // The plugin claimed file.ref and host.action; the version mismatch
        // clips them, and the clip is what the runtime enforces.
        assert_eq!(
            runtime.capabilities(),
            vec!["rpc.invoke".to_string(), "event.emit".to_string()]
        );
        let degraded = {
            let events = seen.lock().unwrap();
            events
                .iter()
                .find(|(_, topic, _)| topic == "plugin.degraded")
                .map(|(_, _, payload)| payload.clone())
        };
        let reason = match degraded {
            Some(payload) => payload["reason"].as_str().unwrap_or_default().to_string(),
            None => panic!("a downgrade must be announced, not silent"),
        };
        assert!(reason.contains("99"), "{reason}");
        assert!(reason.contains("file.ref"), "{reason}");
        finish(&runtime);
    }

    #[test]
    fn a_degraded_plugin_must_not_send_file_references() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime_from("ext-degraded");
        let failure = invoke(&runtime, "big_result").unwrap_err();
        assert_eq!(failure.code, -32000);
        assert!(failure.message.contains("file.ref"), "{}", failure.message);
        assert!(
            matches!(runtime.phase(), Phase::Degraded(_)),
            "a refused reference is one bad frame, not a dead channel"
        );
        // Refusing to read a spill leaves it to the writer, and to the sweep.
        assert_eq!(spool_entries(&runtime), 1);
        finish(&runtime);
    }

    #[test]
    fn a_degraded_plugin_has_no_outbound_file_reference_either() {
        let _serial = SERIAL.lock().unwrap();
        let (runtime, _sup) = fixture_runtime_from("ext-degraded");
        // 9 MiB of args will not fit one frame, and spilling them is not
        // negotiated: this fails the request instead of wedging the pipe.
        let failure = runtime
            .invoke(
                "big_echo",
                json!({ "blob": "a".repeat(9 * 1024 * 1024) }),
            )
            .unwrap_err();
        assert_eq!(failure.code, -32000);
        assert!(failure.message.contains("帧上限"), "{}", failure.message);
        assert_eq!(
            spool_entries(&runtime),
            0,
            "without file.ref nothing may be written to the spool"
        );
        // The channel is still usable afterwards.
        assert_eq!(invoke(&runtime, "ping").expect("ping")["ok"], json!(true));
        finish(&runtime);
    }

    #[test]
    fn a_degraded_plugin_cannot_use_host_action() {
        let _serial = SERIAL.lock().unwrap();
        let seen = capture_events();
        let applied = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
        let sink_applied = Arc::clone(&applied);
        crate::set_host_action_handler(Arc::new(move |plugin, kind, params| {
            sink_applied
                .lock()
                .unwrap()
                .push((plugin.to_string(), kind.to_string(), params.clone()));
        }));
        let (runtime, _sup) = fixture_runtime_from("ext-degraded");
        invoke(&runtime, "action_draft").expect("action_draft invoke");
        let rejected = wait_for_rejections(&seen, 1).remove(0);
        assert_eq!(rejected["type"], json!("draft_chat_prompt"));
        assert!(
            rejected["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("host.action"),
            "{}",
            rejected["reason"]
        );
        assert!(applied.lock().unwrap().is_empty(), "nothing may reach the host");
        finish(&runtime);
    }

    #[test]
    fn announced_host_actions_reach_the_host_and_the_rest_are_reported() {
        let _serial = SERIAL.lock().unwrap();
        let seen = capture_events();
        let applied = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
        let sink_applied = Arc::clone(&applied);
        crate::set_host_action_handler(Arc::new(move |plugin, kind, params| {
            sink_applied
                .lock()
                .unwrap()
                .push((plugin.to_string(), kind.to_string(), params.clone()));
        }));
        let (runtime, _sup) = fixture_runtime();
        invoke(&runtime, "action_draft").expect("action_draft");
        invoke(&runtime, "action_open").expect("action_open");
        invoke(&runtime, "action_unknown").expect("action_unknown");
        invoke(&runtime, "action_hollow").expect("action_hollow");
        let rejected = wait_for_rejections(&seen, 2);
        let applied = applied.lock().unwrap().clone();
        // Only the two announced types are delivered, with the payload the host
        // itself named — not whatever extra members the plugin sent along.
        assert_eq!(
            applied,
            vec![
                (
                    "fixture-plugin".to_string(),
                    "draft_chat_prompt".to_string(),
                    json!({ "prompt": "从后端预填" })
                ),
                (
                    "fixture-plugin".to_string(),
                    "open_eb_action".to_string(),
                    json!({ "uri": "eb-action://workbench/fixture-plugin?job=1" })
                ),
            ]
        );
        let unknown = rejected
            .iter()
            .find(|payload| payload["type"] == json!("open_url"))
            .expect("the unknown type must be reported");
        assert!(
            unknown["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("open_eb_action"),
            "{}",
            unknown["reason"]
        );
        let hollow = rejected
            .iter()
            .find(|payload| payload["type"] == json!("draft_chat_prompt"))
            .expect("a known type with no prompt must be reported");
        assert!(
            hollow["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("prompt"),
            "{}",
            hollow["reason"]
        );
        assert!(
            matches!(runtime.phase(), Phase::Ready),
            "a rejected action is not a protocol failure"
        );
        finish(&runtime);
    }

    #[test]
    fn host_invoke_is_not_a_negotiated_transport_capability() {
        assert!(!HOST_CAPABILITIES.contains(&"host.invoke"));
    }

    #[test]
    fn host_invoke_frame_is_handled_without_dead_and_falls_back_fail_closed() {
        let _serial = SERIAL.lock().unwrap();
        let _state = IsolatedState::new("fallback");
        let (runtime, _sup) = fixture_runtime();
        runtime.ensure_started().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let sink_capture = Arc::clone(&captured);
        crate::set_event_sink(Arc::new(move |plugin, topic, payload| {
            sink_capture
                .lock()
                .unwrap()
                .push((plugin.to_string(), topic.to_string(), payload));
        }));
        runtime.dispatch(json!({
            "jsonrpc": "2.0",
            "id": 777,
            "method": "host.invoke",
            "params": { "service": "schedule", "method": "list", "params": {} },
        }));
        assert!(matches!(runtime.phase(), Phase::Ready));
        let record = crate::last_call_rejection("fixture-plugin").expect("fallback record");
        assert_eq!(
            record.reason,
            crate::host_invoke::RejectionReason::Undeclared
        );
        assert_eq!(record.service.as_deref(), Some("schedule"));
        assert_eq!(record.method.as_deref(), Some("list"));
        assert_eq!(record.capability.as_deref(), Some("schedule.read"));
        let events = captured.lock().unwrap();
        let (plugin, topic, payload) = events
            .iter()
            .rev()
            .find(|(_, topic, _)| topic == "plugin.call_rejected")
            .expect("plugin.call_rejected event");
        assert_eq!(plugin, "fixture-plugin");
        assert_eq!(topic, "plugin.call_rejected");
        assert_eq!(payload, &record.payload());
        finish(&runtime);
    }

    #[test]
    fn host_invoke_malformed_and_file_ref_frames_do_not_kill_the_plugin() {
        let _serial = SERIAL.lock().unwrap();
        let _state = IsolatedState::new("malformed");
        let (runtime, _sup) = fixture_runtime();
        runtime.ensure_started().unwrap();
        runtime.dispatch(json!({
            "jsonrpc": "2.0",
            "id": 778,
            "method": "host.invoke",
            "params": {
                "service": "schedule",
                "method": "list",
                "params": { "blob": { "$eb_file": { "path": "/etc/hosts", "bytes": 1 } } },
            },
        }));
        runtime.dispatch(json!({
            "jsonrpc": "1.0",
            "id": 779,
            "method": "host.invoke",
            "params": {},
        }));
        assert!(matches!(runtime.phase(), Phase::Ready));
        finish(&runtime);
    }

    #[test]
    fn host_invoke_is_not_gated_by_transport_capability_negotiation() {
        let _serial = SERIAL.lock().unwrap();
        let _state = IsolatedState::new("transport");
        let (runtime, _sup) = fixture_runtime_from("ext-degraded");
        runtime.ensure_started().unwrap();
        assert!(matches!(runtime.phase(), Phase::Degraded(_)));
        runtime.dispatch(json!({
            "jsonrpc": "2.0",
            "id": 780,
            "method": "host.invoke",
            "params": { "service": "schedule", "method": "list", "params": {} },
        }));
        assert!(matches!(runtime.phase(), Phase::Degraded(_)));
        let record = crate::last_call_rejection("degraded-plugin").expect("fallback record");
        assert_eq!(record.reason, crate::host_invoke::RejectionReason::Undeclared);
        assert_eq!(record.service.as_deref(), Some("schedule"));
        finish(&runtime);
    }
}
