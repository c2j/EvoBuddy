//! The stdio NDJSON JSON-RPC 2.0 channel to one external plugin process.
//!
//! One reader thread owns the child's stdout and dispatches every frame:
//! responses go to a pending map keyed by request id (concurrent RPCs never
//! serialize), `event.emit` notifications go to the host's event sink, and
//! `host.action` frames go to the host-action handler. Writes are serialized
//! through one mutex; a single wedged RPC cannot block the pipe for others.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::ChildStdin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use eb_api::process::{ProcessSupervisor, SidecarSpec};
use serde_json::{json, Value};

use crate::manifest::Discovered;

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

/// Protocol version this host speaks. Negotiated in `system.init`.
pub const PROTOCOL_VERSION: u64 = 1;

#[derive(Clone, Debug)]
pub enum Phase {
    Stopped,
    Starting,
    Ready,
    /// Process gone or protocol broken; the string is shown to the user.
    Dead(String),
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
    /// Self-handle for the reader/start threads, which must own an `Arc`.
    weak: Weak<PluginRuntime>,
}

struct Transport {
    stdin: ChildStdin,
    managed: eb_api::process::ManagedPid,
}

#[derive(Clone, Debug)]
pub struct RpcFailure {
    pub code: i64,
    pub message: String,
}

impl PluginRuntime {
    pub fn new(discovered: Discovered, supervisor: Arc<dyn ProcessSupervisor>) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            discovered,
            supervisor,
            phase: Mutex::new(Phase::Stopped),
            changed: Condvar::new(),
            transport: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            weak: weak.clone(),
        })
    }

    pub fn phase(&self) -> Phase {
        self.phase.lock().unwrap().clone()
    }

    fn set_phase(&self, phase: Phase) {
        *self.phase.lock().unwrap() = phase;
        self.changed.notify_all();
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

    /// Bring the plugin to `Ready`, waiting up to `READY_WAIT` when another
    /// thread is already starting it. `Err` carries the dead reason.
    pub fn ensure_started(&self) -> Result<(), String> {
        let deadline = Instant::now() + READY_WAIT;
        loop {
            let phase = self.phase();
            match phase {
                Phase::Ready => return Ok(()),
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
            Ok(()) => self.set_phase(Phase::Ready),
            Err(reason) => {
                self.kill_transport();
                self.set_phase(Phase::Dead(reason.clone()));
                crate::emit_event(&self.discovered.manifest.id, "plugin.crashed", json!({ "reason": reason }));
            }
        }
    }

    fn start_inner(&self) -> Result<(), String> {
        let backend = self
            .discovered
            .manifest
            .backend
            .clone()
            .ok_or("plugin declares no backend")?;
        let data_dir = plugin_data_dir(&self.discovered.manifest.id);
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| format!("cannot create data dir {}: {e}", data_dir.display()))?;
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
        *self.transport.lock().unwrap() = Some(Transport {
            stdin,
            managed: child.pid,
        });
        self.spawn_reader(stdout);
        let init = self
            .request(
                "system.init",
                json!({
                    "data_dir": data_dir,
                    "host_version": env!("CARGO_PKG_VERSION"),
                    "protocol_version": PROTOCOL_VERSION,
                    "capabilities": ["rpc.invoke", "event.emit", "host.action", "sse.events"],
                }),
                INIT_TIMEOUT,
            )
            .map_err(|failure| failure.message)?;
        if let Some(supported) = init.get("supported_protocol").and_then(Value::as_u64) {
            if supported != PROTOCOL_VERSION {
                return Err(format!(
                    "plugin speaks protocol {supported}, host speaks {PROTOCOL_VERSION}"
                ));
            }
        }
        Ok(())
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
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            if line.len() > MAX_FRAME {
                self.die("plugin exceeded the 8 MiB frame limit");
                return;
            }
            let text = String::from_utf8_lossy(&line);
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
        let has_method = message.get("method").is_some();
        let has_id = message.get("id").is_some();
        if has_method && has_id {
            // A request *from* the plugin. The protocol defines no
            // host-answered methods; refuse politely.
            let id = message.get("id").cloned().unwrap_or(Value::Null);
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
                "host.action" => {
                    let kind = params.get("type").and_then(Value::as_str).unwrap_or("");
                    if kind == "draft_chat_prompt" {
                        if let Some(prompt) = params.get("prompt").and_then(Value::as_str) {
                            crate::draft_chat_prompt(prompt);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Send a request and wait for its response. Concurrent callers get
    /// independent ids and independent waiters. The plugin's JSON-RPC error
    /// code survives in [`RpcFailure`].
    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcFailure> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(error) = self.write_frame(&frame) {
            self.pending.lock().unwrap().remove(&id);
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
        if matches!(self.phase(), Phase::Ready | Phase::Starting) {
            let _ = self.request("system.shutdown", json!({}), SHUTDOWN_TIMEOUT);
        }
        self.kill_transport();
        self.set_phase(Phase::Stopped);
    }

    fn die(&self, reason: &str) {
        // Only a live phase becomes Dead; Stopped (post-shutdown) stays put.
        let mut phase = self.phase.lock().unwrap();
        if matches!(*phase, Phase::Ready | Phase::Starting) {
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

    fn write_frame(&self, frame: &Value) -> Result<(), String> {
        let mut transport = self.transport.lock().unwrap();
        let Some(transport) = transport.as_mut() else {
            return Err("plugin is not running".to_string());
        };
        let mut line = serde_json::to_string(frame).map_err(|e| e.to_string())?;
        line.push('\n');
        transport
            .stdin
            .write_all(line.as_bytes())
            .and_then(|()| transport.stdin.flush())
            .map_err(|e| format!("plugin stdin write failed: {e}"))
    }
}

fn plugin_data_dir(id: &str) -> std::path::PathBuf {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    home.join(".evobuddy").join("plugin-data").join(id)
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
    }

    fn fixture_root() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("ext-fixture")
    }

    fn fixture_runtime() -> (Arc<PluginRuntime>, Arc<TestSupervisor>) {
        let root = fixture_root();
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
        let runtime = PluginRuntime::new(discovered, supervisor.clone());
        (runtime, supervisor)
    }

    fn invoke(runtime: &PluginRuntime, cmd: &str) -> Result<Value, RpcFailure> {
        runtime.invoke(cmd, serde_json::json!({}))
    }

    /// These tests spawn real plugin processes; running them in parallel
    /// makes process startup dominate the timing assertions. Serialize them.
    static SERIAL: Mutex<()> = Mutex::new(());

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
}
